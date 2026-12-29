package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"os/exec"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/iot"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/repo"
)

type ctxKeyCaller struct{}

// Caller identifies the authenticated principal and role ("owner" or "viewer").
type Caller struct {
	UserARN  string
	Role     string
	TenantID string
}

func withCaller(ctx context.Context, c Caller) context.Context {
	return context.WithValue(ctx, ctxKeyCaller{}, c)
}

func callerFromContext(ctx context.Context) Caller {
	if c, ok := ctx.Value(ctxKeyCaller{}).(Caller); ok {
		if c.TenantID == "" {
			c.TenantID = "default"
		}
		return c
	}
	return Caller{Role: "owner", TenantID: "default"}
}

// BrowseResult matches `gateway-host browse --format json-report`.
type BrowseResult struct {
	Tags         []compiler.ImportRow `json:"tags"`
	Truncated    bool                 `json:"truncated"`
	VisitedNodes int                  `json:"visited_nodes"`
	FailedNodes  int                  `json:"failed_nodes"`
}

// BrowseFunc runs OPC UA address-space browsing in local mode.
type BrowseFunc func(ctx context.Context, req BrowseRequest) (BrowseResult, error)

// BrowseRequest specifies parameters for local PLC auto-browse.
type BrowseRequest struct {
	Endpoint      string `json:"endpoint"`
	Root          string `json:"root,omitempty"`
	MaxDepth      int    `json:"max_depth,omitempty"`
	MaxNodes      int    `json:"max_nodes,omitempty"`
	DefaultScanMs uint32 `json:"default_scan_ms,omitempty"`
}

// APIOptions configures the gateway-api HTTP handler.
type APIOptions struct {
	LocalMode     bool
	AllowedOrigin string
	BrowseBin     string
	BrowseFn      BrowseFunc
	Repo          repo.ConfigRepo
	IoT           iot.Client
}

// API implements all /api/things/* endpoints for both local HTTP and AWS Lambda Function URL.
type API struct {
	localMode     bool
	allowedOrigin string
	browseBin     string
	browseFn      BrowseFunc
	repo          repo.ConfigRepo
	iot           iot.Client
	mux           *http.ServeMux
}

// NewAPI builds the HTTP handler for gateway-api.
func NewAPI(opts APIOptions) *API {
	a := &API{
		localMode:     opts.LocalMode,
		allowedOrigin: opts.AllowedOrigin,
		browseBin:     opts.BrowseBin,
		browseFn:      opts.BrowseFn,
		repo:          opts.Repo,
		iot:           opts.IoT,
		mux:           http.NewServeMux(),
	}
	if a.browseFn == nil && a.localMode && a.browseBin != "" {
		a.browseFn = a.execBrowseBin
	}
	a.registerRoutes()
	return a
}

func (a *API) registerRoutes() {
	a.mux.HandleFunc("GET /healthz", a.handleHealthz)
	a.mux.HandleFunc("GET /api/things", a.handleListThings)
	a.mux.HandleFunc("GET /api/things/{thing}/config", a.handleGetConfig)
	a.mux.HandleFunc("PUT /api/things/{thing}/config", a.handlePutConfig)
	a.mux.HandleFunc("GET /api/things/{thing}/versions/{version}", a.handleGetVersion)
	a.mux.HandleFunc("POST /api/things/{thing}/import", a.handleImport)
	a.mux.HandleFunc("GET /api/things/{thing}/export", a.handleExport)
	a.mux.HandleFunc("POST /api/things/{thing}/browse", a.handleBrowse)
	a.mux.HandleFunc("POST /api/things/{thing}/deploy", a.handleDeploy)
	a.mux.HandleFunc("POST /api/things/{thing}/disable", a.handleDisable)
	a.mux.HandleFunc("POST /api/things/{thing}/platform-telemetry", a.handleSetPlatformTelemetry)
	a.mux.HandleFunc("GET /api/things/{thing}/telemetry", a.handleGetTelemetry)
	a.mux.HandleFunc("GET /api/things/{thing}/telemetry/archives", a.handleListArchives)
	a.mux.HandleFunc("GET /api/things/{thing}/telemetry/archive-file", a.handleReadLocalArchive)
}

