//! The out-of-band tag bundle: a retained MQTT message carrying the full tag
//! list, grouped by scan rate so 250 tags fit in a few kilobytes.
//!
//! The bundle is deliberately *not* in the shadow: AWS IoT caps a shadow
//! document at 8 KB, and echoing 250 addresses back in `reported` would blow
//! that budget twice over. The shadow carries only `cfg {v, n, sha256, topic}`
//! and the device applies a bundle only when both the version and the digest
//! match, which makes the two planes impossible to desynchronise silently.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::codec::{hex_eq_ignore_case, sha256_hex};
use crate::node::{node_id_string, IdType, NodeError};
use crate::settings::CfgRef;
use crate::{DeviceLimits, ESP32S3_LIMITS};

/// Permitted scan-rate range, in milliseconds.
pub const MIN_SCAN_RATE_MS: u32 = 50;
/// Permitted scan-rate range, in milliseconds.
pub const MAX_SCAN_RATE_MS: u32 = 3_600_000;

/// Wire form of the bundle. Field names are single letters on purpose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TagBundle {
    /// Bundle version; must equal `cfg.v` from the shadow.
    pub v: u32,
    /// Groups of tags that share a scan rate (and therefore a subscription).
    pub g: Vec<TagGroup>,
}

/// A set of addresses sharing scan rate, deadband and identifier type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TagGroup {
    /// Scan rate / sampling interval in milliseconds.
    pub r: u32,
    /// Optional absolute deadband. Parsed and carried; not applied until the
    /// report-by-exception phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub d: Option<f64>,
    /// Optional per-group override of the instance-level `id_type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub i: Option<IdType>,
    /// Monotonic per-device wire tag aliases (`>= 1`), parallel to `a`.
    /// Omitted in legacy pre-alias bundles, in which case deterministic
    /// 1-based aliases are assigned in bundle order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub id: Vec<u32>,
    /// Bare tag addresses.
    pub a: Vec<String>,
}

/// One tag, after the groups have been flattened.
#[derive(Debug, Clone, PartialEq)]
pub struct TagSpec {
    /// Monotonic per-device wire tag alias (`>= 1`), used as the telemetry key.
    pub id: u32,
    /// Bare address as it appeared in the bundle.
    pub address: String,
    /// Fully rendered NodeId string, e.g. `ns=2;s=Chan1.Dev1.Tag0001`.
    pub node_id: String,
    /// Sampling interval in milliseconds.
    pub scan_rate_ms: u32,
    /// Absolute deadband, if the group specified one.
    pub deadband: Option<f64>,
}

