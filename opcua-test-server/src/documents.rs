//! The cloud half of the fixture: the two-plane configuration the gateway
//! expects, built from the catalogue.
//!
//! * control plane — `state.desired` of the `opcua` named shadow, carrying the
//!   small settings and, in `cfg`, a *pointer* to the tag list;
//! * data plane — the tag bundle itself, which the cloud publishes retained.
//!
//! Built with plain `serde_json` on purpose, not with `gateway-core`'s types.
//! These documents stand in for a producer the firmware does not control, so
//! they must be written independently of the parser they are fed to; sharing
//! the types would let a schema bug agree with itself and pass.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::catalogue::{Tag, NAMESPACE_URI};
use crate::export::ExportTag;

/// A tag bundle exactly as it is published.
#[derive(Debug, Clone)]
pub struct Bundle {
    /// Bundle version; `cfg.v` must match it.
    pub version: u32,
    /// The exact bytes the digest is computed over.
    pub payload: Vec<u8>,
    /// Lowercase hex SHA-256 of `payload`.
    pub sha256: String,
    /// Number of tags in the bundle.
    pub count: usize,
    /// Retained topic the bundle is published on.
    pub topic: String,
}

/// Builds the grouped wire form of the tag bundle and its digest.
///
/// Byte-deterministic: groups are ordered by `(scan_rate_ms, deadband)` and
/// tags keep their catalogue order, assigned deterministic `1..=tags.len()`
/// `u32` wire aliases, so republishing an unchanged tag set yields the same
/// SHA-256 — which is what makes the gateway's idempotency check meaningful.
pub fn bundle(thing: &str, version: u32, tags: &[Tag]) -> Bundle {
    let entries: Vec<(u32, Option<f64>, &str)> = tags
        .iter()
        .map(|t| (t.scan_rate_ms, t.deadband, t.address))
        .collect();
    build_bundle(thing, version, &entries)
}

/// Builds a grouped wire bundle from [`ExportTag`] entries.
///
/// When `include_deadband` is `false`, every tag's deadband is omitted (used
/// by the benchmark harness to compare deadband-off vs deadband-on traffic).
pub fn bundle_from_export_tags(
    thing: &str,
    version: u32,
    tags: &[ExportTag],
    include_deadband: bool,
) -> Bundle {
    let entries: Vec<(u32, Option<f64>, &str)> = tags
        .iter()
        .map(|t| {
            let db = if include_deadband { t.deadband } else { None };
            (t.scan_rate_ms, db, t.address.as_str())
        })
        .collect();
    build_bundle(thing, version, &entries)
}

fn canonical_deadband(deadband: Option<f64>) -> Option<f64> {
    deadband.filter(|&d| d.is_finite() && d > 0.0)
}

fn build_bundle(thing: &str, version: u32, entries: &[(u32, Option<f64>, &str)]) -> Bundle {
    // Structs rather than `json!`, which would sort the keys: the documented
    // wire form is `{"v":…,"g":[{"r":…,"d":…,"id":[…],"a":[…]}]}`, in that order.
    #[derive(Serialize)]
    struct Wire<'a> {
        v: u32,
        g: Vec<Group<'a>>,
    }
    #[derive(Serialize)]
    struct Group<'a> {
        r: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        d: Option<f64>,
        id: Vec<u32>,
        a: Vec<&'a str>,
    }

    type GroupBucket<'a> = (Option<f64>, Vec<u32>, Vec<&'a str>);
    let mut by_key: BTreeMap<(u32, u64), GroupBucket<'_>> = BTreeMap::new();
    for (idx, &(scan_rate_ms, raw_deadband, address)) in entries.iter().enumerate() {
        let d = canonical_deadband(raw_deadband);
        let d_key = d.map(f64::to_bits).unwrap_or(0);
        let entry = by_key
            .entry((scan_rate_ms, d_key))
            .or_insert((d, Vec::new(), Vec::new()));
        entry.1.push((idx + 1) as u32);
        entry.2.push(address);
    }
    let wire = Wire {
        v: version,
        g: by_key
            .into_iter()
            .map(|((r, _), (d, id, a))| Group { r, d, id, a })
            .collect(),
    };

    // `serde_json::to_vec` never emits incidental whitespace, and the digest
    // is over these exact bytes: the separators are part of the contract.
    let payload = serde_json::to_vec(&wire).expect("the bundle always serialises");
    let sha256 = Sha256::digest(&payload)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    Bundle {
        version,
        payload,
        sha256,
        count: entries.len(),
        topic: bundle_topic(thing, version),
    }
}