func (a *API) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if !a.applyCORSAndCheckOrigin(w, r) {
		writeError(w, http.StatusForbidden, "origin not allowed")
		return
	}
	if r.Method == http.MethodOptions {
		w.WriteHeader(http.StatusNoContent)
		return
	}
	a.mux.ServeHTTP(w, r)
}

func isLocalhostOrigin(origin string) bool {
	u, err := url.Parse(origin)
	if err != nil || (u.Scheme != "http" && u.Scheme != "https") || u.User != nil {
		return false
	}
	host := strings.ToLower(u.Hostname())
	return host == "localhost" || host == "127.0.0.1" || host == "::1"
}

func (a *API) applyCORSAndCheckOrigin(w http.ResponseWriter, r *http.Request) bool {
	origin := strings.TrimSpace(r.Header.Get("Origin"))
	if origin != "" {
		allowed := false
		if a.localMode {
			allowed = isLocalhostOrigin(origin)
		} else if a.allowedOrigin != "" && origin == a.allowedOrigin {
			allowed = true
		}
		if !allowed {
			return false
		}
		// In AWS mode, aws_lambda_function_url.cors already injects the
		// Access-Control-* and Vary headers on every response; setting them
		// again here duplicates Access-Control-Allow-Origin and causes
		// browsers to reject the response with a CORS error.
		if a.localMode {
			w.Header().Set("Access-Control-Allow-Origin", origin)
			w.Header().Set("Vary", "Origin")
			w.Header().Set("Access-Control-Allow-Methods", "GET, PUT, POST, OPTIONS")
			w.Header().Set("Access-Control-Allow-Headers", "Content-Type, If-Match, Authorization, X-Amz-Date, X-Amz-Security-Token, X-Amz-Content-Sha256")
			w.Header().Set("Access-Control-Expose-Headers", "ETag")
		}
	}
	return true
}

func (a *API) requireOwner(w http.ResponseWriter, r *http.Request) (Caller, bool) {
	c := callerFromContext(r.Context())
	if !a.localMode && c.Role != "owner" {
		writeError(w, http.StatusForbidden, "owner role required for write operations")
		return c, false
	}
	return c, true
}

func (a *API) handleHealthz(w http.ResponseWriter, _ *http.Request) {
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":   true,
		"mode": a.modeName(),
	})
}

func (a *API) modeName() string {
	if a.localMode {
		return "local"
	}
	return "aws"
}

