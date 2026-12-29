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

// ImportOptions controls optional ApplyImport behavior.
type ImportOptions struct {
	// KnownAliases is the append-only (alias -> tag_uuid) map from storage so
	// restoring a previously deleted tag by its UUID reclaims its original alias.
	KnownAliases map[uint32]string
	// BrowseSuggestions treats browse-generated defaults (scan_rate_ms, empty
	// deadband, label, unit, description) as suggestions for new tags only,
	// preserving operator-configured values on matched existing tags.
	BrowseSuggestions bool
}

// ImportRow represents one tag record from CSV or JSON import.
type ImportRow struct {
	TagUUID         string          `json:"tag_uuid"`
	Alias           uint32          `json:"alias,omitempty"`
	Address         string          `json:"address"`
	NamespaceIndex  *uint16         `json:"namespace_index,omitempty"`
	ScanRateMs      uint32          `json:"scan_rate_ms"`
	Deadband        *float64        `json:"deadband,omitempty"`
	IDType          string          `json:"id_type,omitempty"`
	DataType        string          `json:"data_type,omitempty"`
	Label           string          `json:"label,omitempty"`
	Unit            string          `json:"unit,omitempty"`
	Description     string          `json:"description,omitempty"`
	Enabled         *bool           `json:"enabled,omitempty"`
	SuggestionsOnly bool            `json:"suggestions_only,omitempty"`
	Present         map[string]bool `json:"-"`
}

