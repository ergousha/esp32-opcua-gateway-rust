package main

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/aws/aws-lambda-go/events"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/iot"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/repo"
)

type fakeIoT struct {
	things          []string
	shadow          iot.ShadowState
	publishedTopics []string
	publishedPay    map[string][]byte
	desiredUpdates  []any
	platformEnabled bool
}

func newFakeIoT() *fakeIoT {
	en := true
	return &fakeIoT{
		things:          []string{"local-gw"},
		publishedPay:    make(map[string][]byte),
		platformEnabled: true,
		shadow: iot.ShadowState{
			PlatformTelemetryEnabled: &en,
			Reported: &iot.ReportedShadow{
				FW:    "0.6.0",
				Caps:  [2]uint32{250, 10240},
				State: "idle",
			},
		},
	}
}

func (f *fakeIoT) ListThings(context.Context) ([]string, error) { return f.things, nil }
func (f *fakeIoT) VerifyThing(_ context.Context, thing string) error {
	if thing == "" {
		return http.ErrMissingFile
	}
	return nil
}
func (f *fakeIoT) GetShadow(context.Context, string) (iot.ShadowState, error) {
	en := f.platformEnabled
	st := f.shadow
	st.PlatformTelemetryEnabled = &en
	return st, nil
}
func (f *fakeIoT) PublishBundle(_ context.Context, _ string, _ uint32, topic string, payload []byte) error {
	f.publishedTopics = append(f.publishedTopics, topic)
	f.publishedPay[topic] = append([]byte(nil), payload...)
	return nil
}
func (f *fakeIoT) UpdateDesired(_ context.Context, _ string, desired any) error {
	f.desiredUpdates = append(f.desiredUpdates, desired)
	return nil
}
func (f *fakeIoT) GetTelemetry(_ context.Context, thing string, _ int) (iot.TelemetrySnapshot, error) {
	return iot.TelemetrySnapshot{Thing: thing, Mode: "local"}, nil
}
func (f *fakeIoT) ListArchives(_ context.Context, _ string, _, _ time.Time, _ string) ([]iot.ArchiveObject, error) {
	return []iot.ArchiveObject{}, nil
}
func (f *fakeIoT) ReadLocalArchive(context.Context, string, string) ([]byte, error) {
	return nil, http.ErrMissingFile
}
func (f *fakeIoT) SetLocalPlatformTelemetry(_ context.Context, _ string, enabled bool) error {
	f.platformEnabled = enabled
	return nil
}
func (f *fakeIoT) Close() error { return nil }