func (a *API) handleListThings(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	caller := callerFromContext(ctx)

	seen := make(map[string]struct{})
	if iotThings, err := a.iot.ListThings(ctx); err == nil {
		for _, t := range iotThings {
			seen[t] = struct{}{}
		}
	} else if !a.localMode {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	if repoThings, err := a.repo.ListThings(ctx, caller.TenantID); err == nil {
		for _, t := range repoThings {
			seen[t] = struct{}{}
		}
	}

	names := make([]string, 0, len(seen))
	for t := range seen {
		names = append(names, t)
	}
	slices.Sort(names)

	summaries := make([]iot.ThingSummary, 0, len(names))
	for _, thing := range names {
		shadow, _ := a.iot.GetShadow(ctx, thing)
		summary := iot.ThingSummary{
			Thing:                    thing,
			State:                    "unknown",
			PlatformTelemetryEnabled: shadow.PlatformTelemetryEnabled,
			Reported:                 shadow.Reported,
		}
		if shadow.Reported != nil {
			summary.State = shadow.Reported.State
			summary.CfgV = shadow.Reported.CfgV
			summary.Applied = shadow.Reported.Applied
			summary.Failed = shadow.Reported.Failed
		}
		summaries = append(summaries, summary)
	}

	writeJSON(w, http.StatusOK, map[string]any{
		"mode":   a.modeName(),
		"role":   caller.Role,
		"things": summaries,
	})
}

func (a *API) loadOrDefaultConfig(ctx context.Context, tenantID, thing string) (repo.StoredConfig, error) {
	stored, err := a.repo.GetCurrent(ctx, tenantID, thing)
	if err == nil {
		return stored, nil
	}
	if !errors.Is(err, repo.ErrNotFound) {
		return repo.StoredConfig{}, err
	}
	return repo.StoredConfig{
		Revision: 0,
		Config:   compiler.DefaultConfig(tenantID, thing, a.localMode),
	}, nil
}

func (a *API) handleGetConfig(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	caller := callerFromContext(ctx)
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}

	stored, err := a.loadOrDefaultConfig(ctx, caller.TenantID, thing)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	shadow, err := a.iot.GetShadow(ctx, thing)
	if err != nil {
		slog.Warn("GetShadow failed", "thing", thing, "err", err)
	}
	versions, err := a.repo.ListVersions(ctx, caller.TenantID, thing)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}

	limits := shadow.Reported.Limits()
	var preview *compiler.CompileResult
	var previewErr string
	if len(stored.Config.Tags) > 0 {
		nextV := max(stored.Config.ActiveVersion+1, 1)
		if res, err := compiler.Compile(stored.Config, nextV, limits); err == nil {
			preview = &res
		} else {
			previewErr = err.Error()
		}
	}

	etag := repo.FormatETag(stored.Revision)
	w.Header().Set("ETag", etag)
	writeJSON(w, http.StatusOK, map[string]any{
		"mode":                       a.modeName(),
		"role":                       caller.Role,
		"revision":                   stored.Revision,
		"etag":                       etag,
		"updated_at":                 stored.Updated,
		"config":                     stored.Config,
		"limits":                     limits,
		"versions":                   versions,
		"reported":                   shadow.Reported,
		"desired":                    shadow.Desired,
		"platform_telemetry_enabled": shadow.PlatformTelemetryEnabled,
		"compile_preview":            preview,
		"compile_error":              previewErr,
	})
}

func (a *API) handleGetVersion(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	caller := callerFromContext(ctx)
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}
	v64, err := strconv.ParseUint(r.PathValue("version"), 10, 32)
	if err != nil || v64 == 0 {
		writeError(w, http.StatusBadRequest, "invalid version number")
		return
	}
	snap, err := a.repo.GetVersion(ctx, caller.TenantID, thing, uint32(v64))
	if errors.Is(err, repo.ErrNotFound) {
		writeError(w, http.StatusNotFound, "version not found")
		return
	}
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, snap)
}

func parseIfMatch(r *http.Request, required bool) (*uint64, error) {
	hdr := strings.TrimSpace(r.Header.Get("If-Match"))
	if hdr == "" {
		if required {
			return nil, errors.New("If-Match header is required (use ETag from GET /config)")
		}
		return nil, nil
	}
	rev, wildcard, err := repo.ParseETag(hdr)
	if err != nil {
		return nil, err
	}
	if wildcard {
		return nil, nil
	}
	return &rev, nil
}

