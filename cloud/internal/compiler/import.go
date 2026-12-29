package compiler

import (
	"bytes"
	"encoding/csv"
	"encoding/json"
	"fmt"
	"io"
	"strconv"
	"strings"
)

// ImportMode determines how imported rows interact with existing tags.
type ImportMode string

const (
	ImportMerge   ImportMode = "merge"
	ImportReplace ImportMode = "replace"
)

// ImportRow represents one tag record from CSV or JSON import.
type ImportRow struct {
	TagUUID     string   `json:"tag_uuid"`
	Alias       uint32   `json:"alias,omitempty"`
	Address     string   `json:"address"`
	ScanRateMs  uint32   `json:"scan_rate_ms"`
	Deadband    *float64 `json:"deadband,omitempty"`
	IDType      string   `json:"id_type,omitempty"`
	DataType    string   `json:"data_type,omitempty"`
	Label       string   `json:"label,omitempty"`
	Unit        string   `json:"unit,omitempty"`
	Description string   `json:"description,omitempty"`
	Enabled     *bool    `json:"enabled,omitempty"`
}

// ImportRowError describes a validation error for a specific input row.
type ImportRowError struct {
	Row     int    `json:"row"`
	Address string `json:"address,omitempty"`
	Message string `json:"message"`
}

// ImportResult reports dry-run or applied batch import details.
type ImportResult struct {
	Mode              ImportMode       `json:"mode"`
	DryRun            bool             `json:"dry_run"`
	RowsParsed        int              `json:"rows_parsed"`
	NewTags           int              `json:"new_tags"`
	PreservedByUUID   int              `json:"preserved_by_uuid"`
	PreservedByAddr   int              `json:"preserved_by_address"`
	RemovedTags       int              `json:"removed_tags"`
	TotalTags         int              `json:"total_tags"`
	EnabledTags       int              `json:"enabled_tags"`
	Errors            []ImportRowError `json:"errors,omitempty"`
	Warnings          []string         `json:"warnings,omitempty"`
	BundleBytes       int              `json:"bundle_bytes"`
	MaxBundleBytes    uint32           `json:"max_bundle_bytes"`
	MaxTags           uint32           `json:"max_tags"`
	DistinctScanRates int              `json:"distinct_scan_rates"`
	CostEstimate      CostEstimate     `json:"cost_estimate"`
	Config            GatewayConfig    `json:"-"`
}

// ParseImportPayload parses either a JSON array of ImportRow or an RFC 4180 CSV
// (with canonical header row). Format may be "csv", "json", or "" (auto-detect).
func ParseImportPayload(data []byte, format string) ([]ImportRow, []ImportRowError, error) {
	trimmed := bytes.TrimSpace(data)
	if len(trimmed) == 0 {
		return nil, nil, fmt.Errorf("empty import payload")
	}
	f := strings.ToLower(strings.TrimSpace(format))
	if f == "" {
		if trimmed[0] == '[' || trimmed[0] == '{' {
			f = "json"
		} else {
			f = "csv"
		}
	}
	switch f {
	case "json":
		return parseImportJSON(trimmed)
	case "csv":
		return parseImportCSV(trimmed)
	default:
		return nil, nil, fmt.Errorf("unsupported import format %q (expected csv or json)", format)
	}
}

func parseImportJSON(data []byte) ([]ImportRow, []ImportRowError, error) {
	var rows []ImportRow
	if data[0] == '{' {
		var wrapper struct {
			Tags []ImportRow `json:"tags"`
		}
		if err := json.Unmarshal(data, &wrapper); err != nil {
			return nil, nil, fmt.Errorf("parsing JSON object: %w", err)
		}
		rows = wrapper.Tags
	} else {
		if err := json.Unmarshal(data, &rows); err != nil {
			return nil, nil, fmt.Errorf("parsing JSON array: %w", err)
		}
	}
	return rows, nil, nil
}

