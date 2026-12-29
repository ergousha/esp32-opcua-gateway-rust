package repo

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
)

// MaxVersionSnapshots limits retained deploy snapshots per (tenant_id, thing).
const MaxVersionSnapshots = 10

// ErrRevisionConflict indicates an optimistic-concurrency (If-Match / ETag) mismatch.
var ErrRevisionConflict = errors.New("revision conflict")

// ErrAliasConflict indicates an attempt to reassign an existing immutable wire alias.
var ErrAliasConflict = errors.New("alias conflict")

// ErrNotFound indicates a requested record does not exist.
var ErrNotFound = errors.New("not found")

// VersionSummary is lightweight metadata for a deployed bundle version.
type VersionSummary struct {
	Version     uint32 `json:"version"`
	DeployedAt  string `json:"deployed_at"`
	TagCount    int    `json:"tag_count"`
	BundleBytes int    `json:"bundle_bytes"`
	SHA256      string `json:"sha256"`
	Topic       string `json:"topic"`
	DeployedBy  string `json:"deployed_by,omitempty"`
}

// VersionSnapshot stores a complete immutable deployed configuration snapshot.
type VersionSnapshot struct {
	VersionSummary
	Config compiler.GatewayConfig `json:"config"`
}

// StoredConfig pairs a GatewayConfig with its monotonic optimistic-locking revision.
type StoredConfig struct {
	Revision uint64                 `json:"revision"`
	Config   compiler.GatewayConfig `json:"config"`
	Updated  string                 `json:"updated_at,omitempty"`
}

// FormatETag formats a monotonic revision into a strong HTTP ETag header value.
func FormatETag(rev uint64) string {
	return fmt.Sprintf(`"rev-%d"`, rev)
}

// ParseETag parses an HTTP If-Match header (`"rev-42"`, `W/"rev-42"`, or `rev-42`).
// Returns (0, true, nil) when header is "*" (wildcard match).
func ParseETag(header string) (rev uint64, wildcard bool, err error) {
	h := strings.TrimSpace(header)
	if h == "" {
		return 0, false, errors.New("missing If-Match header")
	}
	if h == "*" {
		return 0, true, nil
	}
	h = strings.TrimPrefix(h, "W/")
	h = strings.Trim(h, `"`)
	if !strings.HasPrefix(h, "rev-") {
		return 0, false, fmt.Errorf("invalid ETag %q", header)
	}
	n, err := strconv.ParseUint(strings.TrimPrefix(h, "rev-"), 10, 64)
	if err != nil {
		return 0, false, fmt.Errorf("invalid ETag %q: %w", header, err)
	}
	return n, false, nil
}

// ConfigRepo abstracts local file storage and AWS DynamoDB persistence.
type ConfigRepo interface {
	// GetCurrent loads the CURRENT slot for (tenantID, thing). Returns ErrNotFound if absent.
	GetCurrent(ctx context.Context, tenantID, thing string) (StoredConfig, error)
	// SaveCurrent persists cfg with optimistic concurrency check against expectedRev
	// (when expectedRev is non-nil). Also appends any new (alias -> tag_uuid) pairs
	// to the ALIASES dictionary. Returns the new revision.
	SaveCurrent(ctx context.Context, cfg compiler.GatewayConfig, expectedRev *uint64) (StoredConfig, error)
	// SaveVersion stores immutable VERSION#<06d> snapshot and prunes versions beyond last 10.
	SaveVersion(ctx context.Context, snap VersionSnapshot) error
	// ListVersions returns version summaries newest-first (up to MaxVersionSnapshots).
	ListVersions(ctx context.Context, tenantID, thing string) ([]VersionSummary, error)
	// GetVersion loads a specific VERSION#<06d> snapshot.
	GetVersion(ctx context.Context, tenantID, thing string, version uint32) (VersionSnapshot, error)
	// GetAliases returns the append-only (alias_u32 -> tag_uuid) map for telemetry ingest.
	GetAliases(ctx context.Context, tenantID, thing string) (map[uint32]string, error)
	// ListThings returns all known thing names for a tenant.
	ListThings(ctx context.Context, tenantID string) ([]string, error)
}

// PartitionKey builds the multi-tenant DynamoDB PK `TENANT#<tenant>#THING#<thing>`.
func PartitionKey(tenantID, thing string) string {
	if tenantID == "" {
		tenantID = "default"
	}
	return fmt.Sprintf("TENANT#%s#THING#%s", tenantID, thing)
}

// VersionSlot formats the sortable DynamoDB range key `VERSION#<06d>`.
func VersionSlot(version uint32) string {
	return fmt.Sprintf("VERSION#%06d", version)
}