func (a *API) handlePutConfig(w http.ResponseWriter, r *http.Request) {
	caller, ok := a.requireOwner(w, r)
	if !ok {
		return
	}
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}

	expectedRev, err := parseIfMatch(r, true)
	if err != nil {
		writeError(w, http.StatusPreconditionRequired, err.Error())
		return
	}

	var incoming compiler.GatewayConfig
	if err := decodeJSONBody(r, &incoming, 2*1024*1024); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	incoming.TenantID = caller.TenantID
	incoming.Thing = thing

	// Preserve ActiveVersion and monotonic NextAlias from stored config if client sent stale 0.
	if cur, err := a.repo.GetCurrent(ctx, caller.TenantID, thing); err == nil {
		if incoming.ActiveVersion < cur.Config.ActiveVersion {
			incoming.ActiveVersion = cur.Config.ActiveVersion
		}
		if incoming.NextAlias < cur.Config.NextAlias {
			incoming.NextAlias = cur.Config.NextAlias
		}
	}

	// Enforce append-only ALIASES immutability: reject conflicting alias/UUID
	// pairs and allocate fresh server-side aliases for new tags (ignoring any
	// client-supplied alias on newly created tags).
	storedAliases, err := a.repo.GetAliases(ctx, caller.TenantID, thing)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	uuidToAlias := make(map[string]uint32, len(storedAliases))
	for alias, uuid := range storedAliases {
		uuidToAlias[strings.ToLower(uuid)] = alias
		if alias >= incoming.NextAlias {
			incoming.NextAlias = alias + 1
		}
	}
	for i := range incoming.Tags {
		t := &incoming.Tags[i]
		rawUUID := strings.TrimSpace(t.TagUUID)
		if rawUUID == "" {
			// Brand-new tag: always allocate alias on the server.
			t.Alias = 0
			continue
		}
		parsed, err := compiler.ParseUUID(rawUUID)
		if err != nil {
			writeError(w, http.StatusBadRequest, fmt.Sprintf("tag %q: %v", t.Address, err))
			return
		}
		canonUUID := parsed.String()
		t.TagUUID = canonUUID
		if knownAlias, exists := uuidToAlias[canonUUID]; exists {
			if t.Alias == 0 {
				t.Alias = knownAlias
			} else if t.Alias != knownAlias {
				writeError(w, http.StatusBadRequest, fmt.Sprintf("tag %q (%s): alias %d conflicts with existing permanent alias %d", t.Address, canonUUID, t.Alias, knownAlias))
				return
			}
		} else {
			if t.Alias > 0 {
				if ownerUUID, taken := storedAliases[t.Alias]; taken && !strings.EqualFold(ownerUUID, canonUUID) {
					writeError(w, http.StatusBadRequest, fmt.Sprintf("tag %q: alias %d is already permanently assigned to %s", t.Address, t.Alias, ownerUUID))
					return
				}
			}
			// New UUID not in ALIASES: always allocate monotonically on the server.
			t.Alias = 0
		}
	}

	if err := compiler.NormalizeAndAllocate(&incoming); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	shadow, _ := a.iot.GetShadow(ctx, thing)
	limits := shadow.Reported.Limits()
	warnings, err := compiler.ValidateAuthoring(incoming, limits)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	saved, err := a.repo.SaveCurrent(ctx, incoming, expectedRev)
	if errors.Is(err, repo.ErrRevisionConflict) {
		a.writeConflict(ctx, w, caller.TenantID, thing, err)
		return
	}
	if errors.Is(err, repo.ErrAliasConflict) {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}

	etag := repo.FormatETag(saved.Revision)
	w.Header().Set("ETag", etag)
	writeJSON(w, http.StatusOK, map[string]any{
		"revision": saved.Revision,
		"etag":     etag,
		"config":   saved.Config,
		"warnings": warnings,
	})
}

