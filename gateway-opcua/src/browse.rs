//! Host-only OPC UA address-space browser for zero-cloud-cost PLC discovery.
//!
//! Connects to an OPC UA endpoint, recursively browses hierarchical references
//! starting at `Objects` (or a caller-supplied root NodeId), reads `DataType`,
//! `DisplayName`, `Description`, and optional `EngineeringUnits` / `EURange`
//! properties, and formats the result as import-ready CSV or JSON.
//!
//! Non-numeric nodes (`Boolean`, `String`, `ByteString`, `Guid`, etc.) always
//! have `deadband: None` so operators never trigger `BadFilterNotAllowed` when
//! importing into the gateway.

use std::collections::{HashSet, VecDeque};
use std::str::FromStr;

use anyhow::{anyhow, Result};
use gateway_core::codec::base64_encode;
use gateway_core::node::IdType;
use gateway_core::settings::InstanceSettings;
use opcua_types::{
    AttributeId, BrowseDescription, BrowseDirection, EUInformation, Identifier, NodeClass, NodeId,
    ObjectId, QualifiedName, Range, ReadValueId, ReferenceTypeId, TimestampsToReturn, Variant,
};
use serde::Serialize;

use crate::session::Connection;

/// Standard `Server` diagnostics object under `ObjectsFolder`; skipped by
/// default so browsing yields plant tags rather than server counters.
const SERVER_OBJECT_ID: u32 = 2253;

/// `BrowseResultMask::All` bitmask (OPC UA Part 4, Table 125).
const BROWSE_RESULT_MASK_ALL: u32 = 0x3f;

/// How many nodes to read attributes for per `Read` request.
const READ_CHUNK_SIZE: usize = 50;

/// Maximum references requested per `Browse` / `BrowseNext` call so large
/// folders paginate cleanly inside the session's 16 KiB message cap.
const MAX_REFERENCES_PER_NODE: u32 = 50;

/// Options controlling [`browse_endpoint`].
#[derive(Debug, Clone)]
pub struct BrowseOptions {
    /// Target `opc.tcp://` endpoint URL.
    pub endpoint: String,
    /// Optional starting NodeId string (defaults to `ObjectsFolder`, `i=85`).
    pub root_node_id: Option<String>,
    /// Maximum recursion depth from the root node.
    pub max_depth: usize,
    /// Maximum total nodes visited while browsing.
    pub max_nodes: usize,
    /// Default `scan_rate_ms` populated on discovered tags.
    pub default_scan_rate_ms: u32,
    /// Session keep-alive interval in milliseconds.
    pub keepalive_ms: u32,
}

/// One discovered variable tag, formatted for CSV/JSON import into the Web UI
/// or `gateway-api`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiscoveredTag {
    /// Empty on raw PLC discovery so `gateway-api` mints a fresh `UUIDv7`.
    pub tag_uuid: String,
    /// Bare NodeId identifier string (without `ns=...;s=...` prefix).
    pub address: String,
    /// Namespace index reported by the server for this node.
    pub namespace_index: u16,
    /// Suggested scan rate in milliseconds.
    pub scan_rate_ms: u32,
    /// Suggested deadband (`None` by default; always `None` for non-numeric).
    pub deadband: Option<f64>,
    /// NodeId identifier flavour.
    pub id_type: IdType,
    /// Resolved OPC UA DataType name (e.g. `Double`, `Boolean`, `String`).
    pub data_type: String,
    /// True when the DataType supports OPC UA absolute deadband filters.
    pub is_numeric: bool,
    /// Display name reported by the server.
    pub label: String,
    /// Engineering unit display name if `EngineeringUnits` property exists.
    pub unit: String,
    /// Node description (plus optional `EURange` summary).
    pub description: String,
}

struct FoundVariable {
    node_id: NodeId,
    fallback_label: String,
}

/// Outcome of [`browse_endpoint`], including truncation and per-node failure
/// counts so callers never mistake a partial discovery for a complete one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BrowseReport {
    /// Discovered variable tags.
    pub tags: Vec<DiscoveredTag>,
    /// True when `max_nodes` cut traversal short or dropped continuation points.
    pub truncated: bool,
    /// Total nodes visited during traversal.
    pub visited_nodes: usize,
    /// Number of nodes whose `Browse` call returned a non-Good status.
    pub failed_nodes: usize,
}

