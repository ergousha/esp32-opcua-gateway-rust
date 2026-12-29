//! Automated local 250-tag industrial performance benchmark (Phase 2).
//!
//! Calls `gateway_opcua::preload_types()` at startup (matching ESP32 boot) and
//! measures sync time, bundle wire size, heap delta/peak via a counting global
//! allocator, sample throughput, `SampleQueue` `coalesced`/`dropped` counters,
//! `dt_ms` + `json+gzip` compression ratio, Firehose Base64 record size,
//! gzip CPU encode time, and paced store-and-forward drain behavior across:
//!
//! * **Profile A:** Default Firehose-aligned limits (`3,700 B`, `10 s`, `10/min`), no deadband.
//! * **Profile B:** Default Firehose-aligned limits (`3,700 B`, `10 s`, `10/min`), deadband +
//!   `max_silence_s = 3,600` + simulated MQTT outage & paced drain check.
//! * **Profile C:** `5,000 B` wire cap + relaxed `60/min` limiter (local-only comparison).
//!
//! Run:
//! ```sh
//! RUSTUP_TOOLCHAIN=stable cargo run --release -p gateway-host --example bench_250 --target host-tuple -- --duration-s 60 --outage-s 15
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use gateway_core::batcher::{firehose_record_bytes, FIREHOSE_BILLING_UNIT_BYTES};
use gateway_core::settings::{
    DesiredSettings, DEFAULT_BATCH_MAX_BYTES, DEFAULT_MAX_SILENCE_S, MIN_PUBLISH_BATCH_AGE_MS,
    PUBLISH_BATCH_BYTES,
};
use gateway_core::MAX_BUNDLE_BYTES;
use gateway_opcua::{AppliedConfig, Options};
use gateway_runtime::{MqttTransport, PublishLimits, Publisher, QoS, STORE_FORWARD_CAP_BYTES};
use opcua_test_server::documents::{self, Desired};
use opcua_test_server::{Churn, Profile, TestServer};

struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

fn record_peak(live: usize) {
    let mut peak = PEAK_BYTES.load(Ordering::Relaxed);
    while live > peak {
        match PEAK_BYTES.compare_exchange_weak(peak, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => peak = actual,
        }
    }
}

