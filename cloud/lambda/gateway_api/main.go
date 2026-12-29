package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"os/signal"
	"path/filepath"
	"slices"
	"strings"
	"syscall"
	"time"

	"github.com/aws/aws-lambda-go/events"
	"github.com/aws/aws-lambda-go/lambda"
	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/config"
	"github.com/aws/aws-sdk-go-v2/service/dynamodb"
	awsiot "github.com/aws/aws-sdk-go-v2/service/iot"
	"github.com/aws/aws-sdk-go-v2/service/iotdataplane"
	"github.com/aws/aws-sdk-go-v2/service/s3"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/ingest"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/iot"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/repo"
)

func main() {
	local := flag.Bool("local", false, "run local HTTP server + Mosquitto shadow shim (no AWS credentials)")
	listen := flag.String("listen", envOr("API_LISTEN", ":8080"), "HTTP listen address in --local mode")
	mqttURL := flag.String("mqtt-url", envOr("MQTT_URL", "tcp://127.0.0.1:1883"), "Mosquitto broker URL in --local mode")
	stateDir := flag.String("state-dir", envOr("STATE_DIR", "/tmp/gateway-api"), "local state & archive directory")
	defaultThing := flag.String("default-thing", envOr("DEFAULT_THING", "local-gw"), "default thing seeded in --local mode")
	browseBin := flag.String("browse-bin", envOr("BROWSE_BIN", "/usr/local/bin/gateway-host"), "path to gateway-host binary for local PLC browse")
	flag.Parse()

	if *local || os.Getenv("AWS_LAMBDA_RUNTIME_API") == "" {
		runLocal(*listen, *mqttURL, *stateDir, *defaultThing, *browseBin)
		return
	}
	runLambda()
}

func runLocal(listen, mqttURL, stateDir, defaultThing, browseBin string) {
	if err := os.MkdirAll(stateDir, 0o755); err != nil {
		slog.Error("failed to create state dir", "dir", stateDir, "err", err)
		os.Exit(1)
	}
	localRepo, err := repo.NewLocalRepo(filepath.Join(stateDir, "configs.json"))
	if err != nil {
		slog.Error("failed to open local repo", "err", err)
		os.Exit(1)
	}
	decoder := ingest.NewDecoder(localRepo)
	mqttClient, err := iot.NewLocalMQTTClient(iot.LocalMQTTOptions{
		BrokerURL:    mqttURL,
		ArchiveDir:   filepath.Join(stateDir, "archives"),
		ShadowFile:   filepath.Join(stateDir, "shadows.json"),
		DefaultThing: defaultThing,
		Decoder:      decoder,
	})
	if err != nil {
		slog.Error("failed to connect local MQTT client", "url", mqttURL, "err", err)
		os.Exit(1)
	}
	defer mqttClient.Close()

	api := NewAPI(APIOptions{
		LocalMode: true,
		BrowseBin: browseBin,
		Repo:      localRepo,
		IoT:       mqttClient,
	})

	srv := &http.Server{
		Addr:              listen,
		Handler:           api,
		ReadHeaderTimeout: 10 * time.Second,
	}

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	go func() {
		<-ctx.Done()
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = srv.Shutdown(shutdownCtx)
	}()

	slog.Info("gateway-api running in local mode", "listen", listen, "mqtt", mqttURL, "state_dir", stateDir)
	if err := srv.ListenAndServe(); err != nil && err != http.ErrServerClosed {
		slog.Error("HTTP server error", "err", err)
		os.Exit(1)
	}
}

func runLambda() {
	ctx := context.Background()
	awsCfg, err := config.LoadDefaultConfig(ctx)
	if err != nil {
		slog.Error("failed to load AWS config", "err", err)
		os.Exit(1)
	}

	table := mustEnv("CONFIG_TABLE")
	iotEndpoint := strings.TrimSpace(os.Getenv("IOT_ENDPOINT"))
	fleetGroup := os.Getenv("FLEET_GROUP")
	excludedGroup := os.Getenv("EXCLUDED_GROUP")
	telemetryBucket := os.Getenv("TELEMETRY_BUCKET")
	allowedOrigin := os.Getenv("ALLOWED_ORIGIN")
	ownerRoles, err := parseRoleList(os.Getenv("OWNER_ROLES"), true)
	if err != nil {
		slog.Error("invalid OWNER_ROLES configuration", "err", err)
		os.Exit(1)
	}
	viewerRoles, err := parseRoleList(os.Getenv("VIEWER_ROLES"), false)
	if err != nil {
		slog.Error("invalid VIEWER_ROLES configuration", "err", err)
		os.Exit(1)
	}
	defaultTenant := envOr("DEFAULT_TENANT_ID", "default")

	ddbRepo := repo.NewDynamoRepo(dynamodb.NewFromConfig(awsCfg), table)
	iotDataClient := iotdataplane.NewFromConfig(awsCfg, func(o *iotdataplane.Options) {
		if iotEndpoint != "" {
			o.BaseEndpoint = aws.String("https://" + strings.TrimPrefix(iotEndpoint, "https://"))
		}
	})
	awsClient := iot.NewAWSIoTClient(iot.AWSClientOptions{
		IoT:             awsiot.NewFromConfig(awsCfg),
		IoTData:         iotDataClient,
		S3:              s3.NewFromConfig(awsCfg),
		FleetGroup:      fleetGroup,
		ExcludedGroup:   excludedGroup,
		TelemetryBucket: telemetryBucket,
	})

	api := NewAPI(APIOptions{
		LocalMode:     false,
		AllowedOrigin: allowedOrigin,
		Repo:          ddbRepo,
		IoT:           awsClient,
	})

	lambda.Start(func(ctx context.Context, req events.LambdaFunctionURLRequest) (events.LambdaFunctionURLResponse, error) {
		return adaptLambdaURL(ctx, api, req, ownerRoles, viewerRoles, defaultTenant)
	})
}