/// Connects to `opts.endpoint` and discovers `Variable` nodes.
pub async fn browse_endpoint(opts: &BrowseOptions) -> Result<BrowseReport> {
    let instance = InstanceSettings {
        endpoint: opts.endpoint.clone(),
        keepalive_ms: opts.keepalive_ms,
        ..Default::default()
    };
    instance
        .validate()
        .map_err(|e| anyhow!("invalid browse endpoint settings: {e}"))?;

    let root = match &opts.root_node_id {
        Some(raw) => {
            NodeId::from_str(raw).map_err(|e| anyhow!("invalid root NodeId {raw:?}: {e:?}"))?
        }
        None => NodeId::from(ObjectId::ObjectsFolder),
    };
    let skip_server_object = opts.root_node_id.is_none();

    let connection = Connection::connect(&instance, "gateway-host-browse").await?;
    let result = browse_connected(&connection, root, skip_server_object, opts).await;
    connection.shutdown().await;
    result
}

async fn browse_connected(
    connection: &Connection,
    root: NodeId,
    skip_server_object: bool,
    opts: &BrowseOptions,
) -> Result<BrowseReport> {
    let session = connection.session();
    let mut visited: HashSet<NodeId> = HashSet::new();
    let mut queue: VecDeque<(NodeId, usize)> = VecDeque::new();
    let mut variables: Vec<FoundVariable> = Vec::new();
    let mut seen_vars: HashSet<NodeId> = HashSet::new();
    let mut truncated = false;
    let mut failed_nodes = 0usize;

    visited.insert(root.clone());
    queue.push_back((root, 0));

    let hierarchical: NodeId = ReferenceTypeId::HierarchicalReferences.into();
    let has_property: NodeId = ReferenceTypeId::HasProperty.into();
    let server_obj = NodeId::new(0u16, SERVER_OBJECT_ID);

    while let Some((node_id, depth)) = queue.pop_front() {
        if visited.len() >= opts.max_nodes {
            truncated = true;
            break;
        }
        if depth >= opts.max_depth {
            continue;
        }

        let current_node = node_id.clone();
        let desc = BrowseDescription {
            node_id,
            browse_direction: BrowseDirection::Forward,
            reference_type_id: hierarchical.clone(),
            include_subtypes: true,
            node_class_mask: (NodeClass::Object as u32) | (NodeClass::Variable as u32),
            result_mask: BROWSE_RESULT_MASK_ALL,
        };

        let results = session
            .browse(&[desc], MAX_REFERENCES_PER_NODE, None)
            .await
            .map_err(|e| anyhow!("browse failed: {e}"))?;

        for mut br in results {
            if !br.status_code.is_good() {
                failed_nodes += 1;
                log::warn!("browse failed for {current_node}: {}", br.status_code);
                continue;
            }
            loop {
                if let Some(refs) = br.references {
                    for r in refs {
                        if r.reference_type_id == has_property {
                            continue;
                        }
                        let child_id = r.node_id.node_id;
                        if skip_server_object && child_id == server_obj {
                            continue;
                        }
                        if visited.len() >= opts.max_nodes {
                            truncated = true;
                            break;
                        }
                        if !visited.insert(child_id.clone()) {
                            continue;
                        }
                        match r.node_class {
                            NodeClass::Object => {
                                if depth + 1 < opts.max_depth {
                                    queue.push_back((child_id, depth + 1));
                                }
                            }
                            NodeClass::Variable => {
                                if seen_vars.insert(child_id.clone()) {
                                    let fallback_label = if !r.display_name.text.is_empty() {
                                        r.display_name.text.as_ref().to_string()
                                    } else {
                                        r.browse_name.name.as_ref().to_string()
                                    };
                                    variables.push(FoundVariable {
                                        node_id: child_id.clone(),
                                        fallback_label,
                                    });
                                }
                                // Structured variables may expose child variables via HasComponent.
                                if depth + 1 < opts.max_depth {
                                    queue.push_back((child_id, depth + 1));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if br.continuation_point.is_null_or_empty() {
                    break;
                }
                if visited.len() >= opts.max_nodes {
                    truncated = true;
                    let _ = session.browse_next(true, &[br.continuation_point]).await;
                    break;
                }
                let next = session
                    .browse_next(false, &[br.continuation_point])
                    .await
                    .map_err(|e| anyhow!("browse_next failed: {e}"))?;
                match next.into_iter().next() {
                    Some(n) if n.status_code.is_good() => br = n,
                    Some(n) => {
                        failed_nodes += 1;
                        log::warn!("browse_next failed for {current_node}: {}", n.status_code);
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    let mut tags = Vec::with_capacity(variables.len());
    for chunk in variables.chunks(READ_CHUNK_SIZE) {
        let mut reads = Vec::with_capacity(chunk.len() * 3);
        for var in chunk {
            for attr in [
                AttributeId::DataType,
                AttributeId::DisplayName,
                AttributeId::Description,
            ] {
                reads.push(ReadValueId {
                    node_id: var.node_id.clone(),
                    attribute_id: attr as u32,
                    index_range: Default::default(),
                    data_encoding: QualifiedName::null(),
                });
            }
        }
        let values = session
            .read(&reads, TimestampsToReturn::Neither, 0.0)
            .await
            .map_err(|e| anyhow!("reading variable attributes: {e}"))?;

        for (idx, var) in chunk.iter().enumerate() {
            let base = idx * 3;
            let (data_type, is_numeric) = values
                .get(base)
                .and_then(|dv| dv.value.as_ref())
                .map(describe_data_type)
                .unwrap_or_else(|| ("Unknown".to_string(), false));
            let label = values
                .get(base + 1)
                .and_then(|dv| dv.value.as_ref())
                .and_then(variant_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| var.fallback_label.clone());
            let mut description = values
                .get(base + 2)
                .and_then(|dv| dv.value.as_ref())
                .and_then(variant_text)
                .unwrap_or_default();

            let (unit, eu_range) = read_engineering_props(session, &var.node_id).await;
            if let Some(range) = eu_range {
                if description.is_empty() {
                    description = range;
                } else {
                    description.push_str("; ");
                    description.push_str(&range);
                }
            }

            let Some((id_type, address)) = extract_identifier(&var.node_id) else {
                continue;
            };
            tags.push(DiscoveredTag {
                tag_uuid: String::new(),
                address,
                namespace_index: var.node_id.namespace,
                scan_rate_ms: opts.default_scan_rate_ms,
                deadband: None,
                id_type,
                data_type,
                is_numeric,
                label,
                unit,
                description,
            });
        }
    }

    tags.sort_by(|a, b| {
        a.namespace_index
            .cmp(&b.namespace_index)
            .then_with(|| a.address.cmp(&b.address))
    });
    if truncated || failed_nodes > 0 {
        log::warn!(
            "browse incomplete: {} tags found, visited={}, truncated={truncated}, failed_nodes={failed_nodes}",
            tags.len(),
            visited.len()
        );
    }
    Ok(BrowseReport {
        tags,
        truncated,
        visited_nodes: visited.len(),
        failed_nodes,
    })
}

async fn read_engineering_props(
    session: &opcua_client::Session,
    node_id: &NodeId,
) -> (String, Option<String>) {
    let desc = BrowseDescription {
        node_id: node_id.clone(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::HasProperty.into(),
        include_subtypes: false,
        node_class_mask: NodeClass::Variable as u32,
        result_mask: BROWSE_RESULT_MASK_ALL,
    };
    let Ok(results) = session.browse(&[desc], 0, None).await else {
        return (String::new(), None);
    };
    let mut eu_node = None;
    let mut range_node = None;
    for br in results {
        for r in br.references.unwrap_or_default() {
            match r.browse_name.name.as_ref() {
                "EngineeringUnits" => eu_node = Some(r.node_id.node_id),
                "EURange" => range_node = Some(r.node_id.node_id),
                _ => {}
            }
        }
    }
    let mut reads = Vec::new();
    if let Some(id) = &eu_node {
        reads.push(ReadValueId::from(id.clone()));
    }
    if let Some(id) = &range_node {
        reads.push(ReadValueId::from(id.clone()));
    }
    if reads.is_empty() {
        return (String::new(), None);
    }
    let Ok(values) = session.read(&reads, TimestampsToReturn::Neither, 0.0).await else {
        return (String::new(), None);
    };
    let mut cursor = 0;
    let mut unit = String::new();
    let mut eu_range = None;
    if eu_node.is_some() {
        if let Some(Variant::ExtensionObject(ext)) =
            values.get(cursor).and_then(|dv| dv.value.as_ref())
        {
            if let Some(info) = ext.inner_as::<EUInformation>() {
                unit = info.display_name.text.as_ref().to_string();
            }
        }
        cursor += 1;
    }
    if range_node.is_some() {
        if let Some(Variant::ExtensionObject(ext)) =
            values.get(cursor).and_then(|dv| dv.value.as_ref())
        {
            if let Some(range) = ext.inner_as::<Range>() {
                eu_range = Some(format!("EURange={}..{}", range.low, range.high));
            }
        }
    }
    (unit, eu_range)
}

fn extract_identifier(node_id: &NodeId) -> Option<(IdType, String)> {
    match &node_id.identifier {
        Identifier::String(s) => Some((IdType::S, s.as_ref().to_string())),
        Identifier::Numeric(n) => Some((IdType::I, n.to_string())),
        Identifier::Guid(g) => Some((IdType::G, g.to_string())),
        Identifier::ByteString(b) => b
            .value
            .as_ref()
            .map(|bytes| (IdType::B, base64_encode(bytes))),
    }
}

fn variant_text(v: &Variant) -> Option<String> {
    match v {
        Variant::LocalizedText(t) => Some(t.text.as_ref().to_string()),
        Variant::String(s) => Some(s.as_ref().to_string()),
        _ => None,
    }
}

fn describe_data_type(v: &Variant) -> (String, bool) {
    let Variant::NodeId(node_id) = v else {
        return ("Unknown".to_string(), false);
    };
    if node_id.namespace != 0 {
        return (node_id.to_string(), false);
    }
    let Identifier::Numeric(id) = node_id.identifier else {
        return (node_id.to_string(), false);
    };
    let (name, numeric) = match id {
        1 => ("Boolean", false),
        2 => ("SByte", true),
        3 => ("Byte", true),
        4 => ("Int16", true),
        5 => ("UInt16", true),
        6 => ("Int32", true),
        7 => ("UInt32", true),
        8 => ("Int64", true),
        9 => ("UInt64", true),
        10 => ("Float", true),
        11 => ("Double", true),
        12 => ("String", false),
        13 => ("DateTime", false),
        14 => ("Guid", false),
        15 => ("ByteString", false),
        16 => ("XmlElement", false),
        17 => ("NodeId", false),
        18 => ("ExpandedNodeId", false),
        19 => ("StatusCode", false),
        20 => ("QualifiedName", false),
        21 => ("LocalizedText", false),
        22 => ("Structure", false),
        23 => ("DataValue", false),
        24 => ("BaseDataType", false),
        25 => ("DiagnosticInfo", false),
        other => return (format!("ns=0;i={other}"), false),
    };
    (name.to_string(), numeric)
}

fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

fn id_type_str(id_type: IdType) -> &'static str {
    match id_type {
        IdType::S => "s",
        IdType::I => "i",
        IdType::G => "g",
        IdType::B => "b",
    }
}

/// Renders discovered tags as import-ready RFC 4180 CSV.
pub fn format_csv(tags: &[DiscoveredTag]) -> String {
    let mut out = String::from(
        "tag_uuid,namespace_index,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description\n",
    );
    for tag in tags {
        let deadband = if tag.is_numeric {
            tag.deadband.map(|d| d.to_string()).unwrap_or_default()
        } else {
            String::new()
        };
        let row = [
            csv_escape(&tag.tag_uuid),
            tag.namespace_index.to_string(),
            csv_escape(&tag.address),
            tag.scan_rate_ms.to_string(),
            deadband,
            id_type_str(tag.id_type).to_string(),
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

/// Renders discovered tags as pretty-printed JSON.
pub fn format_json(tags: &[DiscoveredTag]) -> Result<String> {
    Ok(serde_json::to_string_pretty(tags)?)
}
