//! The cloud half of the harness: the two-plane configuration the firmware
//! expects, plus the observability needed to assert on what the device did.
//!
//! Two planes, because a 250-tag list does not fit in AWS IoT's 8 KB shadow
//! (`docs/OPCUA_CLIENT_REQUIREMENTS.md` §3):
//!
//! * control plane — the `opcua` NAMED shadow carries the small stuff and, in
//!   `cfg`, a *pointer* to the tag list: version, count, SHA-256, topic;
//! * data plane — the tag bundle itself, published RETAINED on that topic so a
//!   device that reboots gets it without any request/response dance.
//!
//! Everything here goes through IAM-authorised HTTPS — `UpdateThingShadow`,
//! `GetThingShadow`, `Publish` with `retain`, `GetRetainedMessage`, and S3
//! `ListObjectsV2`/`GetObject` on the real production ingest bucket
//! `gateway-telemetry-<account>` — so the harness needs no device certificate
//! of its own. Telemetry is observed through the production pipeline
//! (`gateway_opcua_telemetry_ingest` -> Firehose -> `gateway-ingest` -> S3).

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use aws_sdk_iotdataplane::primitives::Blob;
use chrono::{DateTime, Timelike};
use gateway_core::batcher::decompress_gzip;
use gateway_core::shadow::SHADOW_NAME;
use opcua_test_server::documents::Bundle;
use serde::Deserialize;
use serde_json::{json, Value};

/// Key prefix of Hive-partitioned `.ndjson.gz` telemetry objects written by
/// Amazon Data Firehose (`gateway-telemetry`).
pub const TELEMETRY_PREFIX: &str = "telemetry/";

/// Maximum decompressed size of a single Firehose `.ndjson.gz` object.
const MAX_OBJECT_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// Maximum S3 listing pages per `telemetry_since` call.
const MAX_S3_LIST_PAGES: usize = 50;

/// Maximum S3 objects downloaded per `telemetry_since` call.
const MAX_S3_OBJECTS_PER_POLL: usize = 200;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Canonical enriched NDJSON row emitted by `gateway-ingest` into S3.
#[derive(Debug, Clone, Deserialize)]
pub struct EnrichedRow {
    pub thing: String,
    #[serde(default)]
    pub tag_uuid: Option<String>,
    pub alias: u32,
    pub cfg_v: u32,
    pub batch_ts_ms: i64,
    pub ts_ms: i64,
    pub rx_ts_ms: i64,
    pub value: Value,
    #[serde(default)]
    pub status: u32,
}

/// Thin wrapper over the AWS APIs the harness needs (IoT Data Plane + S3).
pub struct Cloud {
    thing: String,
    telemetry_bucket: String,
    data: aws_sdk_iotdataplane::Client,
    s3: aws_sdk_s3::Client,
    /// Reject a `reported` block AWS last wrote before this instant.
    fresh_since_ms: Option<i64>,
    /// When AWS last wrote any `reported` field, as of the latest poll.
    last_reported_ts_ms: Option<i64>,
}

impl Cloud {
    /// Credentials come from the usual chain (`source aws-env.sh`, a profile,
    /// SSO…). `iot_endpoint` is the account's ATS data endpoint — the same
    /// host the firmware's MQTT connection uses.
    ///
    /// When `telemetry_bucket` is `None`, resolves `gateway-telemetry-<account>`
    /// via STS `GetCallerIdentity`.
    pub async fn new(
        thing: &str,
        region: &str,
        iot_endpoint: &str,
        telemetry_bucket: Option<&str>,
    ) -> Result<Self> {
        let shared = aws_config::from_env()
            .region(aws_config::Region::new(region.to_string()))
            .load()
            .await;
        let data_config = aws_sdk_iotdataplane::config::Builder::from(&shared)
            .endpoint_url(format!("https://{iot_endpoint}"))
            .build();
        let bucket = match telemetry_bucket.filter(|s| !s.is_empty()) {
            Some(b) => b.to_string(),
            None => {
                let sts = aws_sdk_sts::Client::new(&shared);
                let ident = sts
                    .get_caller_identity()
                    .send()
                    .await
                    .context("STS GetCallerIdentity (pass --telemetry-bucket to skip)")?;
                let account = ident
                    .account()
                    .ok_or_else(|| anyhow!("STS GetCallerIdentity returned no account ID"))?;
                format!("gateway-telemetry-{account}")
            }
        };
        Ok(Self {
            thing: thing.to_string(),
            telemetry_bucket: bucket,
            data: aws_sdk_iotdataplane::Client::from_conf(data_config),
            s3: aws_sdk_s3::Client::new(&shared),
            fresh_since_ms: None,
            last_reported_ts_ms: None,
        })
    }