func (a *API) handleImport(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}

	q := r.URL.Query()
	dryRun := strings.EqualFold(q.Get("dry_run"), "true") || q.Get("dry_run") == "1"
	mode := compiler.ImportMode(strings.ToLower(q.Get("mode")))
	if mode == "" {
		mode = compiler.ImportMerge
	}
	format := q.Get("format")
	browseSuggestions := strings.EqualFold(q.Get("source"), "browse")

	caller := callerFromContext(ctx)
	if !dryRun {
		var ok bool
		if caller, ok = a.requireOwner(w, r); !ok {
			return
		}
	}

	body, err := io.ReadAll(io.LimitReader(r.Body, 4*1024*1024))
	if err != nil {
		writeError(w, http.StatusBadRequest, fmt.Sprintf("reading body: %v", err))
		return
	}

	// Support optional JSON envelope {"format":"csv","mode":"replace","data":"..."}.
	payload := body
	if len(bytes.TrimSpace(body)) > 0 && bytes.TrimSpace(body)[0] == '{' {
		var env struct {
			Format string `json:"format"`
			Mode   string `json:"mode"`
			Data   string `json:"data"`
		}
		if json.Unmarshal(body, &env) == nil && env.Data != "" {
			payload = []byte(env.Data)
			if env.Format != "" {
				format = env.Format
			}
			if env.Mode != "" {
				mode = compiler.ImportMode(strings.ToLower(env.Mode))
			}
		}
	}

	rows, parseErrs, err := compiler.ParseImportPayload(payload, format)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	stored, err := a.loadOrDefaultConfig(ctx, caller.TenantID, thing)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	knownAliases, err := a.repo.GetAliases(ctx, caller.TenantID, thing)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	shadow, _ := a.iot.GetShadow(ctx, thing)
	limits := shadow.Reported.Limits()

	result := compiler.ApplyImportWithOptions(stored.Config, rows, parseErrs, mode, dryRun, limits, compiler.ImportOptions{
		KnownAliases:      knownAliases,
		BrowseSuggestions: browseSuggestions,
	})

	if dryRun {
		writeJSON(w, http.StatusOK, result)
		return
	}

	if len(result.Errors) > 0 {
		writeJSON(w, http.StatusBadRequest, result)
		return
	}

	expectedRev, err := parseIfMatch(r, true)
	if err != nil {
		writeError(w, http.StatusPreconditionRequired, err.Error())
		return
	}

	saved, err := a.repo.SaveCurrent(ctx, result.Config, expectedRev)
	if errors.Is(err, repo.ErrRevisionConflict) {
		a.writeConflict(ctx, w, caller.TenantID, thing, err)
		return
	}
	if errors.Is(err, repo.ErrAliasConflict) {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}

	etag := repo.FormatETag(saved.Revision)
	w.Header().Set("ETag", etag)
	writeJSON(w, http.StatusOK, map[string]any{
		"revision": saved.Revision,
		"etag":     etag,
		"import":   result,
		"config":   saved.Config,
	})
}

func (a *API) handleExport(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	caller := callerFromContext(ctx)
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}

	stored, err := a.loadOrDefaultConfig(ctx, caller.TenantID, thing)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}

	format := strings.ToLower(r.URL.Query().Get("format"))
	if format == "" {
		format = "csv"
	}
	switch format {
	case "csv":
		data, err := compiler.ExportCSV(stored.Config.Tags)
		if err != nil {
			writeError(w, http.StatusInternalServerError, err.Error())
			return
		}
		w.Header().Set("Content-Type", "text/csv; charset=utf-8")
		w.Header().Set("Content-Disposition", fmt.Sprintf(`attachment; filename="%s-tags.csv"`, thing))
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(data)
	case "json":
		data, err := compiler.ExportJSON(stored.Config.Tags)
		if err != nil {
			writeError(w, http.StatusInternalServerError, err.Error())
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.Header().Set("Content-Disposition", fmt.Sprintf(`attachment; filename="%s-tags.json"`, thing))
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(data)
	default:
		writeError(w, http.StatusBadRequest, "format must be csv or json")
	}
}