func parseImportCSV(data []byte) ([]ImportRow, []ImportRowError, error) {
	r := csv.NewReader(bytes.NewReader(data))
	r.FieldsPerRecord = -1
	r.TrimLeadingSpace = true

	header, err := r.Read()
	if err != nil {
		return nil, nil, fmt.Errorf("reading CSV header: %w", err)
	}
	cols := make(map[string]int, len(header))
	for i, h := range header {
		// Strip UTF-8 BOM if present on first column.
		h = strings.TrimPrefix(h, "\uFEFF")
		cols[strings.ToLower(strings.TrimSpace(h))] = i
	}
	if _, ok := cols["address"]; !ok {
		return nil, nil, fmt.Errorf("CSV header must include an 'address' column")
	}

	get := func(rec []string, name string) string {
		idx, ok := cols[name]
		if !ok || idx >= len(rec) {
			return ""
		}
		return strings.TrimSpace(rec[idx])
	}

	var rows []ImportRow
	var rowErrs []ImportRowError
	lineNum := 1
	for {
		rec, err := r.Read()
		if err == io.EOF {
			break
		}
		lineNum++
		if err != nil {
			rowErrs = append(rowErrs, ImportRowError{Row: lineNum, Message: err.Error()})
			continue
		}
		// Skip completely empty rows.
		allEmpty := true
		for _, field := range rec {
			if strings.TrimSpace(field) != "" {
				allEmpty = false
				break
			}
		}
		if allEmpty {
			continue
		}

		addr := get(rec, "address")
		scanStr := get(rec, "scan_rate_ms")
		var scanRate uint32 = 1000
		if scanStr != "" {
			v, err := strconv.ParseUint(scanStr, 10, 32)
			if err != nil {
				rowErrs = append(rowErrs, ImportRowError{Row: lineNum, Address: addr, Message: fmt.Sprintf("invalid scan_rate_ms %q", scanStr)})
				continue
			}
			scanRate = uint32(v)
		}

		var db *float64
		if dbStr := get(rec, "deadband"); dbStr != "" {
			v, err := strconv.ParseFloat(dbStr, 64)
			if err != nil {
				rowErrs = append(rowErrs, ImportRowError{Row: lineNum, Address: addr, Message: fmt.Sprintf("invalid deadband %q", dbStr)})
				continue
			}
			db = &v
		}

		var enabled *bool
		if enStr := get(rec, "enabled"); enStr != "" {
			b, err := strconv.ParseBool(enStr)
			if err != nil {
				rowErrs = append(rowErrs, ImportRowError{Row: lineNum, Address: addr, Message: fmt.Sprintf("invalid enabled %q", enStr)})
				continue
			}
			enabled = &b
		}

		rows = append(rows, ImportRow{
			TagUUID:     get(rec, "tag_uuid"),
			Address:     addr,
			ScanRateMs:  scanRate,
			Deadband:    db,
			IDType:      get(rec, "id_type"),
			DataType:    get(rec, "data_type"),
			Label:       get(rec, "label"),
			Unit:        get(rec, "unit"),
			Description: get(rec, "description"),
			Enabled:     enabled,
		})
	}
	return rows, rowErrs, nil
}

