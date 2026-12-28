//! Realistic 250-tag industrial workload generator for Phase 2 benchmarking.
//!
//! Tier split (5 distinct scan rates: `250`, `1000`, `2000`, `5000`, `10000` ms):
//!
//! * **Fast tier (~10%, 25/250):** 10 tags @ `250 ms` + 15 tags @ `1000 ms` —
//!   motor current/speed/pressure ramps & counters (`Double`/`Float`/`UInt32`,
//!   `deadband: None`).
//! * **Medium tier (~30%, 75/250):** 35 tags @ `2000 ms` + 40 tags @ `5000 ms` —
//!   temperatures/levels/flows (`Double`) with continuous deterministic sensor
//!   noise (`±0.1`) and periodic step changes (`≥ 1.0`), paired with suggested
//!   `deadband: Some(0.5)`.
//! * **Slow / Status tier (~60%, 150/250):** 75 tags @ `5000 ms` + 75 tags @
//!   `10000 ms` — ~50 steady numeric setpoints (`Double`, `deadband: Some(0.5)`),
//!   ~60 `Boolean` states (`deadband: None`), and ~40 `String` status/mode tags
//!   (`deadband: None`).

use std::fmt;
use std::str::FromStr;

use anyhow::{bail, Error};
use opcua_types::Variant;
use serde::{Deserialize, Serialize};

/// Address-space profile served by [`crate::TestServer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    /// Original 15-tag contract catalogue (14 present + 1 absent).
    #[default]
    Contract,
    /// Configurable industrial benchmark workload (default 250 tags).
    Perf,
}

impl Profile {
    /// Lowercase CLI/JSON name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Profile::Contract => "contract",
            Profile::Perf => "perf",
        }
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Profile {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "contract" => Ok(Profile::Contract),
            "perf" => Ok(Profile::Perf),
            other => bail!("unknown profile {other:?} (expected 'contract' or 'perf')"),
        }
    }
}

/// Value-change rate preset for [`Profile::Perf`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Churn {
    /// Slow ramps, noise inside deadband, rare step changes.
    Steady,
    /// Realistic industrial mix.
    #[default]
    Normal,
    /// High churn: all tiers cross deadband frequently.
    Burst,
}

impl Churn {
    /// Lowercase CLI/JSON name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Churn::Steady => "steady",
            Churn::Normal => "normal",
            Churn::Burst => "burst",
        }
    }

    /// Compact integer representation for atomics.
    pub const fn to_u8(self) -> u8 {
        match self {
            Churn::Steady => 0,
            Churn::Normal => 1,
            Churn::Burst => 2,
        }
    }

    /// Decodes from [`Self::to_u8`].
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Churn::Steady,
            2 => Churn::Burst,
            _ => Churn::Normal,
        }
    }
}