func (a *API) handleBrowse(w http.ResponseWriter, r *http.Request) {
	if !a.localMode || a.browseFn == nil {
		writeError(w, http.StatusNotImplemented, "PLC auto-browse is only available in local mode; run `gateway-host browse` on the factory LAN and upload the exported CSV/JSON")
		return
	}
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}

	var req BrowseRequest
	if err := decodeJSONBody(r, &req, 64*1024); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if !strings.HasPrefix(req.Endpoint, "opc.tcp://") {
		writeError(w, http.StatusBadRequest, "endpoint must start with opc.tcp://")
		return
	}
	if req.MaxDepth <= 0 {
		req.MaxDepth = 8
	}
	if req.MaxNodes <= 0 {
		req.MaxNodes = 1000
	}
	if req.DefaultScanMs < compiler.MinScanRateMs {
		req.DefaultScanMs = 1000
	}

	browseCtx, cancel := context.WithTimeout(ctx, 25*time.Second)
	defer cancel()
	report, err := a.browseFn(browseCtx, req)
	if err != nil {
		writeError(w, http.StatusBadGateway, fmt.Sprintf("browse failed: %v", err))
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"endpoint":      req.Endpoint,
		"count":         len(report.Tags),
		"tags":          report.Tags,
		"truncated":     report.Truncated,
		"visited_nodes": report.VisitedNodes,
		"failed_nodes":  report.FailedNodes,
	})
}

func (a *API) execBrowseBin(ctx context.Context, req BrowseRequest) (BrowseResult, error) {
	args := []string{
		"browse",
		"--endpoint", req.Endpoint,
		"--max-depth", strconv.Itoa(req.MaxDepth),
		"--max-nodes", strconv.Itoa(req.MaxNodes),
		"--default-scan-ms", strconv.FormatUint(uint64(req.DefaultScanMs), 10),
		"--format", "json-report",
	}
	if req.Root != "" {
		args = append(args, "--root", req.Root)
	}
	cmd := exec.CommandContext(ctx, a.browseBin, args...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return BrowseResult{}, fmt.Errorf("%w: %s", err, strings.TrimSpace(stderr.String()))
	}
	var report BrowseResult
	if err := json.Unmarshal(stdout.Bytes(), &report); err != nil {
		return BrowseResult{}, fmt.Errorf("parsing browse output: %w", err)
	}
	return report, nil
}

