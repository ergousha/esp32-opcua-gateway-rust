package iot

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"time"

	mqtt "github.com/eclipse/paho.mqtt.golang"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/ingest"
)

const (
	maxRecentRows    = 2000
	maxRecentBatches = 120
)

type localShadowDoc struct {
	Desired         json.RawMessage `json:"desired,omitempty"`
	Reported        *ReportedShadow `json:"reported,omitempty"`
	Version         uint64          `json:"version"`
	PlatformEnabled bool            `json:"platform_enabled"`
	PlatformVersion uint64          `json:"platform_version"`
}

type localTelemetryBuf struct {
	batchesTotal   uint64
	rowsTotal      uint64
	wireBytesTotal uint64
	rawBytesTotal  uint64
	batches        []BatchStat
	rows           []ingest.EnrichedRow
}

// LocalMQTTClient implements Client against a local Mosquitto broker, embedding
// an AWS IoT Named Shadow responder (`opcua` + `platform`) and ingesting live
// `dt/+/opcua` + `$aws/rules/#` gzip batches through shared `internal/ingest`.
type LocalMQTTClient struct {
	client     mqtt.Client
	decoder    *ingest.Decoder
	archiveDir string
	shadowFile string
	tenantID   string

	mu           sync.RWMutex
	shadows      map[string]*localShadowDoc
	telemetry    map[string]*localTelemetryBuf
	publishedVer map[string]map[uint32]struct{}
	knownThings  map[string]struct{}
}

// LocalMQTTOptions configures LocalMQTTClient.
type LocalMQTTOptions struct {
	BrokerURL    string
	ClientID     string
	ArchiveDir   string
	ShadowFile   string
	TenantID     string
	DefaultThing string
	Decoder      *ingest.Decoder
}

// NewLocalMQTTClient connects to Mosquitto and starts the local shadow + ingest shim.
func NewLocalMQTTClient(opts LocalMQTTOptions) (*LocalMQTTClient, error) {
	if opts.TenantID == "" {
		opts.TenantID = "default"
	}
	if opts.ClientID == "" {
		opts.ClientID = fmt.Sprintf("gateway-api-local-%d", time.Now().UnixNano()%1_000_000)
	}
	if opts.ArchiveDir != "" {
		if err := os.MkdirAll(opts.ArchiveDir, 0o755); err != nil {
			return nil, fmt.Errorf("creating archive dir: %w", err)
		}
	}

	c := &LocalMQTTClient{
		decoder:      opts.Decoder,
		archiveDir:   opts.ArchiveDir,
		shadowFile:   opts.ShadowFile,
		tenantID:     opts.TenantID,
		shadows:      make(map[string]*localShadowDoc),
		telemetry:    make(map[string]*localTelemetryBuf),
		publishedVer: make(map[string]map[uint32]struct{}),
		knownThings:  make(map[string]struct{}),
	}
	if err := c.loadShadows(); err != nil {
		return nil, fmt.Errorf("loading persisted local shadows: %w", err)
	}
	if opts.DefaultThing != "" {
		c.knownThings[opts.DefaultThing] = struct{}{}
		c.ensureShadowLocked(opts.DefaultThing)
	}

	mopts := mqtt.NewClientOptions().
		AddBroker(opts.BrokerURL).
		SetClientID(opts.ClientID).
		SetAutoReconnect(true).
		SetConnectRetry(true).
		SetConnectRetryInterval(2 * time.Second).
		SetCleanSession(true).
		SetOrderMatters(false).
		SetOnConnectHandler(func(cli mqtt.Client) {
			c.subscribeAll(cli)
		})

	c.client = mqtt.NewClient(mopts)
	tok := c.client.Connect()
	if !tok.WaitTimeout(10 * time.Second) {
		return nil, fmt.Errorf("timeout connecting to MQTT broker %s", opts.BrokerURL)
	}
	if err := tok.Error(); err != nil {
		return nil, fmt.Errorf("connecting to MQTT broker %s: %w", opts.BrokerURL, err)
	}
	return c, nil
}

