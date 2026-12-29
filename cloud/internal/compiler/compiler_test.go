package compiler

import (
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

type goldenFile struct {
	Valid []struct {
		Name               string          `json:"name"`
		Thing              string          `json:"thing"`
		Version            uint32          `json:"version"`
		Limits             DeviceLimits    `json:"limits"`
		Instance           InstanceConfig  `json:"instance"`
		Telemetry          TelemetryConfig `json:"telemetry"`
		Tags               []TagConfig     `json:"tags"`
		ExpectedBundleJSON string          `json:"expected_bundle_json"`
		ExpectedSHA256     string          `json:"expected_sha256"`
	} `json:"valid"`
	InvalidBundles []struct {
		Name       string `json:"name"`
		NS         uint16 `json:"ns"`
		IDType     string `json:"id_type"`
		BundleJSON string `json:"bundle_json"`
	} `json:"invalid_bundles"`
	InvalidTopics []string `json:"invalid_topics"`
}

func TestGoldenBundlesMatchRustContract(t *testing.T) {
	path := filepath.Join("..", "..", "..", "testdata", "golden_bundles.json")
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read golden file: %v", err)
	}
	var g goldenFile
	if err := json.Unmarshal(raw, &g); err != nil {
		t.Fatalf("parse golden file: %v", err)
	}
	if len(g.Valid) == 0 {
		t.Fatal("expected at least one valid golden case")
	}

	for _, tc := range g.Valid {
		t.Run(tc.Name, func(t *testing.T) {
			cfg := GatewayConfig{
				TenantID:  "default",
				Thing:     tc.Thing,
				Enabled:   true,
				Instance:  tc.Instance,
				Telemetry: tc.Telemetry,
				Tags:      tc.Tags,
			}
			res, err := Compile(cfg, tc.Version, tc.Limits)
			if err != nil {
				t.Fatalf("Compile failed: %v", err)
			}
			if string(res.BundleJSON) != tc.ExpectedBundleJSON {
				t.Fatalf("bundle JSON mismatch:\ngot:  %s\nwant: %s", string(res.BundleJSON), tc.ExpectedBundleJSON)
			}
			if res.SHA256 != tc.ExpectedSHA256 {
				t.Fatalf("sha256 mismatch:\ngot:  %s\nwant: %s", res.SHA256, tc.ExpectedSHA256)
			}
			if res.Desired.Cfg.SHA256 != tc.ExpectedSHA256 {
				t.Fatalf("desired cfg.sha256 mismatch: %s", res.Desired.Cfg.SHA256)
			}
			if res.Desired.Cfg.V != tc.Version {
				t.Fatalf("desired cfg.v=%d, want %d", res.Desired.Cfg.V, tc.Version)
			}
		})
	}

	for _, topic := range g.InvalidTopics {
		if err := ValidateTopic(topic); err == nil {
			t.Errorf("expected ValidateTopic(%q) to fail", topic)
		}
	}
}

func TestUUIDv7MonotonicAndEncodings(t *testing.T) {
	var prev UUID
	for i := range 200 {
		u, err := NewUUIDv7()
		if err != nil {
			t.Fatalf("NewUUIDv7[%d]: %v", i, err)
		}
		if u.Version() != 7 {
			t.Fatalf("expected version 7, got %d", u.Version())
		}
		if (u[8] & 0xc0) != 0x80 {
			t.Fatalf("expected RFC 9562 variant bits, got %02x", u[8])
		}
		s := u.String()
		parsed, err := ParseUUID(s)
		if err != nil || parsed != u {
			t.Fatalf("round-trip ParseUUID(%q) failed: %v", s, err)
		}
		b32 := u.CrockfordBase32()
		if len(b32) != 26 {
			t.Fatalf("expected 26-char Crockford Base32, got %q", b32)
		}
		if i > 0 && u.String() <= prev.String() {
			t.Fatalf("UUIDv7 not strictly monotonic: %s <= %s", u.String(), prev.String())
		}
		prev = u
	}
}