func TestAPIFlowETagImportDeployDisableAndSecurity(t *testing.T) {
	r, err := repo.NewLocalRepo(filepath.Join(t.TempDir(), "state.json"))
	if err != nil {
		t.Fatalf("NewLocalRepo: %v", err)
	}
	fiot := newFakeIoT()
	api := NewAPI(APIOptions{
		LocalMode: true,
		Repo:      r,
		IoT:       fiot,
		BrowseFn: func(_ context.Context, req BrowseRequest) (BrowseResult, error) {
			return BrowseResult{
				Tags: []compiler.ImportRow{{
					Address:    "Motor.Temp",
					ScanRateMs: req.DefaultScanMs,
					DataType:   "Double",
					Label:      "Motor Temp",
				}},
				Truncated:    true,
				VisitedNodes: 100,
				FailedNodes:  2,
			}, nil
		},
	})

	// 0. Local CORS / Origin check rejects untrusted origins and accepts localhost.
	evilReq := httptest.NewRequest(http.MethodPost, "/api/things/local-gw/disable", nil)
	evilReq.Header.Set("Origin", "https://evil.example")
	rec := httptest.NewRecorder()
	api.ServeHTTP(rec, evilReq)
	if rec.Code != http.StatusForbidden || rec.Header().Get("Access-Control-Allow-Origin") != "" {
		t.Fatalf("expected 403 and no ACAO for evil origin, got code=%d acao=%q", rec.Code, rec.Header().Get("Access-Control-Allow-Origin"))
	}

	localOriginReq := httptest.NewRequest(http.MethodGet, "/healthz", nil)
	localOriginReq.Header.Set("Origin", "http://localhost:3000")
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, localOriginReq)
	if rec.Code != http.StatusOK || rec.Header().Get("Access-Control-Allow-Origin") != "http://localhost:3000" {
		t.Fatalf("expected localhost origin allowed, got code=%d acao=%q", rec.Code, rec.Header().Get("Access-Control-Allow-Origin"))
	}

	// 1. GET initial config -> ETag "rev-0"
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/things/local-gw/config", nil))
	if rec.Code != http.StatusOK || rec.Header().Get("ETag") != `"rev-0"` {
		t.Fatalf("GET config: code=%d etag=%q body=%s", rec.Code, rec.Header().Get("ETag"), rec.Body.String())
	}

	// 2. Local browse returns structured truncated/failed_nodes report.
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, httptest.NewRequest(http.MethodPost, "/api/things/local-gw/browse",
		strings.NewReader(`{"endpoint":"opc.tcp://opcua-test-server:4855/ergousha/test"}`)))
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), `"truncated":true`) || !strings.Contains(rec.Body.String(), `"failed_nodes":2`) {
		t.Fatalf("POST browse: code=%d body=%s", rec.Code, rec.Body.String())
	}

	// 3. Import persist with rev-0 -> rev-1.
	csvBody := "address,scan_rate_ms,deadband,id_type,data_type,label,unit,description\nTemp1,1000,0.5,s,Double,Temp 1,C,Zone 1\nRun1,5000,,s,Boolean,Run,,Status\n"
	req := httptest.NewRequest(http.MethodPost, "/api/things/local-gw/import?mode=replace", strings.NewReader(csvBody))
	req.Header.Set("If-Match", `"rev-0"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Header().Get("ETag") != `"rev-1"` {
		t.Fatalf("import persist: code=%d etag=%q body=%s", rec.Code, rec.Header().Get("ETag"), rec.Body.String())
	}

	// 4. PUT /config must never allow hijacking an existing alias or setting arbitrary aliases on new tags.
	cur, err := r.GetCurrent(context.Background(), "default", "local-gw")
	if err != nil {
		t.Fatalf("GetCurrent: %v", err)
	}
	hijackCfg := cur.Config
	// Try to assign existing alias 1 to a brand-new UUID -> must fail 400.
	newUUID, _ := compiler.NewUUIDv7()
	hijackCfg.Tags = append(hijackCfg.Tags, compiler.TagConfig{
		TagUUID:    newUUID.String(),
		Alias:      1,
		Address:    "Hijack",
		ScanRateMs: 1000,
		Enabled:    true,
	})
	hijackBody, _ := json.Marshal(hijackCfg)
	req = httptest.NewRequest(http.MethodPut, "/api/things/local-gw/config", bytes.NewReader(hijackBody))
	req.Header.Set("If-Match", `"rev-1"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 on alias hijack, got %d body=%s", rec.Code, rec.Body.String())
	}

	// Blank UUID with client-supplied alias=1 must ignore alias=1 and allocate alias=3.
	newTagCfg := cur.Config
	newTagCfg.Tags = append(newTagCfg.Tags, compiler.TagConfig{
		TagUUID:    "",
		Alias:      1,
		Address:    "FreshTag",
		ScanRateMs: 1000,
		Enabled:    true,
	})
	newTagBody, _ := json.Marshal(newTagCfg)
	req = httptest.NewRequest(http.MethodPut, "/api/things/local-gw/config", bytes.NewReader(newTagBody))
	req.Header.Set("If-Match", `"rev-1"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Header().Get("ETag") != `"rev-2"` {
		t.Fatalf("PUT new tag: code=%d etag=%q body=%s", rec.Code, rec.Header().Get("ETag"), rec.Body.String())
	}
	var putResp struct {
		Config compiler.GatewayConfig `json:"config"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &putResp)
	if putResp.Config.Tags[2].Alias != 3 {
		t.Fatalf("expected server-allocated alias 3 for new tag, got %d", putResp.Config.Tags[2].Alias)
	}

	// 5. Deploy with current ETag "rev-2" -> v1.
	req = httptest.NewRequest(http.MethodPost, "/api/things/local-gw/deploy", nil)
	req.Header.Set("If-Match", `"rev-2"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Header().Get("ETag") != `"rev-3"` {
		t.Fatalf("deploy v1: code=%d etag=%q body=%s", rec.Code, rec.Header().Get("ETag"), rec.Body.String())
	}
	desiredCountBeforeDisable := len(fiot.desiredUpdates)

	// 6. Stale If-Match on /disable must return 412 AND NOT call UpdateDesired!
	req = httptest.NewRequest(http.MethodPost, "/api/things/local-gw/disable", nil)
	req.Header.Set("If-Match", `"rev-1"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusPreconditionFailed {
		t.Fatalf("expected 412 on stale disable, got %d body=%s", rec.Code, rec.Body.String())
	}
	if len(fiot.desiredUpdates) != desiredCountBeforeDisable {
		t.Fatalf("stale disable must not call UpdateDesired; calls went from %d to %d", desiredCountBeforeDisable, len(fiot.desiredUpdates))
	}

	// 7. Valid /disable with current ETag "rev-3" persists enabled=false and updates shadow.
	req = httptest.NewRequest(http.MethodPost, "/api/things/local-gw/disable", nil)
	req.Header.Set("If-Match", `"rev-3"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Header().Get("ETag") != `"rev-4"` {
		t.Fatalf("disable: code=%d etag=%q body=%s", rec.Code, rec.Header().Get("ETag"), rec.Body.String())
	}
	lastDesired, _ := json.Marshal(fiot.desiredUpdates[len(fiot.desiredUpdates)-1])
	if string(lastDesired) != `{"enabled":false}` {
		t.Fatalf("expected minimal disable desired, got %s", string(lastDesired))
	}
}

func TestFailClosedAWSRBACAndRoleParsing(t *testing.T) {
	// parseRoleList accepts JSON arrays (platform format) and CSV, rejects empty required or malformed.
	owners, err := parseRoleList(`["esp32-ztp-portal-owner"]`, true)
	if err != nil || len(owners) != 1 || owners[0] != "esp32-ztp-portal-owner" {
		t.Fatalf("JSON role parse failed: %v %v", owners, err)
	}
	viewers, err := parseRoleList(`["esp32-ztp-portal-viewer"]`, false)
	if err != nil || len(viewers) != 1 || viewers[0] != "esp32-ztp-portal-viewer" {
		t.Fatalf("JSON viewer parse failed: %v %v", viewers, err)
	}
	if _, err := parseRoleList("", true); err == nil {
		t.Fatal("expected error for empty required OWNER_ROLES")
	}
	if _, err := parseRoleList(`["unterminated`, true); err == nil {
		t.Fatal("expected error for malformed JSON role list")
	}

	r, _ := repo.NewLocalRepo(filepath.Join(t.TempDir(), "state.json"))
	fiot := newFakeIoT()
	awsAPI := NewAPI(APIOptions{LocalMode: false, Repo: r, IoT: fiot})

	mkEvent := func(method, path, role string) events.LambdaFunctionURLRequest {
		return events.LambdaFunctionURLRequest{
			RawPath: path,
			Headers: map[string]string{"if-match": `"rev-0"`},
			RequestContext: events.LambdaFunctionURLRequestContext{
				DomainName: "example.lambda-url.eu-central-1.on.aws",
				HTTP:       events.LambdaFunctionURLRequestContextHTTPDescription{Method: method, Path: path},
				Authorizer: &events.LambdaFunctionURLRequestContextAuthorizerDescription{
					IAM: &events.LambdaFunctionURLRequestContextAuthorizerIAMDescription{
						UserARN: "arn:aws:sts::123456789012:assumed-role/" + role + "/session1",
					},
				},
			},
		}
	}

	// Viewer: allowed on GET, forbidden on POST.
	resp, _ := adaptLambdaURL(context.Background(), awsAPI, mkEvent(http.MethodGet, "/api/things/local-gw/config", "esp32-ztp-portal-viewer"), owners, viewers, "default")
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("viewer GET expected 200, got %d body=%s", resp.StatusCode, resp.Body)
	}
	resp, _ = adaptLambdaURL(context.Background(), awsAPI, mkEvent(http.MethodPost, "/api/things/local-gw/deploy", "esp32-ztp-portal-viewer"), owners, viewers, "default")
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("viewer POST expected 403, got %d", resp.StatusCode)
	}

	// Unknown role (or empty ownerRoles): fails closed with 403 even on GET!
	resp, _ = adaptLambdaURL(context.Background(), awsAPI, mkEvent(http.MethodGet, "/api/things/local-gw/config", "some-other-role"), owners, viewers, "default")
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("unknown role expected 403 fail-closed, got %d", resp.StatusCode)
	}
	resp, _ = adaptLambdaURL(context.Background(), awsAPI, mkEvent(http.MethodGet, "/api/things/local-gw/config", "esp32-ztp-portal-viewer"), nil, nil, "default")
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("empty role lists expected 403 fail-closed, got %d", resp.StatusCode)
	}
}

