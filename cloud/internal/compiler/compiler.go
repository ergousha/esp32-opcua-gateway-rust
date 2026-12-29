package compiler

import (
	"cmp"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"slices"
	"strconv"
	"strings"
)

// Hardware and wire limits mirrored from gateway-core.
const (
	DefaultMaxTags         uint32 = 250
	DefaultMaxBundleBytes  uint32 = 10 * 1024
	DefaultBatchMaxBytes          = 3700
	PublishBatchBytes             = 5000
	MaxBatchBytes                 = 32 * 1024
	MinPublishBatchAgeMs          = 10_000
	DefaultBatchMaxItems          = 1000
	DefaultBatchMaxAgeMs          = 60_000
	DefaultMaxSilenceS     uint32 = 3600
	MaxMaxSilenceS         uint32 = 86_400
	DefaultSessionTimeout  uint32 = 60_000
	DefaultKeepaliveMs     uint32 = 10_000
	DefaultPublishMs       uint32 = 1000
	MinScanRateMs          uint32 = 50
	MaxScanRateMs          uint32 = 3_600_000
	MaxIdentifierLen              = 128
	SecurityNone                  = "None"
	BasicIngestPrefix             = "$aws/rules/gateway_"
	FirehoseBillingUnit           = 5120
)

// DeviceLimits carries per-device bundle limits advertised via reported.caps.
type DeviceLimits struct {
	MaxTags        uint32 `json:"max_tags"`
	MaxBundleBytes uint32 `json:"max_bundle_bytes"`
}

// DefaultLimits returns the ESP32-S3R8 default profile.
func DefaultLimits() DeviceLimits {
	return DeviceLimits{
		MaxTags:        DefaultMaxTags,
		MaxBundleBytes: DefaultMaxBundleBytes,
	}
}

// Normalize fills zero limits with ESP32-S3 defaults.
func (l DeviceLimits) Normalize() DeviceLimits {
	if l.MaxTags == 0 {
		l.MaxTags = DefaultMaxTags
	}
	if l.MaxBundleBytes == 0 {
		l.MaxBundleBytes = DefaultMaxBundleBytes
	}
	return l
}

// InstanceConfig mirrors gateway-core InstanceSettings (publish_ms is kept
// internal and defaulted to 1000 for wire compatibility).
type InstanceConfig struct {
	Endpoint         string `json:"endpoint"`
	NS               uint16 `json:"ns"`
	NSURI            string `json:"ns_uri,omitempty"`
	IDType           string `json:"id_type"`
	SecMode          string `json:"sec_mode,omitempty"`
	SecPolicy        string `json:"sec_policy,omitempty"`
	SessionTimeoutMs uint32 `json:"session_timeout_ms"`
	KeepaliveMs      uint32 `json:"keepalive_ms"`
	PublishMs        uint32 `json:"publish_ms,omitempty"`
}

// TelemetryConfig mirrors gateway-core TelemetrySettings.
type TelemetryConfig struct {
	Topic         string `json:"topic"`
	QoS           uint8  `json:"qos"`
	BatchMaxItems int    `json:"batch_max_items"`
	BatchMaxBytes int    `json:"batch_max_bytes"`
	BatchMaxAgeMs uint64 `json:"batch_max_age_ms"`
	MaxSilenceS   uint32 `json:"max_silence_s"`
}

// TagConfig is the cloud authoring representation of a single OPC UA tag.
type TagConfig struct {
	TagUUID     string   `json:"tag_uuid"`
	Alias       uint32   `json:"alias"`
	Address     string   `json:"address"`
	ScanRateMs  uint32   `json:"scan_rate_ms"`
	Deadband    *float64 `json:"deadband,omitempty"`
	IDType      string   `json:"id_type,omitempty"`
	DataType    string   `json:"data_type,omitempty"`
	Label       string   `json:"label,omitempty"`
	Unit        string   `json:"unit,omitempty"`
	Description string   `json:"description,omitempty"`
	Enabled     bool     `json:"enabled"`
}

