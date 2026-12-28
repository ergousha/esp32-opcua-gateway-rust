//! The `opcua` named shadow document: what the cloud asks for, and what the
//! device reports back.
//!
//! Only the *pointer* to the tag list lives here (`cfg`); the list itself is
//! far too big for the 8 KB AWS IoT shadow limit and travels on a retained MQTT
//! topic instead (see [`crate::bundle`]).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::node::IdType;
use crate::{DeviceLimits, ESP32S3_LIMITS};

/// The only security policy this firmware accepts in phase 1.
pub const SECURITY_NONE: &str = "None";

/// Largest telemetry payload we will ever build.
///
/// AWS IoT Core allows 128 KB per publish, but the binding constraint here is
/// the device: a batch is held as a contiguous `Vec<u8>` on a heap with barely
/// 100 KB free once TLS and MQTT have taken their share. 32 KB is roughly
/// three full sweeps of 250 tags and still leaves room for a queued second
/// batch.
pub const MAX_BATCH_BYTES: usize = 32 * 1024;

/// Default compressed telemetry batch cap, aligned to Amazon Data Firehose's
/// 5 KB (5,120 B) per-record rounding boundary after Base64 expansion + JSON
/// wrapper (`3,700 × 4/3 + ~80 B ≈ 5,013 B < 5,120 B`).
pub const DEFAULT_BATCH_MAX_BYTES: usize = 3_700;

/// Largest batch actually published, whatever the shadow asks for.
///
/// AWS IoT bills messaging per 5 KB, and the platform SDK refuses payloads
/// over its per-message limit (5 KB by default), so a bigger batch would cost
/// two units or never leave the device. Documents written before this limit
/// stay valid; they are clamped ([`TelemetrySettings::effective`]).
pub const PUBLISH_BATCH_BYTES: usize = 5_000;

/// Shortest batch age actually used. The platform SDK admits 10 publishes a
/// minute for everything on the connection; telemetry gets at most six.
pub const MIN_PUBLISH_BATCH_AGE_MS: u64 = 10_000;

/// Default periodic refresh interval for silent (steady) active tags, in
/// seconds (1 hour), so every hourly S3 partition is self-contained.
pub const DEFAULT_MAX_SILENCE_S: u32 = 3_600;

/// Upper bound on [`TelemetrySettings::max_silence_s`] (24 hours).
pub const MAX_MAX_SILENCE_S: u32 = 86_400;

/// `state.desired` of the `opcua` named shadow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesiredSettings {
    /// Master switch. When false the driver disconnects and idles.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Which server to talk to and how.
    #[serde(default)]
    pub instance: InstanceSettings,
    /// How samples are batched and where they are published.
    #[serde(default)]
    pub telemetry: TelemetrySettings,
    /// Pointer to the out-of-band tag bundle.
    #[serde(default)]
    pub cfg: CfgRef,
}

/// OPC UA server connection parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceSettings {
    /// `opc.tcp://host:port` endpoint URL.
    pub endpoint: String,
    /// Default namespace index for tag addresses.
    #[serde(default)]
    pub ns: u16,
    /// Optional namespace URI; when the server publishes it, it wins over `ns`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ns_uri: Option<String>,
    /// Default NodeId identifier flavour for tag addresses.
    #[serde(default)]
    pub id_type: IdType,
    /// MessageSecurityMode name. Phase 1 accepts only `"None"`.
    #[serde(default = "default_security")]
    pub sec_mode: String,
    /// SecurityPolicy name. Phase 1 accepts only `"None"`.
    #[serde(default = "default_security")]
    pub sec_policy: String,
    /// Requested session timeout.
    #[serde(default = "default_session_timeout_ms")]
    pub session_timeout_ms: u32,
    /// Secure-channel keep-alive interval.
    #[serde(default = "default_keepalive_ms")]
    pub keepalive_ms: u32,
    /// Requested subscription publishing interval.
    #[serde(default = "default_publish_ms")]
    pub publish_ms: u32,
}

