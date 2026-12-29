package iot

import (
	"context"
	"encoding/json"
	"time"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/ingest"
)

// FailedTag mirrors gateway_core::health::FailedTag.
type FailedTag struct {
	ID uint32 `json:"id"`
	A  string `json:"a"`
	S  uint32 `json:"s"`
}

// ReportedShadow mirrors gateway_core::health::Reported.
type ReportedShadow struct {
	FW           string      `json:"fw"`
	Caps         [2]uint32   `json:"caps"`
	CfgV         uint32      `json:"cfg_v"`
	State        string      `json:"state"`
	Applied      int         `json:"applied"`
	Failed       int         `json:"failed"`
	FailedSample []FailedTag `json:"failed_sample,omitempty"`
	SrvPublishMs uint32      `json:"srv_publish_ms"`
	Dropped      uint64      `json:"dropped"`
	Coalesced    uint64      `json:"coalesced"`
	LastError    *string     `json:"last_error"`
	UptimeS      uint64      `json:"uptime_s"`
	FreeHeap     uint32      `json:"free_heap"`
}

// Limits returns advertised hardware limits or ESP32-S3 defaults when absent.
func (r *ReportedShadow) Limits() compiler.DeviceLimits {
	if r == nil || (r.Caps[0] == 0 && r.Caps[1] == 0) {
		return compiler.DefaultLimits()
	}
	return compiler.DeviceLimits{
		MaxTags:        r.Caps[0],
		MaxBundleBytes: r.Caps[1],
	}.Normalize()
}

// ShadowState combines live opcua shadow data and read-only platform telemetry gate status.
type ShadowState struct {
	Desired                  json.RawMessage `json:"desired,omitempty"`
	Reported                 *ReportedShadow `json:"reported,omitempty"`
	Version                  uint64          `json:"version"`
	PlatformTelemetryEnabled *bool           `json:"platform_telemetry_enabled"`
}

// ThingSummary is returned by GET /api/things.
type ThingSummary struct {
	Thing                    string          `json:"thing"`
	State                    string          `json:"state"`
	CfgV                     uint32          `json:"cfg_v"`
	Applied                  int             `json:"applied"`
	Failed                   int             `json:"failed"`
	PlatformTelemetryEnabled *bool           `json:"platform_telemetry_enabled"`
	Reported                 *ReportedShadow `json:"reported,omitempty"`
}

// BatchStat records wire/raw metrics for one ingested gzipped batch.
type BatchStat struct {
	Topic               string  `json:"topic"`
	CfgV                uint32  `json:"cfg_v"`
	BatchTsMs           int64   `json:"batch_ts_ms"`
	RxTsMs              int64   `json:"rx_ts_ms"`
	RowCount            int     `json:"row_count"`
	WireBytes           int     `json:"wire_bytes"`
	RawBytes            int     `json:"raw_bytes"`
	CompressionRatio    float64 `json:"compression_ratio"`
	FirehoseRecordBytes int     `json:"firehose_record_bytes"`
	FirehoseUnits       int     `json:"firehose_units"`
}

// TelemetrySnapshot is returned by GET /api/things/{thing}/telemetry.
type TelemetrySnapshot struct {
	Thing          string               `json:"thing"`
	Mode           string               `json:"mode"`
	BatchesTotal   uint64               `json:"batches_total"`
	RowsTotal      uint64               `json:"rows_total"`
	WireBytesTotal uint64               `json:"wire_bytes_total"`
	RawBytesTotal  uint64               `json:"raw_bytes_total"`
	AvgCompression float64              `json:"avg_compression_ratio"`
	BatchesPerMin  float64              `json:"batches_per_min"`
	WireKBPerMin   float64              `json:"wire_kb_per_min"`
	RawKBPerMin    float64              `json:"raw_kb_per_min"`
	RecentBatches  []BatchStat          `json:"recent_batches"`
	Rows           []ingest.EnrichedRow `json:"rows"`
	SourceKey      string               `json:"source_key,omitempty"`
}

// ArchiveObject describes one downloadable gzipped NDJSON telemetry archive.
type ArchiveObject struct {
	Key          string `json:"key"`
	Size         int64  `json:"size"`
	LastModified string `json:"last_modified"`
	URL          string `json:"url"`
}

// Client abstracts local Mosquitto + shadow shim and AWS IoT Core + S3 telemetry.
type Client interface {
	// ListThings returns gateway product thing names visible to this backend.
	ListThings(ctx context.Context) ([]string, error)
	// VerifyThing validates that thing belongs to the gateway product.
	VerifyThing(ctx context.Context, thing string) error
	// GetShadow fetches opcua shadow + read-only platform telemetry.enabled status.
	GetShadow(ctx context.Context, thing string) (ShadowState, error)
	// PublishBundle publishes a retained bundle at version and prunes retained bundles v <= version-2.
	PublishBundle(ctx context.Context, thing string, version uint32, topic string, payload []byte) error
	// UpdateDesired updates opcua named shadow state.desired (either full desired or {"enabled":false}).
	UpdateDesired(ctx context.Context, thing string, desired any) error
	// GetTelemetry returns recent enriched rows and compression/throughput stats.
	GetTelemetry(ctx context.Context, thing string, limit int) (TelemetrySnapshot, error)
	// ListArchives returns downloadable .ndjson.gz archive entries between from and to.
	ListArchives(ctx context.Context, thing string, from, to time.Time, baseURL string) ([]ArchiveObject, error)
	// ReadLocalArchive reads raw .ndjson.gz bytes for a local archive key (local mode only).
	ReadLocalArchive(ctx context.Context, thing, key string) ([]byte, error)
	// SetLocalPlatformTelemetry sets platform shadow telemetry.enabled in local mode only.
	SetLocalPlatformTelemetry(ctx context.Context, thing string, enabled bool) error
	// Close releases background connections.
	Close() error
}