func (a *API) handleDeploy(w http.ResponseWriter, r *http.Request) {
	caller, ok := a.requireOwner(w, r)
	if !ok {
		return
	}
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}

	expectedRev, err := parseIfMatch(r, true)
	if err != nil {
		writeError(w, http.StatusPreconditionRequired, err.Error())
		return
	}

	var req struct {
		RollbackVersion uint32 `json:"rollback_version,omitempty"`
	}
	if r.Body != nil {
		body, _ := io.ReadAll(io.LimitReader(r.Body, 64*1024))
		if len(bytes.TrimSpace(body)) > 0 {
			if err := json.Unmarshal(body, &req); err != nil {
				writeError(w, http.StatusBadRequest, fmt.Sprintf("invalid deploy body: %v", err))
				return
			}
		}
	}

	stored, err := a.repo.GetCurrent(ctx, caller.TenantID, thing)
	if errors.Is(err, repo.ErrNotFound) {
		writeError(w, http.StatusBadRequest, "no saved configuration to deploy; save or import tags first")
		return
	}
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if expectedRev != nil && *expectedRev != stored.Revision {
		a.writeConflict(ctx, w, caller.TenantID, thing, repo.ErrRevisionConflict)
		return
	}

	cfg := stored.Config
	if req.RollbackVersion > 0 {
		snap, err := a.repo.GetVersion(ctx, caller.TenantID, thing, req.RollbackVersion)
		if errors.Is(err, repo.ErrNotFound) {
			writeError(w, http.StatusNotFound, fmt.Sprintf("version %d not found", req.RollbackVersion))
			return
		}
		if err != nil {
			writeError(w, http.StatusInternalServerError, err.Error())
			return
		}
		cfg = snap.Config
		if cfg.NextAlias < stored.Config.NextAlias {
			cfg.NextAlias = stored.Config.NextAlias
		}
	}

	// Determine next monotonic bundle version across active_version and saved history.
	nextV := stored.Config.ActiveVersion + 1
	if versions, err := a.repo.ListVersions(ctx, caller.TenantID, thing); err == nil {
		for _, v := range versions {
			if v.Version >= nextV {
				nextV = v.Version + 1
			}
		}
	}
	if nextV == 0 {
		nextV = 1
	}

	cfg.Enabled = true
	cfg.ActiveVersion = nextV
	if err := compiler.NormalizeAndAllocate(&cfg); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	shadow, _ := a.iot.GetShadow(ctx, thing)
	limits := shadow.Reported.Limits()
	compiled, err := compiler.Compile(cfg, nextV, limits)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	// 1. Persist CURRENT + ALIASES with optimistic lock BEFORE publishing so
	//    telemetry ingest immediately knows all newly allocated aliases and any
	//    concurrent edit fails cleanly before touching MQTT/IoT Core.
	saved, err := a.repo.SaveCurrent(ctx, cfg, expectedRev)
	if errors.Is(err, repo.ErrRevisionConflict) {
		a.writeConflict(ctx, w, caller.TenantID, thing, err)
		return
	}
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}

	// 2. Publish retained bundle v<N> and prune retained v <= N-2.
	if err := a.iot.PublishBundle(ctx, thing, nextV, compiled.BundleTopic, compiled.BundleJSON); err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}

	// 3. Update opcua shadow state.desired pointing to v<N>.
	if err := a.iot.UpdateDesired(ctx, thing, compiled.Desired); err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}

	// 4. Record immutable VERSION#<06d> snapshot (auto-pruning beyond last 10).
	snap := repo.VersionSnapshot{
		VersionSummary: repo.VersionSummary{
			Version:     nextV,
			DeployedAt:  time.Now().UTC().Format(time.RFC3339),
			DeployedBy:  caller.UserARN,
			TagCount:    compiled.EnabledTags,
			BundleBytes: compiled.BundleBytes,
			SHA256:      compiled.SHA256,
			Topic:       compiled.BundleTopic,
		},
		Config: saved.Config,
	}
	if err := a.repo.SaveVersion(ctx, snap); err != nil {
		slog.Warn("SaveVersion failed after deploy", "thing", thing, "version", nextV, "err", err)
	}

	etag := repo.FormatETag(saved.Revision)
	w.Header().Set("ETag", etag)
	writeJSON(w, http.StatusOK, map[string]any{
		"version":       compiled.Version,
		"revision":      saved.Revision,
		"etag":          etag,
		"enabled_tags":  compiled.EnabledTags,
		"group_count":   compiled.GroupCount,
		"bundle_bytes":  compiled.BundleBytes,
		"sha256":        compiled.SHA256,
		"bundle_topic":  compiled.BundleTopic,
		"desired":       compiled.Desired,
		"cost_estimate": compiled.CostEstimate,
	})
}

func (a *API) handleDisable(w http.ResponseWriter, r *http.Request) {
	caller, ok := a.requireOwner(w, r)
	if !ok {
		return
	}
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}

	expectedRev, err := parseIfMatch(r, false)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}

	// Check revision and persist enabled=false BEFORE updating the device shadow
	// so a 412 conflict or storage error never stops the gateway prematurely.
	cur, err := a.loadOrDefaultConfig(ctx, caller.TenantID, thing)
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	cur.Config.Enabled = false
	saved, err := a.repo.SaveCurrent(ctx, cur.Config, expectedRev)
	if errors.Is(err, repo.ErrRevisionConflict) {
		a.writeConflict(ctx, w, caller.TenantID, thing, err)
		return
	}
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}

	if err := a.iot.UpdateDesired(ctx, thing, map[string]any{"enabled": false}); err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}

	etag := repo.FormatETag(saved.Revision)
	w.Header().Set("ETag", etag)
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":       true,
		"enabled":  false,
		"revision": saved.Revision,
		"etag":     etag,
	})
}