/// Telemetry batching and destination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySettings {
    /// MQTT topic batches are published to.
    #[serde(default)]
    pub topic: String,
    /// MQTT QoS, 0 or 1. AWS IoT Core does not support QoS 2.
    #[serde(default = "default_qos")]
    pub qos: u8,
    /// Flush when this many samples have accumulated.
    #[serde(default = "default_batch_max_items")]
    pub batch_max_items: usize,
    /// Flush before the encoded payload would exceed this many bytes.
    #[serde(default = "default_batch_max_bytes")]
    pub batch_max_bytes: usize,
    /// Flush when the oldest buffered sample reaches this age.
    #[serde(default = "default_batch_max_age_ms")]
    pub batch_max_age_ms: u64,
    /// Re-emit last-known value for active tags silent for this many seconds
    /// (`0` disables periodic steady-tag checkpoints).
    #[serde(default = "default_max_silence_s")]
    pub max_silence_s: u32,
}

/// Pointer to the tag bundle carried on a retained MQTT topic.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CfgRef {
    /// Bundle version. Monotonic; also embedded in the bundle itself.
    pub v: u32,
    /// Expected tag count, used to reject a truncated bundle early.
    pub n: usize,
    /// Lowercase hex SHA-256 of the exact bundle payload bytes.
    pub sha256: String,
    /// Retained topic the bundle is published on.
    pub topic: String,
}

fn default_enabled() -> bool {
    true
}
fn default_security() -> String {
    SECURITY_NONE.to_string()
}
fn default_session_timeout_ms() -> u32 {
    60_000
}
fn default_keepalive_ms() -> u32 {
    10_000
}
fn default_publish_ms() -> u32 {
    1_000
}
fn default_qos() -> u8 {
    1
}
fn default_batch_max_items() -> usize {
    1_000
}
fn default_batch_max_bytes() -> usize {
    DEFAULT_BATCH_MAX_BYTES
}
fn default_batch_max_age_ms() -> u64 {
    60_000
}
fn default_max_silence_s() -> u32 {
    DEFAULT_MAX_SILENCE_S
}

impl Default for InstanceSettings {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            ns: 0,
            ns_uri: None,
            id_type: IdType::default(),
            sec_mode: default_security(),
            sec_policy: default_security(),
            session_timeout_ms: default_session_timeout_ms(),
            keepalive_ms: default_keepalive_ms(),
            publish_ms: default_publish_ms(),
        }
    }
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        Self {
            topic: String::new(),
            qos: default_qos(),
            batch_max_items: default_batch_max_items(),
            batch_max_bytes: default_batch_max_bytes(),
            batch_max_age_ms: default_batch_max_age_ms(),
            max_silence_s: default_max_silence_s(),
        }
    }
}

/// Why a shadow document was refused.
///
/// Every variant is a *hard* rejection: the firmware keeps running the last
/// known-good configuration and reports the error. Silently coercing a bad
/// value (especially a security setting) is how gateways end up unencrypted
/// without anyone noticing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    /// Endpoint URL was empty or not `opc.tcp://`.
    BadEndpoint(String),
    /// A security policy or mode other than `None` was requested. Phase 1 has
    /// no key storage, so we refuse rather than downgrade.
    SecurityUnsupported {
        /// The offending field name.
        field: &'static str,
        /// The requested value.
        value: String,
    },
    /// A numeric field was outside its permitted range.
    OutOfRange {
        /// The offending field name.
        field: &'static str,
        /// The requested value, rendered.
        value: String,
        /// Inclusive lower bound.
        min: u64,
        /// Inclusive upper bound.
        max: u64,
    },
    /// The telemetry topic was empty or not publishable.
    BadTopic(String),
    /// More tags than the firmware can hold.
    TooManyTags {
        /// Requested count.
        requested: usize,
        /// Hard cap.
        max: usize,
    },
    /// The `cfg.sha256` field was not a 64-character hex digest.
    BadDigest(String),
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingsError::BadEndpoint(e) => {
                write!(f, "endpoint must be an opc.tcp:// URL, got {e:?}")
            }
            SettingsError::SecurityUnsupported { field, value } => write!(
                f,
                "{field}={value:?} is not supported; this firmware only implements {SECURITY_NONE:?}"
            ),
            SettingsError::OutOfRange {
                field,
                value,
                min,
                max,
            } => write!(f, "{field}={value} outside {min}..={max}"),
            SettingsError::BadTopic(t) => write!(f, "invalid MQTT topic {t:?}"),
            SettingsError::TooManyTags { requested, max } => {
                write!(f, "{requested} tags requested, firmware cap is {max}")
            }
            SettingsError::BadDigest(d) => write!(f, "cfg.sha256 is not a hex digest: {d:?}"),
        }
    }
}

impl std::error::Error for SettingsError {}