/// Deterministic `u32` wire alias -> tag address lookup matching [`bundle`].
pub fn tag_id_map(tags: &[Tag]) -> BTreeMap<u32, &'static str> {
    tags.iter()
        .enumerate()
        .map(|(idx, tag)| ((idx + 1) as u32, tag.address))
        .collect()
}

/// Deterministic `u32` wire alias -> tag address lookup matching
/// [`bundle_from_export_tags`].
pub fn tag_id_map_from_export_tags(tags: &[ExportTag]) -> BTreeMap<u32, String> {
    tags.iter()
        .enumerate()
        .map(|(idx, tag)| ((idx + 1) as u32, tag.address.clone()))
        .collect()
}

/// Retained topic the bundle for `version` is published on.
pub fn bundle_topic(thing: &str, version: u32) -> String {
    format!("cmd/{thing}/opcua/tags/v{version}")
}

/// Telemetry topic of `thing` (standard MQTT broker topic).
pub fn telemetry_topic(thing: &str) -> String {
    format!("dt/{thing}/opcua")
}

/// Basic Ingest telemetry topic targeting `gateway_opcua_telemetry_ingest`.
///
/// Bypasses the AWS IoT Core messaging fee and avoids double-counting in
/// `esp32-ztp-guard-publish-*`.
pub fn basic_ingest_telemetry_topic(thing: &str) -> String {
    format!("$aws/rules/gateway_opcua_telemetry_ingest/{thing}")
}

/// Knobs for `state.desired`.
///
/// The overrides exist so negative scenarios can ship a document that is
/// well-formed but must be REFUSED — a non-`None` security policy, a digest
/// that does not match the bundle. Checking that the gateway rejects those
/// loudly matters more than checking that it accepts good ones.
#[derive(Debug, Clone)]
pub struct Desired {
    /// `opc.tcp://` endpoint the gateway should dial.
    pub endpoint: String,
    /// Fallback namespace index.
    pub ns: u16,
    /// Namespace URI; `None` leaves the field out.
    pub ns_uri: Option<String>,
    /// Master switch.
    pub enabled: bool,
    /// SecurityPolicy name.
    pub sec_policy: String,
    /// MessageSecurityMode name.
    pub sec_mode: String,
    /// Session timeout.
    pub session_timeout_ms: u32,
    /// Keep-alive interval.
    pub keepalive_ms: u32,
    /// Subscription publishing interval.
    pub publish_ms: u32,
    /// Batch count limit.
    pub batch_max_items: usize,
    /// Batch size limit.
    pub batch_max_bytes: usize,
    /// Batch age limit.
    pub batch_max_age_ms: u64,
    /// Steady-tag checkpoint interval in seconds (`0` disables).
    pub max_silence_s: u32,
    /// Optional telemetry topic override (e.g. Basic Ingest
    /// `$aws/rules/gateway_opcua_telemetry_ingest/<thing>`).
    pub topic_override: Option<String>,
    /// Replaces the bundle's real digest in `cfg.sha256`.
    pub sha256_override: Option<String>,
}

impl Desired {
    /// A document the gateway should accept, pointing at `endpoint`.
    pub fn new(endpoint: impl Into<String>, ns: u16) -> Self {
        Self {
            endpoint: endpoint.into(),
            ns,
            ns_uri: Some(NAMESPACE_URI.to_string()),
            enabled: true,
            sec_policy: "None".into(),
            sec_mode: "None".into(),
            session_timeout_ms: 60_000,
            keepalive_ms: 10_000,
            publish_ms: 1_000,
            batch_max_items: 1_000,
            batch_max_bytes: 3_700,
            batch_max_age_ms: 2_000,
            max_silence_s: 3_600,
            topic_override: None,
            sha256_override: None,
        }
    }

