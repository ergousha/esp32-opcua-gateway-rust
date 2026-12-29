//! Cross-language contract tests verifying `testdata/golden_bundles.json`
//! produced by `cloud/internal/compiler` (Go) against `gateway-core` (Rust).

use std::path::PathBuf;

use gateway_core::bundle::{self, TagBundle};
use gateway_core::codec::sha256_hex;
use gateway_core::node::IdType;
use gateway_core::settings::{CfgRef, DesiredSettings, InstanceSettings, TelemetrySettings};
use gateway_core::DeviceLimits;
use serde::Deserialize;

#[derive(Deserialize)]
struct GoldenFile {
    valid: Vec<ValidCase>,
    invalid_bundles: Vec<InvalidBundleCase>,
    invalid_topics: Vec<String>,
}

#[derive(Deserialize)]
struct LimitsJson {
    max_tags: u32,
    max_bundle_bytes: u32,
}

#[derive(Deserialize)]
struct ExpectedTag {
    id: u32,
    address: String,
    node_id: String,
    scan_rate_ms: u32,
    deadband: Option<f64>,
}

#[derive(Deserialize)]
struct ValidCase {
    name: String,
    thing: String,
    version: u32,
    limits: LimitsJson,
    instance: InstanceSettings,
    telemetry: TelemetrySettings,
    expected_bundle_json: String,
    expected_sha256: String,
    expected_expanded: Vec<ExpectedTag>,
}

#[derive(Deserialize)]
struct InvalidBundleCase {
    name: String,
    ns: u16,
    id_type: IdType,
    bundle_json: String,
}

fn load_golden() -> GoldenFile {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("testdata")
        .join("golden_bundles.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    serde_json::from_str(&raw).expect("valid golden_bundles.json")
}

#[test]
fn valid_golden_bundles_verify_and_expand_identically() {
    let golden = load_golden();
    assert!(!golden.valid.is_empty());

    for case in golden.valid {
        let limits = DeviceLimits {
            max_tags: case.limits.max_tags,
            max_bundle_bytes: case.limits.max_bundle_bytes,
        };
        let payload = case.expected_bundle_json.as_bytes();
        let actual_sha = sha256_hex(payload);
        assert_eq!(
            actual_sha, case.expected_sha256,
            "{}: sha256 mismatch",
            case.name
        );

        let cfg = CfgRef {
            v: case.version,
            n: case.expected_expanded.len(),
            sha256: actual_sha,
            topic: format!("cmd/{}/opcua/tags/v{}", case.thing, case.version),
        };
        let desired = DesiredSettings {
            enabled: true,
            instance: case.instance.clone(),
            telemetry: case.telemetry.clone(),
            cfg: cfg.clone(),
        };
        desired
            .validate_with_limits(limits)
            .unwrap_or_else(|e| panic!("{}: desired validation failed: {e}", case.name));

        let tags = bundle::parse_and_verify_with_limits(
            payload,
            &cfg,
            case.instance.ns,
            case.instance.id_type,
            limits,
        )
        .unwrap_or_else(|e| panic!("{}: bundle verification failed: {e}", case.name));

        assert_eq!(tags.len(), case.expected_expanded.len(), "{}", case.name);
        for (got, want) in tags.iter().zip(&case.expected_expanded) {
            assert_eq!(got.id, want.id, "{}", case.name);
            assert_eq!(got.address, want.address, "{}", case.name);
            assert_eq!(got.node_id, want.node_id, "{}", case.name);
            assert_eq!(got.scan_rate_ms, want.scan_rate_ms, "{}", case.name);
            assert_eq!(got.deadband, want.deadband, "{}", case.name);
        }
    }
}

#[test]
fn invalid_golden_bundles_and_topics_are_rejected() {
    let golden = load_golden();
    for case in golden.invalid_bundles {
        let parsed: TagBundle = serde_json::from_str(&case.bundle_json)
            .unwrap_or_else(|e| panic!("{}: JSON should parse: {e}", case.name));
        assert!(
            bundle::expand(&parsed, case.ns, case.id_type).is_err(),
            "{}: expected rejection",
            case.name
        );
    }

    for topic in golden.invalid_topics {
        let s = DesiredSettings {
            enabled: true,
            instance: InstanceSettings {
                endpoint: "opc.tcp://h:4840".into(),
                ..InstanceSettings::default()
            },
            telemetry: TelemetrySettings {
                topic: topic.clone(),
                ..TelemetrySettings::default()
            },
            cfg: CfgRef {
                v: 1,
                n: 1,
                sha256: "a".repeat(64),
                topic: "cmd/gw/opcua/tags/v1".into(),
            },
        };
        assert!(s.validate().is_err(), "topic {topic:?} should be rejected");
    }
}