func TestRestoreDeletedTagFromExportReclaimsOriginalAlias(t *testing.T) {
	r, err := repo.NewLocalRepo(filepath.Join(t.TempDir(), "state.json"))
	if err != nil {
		t.Fatalf("NewLocalRepo: %v", err)
	}
	fiot := newFakeIoT()
	api := NewAPI(APIOptions{LocalMode: true, Repo: r, IoT: fiot})

	// 1. Import tags A and B -> aliases 1 and 2.
	req := httptest.NewRequest(http.MethodPost, "/api/things/local-gw/import?mode=replace",
		strings.NewReader("address,scan_rate_ms,data_type\nTagA,1000,Double\nTagB,1000,Double\n"))
	req.Header.Set("If-Match", `"rev-0"`)
	rec := httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("initial import: %d %s", rec.Code, rec.Body.String())
	}
	etag1 := rec.Header().Get("ETag")

	// 2. Export CSV containing TagA (alias 1) and TagB (alias 2) with their UUIDv7s.
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/things/local-gw/export?format=csv", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("export: %d %s", rec.Code, rec.Body.String())
	}
	exportedCSV := rec.Body.String()

	// 3. Remove TagB via replace import containing only TagA.
	req = httptest.NewRequest(http.MethodPost, "/api/things/local-gw/import?mode=replace",
		strings.NewReader("address,scan_rate_ms,data_type\nTagA,1000,Double\n"))
	req.Header.Set("If-Match", etag1)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("delete B import: %d %s", rec.Code, rec.Body.String())
	}
	etag2 := rec.Header().Get("ETag")

	// 4. Re-import the earlier export -> must succeed 200 and restore TagB with its original alias 2!
	req = httptest.NewRequest(http.MethodPost, "/api/things/local-gw/import?mode=replace",
		strings.NewReader(exportedCSV))
	req.Header.Set("If-Match", etag2)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("restore deleted tag failed: code=%d body=%s", rec.Code, rec.Body.String())
	}
	var restored struct {
		Config compiler.GatewayConfig `json:"config"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &restored); err != nil {
		t.Fatalf("unmarshal restore response: %v", err)
	}
	if len(restored.Config.Tags) != 2 || restored.Config.Tags[1].Address != "TagB" || restored.Config.Tags[1].Alias != 2 {
		t.Fatalf("expected TagB restored with original alias 2, got %+v", restored.Config.Tags)
	}
}

func TestAWSModeOmitsDuplicateCORSHeaders(t *testing.T) {
	dir := t.TempDir()
	r, err := repo.NewLocalRepo(filepath.Join(dir, "configs.json"))
	if err != nil {
		t.Fatal(err)
	}
	api := NewAPI(APIOptions{
		LocalMode:     false,
		AllowedOrigin: "https://example.cloudfront.net",
		Repo:          r,
		IoT:           newFakeIoT(),
	})

	// Allowed origin passes origin check but does NOT set Access-Control-Allow-Origin
	// (Lambda Function URL cors block adds it; setting it here would duplicate it).
	req := httptest.NewRequest(http.MethodGet, "/healthz", nil)
	req.Header.Set("Origin", "https://example.cloudfront.net")
	rec := httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("expected 200 for allowed origin, got %d", rec.Code)
	}
	if acao := rec.Header().Get("Access-Control-Allow-Origin"); acao != "" {
		t.Fatalf("expected empty Access-Control-Allow-Origin in AWS mode (handled by Function URL), got %q", acao)
	}

	// Disallowed origin is still rejected with 403.
	badReq := httptest.NewRequest(http.MethodGet, "/healthz", nil)
	badReq.Header.Set("Origin", "https://evil.example")
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, badReq)
	if rec.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for disallowed origin, got %d", rec.Code)
	}
}
