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

func TestImportTwoPassRenameAndReuseOldAddress(t *testing.T) {
	base := DefaultConfig("default", "local-gw", true)
	uA := "01950000-0000-7000-8000-00000000000a"
	base.Tags = []TagConfig{{
		TagUUID:    uA,
		Alias:      1,
		Address:    "X",
		ScanRateMs: 1000,
		Enabled:    true,
	}}
	base.NextAlias = 2

	csvBody := "tag_uuid,address,scan_rate_ms\n" + uA + ",Y,1000\n,X,2000\n"
	rows, errs, err := ParseImportPayload([]byte(csvBody), "csv")
	if err != nil || len(errs) > 0 {
		t.Fatalf("parse: err=%v errs=%v", err, errs)
	}

	for _, mode := range []ImportMode{ImportMerge, ImportReplace} {
		res := ApplyImport(base, rows, errs, mode, false, DefaultLimits())
		if len(res.Errors) > 0 {
			t.Fatalf("mode=%s unexpected errors: %+v", mode, res.Errors)
		}
		if res.TotalTags != 2 || res.PreservedByUUID != 1 || res.NewTags != 1 || res.PreservedByAddr != 0 {
			t.Fatalf("mode=%s unexpected counts: %+v", mode, res)
		}
		var tagA, tagNew *TagConfig
		for i := range res.Config.Tags {
			if res.Config.Tags[i].TagUUID == uA {
				tagA = &res.Config.Tags[i]
			} else {
				tagNew = &res.Config.Tags[i]
			}
		}
		if tagA == nil || tagA.Address != "Y" || tagA.Alias != 1 {
			t.Fatalf("mode=%s expected tag A renamed to Y keeping alias 1, got %+v", mode, tagA)
		}
		if tagNew == nil || tagNew.Address != "X" || tagNew.Alias != 2 {
			t.Fatalf("mode=%s expected new tag at X with alias 2, got %+v", mode, tagNew)
		}
	}
}

func TestImportPreservesOmittedColumnsAndChecksNamespace(t *testing.T) {
	base := DefaultConfig("default", "local-gw", true)
	base.Instance.NS = 2
	db := 0.5
	u1 := "01950000-0000-7000-8000-000000000001"
	base.Tags = []TagConfig{{
		TagUUID:    u1,
		Alias:      1,
		Address:    "Motor.Temp",
		ScanRateMs: 5000,
		Deadband:   &db,
		DataType:   "Double",
		Label:      "Motor Temperature",
		Unit:       "C",
		Enabled:    false,
	}}
	base.NextAlias = 2

	// CSV with only `address` column must keep disabled state, 5000 ms scan rate, deadband, label, unit, data_type.
	rows, errs, err := ParseImportPayload([]byte("address\nMotor.Temp\n"), "csv")
	if err != nil || len(errs) > 0 {
		t.Fatalf("parse: %v %v", err, errs)
	}
	res := ApplyImport(base, rows, errs, ImportMerge, false, DefaultLimits())
	if len(res.Errors) > 0 {
		t.Fatalf("unexpected errors: %+v", res.Errors)
	}
	got := res.Config.Tags[0]
	if got.Enabled || got.ScanRateMs != 5000 || got.Deadband == nil || *got.Deadband != 0.5 || got.Label != "Motor Temperature" || got.Unit != "C" || got.DataType != "Double" {
		t.Fatalf("omitted columns were overwritten: %+v", got)
	}

	// JSON with wrong namespace_index must produce a row error.
	nsJSON := `[{"address":"Other.Node","namespace_index":4,"scan_rate_ms":1000}]`
	nsRows, nsErrs, err := ParseImportPayload([]byte(nsJSON), "json")
	if err != nil {
		t.Fatalf("parse ns json: %v", err)
	}
	nsRes := ApplyImport(base, nsRows, nsErrs, ImportMerge, true, DefaultLimits())
	if len(nsRes.Errors) == 0 || !strings.Contains(nsRes.Errors[0].Message, "namespace_index 4") {
		t.Fatalf("expected namespace_index mismatch error, got %+v", nsRes.Errors)
	}
}