    /// Name of the private S3 bucket queried for delivered telemetry objects.
    pub fn telemetry_bucket(&self) -> &str {
        &self.telemetry_bucket
    }

    /// Treats any `reported` block older than `t0_ms` as no report at all.
    ///
    /// The shadow persists across boots, so a device that is dead, unflashed
    /// or off the network still answers `GetThingShadow` — with whatever it
    /// last managed to report, possibly hours ago. Evaluated naively, that
    /// document makes a device that never booted look like one stuck in
    /// `connecting`, and every downstream assertion then describes firmware
    /// that is not running.
    pub fn require_fresh_since(&mut self, t0_ms: i64) {
        self.fresh_since_ms = Some(t0_ms);
    }

    // -- data plane --------------------------------------------------------

    /// Publishes the tag bundle RETAINED: the device subscribes only after it
    /// has read the shadow, long after the publish.
    pub async fn publish_bundle(&self, bundle: &Bundle) -> Result<()> {
        self.publish_retained(&bundle.topic, bundle.payload.clone())
            .await
    }

    /// Clears a retained message (an empty retained payload deletes it).
    pub async fn clear_retained(&self, topic: &str) -> Result<()> {
        self.publish_retained(topic, Vec::new()).await
    }

    /// The message retained on `topic`, if there is one.
    pub async fn get_retained(&self, topic: &str) -> Result<Option<Vec<u8>>> {
        match self.data.get_retained_message().topic(topic).send().await {
            Ok(out) => Ok(out
                .payload()
                .map(|b| b.as_ref().to_vec())
                .filter(|p| !p.is_empty())),
            Err(e)
                if e.as_service_error()
                    .is_some_and(|se| se.is_resource_not_found_exception()) =>
            {
                Ok(None)
            }
            Err(e) => Err(e).with_context(|| format!("GetRetainedMessage {topic}")),
        }
    }

    pub async fn publish_retained(&self, topic: &str, payload: Vec<u8>) -> Result<()> {
        self.data
            .publish()
            .topic(topic)
            .qos(1)
            .retain(true)
            .payload(Blob::new(payload))
            .send()
            .await
            .with_context(|| format!("publishing retained to {topic}"))?;
        Ok(())
    }

    // -- control plane -----------------------------------------------------

    pub async fn update_desired(&self, desired: &Value) -> Result<()> {
        let payload = serde_json::to_vec(&json!({ "state": { "desired": desired } }))?;
        self.data
            .update_thing_shadow()
            .thing_name(&self.thing)
            .shadow_name(SHADOW_NAME)
            .payload(Blob::new(payload))
            .send()
            .await
            .context("UpdateThingShadow")?;
        Ok(())
    }

    /// Turns the platform's telemetry switch (`platform` shadow,
    /// `desired.telemetry.enabled`) on or off. The firmware publishes OPC UA
    /// batches only while it is on, and the run reads them back from S3.
    pub async fn set_platform_telemetry(&self, enabled: bool) -> Result<()> {
        let payload = serde_json::to_vec(
            &json!({ "state": { "desired": { "telemetry": { "enabled": enabled } } } }),
        )?;
        self.data
            .update_thing_shadow()
            .thing_name(&self.thing)
            .shadow_name("platform")
            .payload(Blob::new(payload))
            .send()
            .await
            .context("UpdateThingShadow platform")?;
        Ok(())
    }

