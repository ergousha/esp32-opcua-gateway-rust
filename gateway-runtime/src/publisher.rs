//! Telemetry publisher with a byte-bounded store-and-forward ring buffer and
//! guard-safe paced draining via [`PublishLimiter`].
//!
//! Batches samples (`gateway_core::batcher`) into encoded payloads held in a
//! bounded ring buffer (`STORE_FORWARD_CAP_BYTES`, default 512 KiB — designed
//! for ESP32-S3R8 PSRAM with zero NVS/Flash wear). Each queued batch retains
//! the MQTT topic and QoS it was collected under so reconfigurations and
//! disables never lose buffered outage data.
//!
//! On reconnect, the newest batch is delivered first so live telemetry stays
//! current while spare rolling-minute rate-limiter slots drain the outage
//! backlog without bursting into cloud guard alarms.

use std::collections::VecDeque;

use gateway_core::batcher::{Batch, Batcher, FlushReason, Sample};
use gateway_core::settings::TelemetrySettings;

use crate::limiter::{PublishLimiter, PublishLimits};
use crate::mqtt::{MqttTransport, QoS};

/// Default store-and-forward ring-buffer byte cap (512 KiB).
pub const STORE_FORWARD_CAP_BYTES: usize = 512 * 1024;

/// Minimum spacing between normal live telemetry publishes.
const MIN_PUBLISH_INTERVAL_MS: i64 = 20;

/// Minimum delay before retrying after a failed MQTT publish.
const FAILED_PUBLISH_BACKOFF_MS: i64 = 5_000;

/// Rolling 60-second window length in milliseconds.
const WINDOW_MS: i64 = 60_000;

struct PendingBatch {
    topic: String,
    qos: QoS,
    payload: Vec<u8>,
    raw_bytes: usize,
    sample_count: usize,
}

struct ActiveStream {
    topic: String,
    qos: QoS,
    max_bytes: usize,
    batcher: Batcher,
}

/// Batches samples and publishes them under a byte-bounded backlog and paced
/// rate limit.
pub struct Publisher {
    active: Option<ActiveStream>,
    store_forward_max_bytes: usize,
    max_message_bytes: usize,
    backlog_interval_ms: i64,
    pending: VecDeque<PendingBatch>,
    pending_bytes: usize,
    limiter: PublishLimiter,
    last_publish_ms: Option<i64>,
    last_error_ms: Option<i64>,
    failing: bool,
    dropped_batches: u64,
    dropped_samples: u64,
    published_batches: u64,
    published_wire_bytes: u64,
    published_raw_bytes: u64,
    published_samples: u64,
    max_wire_batch_bytes: usize,
}

impl Publisher {
    /// Creates an idle publisher with no active stream until [`Self::configure`]
    /// is called. Used as a long-lived owner of the store-and-forward queue.
    pub fn new_idle(store_forward_max_bytes: usize, limits: PublishLimits) -> Self {
        // Reserve headroom for shadow updates and control-plane traffic when
        // the overall per-minute budget allows it.
        let reserved_headroom = if limits.publishes_per_minute > 2 {
            2
        } else {
            0
        };
        let telemetry_budget = limits
            .publishes_per_minute
            .saturating_sub(reserved_headroom)
            .max(1);
        let backlog_interval_ms =
            (WINDOW_MS / telemetry_budget as i64).max(MIN_PUBLISH_INTERVAL_MS);
        let effective_limits = PublishLimits {
            publishes_per_minute: telemetry_budget,
            max_message_bytes: limits.max_message_bytes,
        };
        Self {
            active: None,
            store_forward_max_bytes,
            max_message_bytes: limits.max_message_bytes,
            backlog_interval_ms,
            pending: VecDeque::new(),
            pending_bytes: 0,
            limiter: PublishLimiter::new(effective_limits),
            last_publish_ms: None,
            last_error_ms: None,
            failing: false,
            dropped_batches: 0,
            dropped_samples: 0,
            published_batches: 0,
            published_wire_bytes: 0,
            published_raw_bytes: 0,
            published_samples: 0,
            max_wire_batch_bytes: 0,
        }
    }

    /// Creates a publisher configured with `settings`, the default `512 KiB`
    /// store-and-forward buffer, and platform-default [`PublishLimits`]
    /// (`10/min`, `5,120 B`).
    pub fn new(settings: &TelemetrySettings) -> Self {
        Self::with_options(settings, STORE_FORWARD_CAP_BYTES, PublishLimits::default())
    }