// GatewayConfig is the complete authoring state for a single (tenant_id, thing).
type GatewayConfig struct {
	TenantID      string          `json:"tenant_id"`
	Thing         string          `json:"thing"`
	Enabled       bool            `json:"enabled"`
	ActiveVersion uint32          `json:"active_version"`
	NextAlias     uint32          `json:"next_alias"`
	Instance      InstanceConfig  `json:"instance"`
	Telemetry     TelemetryConfig `json:"telemetry"`
	Tags          []TagConfig     `json:"tags"`
}

// DefaultConfig returns a valid starting authoring config for a thing.
func DefaultConfig(tenantID, thing string, localMode bool) GatewayConfig {
	if tenantID == "" {
		tenantID = "default"
	}
	topic := DefaultTelemetryTopic(thing, localMode)
	endpoint := "opc.tcp://opcua-test-server:4855/ergousha/test"
	nsURI := "urn:ergousha:opcua-test"
	if !localMode {
		endpoint = ""
		nsURI = ""
	}
	return GatewayConfig{
		TenantID:  tenantID,
		Thing:     thing,
		Enabled:   true,
		NextAlias: 1,
		Instance: InstanceConfig{
			Endpoint:         endpoint,
			NS:               2,
			NSURI:            nsURI,
			IDType:           "s",
			SecMode:          SecurityNone,
			SecPolicy:        SecurityNone,
			SessionTimeoutMs: DefaultSessionTimeout,
			KeepaliveMs:      DefaultKeepaliveMs,
			PublishMs:        DefaultPublishMs,
		},
		Telemetry: TelemetryConfig{
			Topic:         topic,
			QoS:           1,
			BatchMaxItems: DefaultBatchMaxItems,
			BatchMaxBytes: DefaultBatchMaxBytes,
			BatchMaxAgeMs: DefaultBatchMaxAgeMs,
			MaxSilenceS:   DefaultMaxSilenceS,
		},
		Tags: []TagConfig{},
	}
}

// DefaultTelemetryTopic returns the preferred Basic Ingest topic.
func DefaultTelemetryTopic(thing string, _ bool) string {
	return fmt.Sprintf("$aws/rules/gateway_opcua_telemetry_ingest/%s", thing)
}

// BundleTopic returns the canonical retained MQTT topic for bundle version v.
func BundleTopic(thing string, version uint32) string {
	return fmt.Sprintf("cmd/%s/opcua/tags/v%d", thing, version)
}

// WireTagGroup matches gateway_core::bundle::TagGroup field-for-field.
type WireTagGroup struct {
	R  uint32   `json:"r"`
	D  *float64 `json:"d,omitempty"`
	I  string   `json:"i,omitempty"`
	ID []uint32 `json:"id"`
	A  []string `json:"a"`
}

// WireTagBundle matches gateway_core::bundle::TagBundle field-for-field.
type WireTagBundle struct {
	V uint32         `json:"v"`
	G []WireTagGroup `json:"g"`
}

// WireCfgRef matches gateway_core::settings::CfgRef.
type WireCfgRef struct {
	V      uint32 `json:"v"`
	N      int    `json:"n"`
	SHA256 string `json:"sha256"`
	Topic  string `json:"topic"`
}

// WireInstanceSettings matches gateway_core::settings::InstanceSettings.
// NSURI is a pointer without omitempty so clearing it emits `"ns_uri": null`,
// which deletes the key during AWS IoT UpdateThingShadow merges.
type WireInstanceSettings struct {
	Endpoint         string  `json:"endpoint"`
	NS               uint16  `json:"ns"`
	NSURI            *string `json:"ns_uri"`
	IDType           string  `json:"id_type"`
	SecMode          string  `json:"sec_mode"`
	SecPolicy        string  `json:"sec_policy"`
	SessionTimeoutMs uint32  `json:"session_timeout_ms"`
	KeepaliveMs      uint32  `json:"keepalive_ms"`
	PublishMs        uint32  `json:"publish_ms"`
}

// WireTelemetrySettings matches gateway_core::settings::TelemetrySettings.
type WireTelemetrySettings struct {
	Topic         string `json:"topic"`
	QoS           uint8  `json:"qos"`
	BatchMaxItems int    `json:"batch_max_items"`
	BatchMaxBytes int    `json:"batch_max_bytes"`
	BatchMaxAgeMs uint64 `json:"batch_max_age_ms"`
	MaxSilenceS   uint32 `json:"max_silence_s"`
}