func (r ImportRow) hasField(name string) bool {
	if r.Present != nil {
		return r.Present[name]
	}
	switch name {
	case "scan_rate_ms":
		return r.ScanRateMs != 0
	case "deadband":
		return r.Deadband != nil
	case "id_type":
		return r.IDType != ""
	case "data_type":
		return r.DataType != ""
	case "label":
		return r.Label != ""
	case "unit":
		return r.Unit != ""
	case "description":
		return r.Description != ""
	case "enabled":
		return r.Enabled != nil
	case "namespace_index":
		return r.NamespaceIndex != nil
	default:
		return false
	}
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
	var rawItems []json.RawMessage
	if data[0] == '{' {
		var wrapper struct {
			Tags []json.RawMessage `json:"tags"`
		}
		if err := json.Unmarshal(data, &wrapper); err != nil {
			return nil, nil, fmt.Errorf("parsing JSON object: %w", err)
		}
		rawItems = wrapper.Tags
	} else {
		if err := json.Unmarshal(data, &rawItems); err != nil {
			return nil, nil, fmt.Errorf("parsing JSON array: %w", err)
		}
	}
	rows := make([]ImportRow, 0, len(rawItems))
	for i, raw := range rawItems {
		var row ImportRow
		if err := json.Unmarshal(raw, &row); err != nil {
			return nil, nil, fmt.Errorf("parsing JSON row %d: %w", i+1, err)
		}
		var rawMap map[string]json.RawMessage
		if err := json.Unmarshal(raw, &rawMap); err != nil {
			return nil, nil, fmt.Errorf("parsing JSON row %d keys: %w", i+1, err)
		}
		row.Present = make(map[string]bool, len(rawMap))
		for k := range rawMap {
			row.Present[strings.ToLower(k)] = true
		}
		// Auto-detect `gateway-host browse` JSON output (which includes `is_numeric`
		// and blank `tag_uuid`) so browse defaults never overwrite operator settings
		// on matched existing tags.
		if row.Present["is_numeric"] && strings.TrimSpace(row.TagUUID) == "" {
			row.SuggestionsOnly = true
		}
		rows = append(rows, row)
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
	presentCols := make(map[string]bool, len(header))
	for i, h := range header {
		h = strings.TrimPrefix(h, "\uFEFF")
		name := strings.ToLower(strings.TrimSpace(h))
		cols[name] = i
		presentCols[name] = true
	}
	if _, ok := cols["address"]; !ok {
		return nil, nil, fmt.Errorf("CSV header must include an 'address' column")
	}

	get := func(rec []string, name string) (string, bool) {
		idx, ok := cols[name]
		if !ok || idx >= len(rec) {
			return "", false
		}
		return strings.TrimSpace(rec[idx]), true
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

		addr, _ := get(rec, "address")
		rowPresent := make(map[string]bool, len(presentCols))
		for k, v := range presentCols {
			rowPresent[k] = v
		}

		var scanRate uint32
		if scanStr, ok := get(rec, "scan_rate_ms"); ok && scanStr != "" {
			v, err := strconv.ParseUint(scanStr, 10, 32)
			if err != nil {
				rowErrs = append(rowErrs, ImportRowError{Row: lineNum, Address: addr, Message: fmt.Sprintf("invalid scan_rate_ms %q", scanStr)})
				continue
			}
			scanRate = uint32(v)
		} else {
			// Empty scan_rate_ms cell should not overwrite an existing tag's rate.
			rowPresent["scan_rate_ms"] = false
		}

		var nsIdx *uint16
		if nsStr, ok := get(rec, "namespace_index"); ok && nsStr != "" {
			v, err := strconv.ParseUint(nsStr, 10, 16)
			if err != nil {
				rowErrs = append(rowErrs, ImportRowError{Row: lineNum, Address: addr, Message: fmt.Sprintf("invalid namespace_index %q", nsStr)})
				continue
			}
			u16 := uint16(v)
			nsIdx = &u16
		} else {
			rowPresent["namespace_index"] = false
		}

		var db *float64
		if dbStr, ok := get(rec, "deadband"); ok && dbStr != "" {
			v, err := strconv.ParseFloat(dbStr, 64)
			if err != nil {
				rowErrs = append(rowErrs, ImportRowError{Row: lineNum, Address: addr, Message: fmt.Sprintf("invalid deadband %q", dbStr)})
				continue
			}
			db = &v
		}

		var enabled *bool
		if enStr, ok := get(rec, "enabled"); ok && enStr != "" {
			b, err := strconv.ParseBool(enStr)
			if err != nil {
				rowErrs = append(rowErrs, ImportRowError{Row: lineNum, Address: addr, Message: fmt.Sprintf("invalid enabled %q", enStr)})
				continue
			}
			enabled = &b
		} else {
			rowPresent["enabled"] = false
		}

		tagUUID, _ := get(rec, "tag_uuid")
		idType, _ := get(rec, "id_type")
		dataType, _ := get(rec, "data_type")
		label, _ := get(rec, "label")
		unit, _ := get(rec, "unit")
		desc, _ := get(rec, "description")

		// Auto-detect `gateway-host browse --format csv` files (carry
		// `namespace_index` with blank `tag_uuid` and no `alias`/`enabled`) so
		// browse defaults never clobber existing operator settings on merge.
		isBrowseCSV := presentCols["namespace_index"] && !presentCols["alias"] && !presentCols["enabled"] && tagUUID == ""

		rows = append(rows, ImportRow{
			TagUUID:         tagUUID,
			Address:         addr,
			NamespaceIndex:  nsIdx,
			ScanRateMs:      scanRate,
			Deadband:        db,
			IDType:          idType,
			DataType:        dataType,
			Label:           label,
			Unit:            unit,
			Description:     desc,
			Enabled:         enabled,
			SuggestionsOnly: isBrowseCSV,
			Present:         rowPresent,
		})
	}
	return rows, rowErrs, nil
}

// ApplyImport merges or replaces rows into base using default options.
func ApplyImport(base GatewayConfig, rows []ImportRow, parseErrors []ImportRowError, mode ImportMode, dryRun bool, limits DeviceLimits) ImportResult {
	return ApplyImportWithOptions(base, rows, parseErrors, mode, dryRun, limits, ImportOptions{})
}

// ApplyImportWithOptions merges or replaces rows into base while preserving
// existing (UUIDv7, alias) identities using two-pass resolution, reclaiming
// original permanent aliases from KnownAliases when restoring previously
// deleted tags, and preserving omitted (or browse-suggested) fields on matched
// existing tags.
func ApplyImportWithOptions(
	base GatewayConfig,
	rows []ImportRow,
	parseErrors []ImportRowError,
	mode ImportMode,
	dryRun bool,
	limits DeviceLimits,
	opts ImportOptions,
) ImportResult {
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
	knownUUIDToAlias := make(map[string]uint32, len(opts.KnownAliases))
	for alias, uuid := range opts.KnownAliases {
		if alias >= nextCfg.NextAlias {
			nextCfg.NextAlias = alias + 1
		}
		if uuid != "" {
			knownUUIDToAlias[strings.ToLower(uuid)] = alias
		}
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

	type parsedCandidate struct {
		rowNum       int
		row          ImportRow
		addr         string
		explicitUUID string
	}

	seenInImportAddr := make(map[string]int, len(rows))
	seenInImportUUID := make(map[string]int, len(rows))
	claimedExistingUUIDs := make(map[string]bool)
	candidates := make([]parsedCandidate, 0, len(rows))

	// Pass 1: validate intra-import uniqueness, namespace_index, and claim all
	// existing tags explicitly matched by tag_uuid before any address fallback.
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

		if r.NamespaceIndex != nil && *r.NamespaceIndex != nextCfg.Instance.NS {
			res.Errors = append(res.Errors, ImportRowError{
				Row:     rowNum,
				Address: addr,
				Message: fmt.Sprintf("namespace_index %d does not match gateway instance.ns %d (update instance.ns or filter to one namespace)", *r.NamespaceIndex, nextCfg.Instance.NS),
			})
			continue
		}

		var explicitUUID string
		if rawUUID := strings.TrimSpace(r.TagUUID); rawUUID != "" {
			parsed, err := ParseUUID(rawUUID)
			if err != nil {
				res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: err.Error()})
				continue
			}
			explicitUUID = parsed.String()
			if prev, dup := seenInImportUUID[explicitUUID]; dup {
				res.Errors = append(res.Errors, ImportRowError{Row: rowNum, Address: addr, Message: fmt.Sprintf("duplicate tag_uuid %s in import (first seen at row %d)", explicitUUID, prev)})
				continue
			}
			seenInImportUUID[explicitUUID] = rowNum
			if _, ok := byUUID[explicitUUID]; ok {
				claimedExistingUUIDs[explicitUUID] = true
			}
		}

		candidates = append(candidates, parsedCandidate{
			rowNum:       rowNum,
			row:          r,
			addr:         addr,
			explicitUUID: explicitUUID,
		})
	}

	// Pass 2: resolve identities (UUID match -> unclaimed address fallback -> mint new)
	// and preserve omitted fields from matched existing tags.
	imported := make([]TagConfig, 0, len(candidates))
	matchedOldUUIDs := make(map[string]struct{})

	for _, c := range candidates {
		r := c.row
		var existing *TagConfig
		var tagUUID string
		var alias uint32

		if c.explicitUUID != "" {
			tagUUID = c.explicitUUID
			if ex, ok := byUUID[c.explicitUUID]; ok {
				cp := ex
				existing = &cp
				alias = ex.Alias
				matchedOldUUIDs[c.explicitUUID] = struct{}{}
				res.PreservedByUUID++
			} else if origAlias, known := knownUUIDToAlias[c.explicitUUID]; known {
				// Restoring a previously deleted tag: reclaim its immutable wire alias.
				alias = origAlias
				res.PreservedByUUID++
			} else {
				alias = nextCfg.NextAlias
				nextCfg.NextAlias++
				res.NewTags++
			}
		} else if ex, ok := byAddr[c.addr]; ok && !claimedExistingUUIDs[strings.ToLower(ex.TagUUID)] {
			cp := ex
			existing = &cp
			tagUUID = ex.TagUUID
			alias = ex.Alias
			claimedExistingUUIDs[strings.ToLower(ex.TagUUID)] = true
			matchedOldUUIDs[strings.ToLower(ex.TagUUID)] = struct{}{}
			res.PreservedByAddr++
		} else {
			u, err := NewUUIDv7()
			if err != nil {
				res.Errors = append(res.Errors, ImportRowError{Row: c.rowNum, Address: c.addr, Message: err.Error()})
				continue
			}
			tagUUID = u.String()
			alias = nextCfg.NextAlias
			nextCfg.NextAlias++
			res.NewTags++
		}

		// Start from matched existing tag (preserving omitted fields) or defaults for new tags.
		var out TagConfig
		if existing != nil {
			out = *existing
			out.TagUUID = tagUUID
			out.Alias = alias
			out.Address = c.addr
		} else {
			out = TagConfig{
				TagUUID:    tagUUID,
				Alias:      alias,
				Address:    c.addr,
				ScanRateMs: 1000,
				Enabled:    true,
			}
		}

		// When merging PLC browse suggestions onto a matched existing tag, keep
		// operator-configured settings (scan_rate_ms, deadband, enabled, and
		// non-empty label/unit/description) and only refresh structural OPC UA
		// metadata (id_type, data_type) or fill blank metadata.
		browseMatched := existing != nil && (opts.BrowseSuggestions || r.SuggestionsOnly)

		if r.hasField("scan_rate_ms") && !browseMatched {
			out.ScanRateMs = r.ScanRateMs
		}
		if r.hasField("id_type") {
			if idt := strings.TrimSpace(r.IDType); !browseMatched || idt != "" {
				out.IDType = idt
			}
		}
		if r.hasField("data_type") {
			if dt := strings.TrimSpace(r.DataType); !browseMatched || dt != "" {
				out.DataType = dt
			}
		}
		if r.hasField("label") {
			if lbl := strings.TrimSpace(r.Label); !browseMatched || out.Label == "" {
				out.Label = lbl
			}
		}
		if r.hasField("unit") {
			if unit := strings.TrimSpace(r.Unit); !browseMatched || out.Unit == "" {
				out.Unit = unit
			}
		}
		if r.hasField("description") {
			if desc := strings.TrimSpace(r.Description); !browseMatched || out.Description == "" {
				out.Description = desc
			}
		}
		if r.hasField("enabled") && r.Enabled != nil && !browseMatched {
			out.Enabled = *r.Enabled
		}
		if r.hasField("deadband") && !browseMatched {
			db, err := CanonicalDeadband(r.Deadband)
			if err != nil {
				res.Errors = append(res.Errors, ImportRowError{Row: c.rowNum, Address: c.addr, Message: err.Error()})
				continue
			}
			out.Deadband = db
		}

		effIDType := out.IDType
		if effIDType == "" {
			effIDType = nextCfg.Instance.IDType
		}
		if err := ValidateAddress(effIDType, out.Address); err != nil {
			res.Errors = append(res.Errors, ImportRowError{Row: c.rowNum, Address: c.addr, Message: err.Error()})
			continue
		}
		if out.ScanRateMs < MinScanRateMs || out.ScanRateMs > MaxScanRateMs {
			res.Errors = append(res.Errors, ImportRowError{
				Row:     c.rowNum,
				Address: c.addr,
				Message: fmt.Sprintf("scan_rate_ms %d outside %d..=%d", out.ScanRateMs, MinScanRateMs, MaxScanRateMs),
			})
			continue
		}
		if out.Deadband != nil && IsNonNumericDataType(out.DataType) {
			res.Warnings = append(res.Warnings, fmt.Sprintf("row %d (%s, %s): deadband=%v — OPC UA rejects deadband on non-numeric tags", c.rowNum, out.Address, out.DataType, *out.Deadband))
		}

		imported = append(imported, out)
	}

	var merged []TagConfig
	if mode == ImportReplace {
		merged = imported
		res.RemovedTags = len(base.Tags) - len(matchedOldUUIDs)
	} else {
		importedByUUID := make(map[string]TagConfig, len(imported))
		usedAddr := make(map[string]struct{}, len(imported))
		for _, t := range imported {
			importedByUUID[strings.ToLower(t.TagUUID)] = t
			usedAddr[t.Address] = struct{}{}
		}
		emitted := make(map[string]struct{}, len(imported))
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
