//! Telemetry batching.
//!
//! The spike published one MQTT message per tag per sample. At 250 tags on a
//! 1 s scan that is 250 publishes/s against an AWS IoT Core limit of 100/s per
//! connection — the connection would be throttled and eventually dropped.
//! Batching collapses that to roughly one publish per second.
//!
//! A batch is flushed on whichever comes first: item count, estimated encoded
//! size, or the age of the oldest buffered sample. Time is injected so the
//! policy is testable without sleeping.
//!
//! A batch never mixes configuration versions. Each sample carries the version
//! of the configuration whose subscription produced it, and a sample from a
//! different version closes the current batch. The version stamped on a batch
//! is therefore true by construction — it cannot depend on how quickly the
//! publisher was rebuilt after a reconfiguration, which is the race that let
//! samples collected under one version go out labelled with the next
//! (`docs/OPCUA_INTEGRATION_TEST.md` §8.17).

use serde::ser::{SerializeSeq, SerializeStruct};
use serde::{Serialize, Serializer};

use crate::settings::TelemetrySettings;
use crate::value::{is_good, TagValue};

/// One tag observation.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// Monotonic per-device wire tag alias (`>= 1`).
    pub id: u32,
    /// Source timestamp from the server, ms since the Unix epoch.
    pub ts_ms: i64,
    /// The value, already reduced to a JSON-representable form.
    pub value: TagValue,
    /// OPC UA StatusCode. Omitted from the wire format when Good.
    pub status: u32,
    /// Configuration version the tag was subscribed under. Not part of the
    /// row: it becomes the batch's `v`.
    pub cfg_v: u32,
}

fn u32_decimal_len(mut n: u32) -> usize {
    let mut len = 1;
    while n >= 10 {
        n /= 10;
        len += 1;
    }
    len
}

fn i64_decimal_len(n: i64) -> usize {
    let mut mag = n.unsigned_abs();
    let mut len = 1 + usize::from(n < 0);
    while mag >= 10 {
        mag /= 10;
        len += 1;
    }
    len
}

impl Sample {
    /// Pessimistic encoded size using a full epoch timestamp, including the
    /// row's brackets and commas.
    pub fn estimated_bytes(&self) -> usize {
        // [id,1753660799871,<value>] plus an optional status field.
        u32_decimal_len(self.id)
            + 1
            + 15
            + 1
            + self.value.estimated_bytes()
            + 2
            + if is_good(self.status) { 0 } else { 12 }
    }

    /// Estimated encoded size inside a [`Batch`] stamped at `base_ts_ms`
    /// (`dt_ms = ts_ms - base_ts_ms`), including slack for batch aging.
    pub fn estimated_bytes_at(&self, base_ts_ms: i64) -> usize {
        let dt_len = i64_decimal_len(self.ts_ms.saturating_sub(base_ts_ms)).max(8) + 1;
        u32_decimal_len(self.id)
            + 1
            + dt_len
            + 1
            + self.value.estimated_bytes()
            + 2
            + if is_good(self.status) { 0 } else { 12 }
    }
}

/// Rows are positional arrays, not objects: at 250 tags the repeated field
/// keys would roughly double the payload. Standalone serialization keeps the
/// absolute `ts_ms`; [`Batch`] serialization emits `dt_ms = ts_ms - batch.t`.
impl Serialize for Sample {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let good = is_good(self.status);
        let mut seq = ser.serialize_seq(Some(if good { 3 } else { 4 }))?;
        seq.serialize_element(&self.id)?;
        seq.serialize_element(&self.ts_ms)?;
        seq.serialize_element(&self.value)?;
        if !good {
            seq.serialize_element(&self.status)?;
        }
        seq.end()
    }
}

struct BatchRow<'a> {
    sample: &'a Sample,
    base_ts_ms: i64,
}

impl Serialize for BatchRow<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let good = is_good(self.sample.status);
        let dt_ms = self.sample.ts_ms.saturating_sub(self.base_ts_ms);
        let mut seq = ser.serialize_seq(Some(if good { 3 } else { 4 }))?;
        seq.serialize_element(&self.sample.id)?;
        seq.serialize_element(&dt_ms)?;
        seq.serialize_element(&self.sample.value)?;
        if !good {
            seq.serialize_element(&self.sample.status)?;
        }
        seq.end()
    }
}

