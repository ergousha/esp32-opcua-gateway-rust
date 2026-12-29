package ingest

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"strings"
	"testing"
)

type stubAliases struct {
	calls int
	maps  []map[uint32]string
}

func (s *stubAliases) GetAliases(_ context.Context, _, _ string) (map[uint32]string, error) {
	idx := s.calls
	if idx >= len(s.maps) {
		idx = len(s.maps) - 1
	}
	s.calls++
	return s.maps[idx], nil
}

func gzipBytes(t *testing.T, data []byte) []byte {
	t.Helper()
	var buf bytes.Buffer
	zw := gzip.NewWriter(&buf)
	if _, err := zw.Write(data); err != nil {
		t.Fatalf("gzip write: %v", err)
	}
	if err := zw.Close(); err != nil {
		t.Fatalf("gzip close: %v", err)
	}
	return buf.Bytes()
}

func TestDecodeGzipBatchReconstructsTimestampsAndResolvesAliases(t *testing.T) {
	lookup := &stubAliases{
		maps: []map[uint32]string{
			{1: "01950000-0000-7000-8000-000000000001"},
			{
				1: "01950000-0000-7000-8000-000000000001",
				2: "01950000-0000-7000-8000-000000000002",
			},
		},
	}
	dec := NewDecoder(lookup)

	raw1 := []byte(`{"t":1753660800000,"v":7,"d":[[1,-129,23.5],[1,0,true]]}`)
	res1, err := dec.DecodeGzipBatch(context.Background(), "default", "gw-1", gzipBytes(t, raw1), 1753660801000)
	if err != nil {
		t.Fatalf("DecodeGzipBatch 1: %v", err)
	}
	if len(res1.Rows) != 2 {
		t.Fatalf("got %d rows, want 2", len(res1.Rows))
	}
	if res1.Rows[0].TsMs != 1753660799871 || res1.Rows[0].TagUUID != "01950000-0000-7000-8000-000000000001" {
		t.Fatalf("unexpected row 0: %+v", res1.Rows[0])
	}
	if lookup.calls != 1 {
		t.Fatalf("expected 1 alias lookup, got %d", lookup.calls)
	}

	// Second batch introduces alias 2 -> triggers cache refresh once.
	raw2 := []byte(`{"t":1753660810000,"v":8,"d":[[2,50,"RUN",2153775104]]}`)
	res2, err := dec.DecodeGzipBatch(context.Background(), "default", "gw-1", gzipBytes(t, raw2), 1753660810100)
	if err != nil {
		t.Fatalf("DecodeGzipBatch 2: %v", err)
	}
	if lookup.calls != 2 {
		t.Fatalf("expected cache refresh on miss (2 calls), got %d", lookup.calls)
	}
	if res2.Rows[0].TsMs != 1753660810050 || res2.Rows[0].Status != 2153775104 || res2.Rows[0].TagUUID != "01950000-0000-7000-8000-000000000002" {
		t.Fatalf("unexpected row from batch 2: %+v", res2.Rows[0])
	}

	ndjson, err := MarshalNDJSON(res2.Rows)
	if err != nil {
		t.Fatalf("MarshalNDJSON: %v", err)
	}
	var parsed EnrichedRow
	if err := json.Unmarshal(bytes.TrimSpace(ndjson), &parsed); err != nil {
		t.Fatalf("unmarshal NDJSON: %v", err)
	}
	if parsed.TagUUID != "01950000-0000-7000-8000-000000000002" || parsed.CfgV != 8 {
		t.Fatalf("round-trip NDJSON mismatch: %+v", parsed)
	}
}

func TestDecompressGzipRejectsZipBombAndNonGzip(t *testing.T) {
	if _, err := DecompressGzip([]byte(`{"t":1,"v":1,"d":[]}`), MaxDecompressedBytes); err == nil {
		t.Fatal("expected non-gzip payload to fail")
	}

	big := []byte(strings.Repeat("A", MaxDecompressedBytes+1024))
	gz := gzipBytes(t, big)
	if _, err := DecompressGzip(gz, MaxDecompressedBytes); err == nil {
		t.Fatal("expected oversized decompressed payload to fail")
	}
}

type errAliases struct{}

func (errAliases) GetAliases(_ context.Context, _, _ string) (map[uint32]string, error) {
	return nil, context.DeadlineExceeded
}

func TestDecodeGzipBatchPropagatesAliasLookupError(t *testing.T) {
	dec := NewDecoder(errAliases{})
	raw := []byte(`{"t":1753660800000,"v":1,"d":[[1,0,42.0]]}`)
	if _, err := dec.DecodeGzipBatch(context.Background(), "default", "gw-1", gzipBytes(t, raw), 1753660800100); err == nil {
		t.Fatal("expected DecodeGzipBatch to propagate alias lookup error")
	}
}

func TestDecodeGzipBatchRejectsExcessiveRowCount(t *testing.T) {
	dec := NewDecoder(nil)
	var buf bytes.Buffer
	buf.WriteString(`{"t":1753660800000,"v":1,"d":[`)
	for i := range MaxRowsPerBatch + 1 {
		if i > 0 {
			buf.WriteByte(',')
		}
		buf.WriteString(`[1,0,1]`)
	}
	buf.WriteString(`]}`)
	if _, err := dec.DecodeGzipBatch(context.Background(), "default", "gw-1", gzipBytes(t, buf.Bytes()), 1753660800100); err == nil {
		t.Fatalf("expected error for > %d rows", MaxRowsPerBatch)
	}
}