// WireDesiredSettings matches gateway_core::settings::DesiredSettings.
type WireDesiredSettings struct {
	Enabled   bool                  `json:"enabled"`
	Instance  WireInstanceSettings  `json:"instance"`
	Telemetry WireTelemetrySettings `json:"telemetry"`
	Cfg       WireCfgRef            `json:"cfg"`
}

// CostEstimate summarizes telemetry billing profile for the UI preview.
type CostEstimate struct {
	BasicIngest          bool    `json:"basic_ingest"`
	EffectiveBatchBytes  int     `json:"effective_batch_bytes"`
	EffectiveBatchAgeMs  uint64  `json:"effective_batch_age_ms"`
	MaxFirehoseRecordB   int     `json:"max_firehose_record_bytes"`
	FirehoseUnitsPerMsg  int     `json:"firehose_units_per_batch"`
	EstBatchesPerMin     float64 `json:"est_batches_per_min"`
	EstSamplesPerSec     float64 `json:"est_samples_per_sec"`
	DistinctScanRates    int     `json:"distinct_scan_rates"`
	SubscriptionWarning  string  `json:"subscription_warning,omitempty"`
	FirehoseUnitsWarning string  `json:"firehose_units_warning,omitempty"`
}

// CompileResult holds the canonical wire artifacts and validation diagnostics.
type CompileResult struct {
	Version      uint32              `json:"version"`
	EnabledTags  int                 `json:"enabled_tags"`
	GroupCount   int                 `json:"group_count"`
	BundleBytes  int                 `json:"bundle_bytes"`
	SHA256       string              `json:"sha256"`
	BundleTopic  string              `json:"bundle_topic"`
	BundleJSON   []byte              `json:"-"`
	Bundle       WireTagBundle       `json:"bundle"`
	Desired      WireDesiredSettings `json:"desired"`
	Warnings     []string            `json:"warnings,omitempty"`
	CostEstimate CostEstimate        `json:"cost_estimate"`
}

// IsNumericDataType returns true when OPC UA absolute deadband filters are
// supported for the given OPC UA built-in DataType name.
func IsNumericDataType(dt string) bool {
	switch strings.TrimSpace(dt) {
	case "SByte", "Byte", "Int16", "UInt16", "Int32", "UInt32", "Int64", "UInt64", "Float", "Double":
		return true
	default:
		return false
	}
}

// IsNonNumericDataType returns true when dt is explicitly known to reject
// OPC UA DeadbandType::Absolute with BadFilterNotAllowed.
func IsNonNumericDataType(dt string) bool {
	s := strings.TrimSpace(dt)
	if s == "" {
		return false
	}
	return !IsNumericDataType(s)
}

// CanonicalDeadband returns nil for nil or 0.0, an error for NaN/Inf/negative,
// and a normalized positive float64 otherwise.
func CanonicalDeadband(d *float64) (*float64, error) {
	if d == nil {
		return nil, nil
	}
	v := *d
	if math.IsNaN(v) || math.IsInf(v, 0) || v < 0 {
		return nil, fmt.Errorf("invalid deadband %v: must be finite and >= 0", v)
	}
	if v == 0 {
		return nil, nil
	}
	cp := v
	return &cp, nil
}

