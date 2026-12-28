//! Telemetry publisher with a byte-bounded store-and-forward ring buffer and
//! guard-safe paced draining via [`PublishLimiter`].
//!
//! Batches samples (`gateway_core::batcher`) into encoded payloads held in a
//! bounded ring buffer (`STORE_FORWARD_CAP_BYTES`, default 512 KiB — designed
//! for ESP32-S3R8 PSRAM with zero NVS/Flash wear). On MQTT reconnect, queued
//! batches drain gradually using reserved telemetry tokens strictly inside the
//! device's rolling-minute publish limit so reconnect bursts never trip cloud
//! guard alarms.

use std::collections::VecDeque;

use gateway_core::batcher::{Batch, Batcher, FlushReason, Sample};
use gateway_core::settings::TelemetrySettings;

use crate::limiter::{PublishLimiter, PublishLimits};
use crate::mqtt::{MqttTransport, QoS};

/// Default store-and-forward ring-buffer byte cap (512 KiB).
pub const STORE_FORWARD_CAP_BYTES: usize = 512 * 1024;

/// Minimum spacing between normal live telemetry publishes.
const MIN_PUBLISH_INTERVAL_MS: i64 = 20;

/// Rolling 60-second window length in milliseconds.
const WINDOW_MS: i64 = 60_000;

/// Batches samples and publishes them under a byte-bounded backlog and paced
/// rate limit.
pub struct Publisher {
    topic: String,
    qos: QoS,
    max_bytes: usize,
    store_forward_max_bytes: usize,
    backlog_interval_ms: i64,
    batcher: Batcher,
    pending: VecDeque<Vec<u8>>,
    pending_bytes: usize,
    limiter: PublishLimiter,
    last_publish_ms: Option<i64>,
    dropped_batches: u64,
    published_batches: u64,
}