func TestCompileValidationEdgeCases(t *testing.T) {
	base := DefaultConfig("default", "gw-1", true)
	base.Tags = []TagConfig{{
		TagUUID:    "01950000-0000-7000-8000-000000000001",
		Alias:      1,
		Address:    "Motor.Temp",
		ScanRateMs: 1000,
		DataType:   "Double",
		Enabled:    true,
	}}

	// Valid baseline.
	if _, err := Compile(base, 1, DefaultLimits()); err != nil {
		t.Fatalf("baseline compile failed: %v", err)
	}

	// Non-numeric tag with positive deadband must be blocked on compile.
	bad := base
	db := 0.5
	bad.Tags = []TagConfig{{
		TagUUID:    "01950000-0000-7000-8000-000000000001",
		Alias:      1,
		Address:    "Motor.Run",
		ScanRateMs: 1000,
		Deadband:   &db,
		DataType:   "Boolean",
		Enabled:    true,
	}}
	if _, err := Compile(bad, 1, DefaultLimits()); err == nil {
		t.Fatal("expected error when deadband > 0 on Boolean tag")
	}

	// Negative / NaN deadband rejected.
	neg := -0.1
	nan := math.NaN()
	for _, badDB := range []*float64{&neg, &nan} {
		if _, err := CanonicalDeadband(badDB); err == nil {
			t.Errorf("expected CanonicalDeadband(%v) error", *badDB)
		}
	}

	// Security other than None rejected.
	sec := base
	sec.Instance.SecPolicy = "Basic256Sha256"
	if _, err := Compile(sec, 1, DefaultLimits()); err == nil {
		t.Fatal("expected error for non-None sec_policy")
	}

	// Basic Ingest topic accepted.
	bi := base
	bi.Telemetry.Topic = "$aws/rules/gateway_opcua_telemetry_ingest/gw-1"
	res, err := Compile(bi, 1, DefaultLimits())
	if err != nil {
		t.Fatalf("expected Basic Ingest topic to succeed: %v", err)
	}
	if !res.CostEstimate.BasicIngest || res.CostEstimate.FirehoseUnitsPerMsg != 1 {
		t.Fatalf("unexpected cost estimate: %+v", res.CostEstimate)
	}
}

func TestIdentityPreservingImportAndExport(t *testing.T) {
	base := DefaultConfig("default", "local-gw", true)
	csv1 := strings.Join([]string{
		"tag_uuid,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description",
		",Temp1,1000,0.5,s,Double,Temperature 1,C,Zone 1",
		",PumpOn,5000,,s,Boolean,Pump Running,,Status",
	}, "\n")

	rows1, errs1, err := ParseImportPayload([]byte(csv1), "csv")
	if err != nil || len(errs1) > 0 {
		t.Fatalf("parse csv1: err=%v rowErrs=%v", err, errs1)
	}
	res1 := ApplyImport(base, rows1, errs1, ImportReplace, false, DefaultLimits())
	if len(res1.Errors) > 0 {
		t.Fatalf("import1 errors: %+v", res1.Errors)
	}
	if res1.NewTags != 2 || res1.TotalTags != 2 || res1.Config.NextAlias != 3 {
		t.Fatalf("unexpected import1 result: %+v", res1)
	}
	tempUUID := res1.Config.Tags[0].TagUUID
	tempAlias := res1.Config.Tags[0].Alias

	// Rename Temp1 -> Temp1_Renamed keeping its tag_uuid, and match PumpOn by address, plus add a new tag.
	csv2 := strings.Join([]string{
		"tag_uuid,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description",
		tempUUID + ",Temp1_Renamed,2000,0.25,s,Double,Temperature 1 Renamed,C,Zone 1",
		",PumpOn,5000,,s,Boolean,Pump Running,,Status",
		",Pressure1,1000,0.1,s,Float,Pressure,bar,Line",
	}, "\n")
	rows2, errs2, err := ParseImportPayload([]byte(csv2), "csv")
	if err != nil {
		t.Fatalf("parse csv2: %v", err)
	}
	res2 := ApplyImport(res1.Config, rows2, errs2, ImportReplace, false, DefaultLimits())
	if len(res2.Errors) > 0 {
		t.Fatalf("import2 errors: %+v", res2.Errors)
	}
	if res2.PreservedByUUID != 1 || res2.PreservedByAddr != 1 || res2.NewTags != 1 {
		t.Fatalf("unexpected preservation counts: %+v", res2)
	}
	if res2.Config.Tags[0].TagUUID != tempUUID || res2.Config.Tags[0].Alias != tempAlias || res2.Config.Tags[0].Address != "Temp1_Renamed" {
		t.Fatalf("renamed tag lost identity: %+v", res2.Config.Tags[0])
	}
	if res2.Config.Tags[2].Alias != 3 || res2.Config.NextAlias != 4 {
		t.Fatalf("expected monotonic alias=3 next=4, got alias=%d next=%d", res2.Config.Tags[2].Alias, res2.Config.NextAlias)
	}

	// Round-trip CSV export keeps tag_uuid and alias.
	exported, err := ExportCSV(res2.Config.Tags)
	if err != nil {
		t.Fatalf("ExportCSV: %v", err)
	}
	if !strings.Contains(string(exported), tempUUID+",1,Temp1_Renamed") {
		t.Fatalf("exported CSV missing preserved identity:\n%s", string(exported))
	}
}
