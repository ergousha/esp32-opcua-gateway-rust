package iot

import (
	"bytes"
	"compress/gzip"
	"context"
	"testing"
	"time"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/ingest"
)

type mapAliases map[uint32]string

func (m mapAliases) GetAliases(_ context.Context, _, _ string) (map[uint32]string, error) {
	return m, nil
}

func TestLocalTelemetryHandleAndArchiveRoundTrip(t *testing.T) {
	dir := t.TempDir()
	dec := ingest.NewDecoder(mapAliases{
		1: "01950000-0000-7000-8000-000000000001",
	})
	cli := &LocalMQTTClient{
		decoder:      dec,
		archiveDir:   dir,
		tenantID:     "default",
		shadows:      make(map[string]*localShadowDoc),
		telemetry:    make(map[string]*localTelemetryBuf),
		publishedVer: make(map[string]map[uint32]struct{}),
		knownThings:  make(map[string]struct{}),
	}

	var gz bytes.Buffer
	zw := gzip.NewWriter(&gz)
	_, _ = zw.Write([]byte(`{"t":1753660800000,"v":1,"d":[[1,-50,42.5]]}`))
	_ = zw.Close()

	cli.handleTelemetry("local-gw", "$aws/rules/gateway_opcua_telemetry_ingest/local-gw", gz.Bytes())

	snap, err := cli.GetTelemetry(context.Background(), "local-gw", 50)
	if err != nil {
		t.Fatalf("GetTelemetry: %v", err)
	}
	if snap.BatchesTotal != 1 || snap.RowsTotal != 1 || len(snap.Rows) != 1 {
		t.Fatalf("unexpected telemetry snapshot: %+v", snap)
	}
	if snap.Rows[0].TagUUID != "01950000-0000-7000-8000-000000000001" || snap.Rows[0].TsMs != 1753660799950 {
		t.Fatalf("unexpected enriched row: %+v", snap.Rows[0])
	}

	archives, err := cli.ListArchives(context.Background(), "local-gw", time.Now().Add(-time.Hour), time.Now().Add(time.Hour), "http://localhost:8080")
	if err != nil {
		t.Fatalf("ListArchives: %v", err)
	}
	if len(archives) != 1 {
		t.Fatalf("expected 1 local archive chunk, got %d", len(archives))
	}
	rawArchive, err := cli.ReadLocalArchive(context.Background(), "local-gw", archives[0].Key)
	if err != nil || len(rawArchive) < 2 || rawArchive[0] != 0x1f || rawArchive[1] != 0x8b {
		t.Fatalf("expected valid gzip archive, err=%v len=%d", err, len(rawArchive))
	}

	// Verify prune window tracks v <= current-2.
	if p := cli.collectPruneVersions("local-gw", 1); len(p) != 0 {
		t.Fatalf("v1 should not prune anything: %v", p)
	}
	if p := cli.collectPruneVersions("local-gw", 2); len(p) != 0 {
		t.Fatalf("v2 should not prune anything: %v", p)
	}
	if p := cli.collectPruneVersions("local-gw", 3); len(p) != 1 || p[0] != 1 {
		t.Fatalf("v3 should prune v1, got %v", p)
	}
}

func TestLocalShadowPersistsDesiredAcrossRestart(t *testing.T) {
	shadowFile := t.TempDir() + "/shadows.json"
	cli1 := &LocalMQTTClient{
		shadowFile:   shadowFile,
		tenantID:     "default",
		shadows:      make(map[string]*localShadowDoc),
		telemetry:    make(map[string]*localTelemetryBuf),
		publishedVer: make(map[string]map[uint32]struct{}),
		knownThings:  make(map[string]struct{}),
	}
	if err := cli1.UpdateDesired(context.Background(), "local-gw", map[string]any{"enabled": false}); err != nil {
		t.Fatalf("UpdateDesired: %v", err)
	}
	if err := cli1.SetLocalPlatformTelemetry(context.Background(), "local-gw", false); err != nil {
		t.Fatalf("SetLocalPlatformTelemetry: %v", err)
	}

	// Simulate gateway-api restart with fresh in-memory state loading from shadowFile.
	cli2 := &LocalMQTTClient{
		shadowFile:   shadowFile,
		tenantID:     "default",
		shadows:      make(map[string]*localShadowDoc),
		telemetry:    make(map[string]*localTelemetryBuf),
		publishedVer: make(map[string]map[uint32]struct{}),
		knownThings:  make(map[string]struct{}),
	}
	if err := cli2.loadShadows(); err != nil {
		t.Fatalf("loadShadows: %v", err)
	}
	st, err := cli2.GetShadow(context.Background(), "local-gw")
	if err != nil {
		t.Fatalf("GetShadow: %v", err)
	}
	if string(st.Desired) != `{"enabled":false}` {
		t.Fatalf("desired shadow not restored across restart: %s", string(st.Desired))
	}
	if st.PlatformTelemetryEnabled == nil || *st.PlatformTelemetryEnabled {
		t.Fatalf("platform telemetry flag not restored: %v", st.PlatformTelemetryEnabled)
	}
}