func (c *LocalMQTTClient) subscribeAll(cli mqtt.Client) {
	// Subscribe explicitly to BOTH `dt/+/opcua` AND `$aws/rules/#` because MQTT `#`
	// does not match `$`-prefixed topics on Mosquitto.
	subs := map[string]byte{
		"$aws/things/+/shadow/name/opcua/get":       1,
		"$aws/things/+/shadow/name/opcua/update":    1,
		"$aws/things/+/shadow/name/platform/get":    1,
		"$aws/things/+/shadow/name/platform/update": 1,
		"dt/+/opcua":                                1,
		"$aws/rules/#":                              1,
	}
	tok := cli.SubscribeMultiple(subs, c.onMessage)
	if tok.WaitTimeout(5*time.Second) && tok.Error() != nil {
		slog.Error("local MQTT subscribe failed", "err", tok.Error())
	} else {
		slog.Info("local MQTT shadow & telemetry shim subscribed")
	}
}

func (c *LocalMQTTClient) ensureShadowLocked(thing string) *localShadowDoc {
	c.knownThings[thing] = struct{}{}
	doc, ok := c.shadows[thing]
	if !ok {
		doc = &localShadowDoc{
			PlatformEnabled: true,
			PlatformVersion: 1,
		}
		c.shadows[thing] = doc
	}
	return doc
}

func (c *LocalMQTTClient) onMessage(_ mqtt.Client, msg mqtt.Message) {
	topic := msg.Topic()
	payload := msg.Payload()

	switch {
	case strings.HasPrefix(topic, "$aws/things/") && strings.HasSuffix(topic, "/shadow/name/opcua/get"):
		thing := extractShadowThing(topic)
		if thing != "" {
			c.handleOpcuaGet(thing)
		}
	case strings.HasPrefix(topic, "$aws/things/") && strings.HasSuffix(topic, "/shadow/name/opcua/update"):
		thing := extractShadowThing(topic)
		if thing != "" {
			c.handleOpcuaUpdate(thing, payload)
		}
	case strings.HasPrefix(topic, "$aws/things/") && strings.HasSuffix(topic, "/shadow/name/platform/get"):
		thing := extractShadowThing(topic)
		if thing != "" {
			c.handlePlatformGet(thing)
		}
	case strings.HasPrefix(topic, "$aws/things/") && strings.HasSuffix(topic, "/shadow/name/platform/update"):
		thing := extractShadowThing(topic)
		if thing != "" {
			c.handlePlatformUpdate(thing, payload)
		}
	case strings.HasPrefix(topic, "dt/") && strings.HasSuffix(topic, "/opcua"):
		parts := strings.Split(topic, "/")
		if len(parts) == 3 && parts[1] != "" {
			c.handleTelemetry(parts[1], topic, payload)
		}
	case strings.HasPrefix(topic, "$aws/rules/"):
		// Basic Ingest: $aws/rules/gateway_<rule>/<thing>
		parts := strings.Split(topic, "/")
		if len(parts) >= 4 && parts[len(parts)-1] != "" {
			c.handleTelemetry(parts[len(parts)-1], topic, payload)
		}
	}
}

func extractShadowThing(topic string) string {
	// $aws/things/<thing>/shadow/name/<name>/<action>
	parts := strings.Split(topic, "/")
	if len(parts) < 7 || parts[0] != "$aws" || parts[1] != "things" {
		return ""
	}
	return parts[2]
}

func (c *LocalMQTTClient) handleOpcuaGet(thing string) {
	c.mu.RLock()
	doc, ok := c.shadows[thing]
	var desired json.RawMessage
	var reported *ReportedShadow
	var ver uint64
	if ok && (len(doc.Desired) > 0 || doc.Reported != nil) {
		desired = append(json.RawMessage(nil), doc.Desired...)
		if doc.Reported != nil {
			cp := *doc.Reported
			reported = &cp
		}
		ver = doc.Version
	}
	c.mu.RUnlock()

	base := fmt.Sprintf("$aws/things/%s/shadow/name/opcua", thing)
	if len(desired) == 0 && reported == nil {
		rej, _ := json.Marshal(map[string]any{"code": 404, "message": "No shadow exists with name: opcua"})
		c.publishAsync(base+"/get/rejected", 1, false, rej)
		return
	}
	state := map[string]any{}
	if len(desired) > 0 {
		state["desired"] = desired
	}
	if reported != nil {
		state["reported"] = reported
	}
	env, _ := json.Marshal(map[string]any{
		"state":     state,
		"version":   ver,
		"timestamp": time.Now().Unix(),
	})
	c.publishAsync(base+"/get/accepted", 1, false, env)
}