struct BatchRows<'a> {
    rows: &'a [Sample],
    base_ts_ms: i64,
}

impl Serialize for BatchRows<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut seq = ser.serialize_seq(Some(self.rows.len()))?;
        for sample in self.rows {
            seq.serialize_element(&BatchRow {
                sample,
                base_ts_ms: self.base_ts_ms,
            })?;
        }
        seq.end()
    }
}

/// A batch as published to the telemetry topic.
///
/// Serialises as `{"t":<batch_ts_ms>,"v":<cfg_v>,"d":[[id,dt_ms,value(,status)],...]}`
/// where `dt_ms = sample.ts_ms - batch.t`.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    /// Device time the batch was assembled, ms since the Unix epoch.
    pub t: i64,
    /// Config version the samples were collected under.
    pub v: u32,
    /// The rows.
    pub d: Vec<Sample>,
}

impl Serialize for Batch {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut state = ser.serialize_struct("Batch", 3)?;
        state.serialize_field("t", &self.t)?;
        state.serialize_field("v", &self.v)?;
        state.serialize_field(
            "d",
            &BatchRows {
                rows: &self.d,
                base_ts_ms: self.t,
            },
        )?;
        state.end()
    }
}

/// Why a batch was flushed. Useful for diagnosing a mis-tuned configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushReason {
    /// `batch_max_items` reached.
    Count,
    /// `batch_max_bytes` would be exceeded by the next sample.
    Bytes,
    /// The oldest sample reached `batch_max_age_ms`.
    Age,
    /// The next sample belongs to a different configuration version.
    Version,
    /// The caller asked for everything buffered (shutdown, config change).
    Forced,
}

/// Accumulates samples and hands out batches according to the configured
/// count/size/age policy.
#[derive(Debug)]
pub struct Batcher {
    max_items: usize,
    max_bytes: usize,
    max_age_ms: i64,
    cfg_version: u32,
    buf: Vec<Sample>,
    bytes: usize,
    oldest_ms: Option<i64>,
}

/// Fixed overhead of the `{"t":...,"v":...,"d":[]}` envelope.
const ENVELOPE_BYTES: usize = 40;

impl Batcher {
    /// Creates a batcher from validated telemetry settings.
    pub fn new(settings: &TelemetrySettings) -> Self {
        Self {
            max_items: settings.batch_max_items.max(1),
            max_bytes: settings.batch_max_bytes.max(ENVELOPE_BYTES + 64),
            max_age_ms: settings.batch_max_age_ms as i64,
            cfg_version: 0,
            buf: Vec::new(),
            bytes: ENVELOPE_BYTES,
            oldest_ms: None,
        }
    }

    /// Number of buffered samples.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True when nothing is buffered.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Adds a sample, returning a batch when the size or count limit is hit,
    /// or when the sample belongs to a different configuration version.
    ///
    /// A sample that would push the buffer past `batch_max_bytes` flushes the
    /// *previous* contents first and then starts the next batch, so no batch
    /// ever exceeds the budget — the alternative (flush after adding) can
    /// produce an oversized, unpublishable payload.
    pub fn push(&mut self, sample: Sample, now_ms: i64) -> Option<(Batch, FlushReason)> {
        let size = sample.estimated_bytes_at(now_ms) + 1;
        let mut flushed = None;

        if !self.buf.is_empty() && sample.cfg_v != self.cfg_version {
            flushed = self.take(now_ms).map(|b| (b, FlushReason::Version));
        } else if !self.buf.is_empty() && self.bytes + size > self.max_bytes {
            flushed = self.take(now_ms).map(|b| (b, FlushReason::Bytes));
        }

        if self.buf.is_empty() {
            self.cfg_version = sample.cfg_v;
        }
        self.oldest_ms.get_or_insert(now_ms);
        self.bytes += size;
        self.buf.push(sample);

        if flushed.is_none() && self.buf.len() >= self.max_items {
            flushed = self.take(now_ms).map(|b| (b, FlushReason::Count));
        }

        flushed
    }