func adaptLambdaURL(
	ctx context.Context,
	api *API,
	req events.LambdaFunctionURLRequest,
	ownerRoles []string,
	viewerRoles []string,
	defaultTenant string,
) (events.LambdaFunctionURLResponse, error) {
	caller := callerFromLambdaRequest(req, ownerRoles, viewerRoles, defaultTenant)
	if req.RequestContext.HTTP.Method != http.MethodOptions {
		if caller.UserARN == "" {
			return events.LambdaFunctionURLResponse{
				StatusCode: http.StatusUnauthorized,
				Headers:    map[string]string{"Content-Type": "application/json"},
				Body:       `{"error":"unauthenticated caller"}`,
			}, nil
		}
		if caller.Role == "" {
			return events.LambdaFunctionURLResponse{
				StatusCode: http.StatusForbidden,
				Headers:    map[string]string{"Content-Type": "application/json"},
				Body:       `{"error":"caller role is not authorized"}`,
			}, nil
		}
	}

	var bodyBytes []byte
	if req.IsBase64Encoded {
		var err error
		bodyBytes, err = base64.StdEncoding.DecodeString(req.Body)
		if err != nil {
			return events.LambdaFunctionURLResponse{
				StatusCode: http.StatusBadRequest,
				Headers:    map[string]string{"Content-Type": "application/json"},
				Body:       `{"error":"invalid base64 body"}`,
			}, nil
		}
	} else {
		bodyBytes = []byte(req.Body)
	}

	target := req.RawPath
	if target == "" {
		target = req.RequestContext.HTTP.Path
	}
	if req.RawQueryString != "" {
		target += "?" + req.RawQueryString
	}

	httpReq := httptest.NewRequest(req.RequestContext.HTTP.Method, "https://"+req.RequestContext.DomainName+target, bytes.NewReader(bodyBytes))
	for k, v := range req.Headers {
		httpReq.Header.Set(k, v)
	}
	httpReq = httpReq.WithContext(withCaller(ctx, caller))

	rec := httptest.NewRecorder()
	api.ServeHTTP(rec, httpReq)

	res := rec.Result()
	defer res.Body.Close()

	headers := make(map[string]string, len(res.Header))
	for k, vals := range res.Header {
		if len(vals) > 0 {
			headers[k] = vals[0]
		}
	}

	isBinary := strings.Contains(headers["Content-Type"], "application/gzip")
	respBody := rec.Body.String()
	if isBinary {
		respBody = base64.StdEncoding.EncodeToString(rec.Body.Bytes())
	}

	return events.LambdaFunctionURLResponse{
		StatusCode:      res.StatusCode,
		Headers:         headers,
		Body:            respBody,
		IsBase64Encoded: isBinary,
	}, nil
}

func callerFromLambdaRequest(req events.LambdaFunctionURLRequest, ownerRoles, viewerRoles []string, defaultTenant string) Caller {
	c := Caller{TenantID: defaultTenant}
	if req.RequestContext.Authorizer == nil || req.RequestContext.Authorizer.IAM == nil {
		return c
	}
	c.UserARN = req.RequestContext.Authorizer.IAM.UserARN
	roleName := assumedRoleName(c.UserARN)
	if roleName == "" {
		return c
	}
	switch {
	case slices.Contains(ownerRoles, roleName):
		c.Role = "owner"
	case slices.Contains(viewerRoles, roleName):
		c.Role = "viewer"
	default:
		// Fail closed: unknown roles receive no access.
		c.Role = ""
	}
	return c
}

// parseRoleList accepts either the platform's JSON string array format
// (`["esp32-ztp-portal-owner"]`) or comma-separated role names.
func parseRoleList(raw string, required bool) ([]string, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		if required {
			return nil, errors.New("role list is required")
		}
		return nil, nil
	}
	var roles []string
	if strings.HasPrefix(trimmed, "[") {
		if err := json.Unmarshal([]byte(trimmed), &roles); err != nil {
			return nil, fmt.Errorf("invalid JSON role array: %w", err)
		}
	} else {
		if strings.ContainsAny(trimmed, `[]"'{}`) {
			return nil, fmt.Errorf("malformed role list %q", trimmed)
		}
		for _, part := range strings.Split(trimmed, ",") {
			if p := strings.TrimSpace(part); p != "" {
				roles = append(roles, p)
			}
		}
	}
	cleaned := make([]string, 0, len(roles))
	for _, r := range roles {
		r = strings.TrimSpace(r)
		if r == "" || strings.ContainsAny(r, `[]"'{}, `) {
			return nil, fmt.Errorf("invalid IAM role name %q", r)
		}
		cleaned = append(cleaned, r)
	}
	if required && len(cleaned) == 0 {
		return nil, errors.New("role list must contain at least one role")
	}
	return cleaned, nil
}

func assumedRoleName(userARN string) string {
	_, rest, ok := strings.Cut(userARN, ":assumed-role/")
	if !ok {
		return ""
	}
	role, _, _ := strings.Cut(rest, "/")
	return role
}

func envOr(k, fallback string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return fallback
}

func mustEnv(k string) string {
	v := os.Getenv(k)
	if v == "" {
		panic(fmt.Sprintf("required environment variable %s is unset", k))
	}
	return v
}