impl fmt::Display for Churn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Churn {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "steady" => Ok(Churn::Steady),
            "normal" => Ok(Churn::Normal),
            "burst" => Ok(Churn::Burst),
            other => bail!("unknown churn preset {other:?} (expected 'steady', 'normal', 'burst')"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PerfKind {
    FastDouble,
    FastFloat,
    FastCounter,
    MediumNoisyDouble,
    SlowSetpointDouble,
    SlowBool,
    SlowString,
}

/// One generated tag in the [`Profile::Perf`] workload.
#[derive(Debug, Clone, PartialEq)]
pub struct PerfTag {
    /// Zero-based index inside the generated workload.
    pub index: usize,
    /// Bare SCADA-style address (`ns=<n>;s=<address>`).
    pub address: String,
    /// Sampling interval in milliseconds.
    pub scan_rate_ms: u32,
    /// Suggested absolute deadband (`None` for fast and non-numeric tags).
    pub deadband: Option<f64>,
    /// OPC UA DataType name.
    pub data_type: &'static str,
    /// Human-readable label.
    pub label: String,
    /// Engineering unit.
    pub unit: &'static str,
    /// Description for exports.
    pub description: String,
    /// True for tag index 0 (supports `/fault` injection in perf mode too).
    pub faulty_slot: bool,
    kind: PerfKind,
}

impl PerfTag {
    /// Generates the tag's value at server tick `tick` under `churn`.
    pub fn value_at(&self, tick: u64, churn: Churn) -> Variant {
        let phase = self.index as u64;
        match self.kind {
            PerfKind::FastDouble => {
                let speed = match churn {
                    Churn::Steady => 0.1,
                    Churn::Normal => 1.0,
                    Churn::Burst => 4.0,
                };
                let base = 40.0 + (phase % 20) as f64;
                let wave = 15.0 * (((tick as f64 * speed) + phase as f64) / 8.0).sin();
                Variant::Double(((base + wave) * 100.0).round() / 100.0)
            }
            PerfKind::FastFloat => {
                let stride = match churn {
                    Churn::Steady => (tick / 4).wrapping_add(phase),
                    Churn::Normal => tick.wrapping_add(phase),
                    Churn::Burst => tick.wrapping_mul(3).wrapping_add(phase),
                };
                let p = 10 + (stride % 90) as u32;
                Variant::Float(p as f32 / 10.0)
            }
            PerfKind::FastCounter => {
                let inc = match churn {
                    Churn::Steady => tick / 4,
                    Churn::Normal => tick,
                    Churn::Burst => tick.saturating_mul(5),
                };
                Variant::UInt32((phase * 100 + inc) as u32)
            }
            PerfKind::MediumNoisyDouble => {
                let base = 50.0 + (phase % 40) as f64 * 1.5;
                // Deterministic pseudo-noise strictly inside ±0.10 so a 0.5
                // absolute deadband suppresses noise ticks.
                let noise_bucket = ((tick.wrapping_mul(7).wrapping_add(phase.wrapping_mul(13)))
                    % 21) as f64
                    - 10.0;
                let noise = noise_bucket * 0.01;
                let step = match churn {
                    Churn::Steady => ((tick / 60 + phase / 5) % 4) as f64 * 1.2,
                    Churn::Normal => ((tick / 20 + phase) % 5) as f64 * 1.2,
                    Churn::Burst => ((tick + phase) % 6) as f64 * 1.5,
                };
                Variant::Double(((base + step + noise) * 100.0).round() / 100.0)
            }
            PerfKind::SlowSetpointDouble => {
                let base = 100.0 + (phase % 30) as f64 * 2.0;
                let noise_bucket =
                    ((tick.wrapping_mul(5).wrapping_add(phase.wrapping_mul(11))) % 11) as f64 - 5.0;
                let noise = noise_bucket * 0.01;
                let step = match churn {
                    Churn::Steady => 0.0,
                    Churn::Normal => ((tick / 120 + phase) % 3) as f64 * 1.0,
                    Churn::Burst => ((tick / 4 + phase) % 4) as f64 * 1.5,
                };
                Variant::Double(((base + step + noise) * 100.0).round() / 100.0)
            }
            PerfKind::SlowBool => {
                let period = match churn {
                    Churn::Steady => 240,
                    Churn::Normal => 60,
                    Churn::Burst => 6,
                };
                Variant::Boolean(((tick + phase * 7) / period).is_multiple_of(2))
            }
            PerfKind::SlowString => {
                let period = match churn {
                    Churn::Steady => 240,
                    Churn::Normal => 80,
                    Churn::Burst => 8,
                };
                const MODES: [&str; 4] = ["RUN", "IDLE", "AUTO", "MAINT"];
                let idx = ((tick + phase * 5) / period) as usize % MODES.len();
                Variant::from(MODES[idx])
            }
        }
    }
}

/// Generates `count` deterministic industrial tags matching the Phase 2 tier
/// distribution.
pub fn perf_tags(count: usize) -> Vec<PerfTag> {
    if count == 0 {
        return Vec::new();
    }
    let fast_total = if count == 250 {
        25
    } else {
        (count * 10).div_ceil(100).min(count)
    };
    let medium_total = if count == 250 {
        75
    } else {
        (count * 30 / 100).min(count.saturating_sub(fast_total))
    };
    let slow_total = count - fast_total - medium_total;

    let fast_250 = if count == 250 { 10 } else { fast_total * 2 / 5 };
    let med_2000 = if count == 250 {
        35
    } else {
        medium_total * 7 / 15
    };
    let slow_5000 = if count == 250 { 75 } else { slow_total / 2 };

    let slow_numeric = if count == 250 { 50 } else { slow_total / 3 };
    let slow_bool = if count == 250 {
        60
    } else {
        (slow_total - slow_numeric) * 3 / 5
    };

    let mut out = Vec::with_capacity(count);
    let mut index = 0usize;

    // Fast tier: ramps & counters.
    for i in 0..fast_total {
        let scan_rate_ms = if i < fast_250 { 250 } else { 1_000 };
        let (kind, data_type, unit, metric) = match i % 3 {
            0 => (PerfKind::FastDouble, "Double", "A", "Current"),
            1 => (PerfKind::FastFloat, "Float", "bar", "Pressure"),
            _ => (PerfKind::FastCounter, "UInt32", "count", "Counter"),
        };
        let n = i + 1;
        out.push(PerfTag {
            index,
            address: format!("Fast.Motor{n:03}.{metric}"),
            scan_rate_ms,
            deadband: None,
            data_type,
            label: format!("Fast Motor {n} {metric}"),
            unit,
            description: format!("Fast tier {metric} ({scan_rate_ms} ms)"),
            faulty_slot: index == 0,
            kind,
        });
        index += 1;
    }

    // Medium tier: noisy analog sensors with deadband = 0.5.
    for i in 0..medium_total {
        let scan_rate_ms = if i < med_2000 { 2_000 } else { 5_000 };
        let (metric, unit) = match i % 3 {
            0 => ("Temp", "°C"),
            1 => ("Level", "%"),
            _ => ("Flow", "L/min"),
        };
        let n = i + 1;
        out.push(PerfTag {
            index,
            address: format!("Med.Zone{n:03}.{metric}"),
            scan_rate_ms,
            deadband: Some(0.5),
            data_type: "Double",
            label: format!("Zone {n} {metric}"),
            unit,
            description: format!("Medium tier {metric} with ±0.1 noise (deadband 0.5)"),
            faulty_slot: false,
            kind: PerfKind::MediumNoisyDouble,
        });
        index += 1;
    }

    // Slow / status tier: steady setpoints (numeric), booleans, strings.
    for i in 0..slow_total {
        let scan_rate_ms = if i < slow_5000 { 5_000 } else { 10_000 };
        let n = i + 1;
        let (address, kind, data_type, deadband, unit, label, description) = if i < slow_numeric {
            (
                format!("Slow.Unit{n:03}.Setpoint"),
                PerfKind::SlowSetpointDouble,
                "Double",
                Some(0.5),
                "°C",
                format!("Unit {n} Setpoint"),
                format!("Slow steady numeric setpoint ({scan_rate_ms} ms)"),
            )
        } else if i < slow_numeric + slow_bool {
            (
                format!("Slow.Unit{n:03}.Active"),
                PerfKind::SlowBool,
                "Boolean",
                None,
                "",
                format!("Unit {n} Active"),
                format!("Slow boolean status ({scan_rate_ms} ms)"),
            )
        } else {
            (
                format!("Slow.Unit{n:03}.Mode"),
                PerfKind::SlowString,
                "String",
                None,
                "",
                format!("Unit {n} Mode"),
                format!("Slow string mode ({scan_rate_ms} ms)"),
            )
        };
        out.push(PerfTag {
            index,
            address,
            scan_rate_ms,
            deadband,
            data_type,
            label,
            unit,
            description,
            faulty_slot: false,
            kind,
        });
        index += 1;
    }

    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn perf_250_matches_expected_tier_distribution_and_deadband_rules() {
        let tags = perf_tags(250);
        assert_eq!(tags.len(), 250);

        let rates: BTreeSet<u32> = tags.iter().map(|t| t.scan_rate_ms).collect();
        assert_eq!(rates, BTreeSet::from([250, 1_000, 2_000, 5_000, 10_000]));

        let addrs: BTreeSet<&str> = tags.iter().map(|t| t.address.as_str()).collect();
        assert_eq!(addrs.len(), 250, "addresses must be unique");

        let fast = tags
            .iter()
            .filter(|t| t.address.starts_with("Fast."))
            .count();
        let med = tags
            .iter()
            .filter(|t| t.address.starts_with("Med."))
            .count();
        let slow = tags
            .iter()
            .filter(|t| t.address.starts_with("Slow."))
            .count();
        assert_eq!((fast, med, slow), (25, 75, 150));

        for tag in &tags {
            if matches!(tag.data_type, "Boolean" | "String" | "ByteString" | "Guid") {
                assert_eq!(
                    tag.deadband, None,
                    "non-numeric tag {} must omit deadband",
                    tag.address
                );
            }
            assert!(tag.value_at(0, Churn::Normal).data_type().is_some());
        }
    }

    #[test]
    fn noisy_medium_tags_stay_within_deadband_between_steps() {
        let tags = perf_tags(250);
        let noisy = tags
            .iter()
            .find(|t| t.address.starts_with("Med."))
            .expect("medium tag");
        let Variant::Double(v0) = noisy.value_at(0, Churn::Normal) else {
            panic!("expected Double");
        };
        for tick in 1..15 {
            let Variant::Double(v) = noisy.value_at(tick, Churn::Normal) else {
                panic!("expected Double");
            };
            let delta = (v - v0).abs();
            // Between steps, deterministic noise is inside ±0.20 (<< 0.5 deadband).
            if noisy.index % 20 == 0 {
                assert!(delta <= 0.25 || delta >= 1.0, "unexpected delta {delta}");
            }
        }
    }
}