    /// Flushes when the oldest buffered sample has aged out. Call periodically.
    ///
    /// Returns `None` for an empty buffer: publishing empty batches would burn
    /// the publish-rate budget for nothing.
    pub fn poll(&mut self, now_ms: i64) -> Option<(Batch, FlushReason)> {
        let oldest = self.oldest_ms?;
        if now_ms.saturating_sub(oldest) >= self.max_age_ms {
            self.take(now_ms).map(|b| (b, FlushReason::Age))
        } else {
            None
        }
    }

    /// Flushes everything buffered regardless of policy.
    pub fn flush(&mut self, now_ms: i64) -> Option<(Batch, FlushReason)> {
        self.take(now_ms).map(|b| (b, FlushReason::Forced))
    }

    fn take(&mut self, now_ms: i64) -> Option<Batch> {
        if self.buf.is_empty() {
            return None;
        }
        self.bytes = ENVELOPE_BYTES;
        self.oldest_ms = None;
        Some(Batch {
            t: now_ms,
            v: self.cfg_version,
            d: std::mem::take(&mut self.buf),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(items: usize, bytes: usize, age: u64) -> TelemetrySettings {
        TelemetrySettings {
            topic: "dt/gw/opcua".into(),
            qos: 1,
            batch_max_items: items,
            batch_max_bytes: bytes,
            batch_max_age_ms: age,
        }
    }

    fn sample(id: u32, status: u32) -> Sample {
        versioned(id, status, 7)
    }

    fn versioned(id: u32, status: u32, cfg_v: u32) -> Sample {
        Sample {
            id,
            ts_ms: 1_753_660_799_871,
            value: TagValue::F64(23.5),
            status,
            cfg_v,
        }
    }

    #[test]
    fn wire_format_matches_the_specification() {
        let batch = Batch {
            t: 1_753_660_800_000,
            v: 7,
            d: vec![
                Sample {
                    id: 1,
                    ts_ms: 1_753_660_799_871,
                    value: TagValue::F64(23.5),
                    status: 0,
                    cfg_v: 7,
                },
                Sample {
                    id: 2,
                    ts_ms: 1_753_660_800_000,
                    value: TagValue::Bool(true),
                    status: 0,
                    cfg_v: 7,
                },
                Sample {
                    id: 3,
                    ts_ms: 1_753_660_800_012,
                    value: TagValue::Str("RUN".into()),
                    status: 0,
                    cfg_v: 7,
                },
                Sample {
                    id: 4,
                    ts_ms: 1_753_660_799_910,
                    value: TagValue::Null,
                    status: 2_153_775_104,
                    cfg_v: 7,
                },
            ],
        };
        assert_eq!(
            serde_json::to_string(&batch).unwrap(),
            r#"{"t":1753660800000,"v":7,"d":[[1,-129,23.5],[2,0,true],[3,12,"RUN"],[4,-90,null,2153775104]]}"#
        );
    }

    #[test]
    fn dt_ms_offsets_round_trip_to_exact_source_timestamps() {
        let base = 1_753_660_800_000;
        let samples = vec![
            Sample {
                id: 10,
                ts_ms: base - 250,
                value: TagValue::I64(1),
                status: 0,
                cfg_v: 1,
            },
            Sample {
                id: 11,
                ts_ms: base,
                value: TagValue::I64(2),
                status: 0,
                cfg_v: 1,
            },
            Sample {
                id: 12,
                ts_ms: base + 375,
                value: TagValue::I64(3),
                status: 0,
                cfg_v: 1,
            },
        ];
        let batch = Batch {
            t: base,
            v: 1,
            d: samples.clone(),
        };
        let encoded: serde_json::Value = serde_json::to_value(&batch).unwrap();
        let t = encoded["t"].as_i64().unwrap();
        let rows = encoded["d"].as_array().unwrap();
        for (row, orig) in rows.iter().zip(&samples) {
            assert_eq!(row[0].as_u64().unwrap(), orig.id as u64);
            assert_eq!(t + row[1].as_i64().unwrap(), orig.ts_ms);
        }
    }

    #[test]
    fn status_is_omitted_only_when_good() {
        let good = serde_json::to_string(&sample(1, 0)).unwrap();
        assert_eq!(good, r#"[1,1753660799871,23.5]"#);
        let bad = serde_json::to_string(&sample(1, 0x8034_0000)).unwrap();
        assert_eq!(bad, r#"[1,1753660799871,23.5,2150891520]"#);
    }

    #[test]
    fn flushes_on_item_count() {
        let mut b = Batcher::new(&settings(3, 64_000, 1_000));
        assert!(b.push(sample(1, 0), 0).is_none());
        assert!(b.push(sample(2, 0), 0).is_none());
        let (batch, why) = b.push(sample(3, 0), 0).unwrap();
        assert_eq!(why, FlushReason::Count);
        assert_eq!(batch.d.len(), 3);
        assert!(b.is_empty());
    }

    #[test]
    fn flushes_on_byte_budget_without_exceeding_it() {
        let budget = 200;
        let mut b = Batcher::new(&settings(1_000, budget, 60_000));
        let mut flushes = 0;
        for i in 1..=40u32 {
            if let Some((batch, why)) = b.push(sample(i, 0), 1_753_660_800_000) {
                assert_eq!(why, FlushReason::Bytes);
                flushes += 1;
                let encoded = serde_json::to_vec(&batch).unwrap().len();
                assert!(
                    encoded <= budget,
                    "batch encoded to {encoded} B > {budget} B"
                );
            }
        }
        assert!(flushes > 0, "byte budget never triggered");
    }

    #[test]
    fn flushes_on_age() {
        let mut b = Batcher::new(&settings(1_000, 64_000, 1_000));
        b.push(sample(1, 0), 10_000);
        assert!(b.poll(10_500).is_none());
        let (batch, why) = b.poll(11_000).unwrap();
        assert_eq!(why, FlushReason::Age);
        assert_eq!(batch.d.len(), 1);
        assert_eq!(batch.t, 11_000);
    }

    #[test]
    fn age_is_measured_from_the_oldest_sample_not_the_newest() {
        let mut b = Batcher::new(&settings(1_000, 64_000, 1_000));
        b.push(sample(1, 0), 10_000);
        b.push(sample(2, 0), 10_900);
        assert!(b.poll(11_000).is_some(), "oldest sample had aged out");
    }

    #[test]
    fn empty_flushes_are_suppressed() {
        let mut b = Batcher::new(&settings(10, 64_000, 100));
        assert!(b.poll(1_000_000).is_none());
        assert!(b.flush(1_000_000).is_none());
    }

    #[test]
    fn batch_carries_the_config_version_of_its_samples() {
        let mut b = Batcher::new(&settings(1, 64_000, 1_000));
        let (batch, _) = b.push(versioned(1, 0, 42), 0).unwrap();
        assert_eq!(batch.v, 42);
    }

    #[test]
    fn a_new_config_version_closes_the_batch() {
        let mut b = Batcher::new(&settings(1_000, 64_000, 60_000));
        assert!(b.push(versioned(1, 0, 1), 0).is_none());
        assert!(b.push(versioned(2, 0, 1), 0).is_none());

        let (old, why) = b.push(versioned(1, 0, 2), 0).unwrap();
        assert_eq!(why, FlushReason::Version);
        assert_eq!(old.v, 1);
        assert_eq!(old.d.len(), 2);

        let (new, _) = b.flush(0).unwrap();
        assert_eq!(new.v, 2);
        assert_eq!(new.d.len(), 1);
    }

    #[test]
    fn versions_never_mix_within_a_batch() {
        let mut b = Batcher::new(&settings(3, 64_000, 60_000));
        let mut batches = Vec::new();
        for (i, v) in [1, 1, 2, 2, 2, 2, 1, 3].into_iter().enumerate() {
            if let Some((batch, _)) = b.push(versioned(i as u32 + 1, 0, v), 0) {
                batches.push(batch);
            }
        }
        batches.extend(b.flush(0).map(|(batch, _)| batch));
        for batch in &batches {
            assert!(batch.d.iter().all(|s| s.cfg_v == batch.v), "{batch:?}");
        }
        let versions: Vec<u32> = batches.iter().map(|b| b.v).collect();
        assert_eq!(versions, vec![1, 2, 2, 1, 3]);
    }
}
