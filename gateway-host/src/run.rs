//! Daemon main loop mirroring `src/telemetry/mod.rs`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use gateway_core::DeviceLimits;
use gateway_opcua::Options;
use gateway_runtime::{ConfigPlane, ConfigUpdate, MqttTransport, PublishLimits, Publisher, QOS1};

use crate::metrics::{self, LimiterMetrics, MetricsSnapshot, StoreForwardMetrics};
use crate::mqtt::{MqttEvent, RumqttcTransport};
use crate::store::FileConfigStore;
use crate::RunArgs;

const DRAIN_CHUNK: usize = 128;
const TICK_MS: u64 = 50;

struct PlatformShadowTopics {
    get: String,
    get_accepted: String,
    update_delta: String,
}

impl PlatformShadowTopics {
    fn new(thing: &str) -> Self {
        let base = format!("$aws/things/{thing}/shadow/name/platform");
        Self {
            get: format!("{base}/get"),
            get_accepted: format!("{base}/get/accepted"),
            update_delta: format!("{base}/update/delta"),
        }
    }
}

fn parse_platform_telemetry(payload: &[u8]) -> Option<bool> {
    let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
    v.pointer("/state/desired/telemetry/enabled")
        .or_else(|| v.pointer("/state/telemetry/enabled"))
        .and_then(serde_json::Value::as_bool)
}