    pub async fn get_shadow(&self) -> Result<Option<Value>> {
        match self
            .data
            .get_thing_shadow()
            .thing_name(&self.thing)
            .shadow_name(SHADOW_NAME)
            .send()
            .await
        {
            Ok(out) => {
                let bytes = out
                    .payload()
                    .map(|b| b.as_ref().to_vec())
                    .unwrap_or_default();
                Ok(Some(
                    serde_json::from_slice(&bytes).context("shadow is not JSON")?,
                ))
            }
            Err(e)
                if e.as_service_error()
                    .is_some_and(|se| se.is_resource_not_found_exception()) =>
            {
                Ok(None)
            }
            Err(e) => Err(e).context("GetThingShadow"),
        }
    }

    /// The `reported` block and when AWS last wrote any of it.
    pub async fn reported_with_ts(&self) -> Result<(Value, Option<i64>)> {
        let doc = self.get_shadow().await?.unwrap_or(Value::Null);
        let reported = doc["state"]["reported"].clone();
        let reported = if reported.is_object() {
            reported
        } else {
            json!({})
        };
        Ok((reported, newest_timestamp_ms(&doc["metadata"]["reported"])))
    }

    /// Why the last poll was rejected as stale, if it was.
    pub fn stale_note(&self) -> Option<String> {
        let fresh_since = self.fresh_since_ms?;
        let Some(last) = self.last_reported_ts_ms else {
            return Some("thing has never reported to the opcua shadow".into());
        };
        if last >= fresh_since {
            return None;
        }
        Some(format!(
            "device has not reported since the run started (shadow last written {} s \
             before it) — the device is not running this firmware, not merely slow",
            (fresh_since - last) / 1000
        ))
    }

