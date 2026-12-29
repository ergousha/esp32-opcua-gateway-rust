export interface DeviceLimits {
  max_tags: number;
  max_bundle_bytes: number;
}

export interface InstanceConfig {
  endpoint: string;
  ns: number;
  ns_uri?: string;
  id_type: "s" | "i" | "g" | "b";
  sec_mode?: string;
  sec_policy?: string;
  session_timeout_ms: number;
  keepalive_ms: number;
}

export interface TelemetryConfig {
  topic: string;
  qos: number;
  batch_max_items: number;
  batch_max_bytes: number;
  batch_max_age_ms: number;
  max_silence_s: number;
}

export interface TagConfig {
  tag_uuid: string;
  alias: number;
  address: string;
  scan_rate_ms: number;
  deadband?: number | null;
  id_type?: string;
  data_type?: string;
  label?: string;
  unit?: string;
  description?: string;
  enabled: boolean;
}

export interface GatewayConfig {
  tenant_id: string;
  thing: string;
  enabled: boolean;
  active_version: number;
  next_alias: number;
  instance: InstanceConfig;
  telemetry: TelemetryConfig;
  tags: TagConfig[];
}

export interface FailedTag {
  id: number;
  a: string;
  s: number;
}

export interface ReportedShadow {
  fw: string;
  caps: [number, number];
  cfg_v: number;
  state: string;
  applied: number;
  failed: number;
  failed_sample?: FailedTag[];
  srv_publish_ms: number;
  dropped: number;
  coalesced: number;
  last_error: string | null;
  uptime_s: number;
  free_heap: number;
}

export interface ThingSummary {
  thing: string;
  state: string;
  cfg_v: number;
  applied: number;
  failed: number;
  platform_telemetry_enabled: boolean | null;
  reported?: ReportedShadow | null;
}

export interface VersionSummary {
  version: number;
  deployed_at: string;
  tag_count: number;
  bundle_bytes: number;
  sha256: string;
  topic: string;
  deployed_by?: string;
}

export interface CostEstimate {
  basic_ingest: boolean;
  effective_batch_bytes: number;
  effective_batch_age_ms: number;
  max_firehose_record_bytes: number;
  firehose_units_per_batch: number;
  est_batches_per_min: number;
  est_samples_per_sec: number;
  distinct_scan_rates: number;
  subscription_warning?: string;
  firehose_units_warning?: string;
}

export interface CompilePreview {
  version: number;
  enabled_tags: number;
  group_count: number;
  bundle_bytes: number;
  sha256: string;
  bundle_topic: string;
  warnings?: string[];
  cost_estimate: CostEstimate;
}

export interface ConfigResponse {
  mode: "local" | "aws";
  role: "owner" | "viewer" | string;
  revision: number;
  etag: string;
  updated_at?: string;
  config: GatewayConfig;
  limits: DeviceLimits;
  versions: VersionSummary[];
  reported?: ReportedShadow | null;
  desired?: unknown;
  platform_telemetry_enabled: boolean | null;
  compile_preview?: CompilePreview | null;
  compile_error?: string;
}

export interface ImportRow {
  tag_uuid?: string;
  alias?: number;
  address: string;
  scan_rate_ms: number;
  deadband?: number | null;
  id_type?: string;
  data_type?: string;
  label?: string;
  unit?: string;
  description?: string;
  enabled?: boolean;
}

export interface ImportRowError {
  row: number;
  address?: string;
  message: string;
}

export interface ImportResult {
  mode: "merge" | "replace";
  dry_run: boolean;
  rows_parsed: number;
  new_tags: number;
  preserved_by_uuid: number;
  preserved_by_address: number;
  removed_tags: number;
  total_tags: number;
  enabled_tags: number;
  errors?: ImportRowError[];
  warnings?: string[];
  bundle_bytes: number;
  max_bundle_bytes: number;
  max_tags: number;
  distinct_scan_rates: number;
  cost_estimate: CostEstimate;
}

export interface DeployResponse {
  version: number;
  revision: number;
  etag: string;
  enabled_tags: number;
  group_count: number;
  bundle_bytes: number;
  sha256: string;
  bundle_topic: string;
  cost_estimate: CostEstimate;
}

export interface EnrichedRow {
  tenant_id: string;
  thing: string;
  tag_uuid?: string;
  alias: number;
  cfg_v: number;
  batch_ts_ms: number;
  ts_ms: number;
  rx_ts_ms: number;
  value: unknown;
  status: number;
}

export interface BatchStat {
  topic: string;
  cfg_v: number;
  batch_ts_ms: number;
  rx_ts_ms: number;
  row_count: number;
  wire_bytes: number;
  raw_bytes: number;
  compression_ratio: number;
  firehose_record_bytes: number;
  firehose_units: number;
}

export interface TelemetrySnapshot {
  thing: string;
  mode: "local" | "aws";
  batches_total: number;
  rows_total: number;
  wire_bytes_total: number;
  raw_bytes_total: number;
  avg_compression_ratio: number;
  batches_per_min: number;
  wire_kb_per_min: number;
  raw_kb_per_min: number;
  recent_batches: BatchStat[];
  rows: EnrichedRow[];
  source_key?: string;
}

export interface ArchiveObject {
  key: string;
  size: number;
  last_modified: string;
  url: string;
}