func (a *API) handleSetPlatformTelemetry(w http.ResponseWriter, r *http.Request) {
	if !a.localMode {
		writeError(w, http.StatusForbidden, "platform shadow is read-only in AWS mode; manage telemetry.enabled via the Platform Portal or CLI")
		return
	}
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}
	var body struct {
		Enabled bool `json:"enabled"`
	}
	if err := decodeJSONBody(r, &body, 4096); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err := a.iot.SetLocalPlatformTelemetry(ctx, thing, body.Enabled); err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":                         true,
		"platform_telemetry_enabled": body.Enabled,
	})
}

func (a *API) handleGetTelemetry(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}
	limit := 200
	if raw := r.URL.Query().Get("limit"); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil && n > 0 {
			limit = n
		}
	}
	snap, err := a.iot.GetTelemetry(ctx, thing, limit)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, snap)
}

func (a *API) handleListArchives(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}
	var from, to time.Time
	if s := r.URL.Query().Get("from"); s != "" {
		t, err := time.Parse(time.RFC3339, s)
		if err != nil {
			writeError(w, http.StatusBadRequest, "invalid 'from' timestamp (expected RFC3339)")
			return
		}
		from = t
	}
	if s := r.URL.Query().Get("to"); s != "" {
		t, err := time.Parse(time.RFC3339, s)
		if err != nil {
			writeError(w, http.StatusBadRequest, "invalid 'to' timestamp (expected RFC3339)")
			return
		}
		to = t
	}

	scheme := "http"
	if r.TLS != nil || strings.EqualFold(r.Header.Get("X-Forwarded-Proto"), "https") {
		scheme = "https"
	}
	baseURL := ""
	if r.Host != "" {
		baseURL = scheme + "://" + r.Host
	}

	archives, err := a.iot.ListArchives(ctx, thing, from, to, baseURL)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"thing":    thing,
		"mode":     a.modeName(),
		"archives": archives,
	})
}

func (a *API) handleReadLocalArchive(w http.ResponseWriter, r *http.Request) {
	if !a.localMode {
		writeError(w, http.StatusNotFound, "not available in AWS mode")
		return
	}
	ctx := r.Context()
	thing := r.PathValue("thing")
	if err := a.iot.VerifyThing(ctx, thing); err != nil {
		writeError(w, http.StatusForbidden, err.Error())
		return
	}
	key := r.URL.Query().Get("key")
	data, err := a.iot.ReadLocalArchive(ctx, thing, key)
	if err != nil {
		writeError(w, http.StatusNotFound, err.Error())
		return
	}
	w.Header().Set("Content-Type", "application/gzip")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(data)
}

func (a *API) writeConflict(ctx context.Context, w http.ResponseWriter, tenantID, thing string, err error) {
	var curRev uint64
	if cur, gerr := a.repo.GetCurrent(ctx, tenantID, thing); gerr == nil {
		curRev = cur.Revision
		w.Header().Set("ETag", repo.FormatETag(cur.Revision))
	}
	writeJSON(w, http.StatusPreconditionFailed, map[string]any{
		"error":            err.Error(),
		"current_revision": curRev,
		"current_etag":     repo.FormatETag(curRev),
	})
}

func decodeJSONBody(r *http.Request, dst any, maxBytes int64) error {
	raw, err := io.ReadAll(io.LimitReader(r.Body, maxBytes))
	if err != nil {
		return fmt.Errorf("reading request body: %w", err)
	}
	if err := json.Unmarshal(raw, dst); err != nil {
		return fmt.Errorf("invalid JSON: %w", err)
	}
	return nil
}

func writeJSON(w http.ResponseWriter, status int, payload any) {
	raw, err := json.Marshal(payload)
	if err != nil {
		http.Error(w, `{"error":"failed to encode response"}`, http.StatusInternalServerError)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_, _ = w.Write(raw)
}

func writeError(w http.ResponseWriter, status int, msg string) {
	writeJSON(w, status, map[string]any{"error": msg})
}