    /// Creates a publisher with explicit store-and-forward capacity and publish
    /// rate/size limits.
    pub fn with_options(
        settings: &TelemetrySettings,
        store_forward_max_bytes: usize,
        limits: PublishLimits,
    ) -> Self {
        let mut p = Self::new_idle(store_forward_max_bytes, limits);
        p.configure(settings, 0);
        p
    }

    /// Flushes any previously active batcher into the pending ring under its
    /// original topic/QoS, then switches to `settings` while preserving the
    /// queued backlog and limiter state.
    pub fn configure(&mut self, settings: &TelemetrySettings, now_ms: i64) {
        self.flush_active(now_ms);
        self.active = Some(ActiveStream {
            topic: settings.topic.clone(),
            qos: match settings.qos {
                0 => QoS::AtMostOnce,
                _ => QoS::AtLeastOnce,
            },
            max_bytes: settings.batch_max_bytes.min(self.max_message_bytes),
            batcher: Batcher::new(settings),
        });
    }

    /// Flushes any active batcher into the pending ring under its original
    /// topic/QoS and stops accepting new samples, while allowing queued outage
    /// batches to keep draining.
    pub fn disable(&mut self, now_ms: i64) {
        self.flush_active(now_ms);
        self.active = None;
    }

    /// Resets publish failure backoff after MQTT reconnect so draining resumes
    /// promptly.
    pub fn on_connected(&mut self) {
        self.last_error_ms = None;
        self.failing = false;
    }

    /// Batches discarded because of encoding error, size cap, or ring-buffer
    /// eviction.
    pub fn dropped_batches(&self) -> u64 {
        self.dropped_batches
    }

    /// Individual samples skipped because even alone they compressed above the
    /// wire limit.
    pub fn dropped_samples(&self) -> u64 {
        self.dropped_samples
    }

    /// Batches currently buffered awaiting MQTT delivery.
    pub fn pending_batches(&self) -> usize {
        self.pending.len()
    }

    /// Total encoded bytes currently buffered awaiting MQTT delivery.
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Total batches successfully handed to the MQTT transport.
    pub fn published_batches(&self) -> u64 {
        self.published_batches
    }

    /// Total gzipped wire bytes successfully published.
    pub fn published_wire_bytes(&self) -> u64 {
        self.published_wire_bytes
    }

    /// Total uncompressed JSON bytes represented by published batches.
    pub fn published_raw_bytes(&self) -> u64 {
        self.published_raw_bytes
    }

    /// Total sample rows represented by published batches.
    pub fn published_samples(&self) -> u64 {
        self.published_samples
    }

    /// Largest gzipped wire batch successfully published so far.
    pub fn max_wire_batch_bytes(&self) -> usize {
        self.max_wire_batch_bytes
    }

    /// Effective telemetry publishes-per-minute budget after reserving
    /// control-plane headroom.
    pub fn telemetry_budget_per_min(&self) -> u32 {
        self.limiter.limits().publishes_per_minute
    }

    /// Cumulative refusals recorded by the internal telemetry limiter.
    pub fn limiter_refused(&self) -> u64 {
        self.limiter.refused_total()
    }

    /// Feeds samples in, flushing whenever the count, size, or version policy
    /// fires.
    pub fn ingest(&mut self, samples: Vec<Sample>, now_ms: i64) {
        let mut flushed = Vec::new();
        if let Some(active) = self.active.as_mut() {
            for sample in samples {
                if let Some((batch, reason)) = active.batcher.push(sample, now_ms) {
                    flushed.push((
                        active.topic.clone(),
                        active.qos,
                        active.max_bytes,
                        active.batcher.last_flushed_estimate(),
                        batch,
                        reason,
                    ));
                }
            }
        }
        for (topic, qos, max_bytes, last_estimate, batch, reason) in flushed {
            self.enqueue(topic, qos, max_bytes, last_estimate, batch, reason);
        }
    }