    /// Renders `state.desired` for `thing`, pointing at `bundle`.
    pub fn to_json(&self, thing: &str, bundle: &Bundle) -> Value {
        let mut instance = json!({
            "endpoint": self.endpoint,
            "ns": self.ns,
            "id_type": "s",
            "sec_mode": self.sec_mode,
            "sec_policy": self.sec_policy,
            "session_timeout_ms": self.session_timeout_ms,
            "keepalive_ms": self.keepalive_ms,
            "publish_ms": self.publish_ms,
        });
        if let Some(uri) = &self.ns_uri {
            instance["ns_uri"] = json!(uri);
        }

        let topic = self
            .topic_override
            .clone()
            .unwrap_or_else(|| telemetry_topic(thing));

        json!({
            "enabled": self.enabled,
            "instance": instance,
            "telemetry": {
                "topic": topic,
                "qos": 1,
                "batch_max_items": self.batch_max_items,
                "batch_max_bytes": self.batch_max_bytes,
                "batch_max_age_ms": self.batch_max_age_ms,
                "max_silence_s": self.max_silence_s,
            },
            "cfg": {
                "v": bundle.version,
                "n": bundle.count,
                "sha256": self.sha256_override.as_deref().unwrap_or(&bundle.sha256),
                "topic": bundle.topic,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue;

    #[test]
    fn bundle_is_compact_grouped_and_deterministic() {
        let a = bundle("thing", 1, &catalogue::tags());
        let b = bundle("thing", 1, &catalogue::tags());
        assert_eq!(a.payload, b.payload);
        assert_eq!(a.sha256, b.sha256);
        assert_eq!(a.sha256.len(), 64);

        let text = String::from_utf8(a.payload.clone()).unwrap();
        assert!(!text.contains(' '), "no incidental whitespace: {text}");
        assert!(
            text.starts_with(
                r#"{"v":1,"g":[{"r":1000,"id":[1,2,3,4,5,6,7,8,9,10,11,12,15],"a":["Line1.Temp","#
            ),
            "documented field order: {text}"
        );

        let doc: Value = serde_json::from_slice(&a.payload).unwrap();
        let rates: Vec<u64> = doc["g"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["r"].as_u64().unwrap())
            .collect();
        assert_eq!(rates, vec![1_000, 5_000]);
        assert_eq!(a.count, catalogue::tags().len());
        assert_eq!(a.topic, "cmd/thing/opcua/tags/v1");
    }

    #[test]
    fn bundle_is_byte_identical_to_the_documented_contract() {
        // The v1 bundle with deterministic `u32` wire aliases matching the
        // catalogue order (`1..=15`).
        let bundle = bundle("28848553144F", 1, &catalogue::tags());
        let expected_payload = r#"{"v":1,"g":[{"r":1000,"id":[1,2,3,4,5,6,7,8,9,10,11,12,15],"a":["Line1.Temp","Line1.Pressure","Line1.Running","Line1.State","Line1.Counter","Line1.BigCounter","Line1.Serial","Line1.Blob","Line1.BatchId","Line1.Profile","Line1.Static","Line1.Faulty","Line1.DoesNotExist"]},{"r":5000,"id":[13,14],"a":["Line2.Level","Line2.Mode"]}]}"#;
        let expected_sha: String = Sha256::digest(expected_payload.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            String::from_utf8(bundle.payload.clone()).unwrap(),
            expected_payload
        );
        assert_eq!(bundle.sha256, expected_sha);
    }

    #[test]
    fn desired_points_at_the_bundle() {
        let bundle = bundle("thing", 3, &catalogue::present());
        let doc = Desired::new("opc.tcp://127.0.0.1:4855/x", 2).to_json("thing", &bundle);
        assert_eq!(doc["cfg"]["v"], 3);
        assert_eq!(doc["cfg"]["n"], catalogue::present().len());
        assert_eq!(doc["cfg"]["sha256"], bundle.sha256.as_str());
        assert_eq!(doc["telemetry"]["topic"], "dt/thing/opcua");
        assert_eq!(doc["instance"]["ns_uri"], NAMESPACE_URI);
    }
}