func (c *LocalMQTTClient) handleOpcuaUpdate(thing string, payload []byte) {
	var req struct {
		State struct {
			Desired  json.RawMessage `json:"desired"`
			Reported json.RawMessage `json:"reported"`
		} `json:"state"`
	}
	base := fmt.Sprintf("$aws/things/%s/shadow/name/opcua", thing)
	if err := json.Unmarshal(payload, &req); err != nil {
		rej, _ := json.Marshal(map[string]any{"code": 400, "message": err.Error()})
		c.publishAsync(base+"/update/rejected", 1, false, rej)
		return
	}

	var deltaDesired json.RawMessage
	c.mu.Lock()
	doc := c.ensureShadowLocked(thing)
	if len(req.State.Reported) > 0 && string(req.State.Reported) != "null" {
		var rep ReportedShadow
		if err := json.Unmarshal(req.State.Reported, &rep); err == nil {
			doc.Reported = &rep
		}
	}
	if len(req.State.Desired) > 0 && string(req.State.Desired) != "null" {
		doc.Desired = append(json.RawMessage(nil), req.State.Desired...)
		deltaDesired = append(json.RawMessage(nil), req.State.Desired...)
	}
	doc.Version++
	ver := doc.Version
	if len(deltaDesired) > 0 {
		c.persistShadowsLocked()
	}
	c.mu.Unlock()

	acc, _ := json.Marshal(map[string]any{
		"state":     req.State,
		"version":   ver,
		"timestamp": time.Now().Unix(),
	})
	c.publishAsync(base+"/update/accepted", 1, false, acc)

	if len(deltaDesired) > 0 {
		delta, _ := json.Marshal(map[string]any{
			"state":     deltaDesired,
			"version":   ver,
			"timestamp": time.Now().Unix(),
		})
		c.publishAsync(base+"/update/delta", 1, false, delta)
	}
}

func (c *LocalMQTTClient) handlePlatformGet(thing string) {
	c.mu.Lock()
	doc := c.ensureShadowLocked(thing)
	enabled := doc.PlatformEnabled
	ver := doc.PlatformVersion
	c.mu.Unlock()

	env, _ := json.Marshal(map[string]any{
		"state": map[string]any{
			"desired": map[string]any{
				"telemetry": map[string]any{"enabled": enabled},
			},
		},
		"version":   ver,
		"timestamp": time.Now().Unix(),
	})
	c.publishAsync(fmt.Sprintf("$aws/things/%s/shadow/name/platform/get/accepted", thing), 1, false, env)
}

func (c *LocalMQTTClient) handlePlatformUpdate(thing string, payload []byte) {
	var req struct {
		State struct {
			Desired struct {
				Telemetry *struct {
					Enabled *bool `json:"enabled"`
				} `json:"telemetry"`
			} `json:"desired"`
		} `json:"state"`
	}
	if err := json.Unmarshal(payload, &req); err != nil {
		return
	}
	if req.State.Desired.Telemetry != nil && req.State.Desired.Telemetry.Enabled != nil {
		_ = c.SetLocalPlatformTelemetry(context.Background(), thing, *req.State.Desired.Telemetry.Enabled)
	}
}

func (c *LocalMQTTClient) handleTelemetry(thing, topic string, payload []byte) {
	if c.decoder == nil {
		return
	}
	rxMs := time.Now().UnixMilli()
	res, err := c.decoder.DecodeGzipBatch(context.Background(), c.tenantID, thing, payload, rxMs)
	if err != nil {
		slog.Warn("local telemetry decode failed", "thing", thing, "topic", topic, "err", err)
		return
	}

	ratio := 1.0
	if res.WireBytes > 0 {
		ratio = math.Round((float64(res.RawBytes)/float64(res.WireBytes))*100) / 100
	}
	fhBytes := compiler.FirehoseRecordBytes(res.WireBytes, len(thing))
	fhUnits := (fhBytes + compiler.FirehoseBillingUnit - 1) / compiler.FirehoseBillingUnit
	if fhUnits < 1 {
		fhUnits = 1
	}

	stat := BatchStat{
		Topic:               topic,
		CfgV:                res.CfgV,
		BatchTsMs:           res.BatchTsMs,
		RxTsMs:              rxMs,
		RowCount:            len(res.Rows),
		WireBytes:           res.WireBytes,
		RawBytes:            res.RawBytes,
		CompressionRatio:    ratio,
		FirehoseRecordBytes: fhBytes,
		FirehoseUnits:       fhUnits,
	}

	c.mu.Lock()
	c.knownThings[thing] = struct{}{}
	buf, ok := c.telemetry[thing]
	if !ok {
		buf = &localTelemetryBuf{}
		c.telemetry[thing] = buf
	}
	buf.batchesTotal++
	buf.rowsTotal += uint64(len(res.Rows))
	buf.wireBytesTotal += uint64(res.WireBytes)
	buf.rawBytesTotal += uint64(res.RawBytes)
	buf.batches = append(buf.batches, stat)
	if len(buf.batches) > maxRecentBatches {
		buf.batches = append([]BatchStat(nil), buf.batches[len(buf.batches)-maxRecentBatches:]...)
	}
	buf.rows = append(buf.rows, res.Rows...)
	if len(buf.rows) > maxRecentRows {
		buf.rows = append([]ingest.EnrichedRow(nil), buf.rows[len(buf.rows)-maxRecentRows:]...)
	}
	c.mu.Unlock()

	if c.archiveDir != "" && len(res.Rows) > 0 {
		if err := c.writeLocalArchiveChunk(thing, rxMs, res.Rows); err != nil {
			slog.Warn("writing local archive chunk failed", "thing", thing, "err", err)
		}
	}
}