impl Publisher {
    /// Creates a publisher with default `512 KiB` store-and-forward buffer and
    /// platform-default [`PublishLimits`] (`10/min`, `5,120 B`).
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
            topic: settings.topic.clone(),
            qos: match settings.qos {
                0 => QoS::AtMostOnce,
                _ => QoS::AtLeastOnce,
            },
            max_bytes: settings.batch_max_bytes.min(limits.max_message_bytes),
            store_forward_max_bytes,
            backlog_interval_ms,
            batcher: Batcher::new(settings),
            pending: VecDeque::new(),
            pending_bytes: 0,
            limiter: PublishLimiter::new(effective_limits),
            last_publish_ms: None,
            dropped_batches: 0,
            published_batches: 0,
        }
    }

    /// Batches discarded because of encoding error, size cap, or ring-buffer
    /// eviction.
    pub fn dropped_batches(&self) -> u64 {
        self.dropped_batches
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
        for sample in samples {
            if let Some((batch, reason)) = self.batcher.push(sample, now_ms) {
                self.enqueue(batch, reason);
            }
        }
    }

    /// Drives age-based flushing and paced send-queue draining. Call on every
    /// loop turn.
    pub fn tick(&mut self, client: &mut impl MqttTransport, now_ms: i64) {
        if let Some((batch, reason)) = self.batcher.poll(now_ms) {
            self.enqueue(batch, reason);
        }

        while let Some(front_len) = self.pending.front().map(Vec::len) {
            // Drain backlog steadily when more than one batch is queued so a
            // reconnect after an outage never bursts into the cloud guard.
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
            if self.limiter.can_admit(front_len, now_ms).is_err() {
                break;
            }
            let Some(payload) = self.pending.pop_front() else {
                break;
            };
            let len = payload.len();
            self.pending_bytes = self.pending_bytes.saturating_sub(len);
            match client.publish(&self.topic, self.qos, false, &payload) {
                Ok(()) => {
                    let _ = self.limiter.admit(len, now_ms);
                    self.last_publish_ms = Some(now_ms);
                    self.published_batches += 1;
                    log::debug!("published {len} B to {}", self.topic);
                }
                Err(e) => {
                    // Put it back at the head and wait for the next tick.
                    // Failed publishes never consume a rate-limiter slot.
                    log::warn!("telemetry publish failed: {e:#}");
                    self.pending_bytes += len;
                    self.pending.push_front(payload);
                    break;
                }
            }
        }
    }

    /// Flushes whatever is buffered in the batcher and attempts delivery within
    /// the limiter budget (e.g. before a configuration change or disable).
    pub fn flush(&mut self, client: &mut impl MqttTransport, now_ms: i64) {
        if let Some((batch, reason)) = self.batcher.flush(now_ms) {
            self.enqueue(batch, reason);
        }
        self.tick(client, now_ms);
    }

    fn enqueue(&mut self, batch: Batch, reason: FlushReason) {
        let count = batch.d.len();
        let payload = match serde_json::to_vec(&batch) {
            Ok(p) => p,
            Err(e) => {
                log::error!("could not encode telemetry batch: {e}");
                self.dropped_batches += 1;
                return;
            }
        };

        let len = payload.len();
        if len > self.max_bytes || len > self.store_forward_max_bytes {
            log::error!(
                "dropping {count}-sample batch: encoded to {len} B, limit is {} B",
                self.max_bytes.min(self.store_forward_max_bytes)
            );
            self.dropped_batches += 1;
            return;
        }

        while self.pending_bytes + len > self.store_forward_max_bytes {
            let Some(evicted) = self.pending.pop_front() else {
                break;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(evicted.len());
            self.dropped_batches += 1;
            log::warn!(
                "store-and-forward buffer full ({} B cap); evicted oldest {} B batch",
                self.store_forward_max_bytes,
                evicted.len()
            );
        }
        log::debug!("queued {count}-sample batch ({reason:?}), {len} B");
        self.pending_bytes += len;
        self.pending.push_back(payload);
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
        now_ms: i64,
    }

    impl FakeMqtt {
        fn new(online: bool) -> Self {
            Self {
                online,
                publishes: Vec::new(),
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

    fn telemetry(max_bytes: usize, max_age_ms: u64) -> TelemetrySettings {
        TelemetrySettings {
            topic: "dt/gw/opcua".into(),
            qos: 1,
            batch_max_items: 200,
            batch_max_bytes: max_bytes,
            batch_max_age_ms: max_age_ms,
        }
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
    fn retains_15_min_outage_in_512k_buffer_and_drains_paced() {
        let mut pubr = Publisher::new(&telemetry(4_000, 10_000));
        assert_eq!(pubr.telemetry_budget_per_min(), 8);
        let mut mqtt = FakeMqtt::new(false);

        // 15 minutes of batches every 10 s = 90 batches (~3.5 KB each? even at
        // ~1.8 KB each, comfortably inside 512 KiB).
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
            buffered >= 80,
            "expected >=80 buffered batches, got {buffered}"
        );
        assert!(pubr.pending_bytes() <= STORE_FORWARD_CAP_BYTES);
        assert_eq!(pubr.dropped_batches(), 0);
        assert!(mqtt.publishes.is_empty());

        // Link comes back; advance clock in 1 s steps and verify rolling 60 s
        // window never exceeds 10 publishes/min (in fact strictly <= 8/min).
        mqtt.online = true;
        let mut t = 900_000i64;
        while pubr.pending_batches() > 0 && t < 2_500_000 {
            mqtt.now_ms = t;
            pubr.tick(&mut mqtt, t);
            t += 1_000;
        }
        assert_eq!(pubr.pending_batches(), 0);
        assert_eq!(pubr.published_batches() as usize, buffered);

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
    fn oldest_batches_are_evicted_when_byte_cap_is_exceeded() {
        let mut pubr = Publisher::with_options(
            &telemetry(1_000, 100),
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
    fn oversized_batch_is_dropped_without_entering_queue() {
        let mut pubr = Publisher::with_options(
            &telemetry(1_000, 1_000),
            STORE_FORWARD_CAP_BYTES,
            PublishLimits {
                publishes_per_minute: 10,
                max_message_bytes: 120,
            },
        );
        let mut mqtt = FakeMqtt::new(true);
        let samples: Vec<_> = (1..=10u32).map(|id| sample(id, 1_000, 123.456)).collect();
        pubr.ingest(samples, 1_000);
        pubr.flush(&mut mqtt, 1_000);
        assert_eq!(pubr.dropped_batches(), 1);
        assert_eq!(pubr.pending_batches(), 0);
        assert!(mqtt.publishes.is_empty());
    }

    #[test]
    fn flush_respects_rate_limit_on_reconfig_and_disable() {
        let mut pubr = Publisher::with_options(
            &telemetry(2_000, 1_000),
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