    /// Polls `reported` until `predicate` holds or time runs out.
    ///
    /// A document older than the run is never handed to `predicate`:
    /// substituting an empty one would be worse than useless, since any
    /// predicate phrased as an absence would pass against a device that is
    /// not even powered on.
    pub async fn wait_for_reported(
        &mut self,
        predicate: impl Fn(&Value) -> bool,
        timeout: Duration,
        on_poll: impl Fn(&Value, bool),
    ) -> (bool, Value) {
        let deadline = Instant::now() + timeout;
        let mut last = json!({});
        while Instant::now() < deadline {
            match self.reported_with_ts().await {
                Ok((reported, ts)) => {
                    last = reported;
                    self.last_reported_ts_ms = ts;
                    let fresh = self.stale_note().is_none();
                    on_poll(&last, fresh);
                    if fresh && predicate(&last) {
                        return (true, last);
                    }
                }
                Err(e) => log::warn!("shadow poll failed: {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        (false, last)
    }

    // -- telemetry observation (S3 Firehose ingest) -----------------------

    /// Reads delivered `.ndjson.gz` objects from `gateway-telemetry-<account>`
    /// using a `StartAfter`-cursored `ListObjectsV2` anchored to `start_ms`'s
    /// UTC hour partition, filtering objects to `LastModified >= start_ms` and
    /// rows strictly to `row.thing == self.thing && row.rx_ts_ms >= start_ms`.
    ///
    /// Reconstructs batches oldest-first in the wire shape `phases.rs` checks:
    /// `{"t": batch_ts_ms, "v": cfg_v, "thing": thing, "ts": rx_ts_ms, "d": [...]}`.
    pub async fn telemetry_since(&self, start_ms: i64) -> Vec<Value> {
        let start_after = start_after_key(start_ms);
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;

        for _ in 0..MAX_S3_LIST_PAGES {
            let mut req = self
                .s3
                .list_objects_v2()
                .bucket(&self.telemetry_bucket)
                .prefix(TELEMETRY_PREFIX)
                .start_after(&start_after)
                .max_keys(1000);
            if let Some(tok) = continuation.take() {
                req = req.continuation_token(tok);
            }
            let out = match req.send().await {
                Ok(o) => o,
                Err(e) => {
                    log::warn!(
                        "S3 ListObjectsV2 failed on bucket {}: {e:#}",
                        self.telemetry_bucket
                    );
                    break;
                }
            };
            for obj in out.contents() {
                let Some(key) = obj.key() else { continue };
                let last_mod_ms = obj
                    .last_modified()
                    .and_then(|t| t.to_millis().ok())
                    .unwrap_or(0);
                if last_mod_ms < start_ms {
                    continue;
                }
                keys.push(key.to_string());
            }
            if out.is_truncated() != Some(true) {
                break;
            }
            continuation = out.next_continuation_token().map(str::to_string);
            if continuation.is_none() {
                break;
            }
        }

        if keys.len() > MAX_S3_OBJECTS_PER_POLL {
            let drop_n = keys.len() - MAX_S3_OBJECTS_PER_POLL;
            keys.drain(..drop_n);
        }

        let mut rows = Vec::new();
        for key in keys {
            let out = match self
                .s3
                .get_object()
                .bucket(&self.telemetry_bucket)
                .key(&key)
                .send()
                .await
            {
                Ok(o) => o,
                Err(e) => {
                    log::warn!("S3 GetObject failed for {key}: {e:#}");
                    continue;
                }
            };
            let bytes = match out.body.collect().await {
                Ok(b) => b.into_bytes(),
                Err(e) => {
                    log::warn!("reading S3 body for {key} failed: {e:#}");
                    continue;
                }
            };
            match parse_s3_ndjson_rows(&self.thing, start_ms, &bytes, key.ends_with(".gz")) {
                Ok(mut parsed) => rows.append(&mut parsed),
                Err(e) => log::warn!("decoding S3 telemetry object {key} failed: {e:#}"),
            }
        }

        group_enriched_rows_into_batches(rows)
    }

    /// Waits until at least `minimum` batches have landed in S3; the IoT Rule
    /// -> Firehose -> `gateway-ingest` -> S3 hop buffers up to
    /// `firehose_buffer_interval_s` (60 s during HIL runs).
    pub async fn wait_for_telemetry(
        &self,
        start_ms: i64,
        minimum: usize,
        timeout: Duration,
    ) -> Vec<Value> {
        let deadline = Instant::now() + timeout;
        let mut batches = Vec::new();
        while Instant::now() < deadline {
            batches = self.telemetry_since(start_ms).await;
            if batches.len() >= minimum {
                break;
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        batches
    }
}

/// Computes the Hive-partition `StartAfter` cursor key for `start_ms` in UTC:
/// `telemetry/dt=YYYY-MM-DD/hr=HH/`.
pub fn start_after_key(start_ms: i64) -> String {
    let ts = DateTime::from_timestamp_millis(start_ms.max(0)).unwrap_or(DateTime::UNIX_EPOCH);
    format!(
        "{TELEMETRY_PREFIX}dt={}/hr={:02}/",
        ts.format("%Y-%m-%d"),
        ts.hour()
    )
}

/// Parses a Firehose S3 object (gzipped or plain NDJSON of [`EnrichedRow`]),
/// keeping only rows where `row.thing == thing && row.rx_ts_ms >= start_ms`.
pub fn parse_s3_ndjson_rows(
    thing: &str,
    start_ms: i64,
    object_bytes: &[u8],
    is_gzip: bool,
) -> Result<Vec<EnrichedRow>> {
    let has_gzip_magic =
        object_bytes.len() >= 2 && object_bytes[0] == 0x1f && object_bytes[1] == 0x8b;
    let raw = if is_gzip || has_gzip_magic {
        decompress_gzip(object_bytes, MAX_OBJECT_DECOMPRESSED_BYTES)
            .map_err(|e| anyhow!("gunzip S3 telemetry object: {e}"))?
    } else {
        object_bytes.to_vec()
    };

    let text = std::str::from_utf8(&raw).context("S3 telemetry object is not UTF-8")?;
    let mut rows = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: EnrichedRow = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("skipping malformed telemetry NDJSON row: {e}");
                continue;
            }
        };
        if row.thing != thing || row.rx_ts_ms < start_ms {
            continue;
        }
        if let Some(uuid) = row.tag_uuid.as_deref().filter(|s| !s.is_empty()) {
            if !is_uuid_v7(uuid) {
                log::warn!(
                    "telemetry row alias={} carries non-UUIDv7 tag_uuid={uuid:?}",
                    row.alias
                );
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Re-groups enriched NDJSON rows into chronological batch objects matching
/// the `[alias_u32, dt_ms, value(, status)]` wire convention.
pub fn group_enriched_rows_into_batches(rows: Vec<EnrichedRow>) -> Vec<Value> {
    let mut by_batch: BTreeMap<(i64, i64, u32, String), Vec<EnrichedRow>> = BTreeMap::new();
    for row in rows {
        by_batch
            .entry((row.rx_ts_ms, row.batch_ts_ms, row.cfg_v, row.thing.clone()))
            .or_default()
            .push(row);
    }

    by_batch
        .into_iter()
        .map(|((rx_ts_ms, batch_ts_ms, cfg_v, thing), batch_rows)| {
            let mut tuples = Vec::with_capacity(batch_rows.len());
            let mut tag_uuids = serde_json::Map::new();
            for row in batch_rows {
                let dt_ms = row.ts_ms - row.batch_ts_ms;
                let tuple = if row.status == 0 {
                    json!([row.alias, dt_ms, row.value])
                } else {
                    json!([row.alias, dt_ms, row.value, row.status])
                };
                tuples.push(tuple);
                if let Some(uuid) = row.tag_uuid.filter(|s| !s.is_empty()) {
                    tag_uuids.insert(row.alias.to_string(), Value::String(uuid));
                }
            }
            let mut obj = json!({
                "t": batch_ts_ms,
                "v": cfg_v,
                "thing": thing,
                "ts": rx_ts_ms,
                "d": tuples,
            });
            if !tag_uuids.is_empty() {
                obj["tag_uuids"] = Value::Object(tag_uuids);
            }
            obj
        })
        .collect()
}

/// Checks RFC 9562 UUIDv7 canonical hyphenated form (`xxxxxxxx-xxxx-7xxx-[89ab]xxx-xxxxxxxxxxxx`).
pub fn is_uuid_v7(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        match idx {
            8 | 13 | 18 | 23 => {
                if b != b'-' {
                    return false;
                }
            }
            14 => {
                if b != b'7' {
                    return false;
                }
            }
            19 => {
                if !matches!(b, b'8' | b'9' | b'a' | b'b' | b'A' | b'B') {
                    return false;
                }
            }
            _ => {
                if !b.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

/// Highest config version a shadow document knows of, desired or reported.
pub fn cfg_version(doc: &Value) -> u32 {
    let desired = doc["state"]["desired"]["cfg"]["v"].as_u64().unwrap_or(0);
    let reported = doc["state"]["reported"]["cfg_v"].as_u64().unwrap_or(0);
    desired.max(reported) as u32
}

/// Newest `timestamp` anywhere under a shadow `metadata` subtree, in ms.
///
/// AWS stamps every reported leaf, in unix *seconds*; the newest stamp is the
/// only evidence that a document came from this boot rather than an old one.
pub fn newest_timestamp_ms(metadata: &Value) -> Option<i64> {
    match metadata {
        Value::Object(map) => {
            let own = map.get("timestamp").and_then(Value::as_i64);
            map.values()
                .filter_map(newest_timestamp_ms)
                .chain(own.map(|s| s * 1000))
                .max()
        }
        Value::Array(items) => items.iter().filter_map(newest_timestamp_ms).max(),
        _ => None,
    }
}

/// Flattens telemetry batches into `{address: [row, …]}`.
///
/// A row is `[id_u32, dt_ms, value]`, with an optional 4th element carrying
/// the StatusCode when it is not Good (§4.3). IDs absent from `id_map` are
/// kept under `unknown#<id>` so callers notice leaked removed tags.
pub fn rows_by_address(
    batches: &[Value],
    id_map: &BTreeMap<u32, &str>,
) -> BTreeMap<String, Vec<Vec<Value>>> {
    let mut out: BTreeMap<String, Vec<Vec<Value>>> = BTreeMap::new();
    for batch in batches {
        for row in batch["d"].as_array().into_iter().flatten() {
            let Some(row) = row.as_array() else { continue };
            if let Some(id) = row.first().and_then(Value::as_u64) {
                let key = id_map
                    .get(&(id as u32))
                    .map(|addr| (*addr).to_string())
                    .unwrap_or_else(|| format!("unknown#{id}"));
                out.entry(key).or_default().push(row.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_timestamp_walks_the_whole_metadata_tree() {
        let metadata = json!({
            "state": { "timestamp": 100 },
            "failed_sample": [ { "a": { "timestamp": 250 } } ],
            "cfg_v": { "timestamp": 200 },
        });
        assert_eq!(newest_timestamp_ms(&metadata), Some(250_000));
        assert_eq!(newest_timestamp_ms(&json!({})), None);
        assert_eq!(newest_timestamp_ms(&Value::Null), None);
    }

    #[test]
    fn rows_are_grouped_by_address_in_order() {
        let mut id_map = BTreeMap::new();
        id_map.insert(1, "a");
        id_map.insert(2, "b");
        let batches = vec![
            json!({"t": 1, "v": 1, "d": [[1, 0, 1.0], [2, 0, true], [99, 0, 5.0]]}),
            json!({"t": 2, "v": 1, "d": [[1, 0, 2.0, 2150891520u32]]}),
            json!({"t": 3, "v": 1}),
        ];
        let rows = rows_by_address(&batches, &id_map);
        assert_eq!(rows["a"].len(), 2);
        assert_eq!(rows["a"][1].len(), 4);
        assert_eq!(rows["b"][0][2], true);
        assert_eq!(rows["unknown#99"][0][2], 5.0);
    }

    #[test]
    fn start_after_key_formats_utc_hive_hour_partition() {
        // 2026-12-29T07:45:12.345Z
        let ts_ms = 1_798_530_312_345i64;
        assert_eq!(start_after_key(ts_ms), "telemetry/dt=2026-12-29/hr=07/");
    }

    #[test]
    fn parse_and_group_s3_gzip_ndjson_filters_thing_and_rx_ts() {
        use std::io::Write;

        use flate2::write::GzEncoder;
        use flate2::Compression;

        let t0 = 1_753_660_801_000i64;
        let uuid1 = "01950a2c-7e40-7000-8000-000000000001";
        let uuid2 = "01950a2c-7e40-7000-8000-000000000002";
        let ndjson = format!(
            "{}\n{}\n{}\n{}\n",
            // Older than t0 -> excluded
            json!({"tenant_id":"default","thing":"gw-1","tag_uuid":uuid1,"alias":1,"cfg_v":5,"batch_ts_ms":1_753_660_700_000i64,"ts_ms":1_753_660_700_010i64,"rx_ts_ms":t0 - 1,"value":1.0,"status":0}),
            // Different thing -> excluded
            json!({"tenant_id":"default","thing":"other-gw","tag_uuid":uuid1,"alias":1,"cfg_v":5,"batch_ts_ms":1_753_660_800_000i64,"ts_ms":1_753_660_800_010i64,"rx_ts_ms":t0 + 100,"value":99.0,"status":0}),
            // Good sample -> 3-element tuple
            json!({"tenant_id":"default","thing":"gw-1","tag_uuid":uuid1,"alias":1,"cfg_v":5,"batch_ts_ms":1_753_660_800_000i64,"ts_ms":1_753_660_800_025i64,"rx_ts_ms":t0,"value":42.5,"status":0}),
            // Bad status sample in same batch -> 4-element tuple
            json!({"tenant_id":"default","thing":"gw-1","tag_uuid":uuid2,"alias":2,"cfg_v":5,"batch_ts_ms":1_753_660_800_000i64,"ts_ms":1_753_660_800_050i64,"rx_ts_ms":t0,"value":null,"status":2150891520u32}),
        );
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(ndjson.as_bytes()).unwrap();
        let gz = enc.finish().unwrap();
        let rows = parse_s3_ndjson_rows("gw-1", t0, &gz, true).unwrap();
        assert_eq!(rows.len(), 2);

        let batches = group_enriched_rows_into_batches(rows);
        assert_eq!(batches.len(), 1);
        let b = &batches[0];
        assert_eq!(b["t"], 1_753_660_800_000i64);
        assert_eq!(b["v"], 5);
        assert_eq!(b["thing"], "gw-1");
        assert_eq!(b["ts"], t0);
        assert_eq!(b["d"][0], json!([1, 25, 42.5]));
        assert_eq!(b["d"][1], json!([2, 50, null, 2150891520u32]));
        assert_eq!(b["tag_uuids"]["1"], uuid1);
        assert_eq!(b["tag_uuids"]["2"], uuid2);

        assert!(is_uuid_v7(uuid1));
        assert!(!is_uuid_v7("01950a2c-7e40-4000-8000-000000000001")); // v4, not v7
        assert!(!is_uuid_v7("not-a-uuid"));
    }
}