// compactTag stores TagUUID as 16 raw bytes inside gzipped DynamoDB `tags_gz`.
type compactTag struct {
	UUIDBytes   []byte   `json:"u"`
	Alias       uint32   `json:"al"`
	Address     string   `json:"a"`
	ScanRateMs  uint32   `json:"r"`
	Deadband    *float64 `json:"d,omitempty"`
	IDType      string   `json:"i,omitempty"`
	DataType    string   `json:"dt,omitempty"`
	Label       string   `json:"l,omitempty"`
	Unit        string   `json:"un,omitempty"`
	Description string   `json:"ds,omitempty"`
	Enabled     bool     `json:"e"`
}

// EncodeTagsGz compresses tags with 16-byte raw UUIDv7s for compact DynamoDB WRUs.
func EncodeTagsGz(tags []compiler.TagConfig) ([]byte, error) {
	compact := make([]compactTag, len(tags))
	for i, t := range tags {
		u, err := compiler.ParseUUID(t.TagUUID)
		if err != nil {
			return nil, fmt.Errorf("tag %q: %w", t.Address, err)
		}
		raw := make([]byte, 16)
		copy(raw, u[:])
		compact[i] = compactTag{
			UUIDBytes:   raw,
			Alias:       t.Alias,
			Address:     t.Address,
			ScanRateMs:  t.ScanRateMs,
			Deadband:    t.Deadband,
			IDType:      t.IDType,
			DataType:    t.DataType,
			Label:       t.Label,
			Unit:        t.Unit,
			Description: t.Description,
			Enabled:     t.Enabled,
		}
	}
	rawJSON, err := json.Marshal(compact)
	if err != nil {
		return nil, err
	}
	var buf bytes.Buffer
	zw := gzip.NewWriter(&buf)
	if _, err := zw.Write(rawJSON); err != nil {
		return nil, err
	}
	if err := zw.Close(); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

// DecodeTagsGz decompresses tags_gz back into compiler.TagConfig slice.
func DecodeTagsGz(gz []byte) ([]compiler.TagConfig, error) {
	if len(gz) == 0 {
		return []compiler.TagConfig{}, nil
	}
	zr, err := gzip.NewReader(bytes.NewReader(gz))
	if err != nil {
		return nil, err
	}
	defer zr.Close()
	raw, err := io.ReadAll(io.LimitReader(zr, 4*1024*1024))
	if err != nil {
		return nil, err
	}
	var compact []compactTag
	if err := json.Unmarshal(raw, &compact); err != nil {
		return nil, err
	}
	out := make([]compiler.TagConfig, len(compact))
	for i, c := range compact {
		u, err := compiler.ParseUUIDBytes(c.UUIDBytes)
		if err != nil {
			return nil, err
		}
		out[i] = compiler.TagConfig{
			TagUUID:     u.String(),
			Alias:       c.Alias,
			Address:     c.Address,
			ScanRateMs:  c.ScanRateMs,
			Deadband:    c.Deadband,
			IDType:      c.IDType,
			DataType:    c.DataType,
			Label:       c.Label,
			Unit:        c.Unit,
			Description: c.Description,
			Enabled:     c.Enabled,
		}
	}
	return out, nil
}

// EncodeAliasesGz encodes (alias_u32 -> UUIDv7) as sorted packed 20-byte records
// ([4B big-endian alias][16B raw UUID]) compressed with gzip.
func EncodeAliasesGz(aliases map[uint32]string) ([]byte, error) {
	keys := make([]uint32, 0, len(aliases))
	for k := range aliases {
		keys = append(keys, k)
	}
	slices.Sort(keys)

	raw := make([]byte, len(keys)*20)
	for i, alias := range keys {
		u, err := compiler.ParseUUID(aliases[alias])
		if err != nil {
			return nil, fmt.Errorf("alias %d: %w", alias, err)
		}
		off := i * 20
		binary.BigEndian.PutUint32(raw[off:off+4], alias)
		copy(raw[off+4:off+20], u[:])
	}

	var buf bytes.Buffer
	zw := gzip.NewWriter(&buf)
	if _, err := zw.Write(raw); err != nil {
		return nil, err
	}
	if err := zw.Close(); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

// DecodeAliasesGz decodes the gzipped 20-byte-record ALIASES blob.
func DecodeAliasesGz(gz []byte) (map[uint32]string, error) {
	out := make(map[uint32]string)
	if len(gz) == 0 {
		return out, nil
	}
	zr, err := gzip.NewReader(bytes.NewReader(gz))
	if err != nil {
		return nil, err
	}
	defer zr.Close()
	raw, err := io.ReadAll(io.LimitReader(zr, 4*1024*1024))
	if err != nil {
		return nil, err
	}
	if len(raw)%20 != 0 {
		return nil, fmt.Errorf("corrupt aliases blob length %d (not multiple of 20)", len(raw))
	}
	for off := 0; off < len(raw); off += 20 {
		alias := binary.BigEndian.Uint32(raw[off : off+4])
		u, err := compiler.ParseUUIDBytes(raw[off+4 : off+20])
		if err != nil {
			return nil, err
		}
		out[alias] = u.String()
	}
	return out, nil
}

func nowRFC3339() string {
	return time.Now().UTC().Format(time.RFC3339)
}