func (c *LocalMQTTClient) writeLocalArchiveChunk(thing string, rxMs int64, rows []ingest.EnrichedRow) error {
	t := time.UnixMilli(rxMs).UTC()
	ndjson, err := ingest.MarshalNDJSON(rows)
	if err != nil {
		return err
	}
	var gzBuf bytes.Buffer
	zw := gzip.NewWriter(&gzBuf)
	if _, err := zw.Write(ndjson); err != nil {
		return err
	}
	if err := zw.Close(); err != nil {
		return err
	}
	rel := fmt.Sprintf("telemetry/dt=%s/hr=%02d/%d-%d.ndjson.gz",
		t.Format("2006-01-02"), t.Hour(), rxMs, time.Now().UnixNano()%10000)
	full := filepath.Join(c.archiveDir, thing, rel)
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		return err
	}
	return os.WriteFile(full, gzBuf.Bytes(), 0o600)
}

func (c *LocalMQTTClient) publishAsync(topic string, qos byte, retained bool, payload []byte) {
	if c.client == nil || !c.client.IsConnected() {
		return
	}
	tok := c.client.Publish(topic, qos, retained, payload)
	go func() {
		tok.WaitTimeout(5 * time.Second)
	}()
}

// ListThings implements Client.
func (c *LocalMQTTClient) ListThings(_ context.Context) ([]string, error) {
	c.mu.RLock()
	defer c.mu.RUnlock()
	out := make([]string, 0, len(c.knownThings))
	for k := range c.knownThings {
		out = append(out, k)
	}
	slices.Sort(out)
	return out, nil
}

// VerifyThing implements Client (local mode accepts any valid thing name).
func (c *LocalMQTTClient) VerifyThing(_ context.Context, thing string) error {
	if thing == "" || strings.ContainsAny(thing, "/+# ") {
		return fmt.Errorf("invalid thing name %q", thing)
	}
	return nil
}

// GetShadow implements Client.
func (c *LocalMQTTClient) GetShadow(_ context.Context, thing string) (ShadowState, error) {
	c.mu.Lock()
	doc := c.ensureShadowLocked(thing)
	enabled := doc.PlatformEnabled
	st := ShadowState{
		Version:                  doc.Version,
		PlatformTelemetryEnabled: &enabled,
	}
	if len(doc.Desired) > 0 {
		st.Desired = append(json.RawMessage(nil), doc.Desired...)
	}
	if doc.Reported != nil {
		cp := *doc.Reported
		cp.FailedSample = append([]FailedTag(nil), doc.Reported.FailedSample...)
		st.Reported = &cp
	}
	c.mu.Unlock()
	return st, nil
}

// PublishBundle publishes the retained bundle at version and prunes retained versions <= version-2.
func (c *LocalMQTTClient) PublishBundle(_ context.Context, thing string, version uint32, topic string, payload []byte) error {
	tok := c.client.Publish(topic, 1, true, payload)
	if !tok.WaitTimeout(5 * time.Second) {
		return errors.New("timeout publishing retained bundle")
	}
	if err := tok.Error(); err != nil {
		return fmt.Errorf("publishing retained bundle: %w", err)
	}

	// Prune retained bundles older than the last 2 versions (v <= version-2).
	toPrune := c.collectPruneVersions(thing, version)
	for _, oldV := range toPrune {
		oldTopic := compiler.BundleTopic(thing, oldV)
		ptok := c.client.Publish(oldTopic, 1, true, []byte{})
		ptok.WaitTimeout(5 * time.Second)
	}
	return nil
}