func TestCompileExplicitNullNSURIWhenCleared(t *testing.T) {
	cfg := DefaultConfig("default", "gw-1", true)
	cfg.Instance.NSURI = ""
	cfg.Tags = []TagConfig{{
		TagUUID:    "01950000-0000-7000-8000-000000000001",
		Alias:      1,
		Address:    "Tag1",
		ScanRateMs: 1000,
		Enabled:    true,
	}}
	res, err := Compile(cfg, 1, DefaultLimits())
	if err != nil {
		t.Fatalf("Compile: %v", err)
	}
	raw, err := json.Marshal(res.Desired)
	if err != nil {
		t.Fatalf("marshal desired: %v", err)
	}
	if !strings.Contains(string(raw), `"ns_uri":null`) {
		t.Fatalf("expected explicit ns_uri:null in desired shadow, got %s", string(raw))
	}
}

func TestImportBrowseSuggestionsPreserveExistingOperatorSettings(t *testing.T) {
	base := DefaultConfig("default", "local-gw", true)
	base.Instance.NS = 2
	db := 0.5
	u1 := "01950000-0000-7000-8000-000000000001"
	base.Tags = []TagConfig{{
		TagUUID:     u1,
		Alias:       1,
		Address:     "Motor.Temp",
		ScanRateMs:  5000,
		Deadband:    &db,
		DataType:    "Double",
		Label:       "Oven Temperature",
		Unit:        "C",
		Description: "Operator note",
		Enabled:     false,
	}}
	base.NextAlias = 2

	// 1. `gateway-host browse` JSON output (auto-detected via `is_numeric` + empty `tag_uuid`).
	browseJSON := `[
		{"tag_uuid":"","address":"Motor.Temp","namespace_index":2,"scan_rate_ms":1000,"deadband":null,"id_type":"s","data_type":"Float","is_numeric":true,"label":"PLC_Node_1","unit":"degC","description":"PLC desc"},
		{"tag_uuid":"","address":"Motor.Speed","namespace_index":2,"scan_rate_ms":1000,"deadband":null,"id_type":"s","data_type":"Double","is_numeric":true,"label":"Motor Speed","unit":"rpm","description":"New tag"}
	]`
	rows, errs, err := ParseImportPayload([]byte(browseJSON), "json")
	if err != nil || len(errs) > 0 {
		t.Fatalf("parse browse json: %v %v", err, errs)
	}
	res := ApplyImportWithOptions(base, rows, errs, ImportMerge, false, DefaultLimits(), ImportOptions{})
	if len(res.Errors) > 0 {
		t.Fatalf("browse merge errors: %+v", res.Errors)
	}
	existing := res.Config.Tags[0]
	if existing.ScanRateMs != 5000 || existing.Label != "Oven Temperature" || existing.Deadband == nil || *existing.Deadband != 0.5 || existing.Enabled {
		t.Fatalf("browse JSON overwrote operator settings on existing tag: %+v", existing)
	}
	// Structural OPC UA data_type refreshed while operator metadata stayed intact.
	if existing.DataType != "Float" {
		t.Fatalf("expected structural data_type updated to Float, got %s", existing.DataType)
	}
	// Brand-new tag receives browse defaults.
	added := res.Config.Tags[1]
	if added.Address != "Motor.Speed" || added.ScanRateMs != 1000 || added.Label != "Motor Speed" || added.Alias != 2 {
		t.Fatalf("new browsed tag missing suggested defaults: %+v", added)
	}

	// 2. `gateway-host browse` CSV output (empty deadband, default 1000 ms scan rate) auto-detected without explicit flag.
	browseCSV := "tag_uuid,namespace_index,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description\n,2,Motor.Temp,1000,,s,Double,PLC_Node_1,degC,PLC desc\n"
	csvRows, csvErrs, err := ParseImportPayload([]byte(browseCSV), "csv")
	if err != nil || len(csvErrs) > 0 {
		t.Fatalf("parse browse csv: %v %v", err, csvErrs)
	}
	csvRes := ApplyImportWithOptions(base, csvRows, csvErrs, ImportMerge, false, DefaultLimits(), ImportOptions{})
	if len(csvRes.Errors) > 0 {
		t.Fatalf("browse CSV merge errors: %+v", csvRes.Errors)
	}
	gotCSV := csvRes.Config.Tags[0]
	if gotCSV.ScanRateMs != 5000 || gotCSV.Label != "Oven Temperature" || gotCSV.Deadband == nil || *gotCSV.Deadband != 0.5 || gotCSV.Enabled {
		t.Fatalf("browse CSV overwrote operator settings on existing tag: %+v", gotCSV)
	}
}