    /// Drives age-based flushing and paced send-queue draining. Call on every
    /// loop turn.
    pub fn tick(&mut self, client: &mut impl MqttTransport, now_ms: i64) {
        let aged = self.active.as_mut().and_then(|active| {
            active.batcher.poll(now_ms).map(|(b, r)| {
                (
                    active.topic.clone(),
                    active.qos,
                    active.max_bytes,
                    active.batcher.last_flushed_estimate(),
                    b,
                    r,
                )
            })
        });
        if let Some((topic, qos, max_bytes, last_estimate, batch, reason)) = aged {
            self.enqueue(topic, qos, max_bytes, last_estimate, batch, reason);
        }

        if let Some(last_err) = self.last_error_ms {
            if now_ms.saturating_sub(last_err) < FAILED_PUBLISH_BACKOFF_MS {
                return;
            }
        }

        while let Some(back_len) = self.pending.back().map(|b| b.payload.len()) {
            // Pace backlog draining so reconnect catch-up never bursts into the
            // cloud guard alarms.
            let min_interval = if self.pending.len() > 1 {
                self.backlog_interval_ms
            } else {
                MIN_PUBLISH_INTERVAL_MS
            };
            if let Some(last) = self.last_publish_ms {
                if now_ms.saturating_sub(last) < min_interval {
                    break;
                }
            }
            if self.limiter.can_admit(back_len, now_ms).is_err() {
                break;
            }
            // Send the newest batch first so live telemetry arrives immediately
            // while spare slots drain older outage batches.
            let Some(item) = self.pending.pop_back() else {
                break;
            };
            let len = item.payload.len();
            self.pending_bytes = self.pending_bytes.saturating_sub(len);
            match client.publish(&item.topic, item.qos, false, &item.payload) {
                Ok(()) => {
                    let _ = self.limiter.admit(len, now_ms);
                    self.last_publish_ms = Some(now_ms);
                    self.last_error_ms = None;
                    self.failing = false;
                    self.published_batches += 1;
                    self.published_wire_bytes += len as u64;
                    self.published_raw_bytes += item.raw_bytes as u64;
                    self.published_samples += item.sample_count as u64;
                    self.max_wire_batch_bytes = self.max_wire_batch_bytes.max(len);
                    log::debug!(
                        "published {len} B (raw {} B) to {}",
                        item.raw_bytes,
                        item.topic
                    );
                }
                Err(e) => {
                    // Put it back at the tail and back off to avoid log floods.
                    // Failed publishes never consume a rate-limiter slot.
                    if self.failing {
                        log::debug!("telemetry publish still failing: {e:#}");
                    } else {
                        log::warn!("telemetry publish failed: {e:#}");
                        self.failing = true;
                    }
                    self.last_error_ms = Some(now_ms);
                    self.pending_bytes += len;
                    self.pending.push_back(item);
                    break;
                }
            }
        }
    }

    /// Flushes whatever is buffered in the batcher and attempts delivery within
    /// the limiter budget (e.g. during graceful shutdown).
    pub fn flush(&mut self, client: &mut impl MqttTransport, now_ms: i64) {
        self.flush_active(now_ms);
        self.tick(client, now_ms);
    }

    fn flush_active(&mut self, now_ms: i64) {
        let flushed = self.active.as_mut().and_then(|active| {
            active.batcher.flush(now_ms).map(|(b, r)| {
                (
                    active.topic.clone(),
                    active.qos,
                    active.max_bytes,
                    active.batcher.last_flushed_estimate(),
                    b,
                    r,
                )
            })
        });
        if let Some((topic, qos, max_bytes, last_estimate, batch, reason)) = flushed {
            self.enqueue(topic, qos, max_bytes, last_estimate, batch, reason);
        }
    }

