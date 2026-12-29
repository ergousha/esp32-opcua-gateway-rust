package ingest

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"sync"
)

// MaxDecompressedBytes guards against gzip bombs inside telemetry batches.
const MaxDecompressedBytes = 256 * 1024

// MaxRowsPerBatch caps rows decoded from a single telemetry batch (firmware
// batch_max_items is <= 2,000), preventing pathological 30k-row payloads from
// expanding past Lambda's 6 MB Firehose transform response limit.
const MaxRowsPerBatch = 4000

// AliasLookup loads the (alias_u32 -> tag_uuid) map for a (tenant_id, thing).
type AliasLookup interface {
	GetAliases(ctx context.Context, tenantID, thing string) (map[uint32]string, error)
}

// RawBatch matches gateway_core::batcher::Batch wire format:
// {"t":<batch_ts_ms>,"v":<cfg_v>,"d":[[alias_u32,dt_ms,value(,status)],...]}.
type RawBatch struct {
	T int64             `json:"t"`
	V uint32            `json:"v"`
	D []json.RawMessage `json:"d"`
}

// EnrichedRow is the canonical NDJSON output row shared between local E2E,
// gateway-ingest (Firehose Transform Lambda), S3 archives, and the Web UI.
type EnrichedRow struct {
	TenantID  string `json:"tenant_id"`
	Thing     string `json:"thing"`
	TagUUID   string `json:"tag_uuid,omitempty"`
	Alias     uint32 `json:"alias"`
	CfgV      uint32 `json:"cfg_v"`
	BatchTsMs int64  `json:"batch_ts_ms"`
	TsMs      int64  `json:"ts_ms"`
	RxTsMs    int64  `json:"rx_ts_ms"`
	Value     any    `json:"value"`
	Status    uint32 `json:"status"`
}

// DecodeResult captures both the enriched rows and compression telemetry stats.
type DecodeResult struct {
	CfgV      uint32
	BatchTsMs int64
	WireBytes int
	RawBytes  int
	Rows      []EnrichedRow
}

// Decoder gunzips dt_ms delta-encoded telemetry batches and resolves wire
// aliases to canonical UUIDv7 tag identities using a per-(tenant, thing) cache.
type Decoder struct {
	lookup AliasLookup
	maxOut int64

	mu    sync.RWMutex
	cache map[string]map[uint32]string
}

// NewDecoder constructs a Decoder backed by lookup (may be nil if alias
// resolution is skipped).
func NewDecoder(lookup AliasLookup) *Decoder {
	return &Decoder{
		lookup: lookup,
		maxOut: MaxDecompressedBytes,
		cache:  make(map[string]map[uint32]string),
	}
}

// Invalidate drops cached aliases for (tenantID, thing).
func (d *Decoder) Invalidate(tenantID, thing string) {
	d.mu.Lock()
	delete(d.cache, cacheKey(tenantID, thing))
	d.mu.Unlock()
}

func cacheKey(tenantID, thing string) string {
	return tenantID + "\x00" + thing
}

// DecompressGzip decompresses an RFC 1952 gzip payload enforcing maxOut bytes.
func DecompressGzip(payload []byte, maxOut int64) ([]byte, error) {
	if len(payload) < 2 || payload[0] != 0x1f || payload[1] != 0x8b {
		return nil, errors.New("payload is not RFC 1952 gzip (missing 0x1f 0x8b magic)")
	}
	zr, err := gzip.NewReader(bytes.NewReader(payload))
	if err != nil {
		return nil, fmt.Errorf("opening gzip stream: %w", err)
	}
	defer zr.Close()

	limited := io.LimitReader(zr, maxOut+1)
	raw, err := io.ReadAll(limited)
	if err != nil {
		return nil, fmt.Errorf("decompressing gzip stream: %w", err)
	}
	if int64(len(raw)) > maxOut {
		return nil, fmt.Errorf("decompressed payload exceeds %d B limit", maxOut)
	}
	return raw, nil
}