fn reset_heap_peak() -> usize {
    let live = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(live, Ordering::Relaxed);
    live
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            record_peak(live);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() {
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                let live = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
                record_peak(live);
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        next
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[derive(Debug, Parser)]
struct Args {
    /// Measurement window per profile in seconds.
    #[arg(long, default_value_t = 60)]
    duration_s: u64,

    /// Number of tags in the perf profile.
    #[arg(long, default_value_t = 250)]
    tags: usize,

    /// Churn preset (`steady`, `normal`, `burst`).
    #[arg(long, default_value = "normal")]
    churn: String,

    /// Simulated MQTT outage duration (seconds) inside Profile B.
    #[arg(long, default_value_t = 15)]
    outage_s: u64,
}

struct RecordingMqtt {
    online: bool,
    publishes: Vec<(i64, usize)>,
    now_ms: i64,
}

impl RecordingMqtt {
    fn new() -> Self {
        Self {
            online: true,
            publishes: Vec::new(),
            now_ms: 0,
        }
    }
}

impl MqttTransport for RecordingMqtt {
    fn publish(&mut self, _topic: &str, _qos: QoS, _retain: bool, payload: &[u8]) -> Result<()> {
        if !self.online {
            anyhow::bail!("simulated MQTT outage");
        }
        self.publishes.push((self.now_ms, payload.len()));
        Ok(())
    }

    fn subscribe(&mut self, _topic: &str, _qos: QoS) -> Result<()> {
        Ok(())
    }

    fn unsubscribe(&mut self, _topic: &str) -> Result<()> {
        Ok(())
    }
}

struct BenchSpec {
    label: &'static str,
    version: u32,
    include_deadband: bool,
    batch_max_bytes: usize,
    batch_max_age_ms: u64,
    limiter_per_min: u32,
    limiter_max_bytes: usize,
    max_silence_s: u32,
    outage_s: u64,
}

struct BenchResult {
    label: &'static str,
    applied: usize,
    failed: usize,
    srv_publish_ms: u32,
    bundle_bytes: usize,
    sync_ms: u128,
    heap_delta_bytes: isize,
    heap_peak_delta_bytes: usize,
    samples_ingested: u64,
    samples_per_sec: f64,
    queue_dropped: u64,
    queue_coalesced: u64,
    live_batches: u64,
    live_pending_batches: usize,
    batches_published: u64,
    batches_per_min: f64,
    batches_generated_per_min: f64,
    avg_samples_per_batch: f64,
    batches_dropped: u64,
    samples_dropped: u64,
    avg_wire_bytes: f64,
    max_wire_bytes: usize,
    avg_raw_bytes: f64,
    compression_ratio: f64,
    avg_firehose_bytes: usize,
    max_firehose_bytes: usize,
    avg_gzip_cpu_us: f64,
    limiter_refused: u64,
    outage_peak_batches: usize,
    outage_peak_bytes: usize,
    drain_max_in_60s: usize,
    drain_elapsed_ms: u64,
}

const THING: &str = "bench-gw";

async fn run_profile(server: &TestServer, spec: BenchSpec, duration_s: u64) -> Result<BenchResult> {
    let exported = server.export_tags();
    let bundle =
        documents::bundle_from_export_tags(THING, spec.version, &exported, spec.include_deadband);
    let mut desired = Desired::new(server.endpoint(), server.namespace_index());
    desired.batch_max_items = 1_000;
    desired.batch_max_bytes = spec.batch_max_bytes;
    desired.batch_max_age_ms = spec.batch_max_age_ms;
    desired.max_silence_s = spec.max_silence_s;

    let settings: DesiredSettings = serde_json::from_value(desired.to_json(THING, &bundle))?;
    let telemetry = settings.telemetry.effective();
    let config = AppliedConfig::new(settings, &bundle.payload)?;

    let heap_base = reset_heap_peak();
    let (client, driver) = gateway_opcua::new(Options::new("bench"));
    let driver_thread = gateway_opcua::spawn_thread(driver, "opcua-bench", 4 * 1024 * 1024)?;

    let sync_start = Instant::now();
    client.apply(config)?;
    let reported = loop {
        let r = client.reported();
        if r.state.as_str() == "running" && r.cfg_v == spec.version {
            break r;
        }
        if sync_start.elapsed() > Duration::from_secs(30) {
            anyhow::bail!("{}: timed out waiting for running: {r:#?}", spec.label);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let sync_ms = sync_start.elapsed().as_millis();

    let limits = PublishLimits {
        publishes_per_minute: spec.limiter_per_min,
        max_message_bytes: spec.limiter_max_bytes,
    };
    let mut publisher = Publisher::with_options(&telemetry, STORE_FORWARD_CAP_BYTES, limits);
    let mut mqtt = RecordingMqtt::new();

    let started = Instant::now();
    let window = Duration::from_secs(duration_s);
    let outage_start = Duration::from_secs(duration_s / 3);
    let outage_end = outage_start + Duration::from_secs(spec.outage_s);

    let mut samples_ingested = 0u64;
    let mut gzip_cpu_ns = 0u128;
    let mut outage_peak_batches = 0usize;
    let mut outage_peak_bytes = 0usize;
    let mut sim_now_ms = gateway_opcua::system_clock_ms();

    let mut ticker = tokio::time::interval(Duration::from_millis(50));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while started.elapsed() < window {
        ticker.tick().await;
        let elapsed = started.elapsed();
        let now_ms = gateway_opcua::system_clock_ms();
        sim_now_ms = now_ms;
        mqtt.now_ms = now_ms;

        let should_be_online =
            spec.outage_s == 0 || elapsed < outage_start || elapsed >= outage_end;
        if should_be_online && !mqtt.online {
            mqtt.online = true;
            publisher.on_connected();
        } else if !should_be_online && mqtt.online {
            mqtt.online = false;
        }

        let samples = client.drain(128);
        samples_ingested += samples.len() as u64;
        let enc_t0 = Instant::now();
        publisher.ingest(samples, now_ms);
        publisher.tick(&mut mqtt, now_ms);
        gzip_cpu_ns += enc_t0.elapsed().as_nanos();

        if !mqtt.online {
            outage_peak_batches = outage_peak_batches.max(publisher.pending_batches());
            outage_peak_bytes = outage_peak_bytes.max(publisher.pending_bytes());
        }
    }

    // Snapshot steady-state live window counters before post-window flush/drain.
    let live_batches = publisher.published_batches();
    let live_pending_batches = publisher.pending_batches();

    // Flush and drain any remaining buffered outage batches using simulated time
    // so we measure the full paced drain curve without waiting minutes.
    mqtt.online = true;
    publisher.on_connected();
    let drain_start_ms = sim_now_ms;
    let drain_start_idx = mqtt.publishes.len();
    publisher.flush(&mut mqtt, sim_now_ms);
    let mut drain_ms = sim_now_ms;
    while publisher.pending_batches() > 0 && drain_ms - drain_start_ms < 600_000 {
        drain_ms += 1_000;
        mqtt.now_ms = drain_ms;
        publisher.tick(&mut mqtt, drain_ms);
    }
    let drain_elapsed_ms = if mqtt.publishes.len() > drain_start_idx && spec.outage_s > 0 {
        (mqtt.publishes.last().unwrap().0 - drain_start_ms).max(0) as u64
    } else {
        0
    };

    let mut drain_max_in_60s = 0usize;
    for (i, &(ts, _)) in mqtt.publishes.iter().enumerate() {
        let count = mqtt.publishes[..=i]
            .iter()
            .filter(|&&(prev, _)| ts - prev < 60_000)
            .count();
        drain_max_in_60s = drain_max_in_60s.max(count);
    }

    let (queue_dropped, queue_coalesced) = client.queue_counters();
    let live_end = LIVE_BYTES.load(Ordering::Relaxed);
    let peak_end = PEAK_BYTES.load(Ordering::Relaxed);

    let batches_published = publisher.published_batches();
    let published_samples = publisher.published_samples();
    let avg_samples_per_batch = if batches_published > 0 {
        published_samples as f64 / batches_published as f64
    } else {
        0.0
    };
    let wire_total = publisher.published_wire_bytes();
    let raw_total = publisher.published_raw_bytes();
    let avg_wire_bytes = if batches_published > 0 {
        wire_total as f64 / batches_published as f64
    } else {
        0.0
    };
    let avg_raw_bytes = if batches_published > 0 {
        raw_total as f64 / batches_published as f64
    } else {
        0.0
    };
    let compression_ratio = if wire_total > 0 {
        raw_total as f64 / wire_total as f64
    } else {
        0.0
    };
    let max_wire_bytes = publisher.max_wire_batch_bytes();
    let avg_firehose_bytes = firehose_record_bytes(avg_wire_bytes.round() as usize, THING.len());
    let max_firehose_bytes = firehose_record_bytes(max_wire_bytes, THING.len());
    let avg_gzip_cpu_us = if batches_published > 0 {
        (gzip_cpu_ns as f64 / 1_000.0) / batches_published as f64
    } else {
        0.0
    };

    drop(client);
    tokio::task::spawn_blocking(move || driver_thread.join())
        .await?
        .map_err(|_| anyhow::anyhow!("driver thread panicked"))?;

    Ok(BenchResult {
        label: spec.label,
        applied: reported.applied,
        failed: reported.failed,
        srv_publish_ms: reported.srv_publish_ms,
        bundle_bytes: bundle.payload.len(),
        sync_ms,
        heap_delta_bytes: live_end as isize - heap_base as isize,
        heap_peak_delta_bytes: peak_end.saturating_sub(heap_base),
        samples_ingested,
        samples_per_sec: samples_ingested as f64 / duration_s.max(1) as f64,
        queue_dropped,
        queue_coalesced,
        live_batches,
        live_pending_batches,
        batches_published,
        batches_per_min: live_batches as f64 * 60.0 / duration_s.max(1) as f64,
        batches_generated_per_min: (live_batches + live_pending_batches as u64) as f64 * 60.0
            / duration_s.max(1) as f64,
        avg_samples_per_batch,
        batches_dropped: publisher.dropped_batches(),
        samples_dropped: publisher.dropped_samples(),
        avg_wire_bytes,
        max_wire_bytes,
        avg_raw_bytes,
        compression_ratio,
        avg_firehose_bytes,
        max_firehose_bytes,
        avg_gzip_cpu_us,
        limiter_refused: publisher.limiter_refused(),
        outage_peak_batches,
        outage_peak_bytes,
        drain_max_in_60s,
        drain_elapsed_ms,
    })
}

fn print_result(r: &BenchResult) {
    println!("=== {} ===", r.label);
    println!(
        "  applied={} failed={} srv_publish_ms={} sync_ms={} bundle={} B (cap {} B)",
        r.applied, r.failed, r.srv_publish_ms, r.sync_ms, r.bundle_bytes, MAX_BUNDLE_BYTES
    );
    println!(
        "  heap_delta={} B peak_delta={} B (~{:.1} KiB)",
        r.heap_delta_bytes,
        r.heap_peak_delta_bytes,
        r.heap_peak_delta_bytes as f64 / 1024.0
    );
    println!(
        "  samples={} ({:.1}/s) queue_dropped={} queue_coalesced={}",
        r.samples_ingested, r.samples_per_sec, r.queue_dropped, r.queue_coalesced
    );
    println!(
        "  live_batches={} ({:.1}/min pub, {:.2}/min gen) live_pending={} total_batches={} avg_samples/batch={:.1} dropped_batches={} dropped_samples={} limiter_refused={}",
        r.live_batches,
        r.batches_per_min,
        r.batches_generated_per_min,
        r.live_pending_batches,
        r.batches_published,
        r.avg_samples_per_batch,
        r.batches_dropped,
        r.samples_dropped,
        r.limiter_refused
    );
    println!(
        "  wire_avg={:.0} B wire_max={} B raw_avg={:.0} B ratio={:.2}x gzip_cpu_avg={:.1} us/batch",
        r.avg_wire_bytes, r.max_wire_bytes, r.avg_raw_bytes, r.compression_ratio, r.avg_gzip_cpu_us
    );
    println!(
        "  firehose_avg={} B firehose_max={} B (5 KB unit = {} B)",
        r.avg_firehose_bytes, r.max_firehose_bytes, FIREHOSE_BILLING_UNIT_BYTES
    );
    if r.outage_peak_batches > 0 {
        println!(
            "  store_and_forward: peak={} batches ({} B) max_in_60s={} drain_ms={}",
            r.outage_peak_batches, r.outage_peak_bytes, r.drain_max_in_60s, r.drain_elapsed_ms
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(
        env_logger::Env::default()
            .default_filter_or("warn,opcua_client=warn,opcua_server=warn,opcua_crypto=off"),
    )
    .init();

    // Match ESP32 boot order.
    gateway_opcua::preload_types();

    let args = Args::parse();
    let churn: Churn = args.churn.parse()?;
    let server = TestServer::start(opcua_test_server::Options {
        profile: Profile::Perf,
        tags: args.tags,
        churn,
        tick: Duration::from_millis(250),
        ..opcua_test_server::Options::loopback()
    })
    .await?;

    println!(
        "250-tag benchmark: tags={} churn={churn} duration={}s outage_s={}",
        args.tags, args.duration_s, args.outage_s
    );

    let specs = vec![
        BenchSpec {
            label: "Profile A: Default 3,700 B Firehose-safe (no deadband)",
            version: 1,
            include_deadband: false,
            batch_max_bytes: DEFAULT_BATCH_MAX_BYTES,
            batch_max_age_ms: MIN_PUBLISH_BATCH_AGE_MS,
            limiter_per_min: 10,
            limiter_max_bytes: 5_120,
            max_silence_s: DEFAULT_MAX_SILENCE_S,
            outage_s: 0,
        },
        BenchSpec {
            label: "Profile B: Default 3,700 B Firehose-safe (deadband + checkpoint + outage)",
            version: 2,
            include_deadband: true,
            batch_max_bytes: DEFAULT_BATCH_MAX_BYTES,
            batch_max_age_ms: MIN_PUBLISH_BATCH_AGE_MS,
            limiter_per_min: 10,
            limiter_max_bytes: 5_120,
            max_silence_s: DEFAULT_MAX_SILENCE_S,
            outage_s: args.outage_s,
        },
        BenchSpec {
            label: "Profile C: 5,000 B cap + 60/min limiter (local-only comparison)",
            version: 3,
            include_deadband: true,
            batch_max_bytes: PUBLISH_BATCH_BYTES,
            batch_max_age_ms: 30_000,
            limiter_per_min: 60,
            limiter_max_bytes: 5_120,
            max_silence_s: DEFAULT_MAX_SILENCE_S,
            outage_s: 0,
        },
    ];

    let mut results = Vec::new();
    for spec in specs {
        let r = run_profile(&server, spec, args.duration_s).await?;
        print_result(&r);
        assert_eq!(
            r.applied, args.tags,
            "{}: expected all tags applied",
            r.label
        );
        assert_eq!(r.failed, 0, "{}: expected 0 failed tags", r.label);
        assert!(
            r.bundle_bytes < MAX_BUNDLE_BYTES,
            "{}: bundle {} >= {}",
            r.label,
            r.bundle_bytes,
            MAX_BUNDLE_BYTES
        );
        if r.label.starts_with("Profile A") || r.label.starts_with("Profile B") {
            assert!(
                r.max_firehose_bytes < FIREHOSE_BILLING_UNIT_BYTES,
                "{}: Firehose record {} >= {}",
                r.label,
                r.max_firehose_bytes,
                FIREHOSE_BILLING_UNIT_BYTES
            );
        }
        if r.outage_peak_batches > 0 {
            assert!(
                r.drain_max_in_60s <= 8,
                "{}: paced drain exceeded 8/60s ({})",
                r.label,
                r.drain_max_in_60s
            );
        }
        results.push(r);
    }

    server.stop().await;
    Ok(())
}