func (c *LocalMQTTClient) collectPruneVersions(thing string, current uint32) []uint32 {
	c.mu.Lock()
	defer c.mu.Unlock()
	vers, ok := c.publishedVer[thing]
	if !ok {
		vers = make(map[uint32]struct{})
		c.publishedVer[thing] = vers
	}
	vers[current] = struct{}{}
	var prune []uint32
	if current >= 3 {
		cutoff := current - 2
		// Always include v-2 even if API restarted between deploys.
		prune = append(prune, cutoff)
		for v := range vers {
			if v <= cutoff {
				if v != cutoff {
					prune = append(prune, v)
				}
				delete(vers, v)
			}
		}
	}
	return prune
}

// UpdateDesired updates local opcua shadow state.desired and emits update/delta.
func (c *LocalMQTTClient) UpdateDesired(_ context.Context, thing string, desired any) error {
	rawDesired, err := json.Marshal(desired)
	if err != nil {
		return err
	}
	c.mu.Lock()
	doc := c.ensureShadowLocked(thing)
	doc.Desired = rawDesired
	doc.Version++
	ver := doc.Version
	c.persistShadowsLocked()
	c.mu.Unlock()

	if c.client == nil {
		return nil
	}
	delta, _ := json.Marshal(map[string]any{
		"state":     json.RawMessage(rawDesired),
		"version":   ver,
		"timestamp": time.Now().Unix(),
	})
	tok := c.client.Publish(fmt.Sprintf("$aws/things/%s/shadow/name/opcua/update/delta", thing), 1, false, delta)
	if !tok.WaitTimeout(5 * time.Second) {
		return errors.New("timeout publishing shadow delta")
	}
	return tok.Error()
}

// SetLocalPlatformTelemetry toggles platform shadow telemetry.enabled locally and notifies gateway-host.
func (c *LocalMQTTClient) SetLocalPlatformTelemetry(_ context.Context, thing string, enabled bool) error {
	c.mu.Lock()
	doc := c.ensureShadowLocked(thing)
	doc.PlatformEnabled = enabled
	doc.PlatformVersion++
	ver := doc.PlatformVersion
	c.persistShadowsLocked()
	c.mu.Unlock()

	if c.client == nil {
		return nil
	}
	delta, _ := json.Marshal(map[string]any{
		"state": map[string]any{
			"telemetry": map[string]any{"enabled": enabled},
		},
		"version":   ver,
		"timestamp": time.Now().Unix(),
	})
	tok := c.client.Publish(fmt.Sprintf("$aws/things/%s/shadow/name/platform/update/delta", thing), 1, false, delta)
	if !tok.WaitTimeout(5 * time.Second) {
		return errors.New("timeout publishing platform shadow delta")
	}
	return tok.Error()
}

func (c *LocalMQTTClient) loadShadows() error {
	if c.shadowFile == "" {
		return nil
	}
	raw, err := os.ReadFile(c.shadowFile)
	if err != nil {
		if os.IsNotExist(err) {
			return nil
		}
		return err
	}
	if len(bytes.TrimSpace(raw)) == 0 {
		return nil
	}
	var saved map[string]*localShadowDoc
	if err := json.Unmarshal(raw, &saved); err != nil {
		return err
	}
	for thing, doc := range saved {
		if doc == nil {
			continue
		}
		c.shadows[thing] = doc
		c.knownThings[thing] = struct{}{}
	}
	return nil
}

func (c *LocalMQTTClient) persistShadowsLocked() {
	if c.shadowFile == "" {
		return
	}
	if err := os.MkdirAll(filepath.Dir(c.shadowFile), 0o755); err != nil {
		slog.Warn("creating shadow state dir failed", "err", err)
		return
	}
	raw, err := json.Marshal(c.shadows)
	if err != nil {
		slog.Warn("marshaling local shadows failed", "err", err)
		return
	}
	tmp := c.shadowFile + ".tmp"
	if err := os.WriteFile(tmp, raw, 0o600); err != nil {
		slog.Warn("writing local shadows failed", "err", err)
		return
	}
	if err := os.Rename(tmp, c.shadowFile); err != nil {
		slog.Warn("renaming local shadows failed", "err", err)
	}
}