// ApplyImport merges or replaces rows into base while preserving existing
// (UUIDv7, alias) identities by tag_uuid first and address second.
// Does not mutate base; returns the candidate updated GatewayConfig inside
// ImportResult.
func ApplyImport(base GatewayConfig, rows []ImportRow, parseErrors []ImportRowError, mode ImportMode, dryRun bool, limits DeviceLimits) ImportResult {
	limits = limits.Normalize()
	if mode != ImportReplace {
		mode = ImportMerge
	}

	nextCfg := base
	nextCfg.Tags = append([]TagConfig(nil), base.Tags...)
	if nextCfg.Instance.IDType == "" {
		nextCfg.Instance.IDType = "s"
	}
	if nextCfg.NextAlias == 0 {
		nextCfg.NextAlias = 1
	}
	for _, t := range base.Tags {
		if t.Alias >= nextCfg.NextAlias {
			nextCfg.NextAlias = t.Alias + 1
		}
	}

	byUUID := make(map[string]TagConfig, len(base.Tags))
	byAddr := make(map[string]TagConfig, len(base.Tags))
	for _, t := range base.Tags {
		if t.TagUUID != "" {
			byUUID[strings.ToLower(t.TagUUID)] = t
		}
		if t.Address != "" {
			byAddr[t.Address] = t
		}
	}

	res := ImportResult{
		Mode:           mode,
		DryRun:         dryRun,
		RowsParsed:     len(rows),
		Errors:         append([]ImportRowError(nil), parseErrors...),
		MaxBundleBytes: limits.MaxBundleBytes,
		MaxTags:        limits.MaxTags,
	}

	seenInImportAddr := make(map[string]int, len(rows))
	seenInImportUUID := make(map[string]int, len(rows))
	imported := make([]TagConfig, 0, len(rows))
	matchedOldUUIDs := make(map[string]struct{})

	for idx, r := range rows {
		rowNum := idx + 1
		addr := strings.TrimSpace(r.Address)
		if addr == "" {
			res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Message: "address is required"})
			continue
		}
		if prev, dup := seenInImportAddr[addr]; dup {
			res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: fmt.Sprintf("duplicate address in import (first seen at row %d)", prev)})
			continue
		}
		seenInImportAddr[addr] = rowNum

		idType := strings.TrimSpace(r.IDType)
		effIDType := idType
		if effIDType == "" {
			effIDType = nextCfg.Instance.IDType
		}
		if err := ValidateAddress(effIDType, addr); err != nil {
			res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: err.Error()})
			continue
		}

		scanRate := r.ScanRateMs
		if scanRate == 0 {
			scanRate = 1000
		}
		if scanRate < MinScanRateMs || scanRate > MaxScanRateMs {
			res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: fmt.Sprintf("scan_rate_ms %d outside %d..=%d", scanRate, MinScanRateMs, MaxScanRateMs)})
			continue
		}

		db, err := CanonicalDeadband(r.Deadband)
		if err != nil {
			res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: err.Error()})
			continue
		}
		dt := strings.TrimSpace(r.DataType)
		if db != nil && IsNonNumericDataType(dt) {
			res.Warnings = append(res.Warnings, fmt.Sprintf("row %d (%s, %s): deadband=%v cleared/warned — OPC UA rejects deadband on non-numeric tags", rowNum, addr, dt, *db))
		}

		var tagUUID string
		var alias uint32
		rawUUID := strings.TrimSpace(r.TagUUID)
		if rawUUID != "" {
			parsed, err := ParseUUID(rawUUID)
			if err != nil {
				res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: err.Error()})
				continue
			}
			tagUUID = parsed.String()
			if prev, dup := seenInImportUUID[tagUUID]; dup {
				res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: fmt.Sprintf("duplicate tag_uuid %s in import (first seen at row %d)", tagUUID, prev)})
				continue
			}
			seenInImportUUID[tagUUID] = rowNum

			if existing, ok := byUUID[tagUUID]; ok {
				alias = existing.Alias
				matchedOldUUIDs[tagUUID] = struct{}{}
				res.PreservedByUUID++
			} else {
				alias = nextCfg.NextAlias
				nextCfg.NextAlias++
				res.NewTags++
			}
		} else if existing, ok := byAddr[addr]; ok {
			tagUUID = existing.TagUUID
			alias = existing.Alias
			matchedOldUUIDs[strings.ToLower(tagUUID)] = struct{}{}
			res.PreservedByAddr++
		} else {
			u, err := NewUUIDv7()
			if err != nil {
				res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: err.Error()})
				continue
			}
			tagUUID = u.String()
			alias = nextCfg.NextAlias
			nextCfg.NextAlias++
			res.NewTags++
		}

		en := true
		if r.Enabled != nil {
			en = *r.Enabled
		}
		imported = append(imported, TagConfig{
			TagUUID:     tagUUID,
			Alias:       alias,
			Address:     addr,
			ScanRateMs:  scanRate,
			Deadband:    db,
			IDType:      idType,
			DataType:    dt,
			Label:       strings.TrimSpace(r.Label),
			Unit:        strings.TrimSpace(r.Unit),
			Description: strings.TrimSpace(r.Description),
			Enabled:     en,
		})
	}

	var merged []TagConfig
	if mode == ImportReplace {
		merged = imported
		res.RemovedTags = len(base.Tags) - len(matchedOldUUIDs)
	} else {
		// Merge: keep unmatched existing tags in order, update matched ones in-place, append new ones.
		importedByUUID := make(map[string]TagConfig, len(imported))
		for _, t := range imported {
			importedByUUID[strings.ToLower(t.TagUUID)] = t
		}
		emitted := make(map[string]struct{}, len(imported))
		usedAddr := make(map[string]struct{}, len(imported))
		for _, t := range imported {
			usedAddr[t.Address] = struct{}{}
		}
		for _, existing := range base.Tags {
			key := strings.ToLower(existing.TagUUID)
			if updated, ok := importedByUUID[key]; ok {
				merged = append(merged, updated)
				emitted[key] = struct{}{}
			} else if _, addrConflict := usedAddr[existing.Address]; addrConflict {
				res.Errors = append(res.Errors, ImportRowError{
					Address: existing.Address,
					Message: fmt.Sprintf("address %q collides with existing tag %s", existing.Address, existing.TagUUID),
				})
			} else {
				merged = append(merged, existing)
			}
		}
		for _, t := range imported {
			key := strings.ToLower(t.TagUUID)
			if _, done := emitted[key]; !done {
				merged = append(merged, t)
			}
		}
	}

	nextCfg.Tags = merged
	res.TotalTags = len(merged)
	enabled := make([]TagConfig, 0, len(merged))
	for _, t := range merged {
		if t.Enabled {
			enabled = append(enabled, t)
		}
	}
	res.EnabledTags = len(enabled)
	res.CostEstimate = EstimateCost(nextCfg, enabled)
	res.DistinctScanRates = res.CostEstimate.DistinctScanRates
	if res.CostEstimate.SubscriptionWarning != "" {
		res.Warnings = append(res.Warnings, res.CostEstimate.SubscriptionWarning)
	}
	if res.CostEstimate.FirehoseUnitsWarning != "" {
		res.Warnings = append(res.Warnings, res.CostEstimate.FirehoseUnitsWarning)
	}

	if uint32(len(enabled)) > limits.MaxTags {
		res.Errors = append(res.Errors, ImportRowError{
			Message: fmt.Sprintf("%d enabled tags exceed device cap %d", len(enabled), limits.MaxTags),
		})
	}

	// Preview compiled bundle size even if instance endpoint/topic aren't filled yet.
	previewCfg := nextCfg
	if previewCfg.Instance.Endpoint == "" {
		previewCfg.Instance.Endpoint = "opc.tcp://preview:4840"
	}
	if previewCfg.Telemetry.Topic == "" {
		previewCfg.Telemetry.Topic = DefaultTelemetryTopic(previewCfg.Thing, true)
	}
	if previewCfg.Thing == "" {
		previewCfg.Thing = "preview"
	}
	// Strip non-numeric deadband only for size estimation if there are warnings,
	// so the operator still gets an accurate byte-size preview.
	if len(enabled) > 0 && len(res.Errors) == 0 {
		version := max(previewCfg.ActiveVersion+1, 1)
		if compiled, err := Compile(previewCfg, version, limits); err == nil {
			res.BundleBytes = compiled.BundleBytes
		} else {
			res.Errors = append(res.Errors, ImportRowError{Message: err.Error()})
		}
	}

	res.Config = nextCfg
	return res
}