// DecodeGzipBatch gunzips a telemetry batch, reconstructs ts_ms = batch.t + dt_ms,
// and resolves alias -> tag_uuid (refreshing the alias cache once on cache miss).
func (d *Decoder) DecodeGzipBatch(ctx context.Context, tenantID, thing string, gzipPayload []byte, rxTsMs int64) (DecodeResult, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	raw, err := DecompressGzip(gzipPayload, d.maxOut)
	if err != nil {
		return DecodeResult{}, err
	}

	var batch RawBatch
	if err := json.Unmarshal(raw, &batch); err != nil {
		return DecodeResult{}, fmt.Errorf("unmarshaling batch JSON: %w", err)
	}
	if batch.V == 0 && len(batch.D) == 0 && batch.T == 0 {
		return DecodeResult{}, errors.New("empty or invalid batch envelope")
	}
	if len(batch.D) > MaxRowsPerBatch {
		return DecodeResult{}, fmt.Errorf("batch contains %d rows, exceeding %d row limit", len(batch.D), MaxRowsPerBatch)
	}

	aliases := d.cachedAliases(tenantID, thing)
	refreshed := false

	rows := make([]EnrichedRow, 0, len(batch.D))
	for i, rawRow := range batch.D {
		var tuple []json.RawMessage
		if err := json.Unmarshal(rawRow, &tuple); err != nil {
			return DecodeResult{}, fmt.Errorf("row %d: not an array: %w", i, err)
		}
		if len(tuple) < 3 || len(tuple) > 4 {
			return DecodeResult{}, fmt.Errorf("row %d: expected 3 or 4 elements, got %d", i, len(tuple))
		}

		var alias uint32
		if err := json.Unmarshal(tuple[0], &alias); err != nil || alias == 0 {
			return DecodeResult{}, fmt.Errorf("row %d: invalid alias %s", i, string(tuple[0]))
		}
		var dtMs int64
		if err := json.Unmarshal(tuple[1], &dtMs); err != nil {
			return DecodeResult{}, fmt.Errorf("row %d: invalid dt_ms %s", i, string(tuple[1]))
		}
		var val any
		dec := json.NewDecoder(bytes.NewReader(tuple[2]))
		dec.UseNumber()
		if err := dec.Decode(&val); err != nil {
			return DecodeResult{}, fmt.Errorf("row %d: invalid value: %w", i, err)
		}
		if num, ok := val.(json.Number); ok {
			if iv, err := num.Int64(); err == nil {
				val = iv
			} else if fv, err := num.Float64(); err == nil {
				val = fv
			}
		}

		var status uint32
		if len(tuple) == 4 {
			if err := json.Unmarshal(tuple[3], &status); err != nil {
				return DecodeResult{}, fmt.Errorf("row %d: invalid status %s", i, string(tuple[3]))
			}
		}

		tagUUID := aliases[alias]
		if tagUUID == "" && d.lookup != nil && !refreshed {
			fresh, err := d.refreshAliases(ctx, tenantID, thing)
			if err != nil {
				return DecodeResult{}, fmt.Errorf("looking up aliases for %s/%s: %w", tenantID, thing, err)
			}
			aliases = fresh
			tagUUID = aliases[alias]
			refreshed = true
		}

		rows = append(rows, EnrichedRow{
			TenantID:  tenantID,
			Thing:     thing,
			TagUUID:   tagUUID,
			Alias:     alias,
			CfgV:      batch.V,
			BatchTsMs: batch.T,
			TsMs:      batch.T + dtMs,
			RxTsMs:    rxTsMs,
			Value:     val,
			Status:    status,
		})
	}

	return DecodeResult{
		CfgV:      batch.V,
		BatchTsMs: batch.T,
		WireBytes: len(gzipPayload),
		RawBytes:  len(raw),
		Rows:      rows,
	}, nil
}

func (d *Decoder) cachedAliases(tenantID, thing string) map[uint32]string {
	d.mu.RLock()
	m := d.cache[cacheKey(tenantID, thing)]
	d.mu.RUnlock()
	if m == nil {
		return map[uint32]string{}
	}
	return m
}

func (d *Decoder) refreshAliases(ctx context.Context, tenantID, thing string) (map[uint32]string, error) {
	m, err := d.lookup.GetAliases(ctx, tenantID, thing)
	if err != nil {
		return nil, err
	}
	if m == nil {
		m = map[uint32]string{}
	}
	d.mu.Lock()
	d.cache[cacheKey(tenantID, thing)] = m
	d.mu.Unlock()
	return m, nil
}

// MarshalNDJSON serializes rows as newline-delimited JSON (each line ending in '\n').
func MarshalNDJSON(rows []EnrichedRow) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	for _, r := range rows {
		if err := enc.Encode(r); err != nil {
			return nil, err
		}
	}
	return buf.Bytes(), nil
}