// GetTelemetry returns recent enriched rows and compression/throughput stats from local ingest.
func (c *LocalMQTTClient) GetTelemetry(_ context.Context, thing string, limit int) (TelemetrySnapshot, error) {
	if limit <= 0 || limit > maxRecentRows {
		limit = 200
	}
	c.mu.RLock()
	defer c.mu.RUnlock()

	snap := TelemetrySnapshot{
		Thing:         thing,
		Mode:          "local",
		RecentBatches: []BatchStat{},
		Rows:          []ingest.EnrichedRow{},
	}
	buf, ok := c.telemetry[thing]
	if !ok {
		return snap, nil
	}
	snap.BatchesTotal = buf.batchesTotal
	snap.RowsTotal = buf.rowsTotal
	snap.WireBytesTotal = buf.wireBytesTotal
	snap.RawBytesTotal = buf.rawBytesTotal
	if buf.wireBytesTotal > 0 {
		snap.AvgCompression = math.Round((float64(buf.rawBytesTotal)/float64(buf.wireBytesTotal))*100) / 100
	}

	// Copy newest batches (up to 30) and newest rows (up to limit).
	bStart := max(len(buf.batches)-30, 0)
	snap.RecentBatches = append(snap.RecentBatches, buf.batches[bStart:]...)

	rStart := max(len(buf.rows)-limit, 0)
	snap.Rows = append(snap.Rows, buf.rows[rStart:]...)

	// Compute trailing-60s wire/raw rate.
	cutoff := time.Now().Add(-time.Minute).UnixMilli()
	var winBatches, winWire, winRaw int
	for _, b := range buf.batches {
		if b.RxTsMs >= cutoff {
			winBatches++
			winWire += b.WireBytes
			winRaw += b.RawBytes
		}
	}
	snap.BatchesPerMin = float64(winBatches)
	snap.WireKBPerMin = math.Round((float64(winWire)/1024.0)*100) / 100
	snap.RawKBPerMin = math.Round((float64(winRaw)/1024.0)*100) / 100
	return snap, nil
}

// ListArchives lists local .ndjson.gz archive chunks in [from, to].
func (c *LocalMQTTClient) ListArchives(_ context.Context, thing string, from, to time.Time, baseURL string) ([]ArchiveObject, error) {
	if c.archiveDir == "" {
		return []ArchiveObject{}, nil
	}
	root := filepath.Join(c.archiveDir, thing)
	if _, err := os.Stat(root); os.IsNotExist(err) {
		return []ArchiveObject{}, nil
	}
	var out []ArchiveObject
	err := filepath.WalkDir(root, func(path string, d os.DirEntry, walkErr error) error {
		if walkErr != nil || d.IsDir() || !strings.HasSuffix(d.Name(), ".ndjson.gz") {
			return nil
		}
		info, err := d.Info()
		if err != nil {
			return nil
		}
		mod := info.ModTime().UTC()
		if !from.IsZero() && mod.Before(from) {
			return nil
		}
		if !to.IsZero() && mod.After(to) {
			return nil
		}
		rel, err := filepath.Rel(root, path)
		if err != nil {
			return nil
		}
		key := filepath.ToSlash(rel)
		dlURL := fmt.Sprintf("%s/api/things/%s/telemetry/archive-file?key=%s",
			strings.TrimRight(baseURL, "/"), url.PathEscape(thing), url.QueryEscape(key))
		out = append(out, ArchiveObject{
			Key:          key,
			Size:         info.Size(),
			LastModified: mod.Format(time.RFC3339),
			URL:          dlURL,
		})
		return nil
	})
	if err != nil {
		return nil, err
	}
	slices.SortFunc(out, func(a, b ArchiveObject) int {
		return strings.Compare(a.Key, b.Key)
	})
	return out, nil
}

// ReadLocalArchive serves raw gzipped NDJSON bytes for a local archive key.
func (c *LocalMQTTClient) ReadLocalArchive(_ context.Context, thing, key string) ([]byte, error) {
	if c.archiveDir == "" {
		return nil, errors.New("local archive dir not configured")
	}
	clean := filepath.Clean(filepath.FromSlash(key))
	if strings.HasPrefix(clean, "..") || filepath.IsAbs(clean) || !strings.HasSuffix(clean, ".ndjson.gz") {
		return nil, errors.New("invalid archive key")
	}
	full := filepath.Join(c.archiveDir, thing, clean)
	return os.ReadFile(full)
}

// Close disconnects from Mosquitto.
func (c *LocalMQTTClient) Close() error {
	if c.client != nil && c.client.IsConnected() {
		c.client.Disconnect(250)
	}
	return nil
}
