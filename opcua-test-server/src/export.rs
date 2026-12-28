//! Tag-list CSV and JSON exporters for batch Web UI / `gateway-api` import.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::catalogue;
use crate::perf::PerfTag;

/// Import-ready tag descriptor matching the Phase 2/3 CSV & JSON schema.
///
/// `tag_uuid` is always empty on raw server exports so `gateway-api` mints
/// fresh RFC 9562 `UUIDv7` identities on first import.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportTag {
    /// Empty string on raw PLC/test-server export.
    pub tag_uuid: String,
    /// Bare NodeId identifier string (`ns=<n>;s=<address>`).
    pub address: String,
    /// Sampling interval in milliseconds.
    pub scan_rate_ms: u32,
    /// Optional absolute deadband (`None` for non-numeric tags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadband: Option<f64>,
    /// NodeId identifier type (`"s"` for string NodeIds).
    pub id_type: String,
    /// OPC UA DataType name.
    pub data_type: String,
    /// Human-readable label.
    pub label: String,
    /// Engineering unit.
    pub unit: String,
    /// Description.
    pub description: String,
}

/// True when `data_type` accepts OPC UA absolute deadband filters.
pub fn is_numeric_data_type(data_type: &str) -> bool {
    matches!(
        data_type,
        "SByte"
            | "Byte"
            | "Int16"
            | "UInt16"
            | "Int32"
            | "UInt32"
            | "Int64"
            | "UInt64"
            | "Float"
            | "Double"
    )
}

/// Converts the 15-tag contract catalogue to [`ExportTag`] entries.
pub fn from_contract() -> Vec<ExportTag> {
    catalogue::tags()
        .into_iter()
        .map(|t| ExportTag {
            tag_uuid: String::new(),
            address: t.address.to_string(),
            scan_rate_ms: t.scan_rate_ms,
            deadband: if is_numeric_data_type(t.data_type) {
                t.deadband
            } else {
                None
            },
            id_type: "s".to_string(),
            data_type: t.data_type.to_string(),
            label: t.label.to_string(),
            unit: t.unit.to_string(),
            description: t.proves.to_string(),
        })
        .collect()
}

/// Converts a generated [`PerfTag`] list to [`ExportTag`] entries.
pub fn from_perf(tags: &[PerfTag]) -> Vec<ExportTag> {
    tags.iter()
        .map(|t| ExportTag {
            tag_uuid: String::new(),
            address: t.address.clone(),
            scan_rate_ms: t.scan_rate_ms,
            deadband: if is_numeric_data_type(t.data_type) {
                t.deadband
            } else {
                None
            },
            id_type: "s".to_string(),
            data_type: t.data_type.to_string(),
            label: t.label.clone(),
            unit: t.unit.to_string(),
            description: t.description.clone(),
        })
        .collect()
}

fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// Renders tags as RFC 4180 CSV with the canonical import header.
pub fn format_csv(tags: &[ExportTag]) -> String {
    let mut out = String::from(
        "tag_uuid,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description\n",
    );
    for tag in tags {
        let deadband = if is_numeric_data_type(&tag.data_type) {
            tag.deadband
                .filter(|&d| d.is_finite() && d > 0.0)
                .map(|d| d.to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let row = [
            csv_escape(&tag.tag_uuid),
            csv_escape(&tag.address),
            tag.scan_rate_ms.to_string(),
            deadband,
            csv_escape(&tag.id_type),
            csv_escape(&tag.data_type),
            csv_escape(&tag.label),
            csv_escape(&tag.unit),
            csv_escape(&tag.description),
        ]
        .join(",");
        out.push_str(&row);
        out.push('\n');
    }
    out
}

/// Renders tags as pretty-printed JSON.
pub fn format_json(tags: &[ExportTag]) -> Result<String> {
    Ok(serde_json::to_string_pretty(tags)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perf::perf_tags;

    #[test]
    fn perf_csv_and_json_export_have_250_rows_and_no_non_numeric_deadband() {
        let tags = from_perf(&perf_tags(250));
        let csv = format_csv(&tags);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 251);
        assert_eq!(
            lines[0],
            "tag_uuid,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description"
        );
        for line in &lines[1..] {
            if line.contains(",Boolean,") || line.contains(",String,") {
                let cols: Vec<&str> = line.splitn(6, ',').collect();
                assert_eq!(cols[3], "", "non-numeric row must omit deadband: {line}");
            }
        }
        let json = format_json(&tags).unwrap();
        let back: Vec<ExportTag> = serde_json::from_str(&json).unwrap();
        assert_eq!(back.len(), 250);
    }
}