/// Why a bundle was refused.
#[derive(Debug, Clone, PartialEq)]
pub enum BundleError {
    /// Payload larger than the NVS budget; refused before parsing.
    TooLarge {
        /// Received size.
        len: usize,
        /// Hard cap.
        max: usize,
    },
    /// Payload was not valid JSON or did not match the schema.
    Malformed(String),
    /// `bundle.v` did not match `cfg.v`.
    VersionMismatch {
        /// Version the shadow asked for.
        expected: u32,
        /// Version the bundle claims.
        actual: u32,
    },
    /// SHA-256 of the payload did not match `cfg.sha256`.
    DigestMismatch {
        /// Digest the shadow asked for.
        expected: String,
        /// Digest actually computed.
        actual: String,
    },
    /// Tag count did not match `cfg.n`.
    CountMismatch {
        /// Count the shadow asked for.
        expected: usize,
        /// Count actually present.
        actual: usize,
    },
    /// More tags than the firmware can hold.
    TooManyTags {
        /// Requested count.
        requested: usize,
        /// Hard cap.
        max: usize,
    },
    /// A scan rate was outside the permitted range.
    BadScanRate(u32),
    /// A deadband value was negative, NaN, or infinite.
    BadDeadband(String),
    /// A group's `id` and `a` arrays had different lengths.
    IdCountMismatch {
        /// Number of entries in `id`.
        ids: usize,
        /// Number of entries in `a`.
        addresses: usize,
    },
    /// A tag alias was 0; wire aliases start at 1.
    ZeroTagId,
    /// The same wire tag alias appeared twice.
    DuplicateId(u32),
    /// The same address appeared twice; the address would be ambiguous.
    DuplicateAddress(String),
    /// An address could not be turned into a NodeId.
    BadAddress(String, NodeError),
    /// The bundle contained no tags at all.
    Empty,
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BundleError::TooLarge { len, max } => write!(f, "bundle is {len} B, cap is {max} B"),
            BundleError::Malformed(e) => write!(f, "malformed bundle: {e}"),
            BundleError::VersionMismatch { expected, actual } => {
                write!(f, "bundle version {actual}, shadow asked for {expected}")
            }
            BundleError::DigestMismatch { expected, actual } => {
                write!(f, "bundle sha256 {actual}, shadow asked for {expected}")
            }
            BundleError::CountMismatch { expected, actual } => {
                write!(f, "bundle has {actual} tags, shadow declared {expected}")
            }
            BundleError::TooManyTags { requested, max } => {
                write!(f, "{requested} tags requested, firmware cap is {max}")
            }
            BundleError::BadScanRate(r) => write!(
                f,
                "scan rate {r} ms outside {MIN_SCAN_RATE_MS}..={MAX_SCAN_RATE_MS}"
            ),
            BundleError::BadDeadband(v) => {
                write!(f, "invalid deadband {v}: must be finite and >= 0")
            }
            BundleError::IdCountMismatch { ids, addresses } => {
                write!(f, "group has {ids} tag ids for {addresses} addresses")
            }
            BundleError::ZeroTagId => write!(f, "tag id 0 is reserved; ids must be >= 1"),
            BundleError::DuplicateId(id) => write!(f, "duplicate tag id {id}"),
            BundleError::DuplicateAddress(a) => write!(f, "duplicate address {a:?}"),
            BundleError::BadAddress(a, e) => write!(f, "address {a:?}: {e}"),
            BundleError::Empty => write!(f, "bundle contains no tags"),
        }
    }
}

impl std::error::Error for BundleError {}

/// Verifies `payload` against the shadow's `cfg` pointer using the default
/// ESP32-S3 limits and expands it into a flat, ordered tag list.
pub fn parse_and_verify(
    payload: &[u8],
    cfg: &CfgRef,
    default_ns: u16,
    default_id_type: IdType,
) -> Result<Vec<TagSpec>, BundleError> {
    parse_and_verify_with_limits(payload, cfg, default_ns, default_id_type, ESP32S3_LIMITS)
}

/// Verifies `payload` against the shadow's `cfg` pointer and `limits`, and
/// expands it into a flat, ordered tag list.
///
/// Verification order matters: cheap structural checks run before the SHA-256
/// so a hostile or corrupt retained message cannot make the device hash
/// megabytes.
pub fn parse_and_verify_with_limits(
    payload: &[u8],
    cfg: &CfgRef,
    default_ns: u16,
    default_id_type: IdType,
    limits: DeviceLimits,
) -> Result<Vec<TagSpec>, BundleError> {
    let max_bytes = limits.max_bundle_bytes as usize;
    if payload.len() > max_bytes {
        return Err(BundleError::TooLarge {
            len: payload.len(),
            max: max_bytes,
        });
    }

    let digest = sha256_hex(payload);
    if !hex_eq_ignore_case(&digest, &cfg.sha256) {
        return Err(BundleError::DigestMismatch {
            expected: cfg.sha256.clone(),
            actual: digest,
        });
    }

    let bundle: TagBundle =
        serde_json::from_slice(payload).map_err(|e| BundleError::Malformed(e.to_string()))?;

    if bundle.v != cfg.v {
        return Err(BundleError::VersionMismatch {
            expected: cfg.v,
            actual: bundle.v,
        });
    }

    let tags = expand_with_limits(&bundle, default_ns, default_id_type, limits)?;

    if tags.len() != cfg.n {
        return Err(BundleError::CountMismatch {
            expected: cfg.n,
            actual: tags.len(),
        });
    }

    Ok(tags)
}