// ValidateTopic mirrors gateway_core::settings::validate_topic.
func ValidateTopic(topic string) error {
	if topic == "" || len(topic) > 256 || strings.ContainsAny(topic, "+#\x00") {
		return fmt.Errorf("invalid MQTT topic %q", topic)
	}
	if strings.HasPrefix(topic, "$") {
		if !strings.HasPrefix(topic, BasicIngestPrefix) {
			return fmt.Errorf("invalid MQTT topic %q", topic)
		}
		rest := strings.TrimPrefix(topic, BasicIngestPrefix)
		rule, thing, ok := strings.Cut(rest, "/")
		if !ok || rule == "" || thing == "" || strings.Contains(thing, "/") {
			return fmt.Errorf("invalid MQTT topic %q", topic)
		}
		for i := 0; i < len(rule); i++ {
			b := rule[i]
			if !((b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z') || (b >= '0' && b <= '9') || b == '_') {
				return fmt.Errorf("invalid MQTT topic %q", topic)
			}
		}
	}
	return nil
}

// ValidateIDType checks that idType is one of s, i, g, b.
func ValidateIDType(idType string) error {
	switch idType {
	case "s", "i", "g", "b":
		return nil
	default:
		return fmt.Errorf("invalid id_type %q (expected s, i, g, or b)", idType)
	}
}

// ValidateAddress mirrors gateway_core::node::node_id_string validation.
func ValidateAddress(idType, address string) error {
	if err := ValidateIDType(idType); err != nil {
		return err
	}
	if address == "" {
		return errors.New("empty node address")
	}
	if len(address) > MaxIdentifierLen {
		return fmt.Errorf("node address too long (%d > %d)", len(address), MaxIdentifierLen)
	}
	switch idType {
	case "s":
		if strings.Contains(address, ";") {
			return fmt.Errorf("string node address %q must not contain ';'", address)
		}
	case "i":
		if _, err := strconv.ParseUint(address, 10, 32); err != nil {
			return fmt.Errorf("not a numeric node identifier: %s", address)
		}
	case "g":
		if !isGUID(address) {
			return fmt.Errorf("not a GUID node identifier: %s", address)
		}
	case "b":
		if !isStandardBase64(address) {
			return fmt.Errorf("not a base64 node identifier: %s", address)
		}
	}
	return nil
}

func isGUID(s string) bool {
	groups := [5]int{8, 4, 4, 4, 12}
	parts := strings.Split(s, "-")
	if len(parts) != 5 {
		return false
	}
	for i, p := range parts {
		if len(p) != groups[i] {
			return false
		}
		for j := 0; j < len(p); j++ {
			b := p[j]
			if !((b >= '0' && b <= '9') || (b >= 'a' && b <= 'f') || (b >= 'A' && b <= 'F')) {
				return false
			}
		}
	}
	return true
}

func isStandardBase64(s string) bool {
	if s == "" || len(s)%4 != 0 {
		return false
	}
	pad := 0
	for i := len(s) - 1; i >= 0 && s[i] == '='; i-- {
		pad++
	}
	if pad > 2 {
		return false
	}
	for i := 0; i < len(s)-pad; i++ {
		b := s[i]
		ok := (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9') || b == '+' || b == '/'
		if !ok {
			return false
		}
	}
	return true
}

// FirehoseRecordBytes mirrors gateway_core::batcher::firehose_record_bytes.
func FirehoseRecordBytes(gzipWireBytes, thingLen int) int {
	return ((gzipWireBytes+2)/3)*4 + thingLen + 44
}

// EstimateCost computes expected batching and billing characteristics.
func EstimateCost(cfg GatewayConfig, enabledTags []TagConfig) CostEstimate {
	effBytes := min(cfg.Telemetry.BatchMaxBytes, PublishBatchBytes)
	if effBytes <= 0 {
		effBytes = DefaultBatchMaxBytes
	}
	effAge := max(cfg.Telemetry.BatchMaxAgeMs, MinPublishBatchAgeMs)
	maxRecord := FirehoseRecordBytes(effBytes, len(cfg.Thing))
	units := (maxRecord + FirehoseBillingUnit - 1) / FirehoseBillingUnit
	if units < 1 {
		units = 1
	}

	rates := make(map[uint32]struct{})
	var samplesPerSec float64
	for _, t := range enabledTags {
		rates[t.ScanRateMs] = struct{}{}
		if t.ScanRateMs > 0 {
			samplesPerSec += 1000.0 / float64(t.ScanRateMs)
		}
	}

	// Assume ~600 samples per 3,700 B compressed batch (scaled linearly with effBytes).
	samplesPerBatch := math.Max(1, float64(effBytes)/3700.0*600.0)
	byRate := (samplesPerSec * 60.0) / samplesPerBatch
	byAge := 60_000.0 / float64(effAge)
	estBatches := math.Max(byRate, byAge)
	if len(enabledTags) == 0 {
		estBatches = 0
	}
	if estBatches > 6.0 {
		estBatches = 6.0
	}

	est := CostEstimate{
		BasicIngest:         strings.HasPrefix(cfg.Telemetry.Topic, BasicIngestPrefix),
		EffectiveBatchBytes: effBytes,
		EffectiveBatchAgeMs: effAge,
		MaxFirehoseRecordB:  maxRecord,
		FirehoseUnitsPerMsg: units,
		EstBatchesPerMin:    math.Round(estBatches*10) / 10,
		EstSamplesPerSec:    math.Round(samplesPerSec*10) / 10,
		DistinctScanRates:   len(rates),
	}
	if len(rates) > 5 {
		est.SubscriptionWarning = fmt.Sprintf("%d distinct scan rates create %d OPC UA subscriptions (recommended <= 5)", len(rates), len(rates))
	}
	if effBytes > DefaultBatchMaxBytes {
		est.FirehoseUnitsWarning = fmt.Sprintf("batch_max_bytes=%d expands to %d B in Base64+JSON (%d× 5 KB Firehose billing units); <= %d B fits in 1 unit",
			effBytes, maxRecord, units, DefaultBatchMaxBytes)
	}
	return est
}

// NormalizeAndAllocate fills defaults, canonicalizes deadbands, validates
// uniqueness, and mints missing UUIDv7s and monotonic u32 aliases.
func NormalizeAndAllocate(cfg *GatewayConfig) error {
	if cfg.TenantID == "" {
		cfg.TenantID = "default"
	}
	if cfg.Instance.IDType == "" {
		cfg.Instance.IDType = "s"
	}
	if cfg.Instance.SecMode == "" {
		cfg.Instance.SecMode = SecurityNone
	}
	if cfg.Instance.SecPolicy == "" {
		cfg.Instance.SecPolicy = SecurityNone
	}
	if cfg.Instance.SessionTimeoutMs == 0 {
		cfg.Instance.SessionTimeoutMs = DefaultSessionTimeout
	}
	if cfg.Instance.KeepaliveMs == 0 {
		cfg.Instance.KeepaliveMs = DefaultKeepaliveMs
	}
	// publish_ms is wire-compat only; default internally to 1000.
	if cfg.Instance.PublishMs == 0 {
		cfg.Instance.PublishMs = DefaultPublishMs
	}
	if cfg.Telemetry.BatchMaxItems == 0 {
		cfg.Telemetry.BatchMaxItems = DefaultBatchMaxItems
	}
	if cfg.Telemetry.BatchMaxBytes == 0 {
		cfg.Telemetry.BatchMaxBytes = DefaultBatchMaxBytes
	}
	if cfg.Telemetry.BatchMaxAgeMs == 0 {
		cfg.Telemetry.BatchMaxAgeMs = DefaultBatchMaxAgeMs
	}

	if cfg.NextAlias == 0 {
		cfg.NextAlias = 1
	}
	for _, t := range cfg.Tags {
		if t.Alias >= cfg.NextAlias {
			cfg.NextAlias = t.Alias + 1
		}
	}

	for i := range cfg.Tags {
		t := &cfg.Tags[i]
		t.Address = strings.TrimSpace(t.Address)
		t.IDType = strings.TrimSpace(t.IDType)
		t.DataType = strings.TrimSpace(t.DataType)
		t.Label = strings.TrimSpace(t.Label)
		t.Unit = strings.TrimSpace(t.Unit)
		t.Description = strings.TrimSpace(t.Description)

		db, err := CanonicalDeadband(t.Deadband)
		if err != nil {
			return fmt.Errorf("tag %q: %w", t.Address, err)
		}
		t.Deadband = db

		if strings.TrimSpace(t.TagUUID) == "" {
			u, err := NewUUIDv7()
			if err != nil {
				return err
			}
			t.TagUUID = u.String()
		} else {
			u, err := ParseUUID(t.TagUUID)
			if err != nil {
				return fmt.Errorf("tag %q: %w", t.Address, err)
			}
			t.TagUUID = u.String()
		}
		if t.Alias == 0 {
			t.Alias = cfg.NextAlias
			cfg.NextAlias++
		}
	}
	return nil
}

// ValidateAuthoring validates settings and all tags (enabled and disabled) for
// draft saves without requiring non-empty tags when disabled or drafting.
func ValidateAuthoring(cfg GatewayConfig, limits DeviceLimits) ([]string, error) {
	limits = limits.Normalize()
	if err := ValidateIDType(cfg.Instance.IDType); err != nil {
		return nil, err
	}

	seenUUID := make(map[string]struct{}, len(cfg.Tags))
	seenAlias := make(map[uint32]struct{}, len(cfg.Tags))
	seenAddr := make(map[string]struct{}, len(cfg.Tags))
	var warnings []string

	for _, t := range cfg.Tags {
		if _, err := ParseUUID(t.TagUUID); err != nil {
			return nil, fmt.Errorf("tag %q: %w", t.Address, err)
		}
		if _, dup := seenUUID[t.TagUUID]; dup {
			return nil, fmt.Errorf("duplicate tag_uuid %s", t.TagUUID)
		}
		seenUUID[t.TagUUID] = struct{}{}

		if t.Alias == 0 {
			return nil, fmt.Errorf("tag %q: alias must be >= 1", t.Address)
		}
		if _, dup := seenAlias[t.Alias]; dup {
			return nil, fmt.Errorf("duplicate tag alias %d", t.Alias)
		}
		seenAlias[t.Alias] = struct{}{}

		if _, dup := seenAddr[t.Address]; dup {
			return nil, fmt.Errorf("duplicate address %q", t.Address)
		}
		seenAddr[t.Address] = struct{}{}

		idType := t.IDType
		if idType == "" {
			idType = cfg.Instance.IDType
		}
		if err := ValidateAddress(idType, t.Address); err != nil {
			return nil, fmt.Errorf("tag %q: %w", t.Address, err)
		}
		if t.ScanRateMs < MinScanRateMs || t.ScanRateMs > MaxScanRateMs {
			return nil, fmt.Errorf("tag %q: scan_rate_ms %d outside %d..=%d", t.Address, t.ScanRateMs, MinScanRateMs, MaxScanRateMs)
		}
		db, err := CanonicalDeadband(t.Deadband)
		if err != nil {
			return nil, fmt.Errorf("tag %q: %w", t.Address, err)
		}
		if db != nil && IsNonNumericDataType(t.DataType) {
			warnings = append(warnings, fmt.Sprintf("tag %q (%s) has deadband=%v; OPC UA servers reject deadband on non-numeric types (BadFilterNotAllowed)", t.Address, t.DataType, *db))
		}
	}

	// Validate instance and telemetry settings if endpoint or topic is populated.
	if cfg.Instance.Endpoint != "" {
		if err := validateInstance(cfg.Instance); err != nil {
			return nil, err
		}
	}
	if cfg.Telemetry.Topic != "" {
		if err := validateTelemetry(cfg.Telemetry); err != nil {
			return nil, err
		}
	}
	if uint32(countEnabled(cfg.Tags)) > limits.MaxTags {
		return nil, fmt.Errorf("%d enabled tags exceed device cap %d", countEnabled(cfg.Tags), limits.MaxTags)
	}
	return warnings, nil
}

func countEnabled(tags []TagConfig) int {
	n := 0
	for _, t := range tags {
		if t.Enabled {
			n++
		}
	}
	return n
}

func validateInstance(inst InstanceConfig) error {
	if !strings.HasPrefix(inst.Endpoint, "opc.tcp://") || len(inst.Endpoint) < len("opc.tcp://x") {
		return fmt.Errorf("endpoint must be an opc.tcp:// URL, got %q", inst.Endpoint)
	}
	if err := ValidateIDType(inst.IDType); err != nil {
		return err
	}
	if !strings.EqualFold(inst.SecPolicy, SecurityNone) {
		return fmt.Errorf("sec_policy=%q is not supported; only %q is allowed", inst.SecPolicy, SecurityNone)
	}
	if !strings.EqualFold(inst.SecMode, SecurityNone) {
		return fmt.Errorf("sec_mode=%q is not supported; only %q is allowed", inst.SecMode, SecurityNone)
	}
	if inst.SessionTimeoutMs < 10_000 || inst.SessionTimeoutMs > 600_000 {
		return fmt.Errorf("session_timeout_ms=%d outside 10000..=600000", inst.SessionTimeoutMs)
	}
	if inst.KeepaliveMs < 1_000 || inst.KeepaliveMs > 60_000 {
		return fmt.Errorf("keepalive_ms=%d outside 1000..=60000", inst.KeepaliveMs)
	}
	publishMs := inst.PublishMs
	if publishMs == 0 {
		publishMs = DefaultPublishMs
	}
	if publishMs < MinScanRateMs || publishMs > MaxScanRateMs {
		return fmt.Errorf("publish_ms=%d outside %d..=%d", publishMs, MinScanRateMs, MaxScanRateMs)
	}
	return nil
}

func validateTelemetry(tel TelemetryConfig) error {
	if err := ValidateTopic(tel.Topic); err != nil {
		return err
	}
	if tel.QoS > 1 {
		return fmt.Errorf("qos=%d outside 0..=1", tel.QoS)
	}
	if tel.BatchMaxItems < 1 || tel.BatchMaxItems > 2000 {
		return fmt.Errorf("batch_max_items=%d outside 1..=2000", tel.BatchMaxItems)
	}
	if tel.BatchMaxBytes < 512 || tel.BatchMaxBytes > MaxBatchBytes {
		return fmt.Errorf("batch_max_bytes=%d outside 512..=%d", tel.BatchMaxBytes, MaxBatchBytes)
	}
	if tel.BatchMaxAgeMs < 100 || tel.BatchMaxAgeMs > 60_000 {
		return fmt.Errorf("batch_max_age_ms=%d outside 100..=60000", tel.BatchMaxAgeMs)
	}
	if tel.MaxSilenceS > MaxMaxSilenceS {
		return fmt.Errorf("max_silence_s=%d outside 0..=%d", tel.MaxSilenceS, MaxMaxSilenceS)
	}
	return nil
}

type groupKey struct {
	r      uint32
	hasD   bool
	dBits  uint64
	dVal   float64
	idType string
}

// Compile validates cfg strictly for deployment at bundleVersion and produces
// the canonical zero-whitespace wire bundle JSON, SHA-256, and opcua desired
// shadow document matching gateway-core byte-for-byte.
func Compile(cfg GatewayConfig, bundleVersion uint32, limits DeviceLimits) (CompileResult, error) {
	limits = limits.Normalize()
	if bundleVersion == 0 {
		return CompileResult{}, errors.New("bundle version must be >= 1")
	}
	if cfg.Thing == "" {
		return CompileResult{}, errors.New("thing name is required")
	}

	// Ensure defaults on read-only copy.
	if cfg.Instance.IDType == "" {
		cfg.Instance.IDType = "s"
	}
	if cfg.Instance.SecMode == "" {
		cfg.Instance.SecMode = SecurityNone
	}
	if cfg.Instance.SecPolicy == "" {
		cfg.Instance.SecPolicy = SecurityNone
	}
	if cfg.Instance.PublishMs == 0 {
		cfg.Instance.PublishMs = DefaultPublishMs
	}

	if err := validateInstance(cfg.Instance); err != nil {
		return CompileResult{}, err
	}
	if err := validateTelemetry(cfg.Telemetry); err != nil {
		return CompileResult{}, err
	}

	warnings, err := ValidateAuthoring(cfg, limits)
	if err != nil {
		return CompileResult{}, err
	}

	enabled := make([]TagConfig, 0, len(cfg.Tags))
	for _, t := range cfg.Tags {
		if t.Enabled {
			enabled = append(enabled, t)
		}
	}
	if len(enabled) == 0 {
		return CompileResult{}, errors.New("bundle contains no enabled tags")
	}
	if uint32(len(enabled)) > limits.MaxTags {
		return CompileResult{}, fmt.Errorf("%d enabled tags requested, device cap is %d", len(enabled), limits.MaxTags)
	}

	grouped := make(map[groupKey][]TagConfig)
	keys := make([]groupKey, 0)

	for _, t := range enabled {
		db, err := CanonicalDeadband(t.Deadband)
		if err != nil {
			return CompileResult{}, err
		}
		if db != nil && IsNonNumericDataType(t.DataType) {
			return CompileResult{}, fmt.Errorf("tag %q has non-numeric data_type %q with deadband=%v; remove deadband before deploying", t.Address, t.DataType, *db)
		}
		effIDType := t.IDType
		if effIDType == "" || effIDType == cfg.Instance.IDType {
			effIDType = ""
		}
		k := groupKey{
			r:      t.ScanRateMs,
			idType: effIDType,
		}
		if db != nil {
			k.hasD = true
			k.dVal = *db
			k.dBits = math.Float64bits(*db)
		}
		if _, exists := grouped[k]; !exists {
			keys = append(keys, k)
		}
		grouped[k] = append(grouped[k], t)
	}

	// Deterministic group order: (r asc, hasD asc [nil before Some], dVal asc, idType asc ["" before explicit]).
	slices.SortFunc(keys, func(a, b groupKey) int {
		if c := cmp.Compare(a.r, b.r); c != 0 {
			return c
		}
		if a.hasD != b.hasD {
			if !a.hasD {
				return -1
			}
			return 1
		}
		if a.hasD {
			if c := cmp.Compare(a.dVal, b.dVal); c != 0 {
				return c
			}
		}
		return cmp.Compare(a.idType, b.idType)
	})

	wireGroups := make([]WireTagGroup, 0, len(keys))
	for _, k := range keys {
		members := grouped[k]
		// Deterministic tag order within each group: alias ascending.
		slices.SortFunc(members, func(a, b TagConfig) int {
			return cmp.Compare(a.Alias, b.Alias)
		})
		ids := make([]uint32, len(members))
		addrs := make([]string, len(members))
		for i, m := range members {
			ids[i] = m.Alias
			addrs[i] = m.Address
		}
		wg := WireTagGroup{
			R:  k.r,
			I:  k.idType,
			ID: ids,
			A:  addrs,
		}
		if k.hasD {
			v := k.dVal
			wg.D = &v
		}
		wireGroups = append(wireGroups, wg)
	}

	bundle := WireTagBundle{
		V: bundleVersion,
		G: wireGroups,
	}
	raw, err := json.Marshal(bundle)
	if err != nil {
		return CompileResult{}, fmt.Errorf("marshaling bundle: %w", err)
	}
	if uint32(len(raw)) > limits.MaxBundleBytes {
		return CompileResult{}, fmt.Errorf("bundle is %d B, device cap is %d B", len(raw), limits.MaxBundleBytes)
	}

	sum := sha256.Sum256(raw)
	digest := hex.EncodeToString(sum[:])
	bTopic := BundleTopic(cfg.Thing, bundleVersion)

	var nsURIPtr *string
	if strings.TrimSpace(cfg.Instance.NSURI) != "" {
		v := strings.TrimSpace(cfg.Instance.NSURI)
		nsURIPtr = &v
	}

	desired := WireDesiredSettings{
		Enabled: true,
		Instance: WireInstanceSettings{
			Endpoint:         cfg.Instance.Endpoint,
			NS:               cfg.Instance.NS,
			NSURI:            nsURIPtr,
			IDType:           cfg.Instance.IDType,
			SecMode:          SecurityNone,
			SecPolicy:        SecurityNone,
			SessionTimeoutMs: cfg.Instance.SessionTimeoutMs,
			KeepaliveMs:      cfg.Instance.KeepaliveMs,
			PublishMs:        cfg.Instance.PublishMs,
		},
		Telemetry: WireTelemetrySettings{
			Topic:         cfg.Telemetry.Topic,
			QoS:           cfg.Telemetry.QoS,
			BatchMaxItems: cfg.Telemetry.BatchMaxItems,
			BatchMaxBytes: cfg.Telemetry.BatchMaxBytes,
			BatchMaxAgeMs: cfg.Telemetry.BatchMaxAgeMs,
			MaxSilenceS:   cfg.Telemetry.MaxSilenceS,
		},
		Cfg: WireCfgRef{
			V:      bundleVersion,
			N:      len(enabled),
			SHA256: digest,
			Topic:  bTopic,
		},
	}

	return CompileResult{
		Version:      bundleVersion,
		EnabledTags:  len(enabled),
		GroupCount:   len(wireGroups),
		BundleBytes:  len(raw),
		SHA256:       digest,
		BundleTopic:  bTopic,
		BundleJSON:   raw,
		Bundle:       bundle,
		Desired:      desired,
		Warnings:     warnings,
		CostEstimate: EstimateCost(cfg, enabled),
	}, nil
}