// ExportCSV renders tags to RFC 4180 CSV preserving tag_uuid and alias.
func ExportCSV(tags []TagConfig) ([]byte, error) {
	var buf bytes.Buffer
	w := csv.NewWriter(&buf)
	if err := w.Write([]string{
		"tag_uuid", "alias", "address", "scan_rate_ms", "deadband",
		"id_type", "data_type", "label", "unit", "description", "enabled",
	}); err != nil {
		return nil, err
	}
	for _, t := range tags {
		db := ""
		if t.Deadband != nil && *t.Deadband > 0 {
			db = strconv.FormatFloat(*t.Deadband, 'g', -1, 64)
		}
		rec := []string{
			t.TagUUID,
			strconv.FormatUint(uint64(t.Alias), 10),
			t.Address,
			strconv.FormatUint(uint64(t.ScanRateMs), 10),
			db,
			t.IDType,
			t.DataType,
			t.Label,
			t.Unit,
			t.Description,
			strconv.FormatBool(t.Enabled),
		}
		if err := w.Write(rec); err != nil {
			return nil, err
		}
	}
	w.Flush()
	return buf.Bytes(), w.Error()
}

// ExportJSON renders tags as indented JSON preserving tag_uuid and alias.
func ExportJSON(tags []TagConfig) ([]byte, error) {
	return json.MarshalIndent(tags, "", "  ")
}