pub async fn execute(args: RunArgs) -> Result<()> {
    let limits = DeviceLimits {
        max_tags: args.max_tags,
        max_bundle_bytes: args.max_bundle_bytes,
    };
    let publish_limits = PublishLimits {
        publishes_per_minute: args.limiter_per_min,
        max_message_bytes: args.limiter_max_bytes,
    };
    let started = Instant::now();
    let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(gateway_opcua::system_clock_ms);

    let mut store = FileConfigStore::new(args.state_dir.clone(), limits)?;

    let mut opcua_opts = Options::new(env!("CARGO_PKG_VERSION"));
    opcua_opts.limits = limits;
    opcua_opts.clock = Arc::clone(&clock);
    let (opcua, driver) = gateway_opcua::new(opcua_opts);
    let driver_thread = gateway_opcua::spawn_thread(driver, "opcua", 4 * 1024 * 1024)?;

    let mut config_plane = ConfigPlane::new(
        &args.thing,
        opcua.clone(),
        limits,
        Box::new(|| metrics::rss_bytes().min(u32::MAX as u64) as u32),
    );
    let platform_topics = PlatformShadowTopics::new(&args.thing);

    // Load cached enabled/disabled state before connecting to MQTT.
    config_plane.bootstrap(&store);

    let (mut mqtt, mut mqtt_rx, mqtt_task) = RumqttcTransport::connect(
        &args.thing,
        &args.mqtt_host,
        args.mqtt_port,
        args.max_bundle_bytes as usize,
        publish_limits,
        Arc::clone(&clock),
    );

    let mut telemetry_enabled = args.telemetry_enabled;
    let metrics_snapshot = Arc::new(Mutex::new(MetricsSnapshot {
        thing: args.thing.clone(),
        mqtt_connected: false,
        telemetry_enabled,
        rss_bytes: metrics::rss_bytes(),
        reported: opcua.reported(),
        store_forward: StoreForwardMetrics {
            pending_batches: 0,
            pending_bytes: 0,
            cap_bytes: args.store_forward_bytes,
            dropped_batches: 0,
            published_batches: 0,
        },
        limiter: LimiterMetrics {
            publishes_per_min: publish_limits.publishes_per_minute,
            max_message_bytes: publish_limits.max_message_bytes,
            available: publish_limits.publishes_per_minute,
            refused_total: 0,
        },
    }));

    let metrics_task = args
        .metrics_port
        .map(|port| metrics::spawn(port, Arc::clone(&metrics_snapshot)));

    let mut publisher: Option<Publisher> = None;
    let mut ticker = tokio::time::interval(Duration::from_millis(TICK_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    log::info!(
        "gateway-host running: thing={} mqtt={}:{} caps=[{}, {}] store_forward={} B telemetry={}",
        args.thing,
        args.mqtt_host,
        args.mqtt_port,
        limits.max_tags,
        limits.max_bundle_bytes,
        args.store_forward_bytes,
        telemetry_enabled
    );

    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                log::info!("shutdown signal received; stopping gateway-host");
                break;
            }
            ev = mqtt_rx.recv() => {
                match ev {
                    Some(MqttEvent::Connected) => {
                        log::info!("connected to MQTT {}:{}", args.mqtt_host, args.mqtt_port);
                        if let Err(e) = config_plane.start(&mut mqtt) {
                            log::error!("could not start config plane subscriptions: {e:#}");
                        }
                        let _ = mqtt.subscribe(&platform_topics.get_accepted, QOS1);
                        let _ = mqtt.subscribe(&platform_topics.update_delta, QOS1);
                        let _ = mqtt.publish(&platform_topics.get, QOS1, false, b"");
                    }
                    Some(MqttEvent::Disconnected) => {
                        log::warn!("MQTT connection lost; buffering telemetry in ring buffer");
                    }
                    Some(MqttEvent::Message { topic, data }) => {
                        if topic == platform_topics.get_accepted || topic == platform_topics.update_delta {
                            if let Some(enabled) = parse_platform_telemetry(&data) {
                                if enabled != telemetry_enabled {
                                    telemetry_enabled = enabled;
                                    log::info!(
                                        "platform shadow switched telemetry {}",
                                        if telemetry_enabled { "on" } else { "off" }
                                    );
                                }
                            }
                        } else {
                            config_plane.handle(&topic, &data, &mut mqtt, &mut store);
                        }
                    }
                    None => break,
                }
            }
            _ = ticker.tick() => {
                let now = (clock)();

                match config_plane.take_update() {
                    Some(ConfigUpdate::Applied(settings)) => {
                        if let Some(mut old) = publisher.take() {
                            old.flush(&mut mqtt, now);
                        }
                        let telemetry = settings.telemetry.effective();
                        log::info!(
                            "telemetry -> {} (qos {}, <={} items, <={} B, <={} ms)",
                            telemetry.topic,
                            telemetry.qos,
                            telemetry.batch_max_items,
                            telemetry.batch_max_bytes,
                            telemetry.batch_max_age_ms
                        );
                        publisher = Some(Publisher::with_options(
                            &telemetry,
                            args.store_forward_bytes,
                            publish_limits,
                        ));
                    }
                    Some(ConfigUpdate::Disabled) => {
                        if let Some(mut old) = publisher.take() {
                            old.flush(&mut mqtt, now);
                        }
                        log::info!("telemetry publisher stopped (OPC UA disabled)");
                    }
                    None => {}
                }

                let samples = opcua.drain(DRAIN_CHUNK);
                if let (true, Some(p)) = (telemetry_enabled, publisher.as_mut()) {
                    p.ingest(samples, now);
                    p.tick(&mut mqtt, now);
                }

                let (q_dropped, q_coalesced) = opcua.queue_counters();
                let dropped = q_dropped + publisher.as_ref().map_or(0, Publisher::dropped_batches);
                let uptime_s = started.elapsed().as_secs();
                opcua.update_reported(|r| {
                    r.dropped = dropped;
                    r.coalesced = q_coalesced;
                    r.uptime_s = uptime_s;
                });

                config_plane.report(&mut mqtt, now);

                if metrics_task.is_some() {
                    let (available, refused_total) = mqtt.limiter_snapshot(now);
                    let mut snap = metrics_snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    snap.mqtt_connected = mqtt.is_connected();
                    snap.telemetry_enabled = telemetry_enabled;
                    snap.rss_bytes = metrics::rss_bytes();
                    snap.reported = opcua.reported();
                    snap.store_forward = StoreForwardMetrics {
                        pending_batches: publisher.as_ref().map_or(0, Publisher::pending_batches),
                        pending_bytes: publisher.as_ref().map_or(0, Publisher::pending_bytes),
                        cap_bytes: args.store_forward_bytes,
                        dropped_batches: publisher.as_ref().map_or(0, Publisher::dropped_batches),
                        published_batches: publisher.as_ref().map_or(0, Publisher::published_batches),
                    };
                    snap.limiter = LimiterMetrics {
                        publishes_per_min: publish_limits.publishes_per_minute,
                        max_message_bytes: publish_limits.max_message_bytes,
                        available,
                        refused_total,
                    };
                }
            }
        }
    }

    if let Some(mut p) = publisher.take() {
        p.flush(&mut mqtt, (clock)());
    }
    mqtt_task.abort();
    if let Some(task) = metrics_task {
        task.abort();
    }
    drop(opcua);
    tokio::task::spawn_blocking(move || driver_thread.join())
        .await?
        .map_err(|_| anyhow!("OPC UA driver thread panicked"))?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