    fn enqueue(
        &mut self,
        topic: String,
        qos: QoS,
        max_bytes: usize,
        last_estimate: usize,
        batch: Batch,
        reason: FlushReason,
    ) {
        let count = batch.d.len();
        let limit = max_bytes.min(self.store_forward_max_bytes);
        let encoded = match batch.encode_gzip_chunks(limit) {
            Ok(e) => e,
            Err(e) => {
                log::error!("dropping {count}-sample batch: {e}");
                self.dropped_batches += 1;
                return;
            }
        };
        if encoded.skipped_samples > 0 {
            self.dropped_samples += encoded.skipped_samples as u64;
        }

        // Adapt the uncompressed staging cap toward ~95% of the wire limit so
        // real industrial compression ratios pack tightly without bisecting.
        if reason == FlushReason::Bytes && encoded.skipped_samples == 0 && last_estimate > 0 {
            if let Some(active) = self.active.as_mut() {
                if active.max_bytes == max_bytes && active.topic == topic {
                    let current = active.batcher.staging_bytes();
                    let min_staging = limit;
                    let max_staging = limit.saturating_mul(8);
                    let next = if encoded.chunks.len() == 1 {
                        let wire_len = encoded.chunks[0].gzip.len().max(1);
                        let target_wire = (limit * 95) / 100;
                        let ideal = (last_estimate.saturating_mul(target_wire)) / wire_len;
                        ((current.saturating_mul(3)).saturating_add(ideal)) / 4
                    } else if encoded.chunks.len() > 1 {
                        (current.saturating_mul(85)) / 100
                    } else {
                        current
                    };
                    active
                        .batcher
                        .set_staging_bytes(next.clamp(min_staging, max_staging));
                }
            }
        }

        for chunk in encoded.chunks {
            let len = chunk.gzip.len();
            // Evict oldest batches first when the byte cap is reached.
            while self.pending_bytes + len > self.store_forward_max_bytes {
                let Some(evicted) = self.pending.pop_front() else {
                    break;
                };
                self.pending_bytes = self.pending_bytes.saturating_sub(evicted.payload.len());
                self.dropped_batches += 1;
                log::warn!(
                    "store-and-forward buffer full ({} B cap); evicted oldest {} B batch",
                    self.store_forward_max_bytes,
                    evicted.payload.len()
                );
            }
            log::debug!(
                "queued {}-sample batch ({reason:?}), {len} B gzip ({} B raw)",
                chunk.sample_count,
                chunk.raw_bytes
            );
            self.pending_bytes += len;
            self.pending.push_back(PendingBatch {
                topic: topic.clone(),
                qos,
                payload: chunk.gzip,
                raw_bytes: chunk.raw_bytes,
                sample_count: chunk.sample_count,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use gateway_core::value::TagValue;

    use super::*;

    struct FakeMqtt {
        online: bool,
        publishes: Vec<(i64, String, Vec<u8>)>,
        attempts: usize,
        now_ms: i64,
    }

    impl FakeMqtt {
        fn new(online: bool) -> Self {
            Self {
                online,
                publishes: Vec::new(),
                attempts: 0,
                now_ms: 0,
            }
        }
    }

    impl MqttTransport for FakeMqtt {
        fn publish(
            &mut self,
            topic: &str,
            _qos: QoS,
            _retain: bool,
            payload: &[u8],
        ) -> anyhow::Result<()> {
            self.attempts += 1;
            if !self.online {
                return Err(anyhow!("offline"));
            }
            self.publishes
                .push((self.now_ms, topic.to_string(), payload.to_vec()));
            Ok(())
        }

        fn subscribe(&mut self, _topic: &str, _qos: QoS) -> anyhow::Result<()> {
            Ok(())
        }

        fn unsubscribe(&mut self, _topic: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn telemetry(topic: &str, max_bytes: usize, max_age_ms: u64) -> TelemetrySettings {
        TelemetrySettings {
            topic: topic.into(),
            qos: 1,
            batch_max_items: 200,
            batch_max_bytes: max_bytes,
            batch_max_age_ms: max_age_ms,
            max_silence_s: 3_600,
        }
    }

    fn decode_batch(gz: &[u8]) -> serde_json::Value {
        assert_eq!(&gz[..2], &[0x1f, 0x8b], "payload must be gzipped");
        let raw = gateway_core::batcher::decompress_gzip(gz, 64 * 1024).unwrap();
        serde_json::from_slice(&raw).unwrap()
    }

    fn sample(id: u32, ts_ms: i64, value: f64) -> Sample {
        Sample {
            id,
            ts_ms,
            value: TagValue::F64(value),
            status: 0,
            cfg_v: 1,
        }
    }

    #[test]
    fn retains_15_min_outage_in_512k_buffer_and_drains_newest_first_paced() {
        let mut pubr = Publisher::new(&telemetry("dt/gw/opcua", 4_000, 10_000));
        assert_eq!(pubr.telemetry_budget_per_min(), 8);
        let mut mqtt = FakeMqtt::new(false);

        for step in 0..90i64 {
            let now = step * 10_000;
            mqtt.now_ms = now;
            let samples: Vec<_> = (1..=80u32)
                .map(|id| sample(id, now, step as f64 + id as f64 * 0.1))
                .collect();
            pubr.ingest(samples, now);
            pubr.tick(&mut mqtt, now);
        }
        pubr.flush(&mut mqtt, 900_000);
        let buffered = pubr.pending_batches();
        assert!(
            buffered >= 40,
            "expected >=40 buffered batches, got {buffered}"
        );
        assert!(pubr.pending_bytes() <= STORE_FORWARD_CAP_BYTES);
        assert_eq!(pubr.dropped_batches(), 0);
        assert!(mqtt.publishes.is_empty());

        mqtt.online = true;
        pubr.on_connected();
        let mut t = 900_000i64;
        while pubr.pending_batches() > 0 && t < 2_500_000 {
            mqtt.now_ms = t;
            pubr.tick(&mut mqtt, t);
            t += 1_000;
        }
        assert_eq!(pubr.pending_batches(), 0);
        assert_eq!(pubr.published_batches() as usize, buffered);

        // First batch delivered after reconnect is the newest, not the oldest.
        for (_, _, gz) in &mqtt.publishes {
            assert_eq!(&gz[..2], &[0x1f, 0x8b]);
        }
        let first_t = decode_batch(&mqtt.publishes[0].2)["t"].as_i64().unwrap();
        let last_t = decode_batch(&mqtt.publishes.last().unwrap().2)["t"]
            .as_i64()
            .unwrap();
        assert!(
            first_t > last_t,
            "expected newest-first drain: {first_t} vs {last_t}"
        );
        assert!(pubr.published_raw_bytes() > pubr.published_wire_bytes());
        assert_eq!(pubr.published_samples(), 90 * 80);

        for (i, &(ts, _, _)) in mqtt.publishes.iter().enumerate() {
            let in_window = mqtt.publishes[..=i]
                .iter()
                .filter(|&&(prev, _, _)| ts - prev < 60_000)
                .count();
            assert!(
                in_window <= 8,
                "burst of {in_window} publishes in rolling 60 s window at t={ts}"
            );
        }
    }

    #[test]
    fn reconfig_and_disable_preserve_buffered_backlog_with_original_topic() {
        let mut pubr = Publisher::new_idle(STORE_FORWARD_CAP_BYTES, PublishLimits::default());
        let mut mqtt = FakeMqtt::new(false);

        pubr.configure(&telemetry("dt/gw/old", 4_000, 10_000), 1_000);
        pubr.ingest(vec![sample(1, 1_000, 1.0)], 1_000);
        pubr.configure(&telemetry("dt/gw/new", 4_000, 10_000), 2_000);
        assert_eq!(pubr.pending_batches(), 1);

        pubr.ingest(vec![sample(2, 2_000, 2.0)], 2_000);
        pubr.disable(3_000);
        assert_eq!(pubr.pending_batches(), 2);

        // Drain once back online; both batches go out on their original topics.
        mqtt.online = true;
        pubr.on_connected();
        pubr.tick(&mut mqtt, 4_000);
        pubr.tick(&mut mqtt, 12_000);
        assert_eq!(pubr.pending_batches(), 0);
        let topics: Vec<&str> = mqtt.publishes.iter().map(|(_, t, _)| t.as_str()).collect();
        assert_eq!(topics, vec!["dt/gw/new", "dt/gw/old"]);
    }

    #[test]
    fn failed_publish_backs_off_instead_of_retrying_every_tick() {
        let mut pubr = Publisher::new(&telemetry("dt/gw/opcua", 4_000, 1_000));
        let mut mqtt = FakeMqtt::new(false);
        pubr.ingest(vec![sample(1, 1_000, 1.0)], 1_000);
        pubr.flush(&mut mqtt, 1_000);
        assert_eq!(mqtt.attempts, 1);

        for step in 1..200i64 {
            let now = 1_000 + step * 50;
            mqtt.now_ms = now;
            pubr.tick(&mut mqtt, now);
        }
        // Over 10 seconds with 5 s backoff: at most 3 attempts total.
        assert!(
            mqtt.attempts <= 3,
            "expected <= 3 attempts in 10 s offline, got {}",
            mqtt.attempts
        );
    }

    #[test]
    fn oldest_batches_are_evicted_when_byte_cap_is_exceeded() {
        let mut pubr = Publisher::with_options(
            &telemetry("dt/gw/opcua", 1_000, 100),
            600,
            PublishLimits {
                publishes_per_minute: 10,
                max_message_bytes: 5_120,
            },
        );
        let mut mqtt = FakeMqtt::new(false);
        for i in 1..=20i64 {
            let now = i * 1_000;
            mqtt.now_ms = now;
            let samples: Vec<_> = (1..=10u32).map(|id| sample(id, now, i as f64)).collect();
            pubr.ingest(samples, now);
            pubr.flush(&mut mqtt, now);
        }
        assert!(pubr.dropped_batches() > 0);
        assert!(pubr.pending_bytes() <= 600);
        assert!(pubr.pending_batches() > 0);
    }

    #[test]
    fn oversized_single_sample_is_skipped_and_counted() {
        let mut pubr = Publisher::with_options(
            &telemetry("dt/gw/opcua", 1_000, 1_000),
            STORE_FORWARD_CAP_BYTES,
            PublishLimits {
                publishes_per_minute: 10,
                max_message_bytes: 40,
            },
        );
        let mut mqtt = FakeMqtt::new(true);
        pubr.ingest(vec![sample(1, 1_000, 123.456)], 1_000);
        pubr.flush(&mut mqtt, 1_000);
        assert_eq!(pubr.dropped_samples(), 1);
        assert_eq!(pubr.dropped_batches(), 0);
        assert_eq!(pubr.pending_batches(), 0);
        assert!(mqtt.publishes.is_empty());
    }

    #[test]
    fn adaptive_staging_grows_toward_target_wire_cap() {
        let mut settings = telemetry("dt/gw/opcua", 3_700, 60_000);
        settings.batch_max_items = 1_000;
        let mut pubr = Publisher::with_options(
            &settings,
            STORE_FORWARD_CAP_BYTES,
            PublishLimits {
                publishes_per_minute: 60,
                max_message_bytes: 5_120,
            },
        );
        let initial = pubr.active.as_ref().unwrap().batcher.staging_bytes();
        let mut mqtt = FakeMqtt::new(true);
        for round in 0..5i64 {
            let base = round * 10_000;
            let samples: Vec<_> = (1..=600u32)
                .map(|id| sample(id, base + id as i64, 20.0 + (id % 20) as f64 * 0.25))
                .collect();
            pubr.ingest(samples, base);
            pubr.tick(&mut mqtt, base);
        }
        let adjusted = pubr.active.as_ref().unwrap().batcher.staging_bytes();
        assert!(
            adjusted > initial,
            "expected adaptive staging to grow from {initial}, got {adjusted}"
        );
        assert_eq!(pubr.dropped_samples(), 0);
        assert_eq!(pubr.dropped_batches(), 0);
    }

    #[test]
    fn incompressible_multi_sample_batch_splits_within_limit() {
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        let mut next_str = || {
            let mut s = String::with_capacity(64);
            for _ in 0..8 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                s.push_str(&format!("{:08x}", seed as u32));
            }
            s
        };
        let mut pubr = Publisher::with_options(
            &telemetry("dt/gw/opcua", 500, 1_000),
            STORE_FORWARD_CAP_BYTES,
            PublishLimits {
                publishes_per_minute: 10,
                max_message_bytes: 400,
            },
        );
        let mut mqtt = FakeMqtt::new(false);
        let samples: Vec<_> = (1..=20u32)
            .map(|id| Sample {
                id,
                ts_ms: 1_000 + id as i64,
                value: TagValue::Str(next_str()),
                status: 0,
                cfg_v: 1,
            })
            .collect();
        pubr.ingest(samples, 1_000);
        pubr.flush(&mut mqtt, 1_000);
        assert_eq!(pubr.dropped_batches(), 0);
        assert!(pubr.pending_batches() >= 2);
        for item in &pubr.pending {
            assert!(item.payload.len() <= 400);
            let doc = decode_batch(&item.payload);
            assert!(doc["d"].is_array());
        }
    }

    #[test]
    fn flush_respects_rate_limit_on_reconfig_and_disable() {
        let mut pubr = Publisher::with_options(
            &telemetry("dt/gw/opcua", 2_000, 1_000),
            STORE_FORWARD_CAP_BYTES,
            PublishLimits {
                publishes_per_minute: 4,
                max_message_bytes: 5_120,
            },
        );
        assert_eq!(pubr.telemetry_budget_per_min(), 2);
        let mut mqtt = FakeMqtt::new(true);
        for i in 0..5i64 {
            let now = 1_000 + i * 100;
            mqtt.now_ms = now;
            pubr.ingest(vec![sample(1, now, i as f64)], now);
            pubr.flush(&mut mqtt, now);
        }
        assert!(mqtt.publishes.len() <= 2);
        assert!(pubr.pending_batches() >= 3);
    }
}