/// Flattens the grouped wire form using the default ESP32-S3 limits.
pub fn expand(
    bundle: &TagBundle,
    default_ns: u16,
    default_id_type: IdType,
) -> Result<Vec<TagSpec>, BundleError> {
    expand_with_limits(bundle, default_ns, default_id_type, ESP32S3_LIMITS)
}

/// Flattens the grouped wire form into per-tag specs, validating against
/// `limits` as it goes.
///
/// Order is preserved so that a re-delivered identical bundle produces an
/// identical plan and the diff comes out empty.
pub fn expand_with_limits(
    bundle: &TagBundle,
    default_ns: u16,
    default_id_type: IdType,
    limits: DeviceLimits,
) -> Result<Vec<TagSpec>, BundleError> {
    let all_omitted = bundle.g.iter().all(|g| g.id.is_empty());
    if !all_omitted {
        for group in &bundle.g {
            if group.id.len() != group.a.len() {
                return Err(BundleError::IdCountMismatch {
                    ids: group.id.len(),
                    addresses: group.a.len(),
                });
            }
        }
    }

    let total: usize = bundle.g.iter().map(|g| g.a.len()).sum();
    if total == 0 {
        return Err(BundleError::Empty);
    }
    let max_tags = limits.max_tags as usize;
    if total > max_tags {
        return Err(BundleError::TooManyTags {
            requested: total,
            max: max_tags,
        });
    }

    let mut seen_ids: HashSet<u32> = HashSet::with_capacity(total);
    let mut seen_addrs: HashSet<&str> = HashSet::with_capacity(total);
    let mut out = Vec::with_capacity(total);
    let mut next_legacy_id: u32 = 1;

    for group in &bundle.g {
        if !(MIN_SCAN_RATE_MS..=MAX_SCAN_RATE_MS).contains(&group.r) {
            return Err(BundleError::BadScanRate(group.r));
        }
        let deadband = match group.d {
            None => None,
            Some(d) if !d.is_finite() || d < 0.0 => {
                return Err(BundleError::BadDeadband(d.to_string()));
            }
            Some(0.0) => None,
            Some(d) => Some(d),
        };
        let id_type = group.i.unwrap_or(default_id_type);

        for (idx, address) in group.a.iter().enumerate() {
            let id = if all_omitted {
                let id = next_legacy_id;
                next_legacy_id = next_legacy_id.saturating_add(1);
                id
            } else {
                group.id[idx]
            };
            if id == 0 {
                return Err(BundleError::ZeroTagId);
            }
            if !seen_ids.insert(id) {
                return Err(BundleError::DuplicateId(id));
            }
            if !seen_addrs.insert(address.as_str()) {
                return Err(BundleError::DuplicateAddress(address.clone()));
            }
            let node_id = node_id_string(default_ns, id_type, address)
                .map_err(|e| BundleError::BadAddress(address.clone(), e))?;
            out.push(TagSpec {
                id,
                address: address.clone(),
                node_id,
                scan_rate_ms: group.r,
                deadband,
            });
        }
    }

    Ok(out)
}