fn range(field: &'static str, value: u64, min: u64, max: u64) -> Result<(), SettingsError> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(SettingsError::OutOfRange {
            field,
            value: value.to_string(),
            min,
            max,
        })
    }
}

/// The Basic Ingest prefix this product may publish to: straight into one of
/// its own rules (`gateway_*`), with no messaging charge. The device policy
/// grants exactly `$aws/rules/gateway_<rule>/<thing>`, ending in the
/// gateway's own thing name.
pub const BASIC_INGEST_PREFIX: &str = "$aws/rules/gateway_";

/// MQTT topics must be non-empty, free of wildcards and of the null character.
/// The only `$` topics allowed are Basic Ingest to this product's rules.
fn validate_topic(topic: &str) -> Result<(), SettingsError> {
    let reserved_ok = topic
        .strip_prefix(BASIC_INGEST_PREFIX)
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(rule, thing)| {
            // `<rest of rule name>/<thing>`: rule names are [A-Za-z0-9_], and
            // the thing is one level (the policy checks it is this device's).
            !rule.is_empty()
                && rule.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !thing.is_empty()
                && !thing.contains('/')
        });
    if topic.is_empty()
        || topic.len() > 256
        || topic.contains(['+', '#', '\0'])
        || (topic.starts_with('$') && !reserved_ok)
    {
        return Err(SettingsError::BadTopic(topic.to_string()));
    }
    Ok(())
}

impl DesiredSettings {
    /// Validates the document against the default ESP32-S3 hard limits.
    pub fn validate(&self) -> Result<(), SettingsError> {
        self.validate_with_limits(ESP32S3_LIMITS)
    }

    /// Validates the document against `limits`.
    ///
    /// A disabled document (`enabled: false`) short-circuits so a minimal
    /// `{"enabled": false}` shadow payload can disable even an unconfigured
    /// device cleanly, while full disabled documents remain valid.
    pub fn validate_with_limits(&self, limits: DeviceLimits) -> Result<(), SettingsError> {
        if !self.enabled {
            return Ok(());
        }
        self.instance.validate()?;
        self.telemetry.validate()?;
        self.cfg.validate_with_limits(limits)?;
        Ok(())
    }
}

impl InstanceSettings {
    /// Validates connection parameters.
    pub fn validate(&self) -> Result<(), SettingsError> {
        if !self.endpoint.starts_with("opc.tcp://") || self.endpoint.len() < "opc.tcp://x".len() {
            return Err(SettingsError::BadEndpoint(self.endpoint.clone()));
        }
        // Default-deny: anything but `None` needs a key store we do not have.
        if !self.sec_policy.eq_ignore_ascii_case(SECURITY_NONE) {
            return Err(SettingsError::SecurityUnsupported {
                field: "sec_policy",
                value: self.sec_policy.clone(),
            });
        }
        if !self.sec_mode.eq_ignore_ascii_case(SECURITY_NONE) {
            return Err(SettingsError::SecurityUnsupported {
                field: "sec_mode",
                value: self.sec_mode.clone(),
            });
        }
        range(
            "session_timeout_ms",
            self.session_timeout_ms as u64,
            10_000,
            600_000,
        )?;
        range("keepalive_ms", self.keepalive_ms as u64, 1_000, 60_000)?;
        range("publish_ms", self.publish_ms as u64, 50, 3_600_000)?;
        Ok(())
    }
}

impl TelemetrySettings {
    /// The settings the publisher runs with: batches clamped to
    /// [`PUBLISH_BATCH_BYTES`] and spaced at least
    /// [`MIN_PUBLISH_BATCH_AGE_MS`].
    pub fn effective(&self) -> Self {
        let mut s = self.clone();
        s.batch_max_bytes = s.batch_max_bytes.min(PUBLISH_BATCH_BYTES);
        s.batch_max_age_ms = s.batch_max_age_ms.max(MIN_PUBLISH_BATCH_AGE_MS);
        s
    }

    /// Validates batching parameters.
    pub fn validate(&self) -> Result<(), SettingsError> {
        validate_topic(&self.topic)?;
        range("qos", self.qos as u64, 0, 1)?;
        range("batch_max_items", self.batch_max_items as u64, 1, 2_000)?;
        range(
            "batch_max_bytes",
            self.batch_max_bytes as u64,
            512,
            MAX_BATCH_BYTES as u64,
        )?;
        range("batch_max_age_ms", self.batch_max_age_ms, 100, 60_000)?;
        range(
            "max_silence_s",
            self.max_silence_s as u64,
            0,
            MAX_MAX_SILENCE_S as u64,
        )?;
        Ok(())
    }
}

