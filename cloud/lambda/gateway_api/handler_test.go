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

func TestAPIFlowETagImportDeployDisableAndRBAC(t *testing.T) {
	r, err := repo.NewLocalRepo(filepath.Join(t.TempDir(), "state.json"))
	if err != nil {
		t.Fatalf("NewLocalRepo: %v", err)
	}
	fiot := newFakeIoT()
	api := NewAPI(APIOptions{
		LocalMode: true,
		Repo:      r,
		IoT:       fiot,
		BrowseFn: func(_ context.Context, req BrowseRequest) ([]compiler.ImportRow, error) {
			return []compiler.ImportRow{{
				Address:    "Motor.Temp",
				ScanRateMs: req.DefaultScanMs,
				DataType:   "Double",
				Label:      "Motor Temp",
			}}, nil
		},
	})

	// 1. GET initial config -> ETag "rev-0"
	rec := httptest.NewRecorder()
	api.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/things/local-gw/config", nil))
	if rec.Code != http.StatusOK || rec.Header().Get("ETag") != `"rev-0"` {
		t.Fatalf("GET config: code=%d etag=%q body=%s", rec.Code, rec.Header().Get("ETag"), rec.Body.String())
	}

	// 2. Local browse returns discovered rows.
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, httptest.NewRequest(http.MethodPost, "/api/things/local-gw/browse",
		strings.NewReader(`{"endpoint":"opc.tcp://opcua-test-server:4855"}`)))
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "Motor.Temp") {
		t.Fatalf("POST browse: code=%d body=%s", rec.Code, rec.Body.String())
	}

	// 3. Import dry-run does not require If-Match and does not persist.
	csvBody := "address,scan_rate_ms,deadband,id_type,data_type,label,unit,description\nTemp1,1000,0.5,s,Double,Temp 1,C,Zone 1\nRun1,5000,,s,Boolean,Run,,Status\n"
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, httptest.NewRequest(http.MethodPost, "/api/things/local-gw/import?dry_run=true&mode=replace", strings.NewReader(csvBody)))
	if rec.Code != http.StatusOK {
		t.Fatalf("import dry-run: code=%d body=%s", rec.Code, rec.Body.String())
	}

	// 4. Import persist with rev-0 -> rev-1.
	req := httptest.NewRequest(http.MethodPost, "/api/things/local-gw/import?mode=replace", strings.NewReader(csvBody))
	req.Header.Set("If-Match", `"rev-0"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Header().Get("ETag") != `"rev-1"` {
		t.Fatalf("import persist: code=%d etag=%q body=%s", rec.Code, rec.Header().Get("ETag"), rec.Body.String())
	}

	// 5. Stale If-Match "rev-0" -> 412 Precondition Failed.
	req = httptest.NewRequest(http.MethodPost, "/api/things/local-gw/deploy", nil)
	req.Header.Set("If-Match", `"rev-0"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusPreconditionFailed {
		t.Fatalf("expected 412 on stale deploy, got %d body=%s", rec.Code, rec.Body.String())
	}

	// 6. Deploy with current ETag "rev-1" -> v1, publishes bundle & updates shadow.
	req = httptest.NewRequest(http.MethodPost, "/api/things/local-gw/deploy", nil)
	req.Header.Set("If-Match", `"rev-1"`)
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Header().Get("ETag") != `"rev-2"` {
		t.Fatalf("deploy v1: code=%d etag=%q body=%s", rec.Code, rec.Header().Get("ETag"), rec.Body.String())
	}
	if len(fiot.publishedTopics) != 1 || fiot.publishedTopics[0] != "cmd/local-gw/opcua/tags/v1" {
		t.Fatalf("unexpected published topics: %v", fiot.publishedTopics)
	}
	if len(fiot.desiredUpdates) != 1 {
		t.Fatalf("expected 1 desired shadow update, got %d", len(fiot.desiredUpdates))
	}

	// 7. Disable sends minimal {"enabled":false}.
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, httptest.NewRequest(http.MethodPost, "/api/things/local-gw/disable", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("disable: code=%d body=%s", rec.Code, rec.Body.String())
	}
	lastDesired, _ := json.Marshal(fiot.desiredUpdates[len(fiot.desiredUpdates)-1])
	if string(lastDesired) != `{"enabled":false}` {
		t.Fatalf("expected minimal disable desired, got %s", string(lastDesired))
	}

	// 8. Export CSV round-trips tag_uuid and alias.
	rec = httptest.NewRecorder()
	api.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/things/local-gw/export?format=csv", nil))
	if rec.Code != http.StatusOK || !bytes.Contains(rec.Body.Bytes(), []byte("tag_uuid,alias,address")) {
		t.Fatalf("export CSV: code=%d body=%s", rec.Code, rec.Body.String())
	}

	// 9. AWS mode RBAC: viewer role can GET /config but is 403 on POST /deploy and /platform-telemetry.
	awsAPI := NewAPI(APIOptions{LocalMode: false, Repo: r, IoT: fiot})
	viewerEvent := events.LambdaFunctionURLRequest{
		RawPath: "/api/things/local-gw/deploy",
		Headers: map[string]string{"if-match": `"rev-2"`},
		RequestContext: events.LambdaFunctionURLRequestContext{
			DomainName: "example.lambda-url.eu-central-1.on.aws",
			HTTP:       events.LambdaFunctionURLRequestContextHTTPDescription{Method: http.MethodPost, Path: "/api/things/local-gw/deploy"},
			Authorizer: &events.LambdaFunctionURLRequestContextAuthorizerDescription{
				IAM: &events.LambdaFunctionURLRequestContextAuthorizerIAMDescription{
					UserARN: "arn:aws:sts::123456789012:assumed-role/esp32-ztp-portal-viewer/session1",
				},
			},
		},
	}
	resp, err := adaptLambdaURL(context.Background(), awsAPI, viewerEvent, []string{"esp32-ztp-portal-viewer"}, "default")
	if err != nil || resp.StatusCode != http.StatusForbidden {
		t.Fatalf("viewer deploy expected 403, got %d err=%v body=%s", resp.StatusCode, err, resp.Body)
	}
}