/// Distinct scan rates present in `tags`, ascending. One subscription each.
pub fn scan_rates(tags: &[TagSpec]) -> Vec<u32> {
    let mut rates: Vec<u32> = tags.iter().map(|t| t.scan_rate_ms).collect();
    rates.sort_unstable();
    rates.dedup();
    rates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_BUNDLE_BYTES, MAX_TAGS};

    fn cfg_for(payload: &[u8], v: u32, n: usize) -> CfgRef {
        CfgRef {
            v,
            n,
            sha256: sha256_hex(payload),
            topic: "cmd/gw/opcua/tags/v7".into(),
        }
    }

    const RAW: &str = r#"{"v":7,"g":[
        {"r":1000,"d":0.0,"id":[1,2],"a":["slow","Chan1.Dev1.Tag0001"]},
        {"r":250,"id":[3],"a":["fast"]},
        {"r":250,"i":"i","id":[4],"a":["4711"]}
    ]}"#;

    #[test]
    fn groups_expand_in_order_with_rendered_node_ids() {
        let cfg = cfg_for(RAW.as_bytes(), 7, 4);
        let tags = parse_and_verify(RAW.as_bytes(), &cfg, 2, IdType::S).unwrap();

        assert_eq!(tags.len(), 4);
        assert_eq!(tags[0].id, 1);
        assert_eq!(tags[0].address, "slow");
        assert_eq!(tags[0].node_id, "ns=2;s=slow");
        assert_eq!(tags[0].scan_rate_ms, 1000);
        // Zero deadband canonicalizes to None.
        assert_eq!(tags[0].deadband, None);
        assert_eq!(tags[1].id, 2);
        assert_eq!(tags[1].node_id, "ns=2;s=Chan1.Dev1.Tag0001");
        assert_eq!(tags[2].id, 3);
        assert_eq!(tags[2].scan_rate_ms, 250);
        assert_eq!(tags[2].deadband, None);
        // Per-group id_type override.
        assert_eq!(tags[3].id, 4);
        assert_eq!(tags[3].node_id, "ns=2;i=4711");
    }

    #[test]
    fn deadband_validation_and_canonicalization() {
        let b_zero = TagBundle {
            v: 1,
            g: vec![TagGroup {
                r: 1000,
                d: Some(0.0),
                i: None,
                id: vec![1],
                a: vec!["a".into()],
            }],
        };
        let b_none = TagBundle {
            v: 1,
            g: vec![TagGroup {
                r: 1000,
                d: None,
                i: None,
                id: vec![1],
                a: vec!["a".into()],
            }],
        };
        let t_zero = expand(&b_zero, 2, IdType::S).unwrap();
        let t_none = expand(&b_none, 2, IdType::S).unwrap();
        assert_eq!(t_zero[0].deadband, None);
        assert!(crate::diff::diff(&t_zero, &t_none).is_empty());

        let b_pos = TagBundle {
            v: 1,
            g: vec![TagGroup {
                r: 1000,
                d: Some(0.5),
                i: None,
                id: vec![1],
                a: vec!["a".into()],
            }],
        };
        assert_eq!(expand(&b_pos, 2, IdType::S).unwrap()[0].deadband, Some(0.5));

        for bad in [-0.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let b = TagBundle {
                v: 1,
                g: vec![TagGroup {
                    r: 1000,
                    d: Some(bad),
                    i: None,
                    id: vec![1],
                    a: vec!["a".into()],
                }],
            };
            assert!(
                matches!(expand(&b, 2, IdType::S), Err(BundleError::BadDeadband(_))),
                "deadband {bad} should be rejected"
            );
        }
    }

    #[test]
    fn distinct_scan_rates_drive_subscription_count() {
        let cfg = cfg_for(RAW.as_bytes(), 7, 4);
        let tags = parse_and_verify(RAW.as_bytes(), &cfg, 2, IdType::S).unwrap();
        assert_eq!(scan_rates(&tags), vec![250, 1000]);
    }

    #[test]
    fn digest_mismatch_is_refused() {
        let mut cfg = cfg_for(RAW.as_bytes(), 7, 4);
        cfg.sha256 = "0".repeat(64);
        assert!(matches!(
            parse_and_verify(RAW.as_bytes(), &cfg, 2, IdType::S),
            Err(BundleError::DigestMismatch { .. })
        ));
    }

    #[test]
    fn digest_comparison_ignores_hex_case() {
        let mut cfg = cfg_for(RAW.as_bytes(), 7, 4);
        cfg.sha256 = cfg.sha256.to_uppercase();
        assert!(parse_and_verify(RAW.as_bytes(), &cfg, 2, IdType::S).is_ok());
    }

    #[test]
    fn version_mismatch_is_refused() {
        let cfg = cfg_for(RAW.as_bytes(), 8, 4);
        assert_eq!(
            parse_and_verify(RAW.as_bytes(), &cfg, 2, IdType::S),
            Err(BundleError::VersionMismatch {
                expected: 8,
                actual: 7
            })
        );
    }

    #[test]
    fn count_mismatch_catches_a_truncated_publish() {
        let cfg = cfg_for(RAW.as_bytes(), 7, 250);
        assert_eq!(
            parse_and_verify(RAW.as_bytes(), &cfg, 2, IdType::S),
            Err(BundleError::CountMismatch {
                expected: 250,
                actual: 4
            })
        );
    }

    #[test]
    fn malformed_json_is_refused() {
        let raw = b"{\"v\":7,\"g\":";
        let cfg = cfg_for(raw, 7, 1);
        assert!(matches!(
            parse_and_verify(raw, &cfg, 2, IdType::S),
            Err(BundleError::Malformed(_))
        ));
    }

    #[test]
    fn oversized_payload_is_refused_before_hashing() {
        let raw = vec![b'x'; MAX_BUNDLE_BYTES + 1];
        let cfg = CfgRef {
            v: 7,
            n: 1,
            sha256: "0".repeat(64),
            topic: "cmd/gw/opcua/tags/v7".into(),
        };
        assert_eq!(
            parse_and_verify(&raw, &cfg, 2, IdType::S),
            Err(BundleError::TooLarge {
                len: MAX_BUNDLE_BYTES + 1,
                max: MAX_BUNDLE_BYTES
            })
        );
    }

    #[test]
    fn legacy_bundle_without_ids_assigns_deterministic_aliases() {
        let raw = br#"{"v":7,"g":[{"r":1000,"a":["slow","mid"]},{"r":250,"a":["fast"]}]}"#;
        let cfg = cfg_for(raw, 7, 3);
        let tags = parse_and_verify(raw, &cfg, 2, IdType::S).unwrap();
        assert_eq!(tags.iter().map(|t| t.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(tags[0].address, "slow");
        assert_eq!(tags[2].address, "fast");
    }

    #[test]
    fn mixed_bundle_with_partial_ids_is_refused() {
        let b = TagBundle {
            v: 1,
            g: vec![
                TagGroup {
                    r: 1000,
                    d: None,
                    i: None,
                    id: vec![1],
                    a: vec!["a".into()],
                },
                TagGroup {
                    r: 250,
                    d: None,
                    i: None,
                    id: vec![],
                    a: vec!["b".into()],
                },
            ],
        };
        assert_eq!(
            expand(&b, 2, IdType::S),
            Err(BundleError::IdCountMismatch {
                ids: 0,
                addresses: 1
            })
        );
    }

    #[test]
    fn id_count_mismatch_is_refused() {
        let b = TagBundle {
            v: 1,
            g: vec![TagGroup {
                r: 1000,
                d: None,
                i: None,
                id: vec![1],
                a: vec!["a".into(), "b".into()],
            }],
        };
        assert_eq!(
            expand(&b, 2, IdType::S),
            Err(BundleError::IdCountMismatch {
                ids: 1,
                addresses: 2
            })
        );
    }

    #[test]
    fn zero_tag_id_is_refused() {
        let b = TagBundle {
            v: 1,
            g: vec![TagGroup {
                r: 1000,
                d: None,
                i: None,
                id: vec![0],
                a: vec!["a".into()],
            }],
        };
        assert_eq!(expand(&b, 2, IdType::S), Err(BundleError::ZeroTagId));
    }

    #[test]
    fn duplicate_ids_are_refused() {
        let b = TagBundle {
            v: 1,
            g: vec![
                TagGroup {
                    r: 1000,
                    d: None,
                    i: None,
                    id: vec![7],
                    a: vec!["a".into()],
                },
                TagGroup {
                    r: 250,
                    d: None,
                    i: None,
                    id: vec![7],
                    a: vec!["b".into()],
                },
            ],
        };
        assert_eq!(expand(&b, 2, IdType::S), Err(BundleError::DuplicateId(7)));
    }

    #[test]
    fn duplicate_addresses_are_refused() {
        let b = TagBundle {
            v: 1,
            g: vec![
                TagGroup {
                    r: 1000,
                    d: None,
                    i: None,
                    id: vec![1],
                    a: vec!["a".into()],
                },
                TagGroup {
                    r: 250,
                    d: None,
                    i: None,
                    id: vec![2],
                    a: vec!["a".into()],
                },
            ],
        };
        assert_eq!(
            expand(&b, 2, IdType::S),
            Err(BundleError::DuplicateAddress("a".into()))
        );
    }

    #[test]
    fn scan_rate_bounds_are_enforced() {
        for r in [0, MIN_SCAN_RATE_MS - 1, MAX_SCAN_RATE_MS + 1] {
            let b = TagBundle {
                v: 1,
                g: vec![TagGroup {
                    r,
                    d: None,
                    i: None,
                    id: vec![1],
                    a: vec!["a".into()],
                }],
            };
            assert_eq!(expand(&b, 2, IdType::S), Err(BundleError::BadScanRate(r)));
        }
    }

    #[test]
    fn tag_cap_is_enforced_during_expansion() {
        let b = TagBundle {
            v: 1,
            g: vec![TagGroup {
                r: 1000,
                d: None,
                i: None,
                id: (1..=(MAX_TAGS + 1) as u32).collect(),
                a: (0..MAX_TAGS + 1).map(|i| format!("t{i}")).collect(),
            }],
        };
        assert_eq!(
            expand(&b, 2, IdType::S),
            Err(BundleError::TooManyTags {
                requested: MAX_TAGS + 1,
                max: MAX_TAGS
            })
        );
    }

    #[test]
    fn parse_and_verify_with_limits_supports_larger_bundles() {
        let limits = DeviceLimits {
            max_tags: 1_000,
            max_bundle_bytes: 65_536,
        };
        let bundle = TagBundle {
            v: 1,
            g: vec![TagGroup {
                r: 1000,
                d: None,
                i: None,
                id: (1..=1_000).collect(),
                a: (1..=1_000)
                    .map(|i| format!("Chan1.Dev1.Tag{i:04}"))
                    .collect(),
            }],
        };
        let raw = serde_json::to_vec(&bundle).unwrap();
        let cfg = cfg_for(&raw, 1, 1_000);
        assert!(parse_and_verify(&raw, &cfg, 2, IdType::S).is_err());
        assert_eq!(
            parse_and_verify_with_limits(&raw, &cfg, 2, IdType::S, limits)
                .unwrap()
                .len(),
            1_000
        );
    }

    #[test]
    fn empty_bundle_is_refused() {
        let b = TagBundle { v: 1, g: vec![] };
        assert_eq!(expand(&b, 2, IdType::S), Err(BundleError::Empty));
    }

    #[test]
    fn bad_address_names_the_offender() {
        let b = TagBundle {
            v: 1,
            g: vec![TagGroup {
                r: 1000,
                d: None,
                i: Some(IdType::I),
                id: vec![1],
                a: vec!["nope".into()],
            }],
        };
        assert!(matches!(
            expand(&b, 2, IdType::S),
            Err(BundleError::BadAddress(a, _)) if a == "nope"
        ));
    }

    /// The whole two-plane design rests on 250 tags fitting comfortably inside
    /// both the retained MQTT message and the NVS partition.
    #[test]
    fn two_hundred_fifty_tags_stay_well_inside_the_budget() {
        let bundle = TagBundle {
            v: 7,
            g: vec![TagGroup {
                r: 1000,
                d: None,
                i: None,
                id: (1..=MAX_TAGS as u32).collect(),
                a: (1..=MAX_TAGS)
                    .map(|i| format!("Chan1.Dev1.Tag{i:04}"))
                    .collect(),
            }],
        };
        let raw = serde_json::to_vec(&bundle).unwrap();
        // Realistic 18-character addresses + u32 aliases land around 6.3 KB,
        // comfortably inside both the NVS budget and the MQTT input buffer.
        let ceiling = MAX_BUNDLE_BYTES * 7 / 10;
        assert!(
            raw.len() < ceiling,
            "250-tag bundle is {} B, expected under {} B",
            raw.len(),
            ceiling
        );

        let cfg = cfg_for(&raw, 7, MAX_TAGS);
        assert_eq!(
            parse_and_verify(&raw, &cfg, 2, IdType::S).unwrap().len(),
            MAX_TAGS
        );
    }
}