impl CfgRef {
    /// Validates the bundle pointer against the default ESP32-S3 limits.
    pub fn validate(&self) -> Result<(), SettingsError> {
        self.validate_with_limits(ESP32S3_LIMITS)
    }

    /// Validates the bundle pointer against `limits`.
    pub fn validate_with_limits(&self, limits: DeviceLimits) -> Result<(), SettingsError> {
        let max = limits.max_tags as usize;
        if self.n > max {
            return Err(SettingsError::TooManyTags {
                requested: self.n,
                max,
            });
        }
        if self.sha256.len() != 64 || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(SettingsError::BadDigest(self.sha256.clone()));
        }
        validate_topic(&self.topic)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = r#"{
      "enabled": true,
      "instance": {
        "endpoint": "opc.tcp://172.17.0.1:4855",
        "ns": 2,
        "ns_uri": "urn:example:server",
        "id_type": "s",
        "sec_mode": "None",
        "sec_policy": "None",
        "session_timeout_ms": 60000,
        "keepalive_ms": 10000,
        "publish_ms": 1000
      },
      "telemetry": {
        "topic": "dt/gw-1/opcua",
        "qos": 1,
        "batch_max_items": 200,
        "batch_max_bytes": 16384,
        "batch_max_age_ms": 1000
      },
      "cfg": {
        "v": 7,
        "n": 250,
        "sha256": "9f2ce1a09f2ce1a09f2ce1a09f2ce1a09f2ce1a09f2ce1a09f2ce1a09f2ce1a0",
        "topic": "cmd/gw-1/opcua/tags/v7"
      }
    }"#;

    fn golden() -> DesiredSettings {
        serde_json::from_str(GOLDEN).unwrap()
    }

    #[test]
    fn golden_document_parses_and_validates() {
        let s = golden();
        s.validate().unwrap();
        assert_eq!(s.instance.ns, 2);
        assert_eq!(s.instance.id_type, IdType::S);
        assert_eq!(s.cfg.v, 7);
        assert_eq!(s.telemetry.batch_max_bytes, 16384);
    }

    #[test]
    fn golden_document_round_trips() {
        let s = golden();
        let back: DesiredSettings =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn omitted_fields_fall_back_to_defaults() {
        let s: DesiredSettings = serde_json::from_str(
            r#"{"instance":{"endpoint":"opc.tcp://h:4840"},
                "telemetry":{"topic":"dt/gw/opcua"},
                "cfg":{"v":1,"n":1,
                       "sha256":"0011223300112233001122330011223300112233001122330011223300112233",
                       "topic":"cmd/gw/opcua/tags/v1"}}"#,
        )
        .unwrap();
        s.validate().unwrap();
        assert!(s.enabled);
        assert_eq!(s.instance.sec_policy, SECURITY_NONE);
        assert_eq!(s.instance.publish_ms, 1_000);
        assert_eq!(s.telemetry.qos, 1);
        assert_eq!(s.telemetry.batch_max_items, 1_000);
        assert_eq!(s.telemetry.batch_max_bytes, DEFAULT_BATCH_MAX_BYTES);
        assert_eq!(s.telemetry.max_silence_s, DEFAULT_MAX_SILENCE_S);
    }

    #[test]
    fn max_silence_s_bounds() {
        let mut s = golden();
        s.telemetry.max_silence_s = 0;
        s.validate().unwrap();
        s.telemetry.max_silence_s = MAX_MAX_SILENCE_S;
        s.validate().unwrap();
        s.telemetry.max_silence_s = MAX_MAX_SILENCE_S + 1;
        assert!(matches!(
            s.validate(),
            Err(SettingsError::OutOfRange {
                field: "max_silence_s",
                ..
            })
        ));
    }

    #[test]
    fn non_none_security_is_a_hard_failure() {
        let mut s = golden();
        s.instance.sec_policy = "Basic256Sha256".into();
        assert_eq!(
            s.validate(),
            Err(SettingsError::SecurityUnsupported {
                field: "sec_policy",
                value: "Basic256Sha256".into()
            })
        );

        let mut s = golden();
        s.instance.sec_mode = "SignAndEncrypt".into();
        assert!(matches!(
            s.validate(),
            Err(SettingsError::SecurityUnsupported {
                field: "sec_mode",
                ..
            })
        ));
    }

    #[test]
    fn endpoint_scheme_is_enforced() {
        let mut s = golden();
        s.instance.endpoint = "http://172.17.0.1:4855".into();
        assert!(matches!(s.validate(), Err(SettingsError::BadEndpoint(_))));
    }

    #[test]
    fn publish_interval_bounds() {
        let mut s = golden();
        s.instance.publish_ms = 10;
        assert!(matches!(
            s.validate(),
            Err(SettingsError::OutOfRange {
                field: "publish_ms",
                ..
            })
        ));
        s.instance.publish_ms = 50;
        s.validate().unwrap();
    }

    #[test]
    fn tag_count_cap_is_enforced() {
        let mut s = golden();
        s.cfg.n = crate::MAX_TAGS + 1;
        assert_eq!(
            s.validate(),
            Err(SettingsError::TooManyTags {
                requested: crate::MAX_TAGS + 1,
                max: crate::MAX_TAGS
            })
        );
    }

    #[test]
    fn minimal_disable_document_parses_and_validates() {
        let s: DesiredSettings = serde_json::from_str(r#"{"enabled":false}"#).unwrap();
        assert!(!s.enabled);
        s.validate().unwrap();
    }

    #[test]
    fn validate_with_limits_supports_larger_hardware_profiles() {
        let mut s = golden();
        s.cfg.n = 600;
        assert!(s.validate().is_err());
        s.validate_with_limits(DeviceLimits {
            max_tags: 1_000,
            max_bundle_bytes: 65_536,
        })
        .unwrap();
    }

    #[test]
    fn batch_byte_budget_cannot_exceed_the_broker_limit() {
        let mut s = golden();
        s.telemetry.batch_max_bytes = MAX_BATCH_BYTES + 1;
        assert!(matches!(
            s.validate(),
            Err(SettingsError::OutOfRange {
                field: "batch_max_bytes",
                ..
            })
        ));
    }

    #[test]
    fn wildcard_and_reserved_topics_are_rejected() {
        for bad in [
            "",
            "dt/+/opcua",
            "dt/gw/#",
            "$aws/rules/x",
            "$aws/rules/vaktus_logs",
            "$aws/rules/gateway_",
            "$aws/rules/gateway_a-b",
            // Basic Ingest ends in exactly one level, the thing name.
            "$aws/rules/gateway_opcua",
            "$aws/rules/gateway_opcua/",
            "$aws/rules/gateway_a-b/28848553144F",
            "$aws/rules/gateway_opcua_telemetry_to_logs/dt/28848553144F/opcua",
            "$aws/things/x/shadow/update",
        ] {
            let mut s = golden();
            s.telemetry.topic = bad.into();
            assert!(
                matches!(s.validate(), Err(SettingsError::BadTopic(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn basic_ingest_to_own_rules_is_allowed() {
        for ok in [
            "$aws/rules/gateway_opcua_logs/28848553144F",
            "$aws/rules/gateway_opcua_telemetry_to_logs/28848553144F",
        ] {
            let mut s = golden();
            s.telemetry.topic = ok.into();
            assert!(s.validate().is_ok(), "{ok}");
        }
    }

    #[test]
    fn published_batches_are_clamped_to_the_platform_limits() {
        let mut s = golden();
        s.telemetry.batch_max_bytes = 16_384;
        s.telemetry.batch_max_age_ms = 1_000;
        assert!(s.validate().is_ok(), "old documents stay valid");
        let e = s.telemetry.effective();
        assert_eq!(e.batch_max_bytes, PUBLISH_BATCH_BYTES);
        assert_eq!(e.batch_max_age_ms, MIN_PUBLISH_BATCH_AGE_MS);
        s.telemetry.batch_max_bytes = 2_048;
        s.telemetry.batch_max_age_ms = 60_000;
        assert_eq!(s.telemetry.effective(), s.telemetry);
    }

    #[test]
    fn digest_must_be_64_hex_chars() {
        let mut s = golden();
        s.cfg.sha256 = "9f2c".into();
        assert!(matches!(s.validate(), Err(SettingsError::BadDigest(_))));
    }

    #[test]
    fn qos_two_is_rejected_because_aws_iot_does_not_support_it() {
        let mut s = golden();
        s.telemetry.qos = 2;
        assert!(matches!(
            s.validate(),
            Err(SettingsError::OutOfRange { field: "qos", .. })
        ));
    }
}
