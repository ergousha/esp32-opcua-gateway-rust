package repo

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sync"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
)

type localThingState struct {
	Current  *StoredConfig              `json:"current,omitempty"`
	Aliases  map[uint32]string          `json:"aliases"`
	Versions map[uint32]VersionSnapshot `json:"versions"`
}

type localFileData struct {
	Tenants map[string]map[string]*localThingState `json:"tenants"`
}

// LocalRepo is a JSON-file-backed ConfigRepo for local dev & Docker Compose.
type LocalRepo struct {
	path string
	mu   sync.RWMutex
	data localFileData
}

// NewLocalRepo loads or initializes a local JSON state file at path.
func NewLocalRepo(path string) (*LocalRepo, error) {
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return nil, fmt.Errorf("creating repo dir: %w", err)
	}
	r := &LocalRepo{
		path: path,
		data: localFileData{Tenants: make(map[string]map[string]*localThingState)},
	}
	raw, err := os.ReadFile(path)
	if err == nil && len(raw) > 0 {
		if err := json.Unmarshal(raw, &r.data); err != nil {
			return nil, fmt.Errorf("parsing local repo %s: %w", path, err)
		}
		if r.data.Tenants == nil {
			r.data.Tenants = make(map[string]map[string]*localThingState)
		}
	} else if err != nil && !os.IsNotExist(err) {
		return nil, err
	}
	return r, nil
}

func (r *LocalRepo) ensureThingLocked(tenantID, thing string) *localThingState {
	if tenantID == "" {
		tenantID = "default"
	}
	tm, ok := r.data.Tenants[tenantID]
	if !ok {
		tm = make(map[string]*localThingState)
		r.data.Tenants[tenantID] = tm
	}
	st, ok := tm[thing]
	if !ok {
		st = &localThingState{
			Aliases:  make(map[uint32]string),
			Versions: make(map[uint32]VersionSnapshot),
		}
		tm[thing] = st
	}
	if st.Aliases == nil {
		st.Aliases = make(map[uint32]string)
	}
	if st.Versions == nil {
		st.Versions = make(map[uint32]VersionSnapshot)
	}
	return st
}

func (r *LocalRepo) persistLocked() error {
	raw, err := json.MarshalIndent(r.data, "", "  ")
	if err != nil {
		return err
	}
	tmp := r.path + ".tmp"
	if err := os.WriteFile(tmp, raw, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, r.path)
}

func cloneStored(s StoredConfig) StoredConfig {
	cp := s
	cp.Config.Tags = append([]compiler.TagConfig(nil), s.Config.Tags...)
	return cp
}

// GetCurrent implements ConfigRepo.
func (r *LocalRepo) GetCurrent(_ context.Context, tenantID, thing string) (StoredConfig, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	r.mu.RLock()
	defer r.mu.RUnlock()
	tm := r.data.Tenants[tenantID]
	if tm == nil || tm[thing] == nil || tm[thing].Current == nil {
		return StoredConfig{}, ErrNotFound
	}
	return cloneStored(*tm[thing].Current), nil
}

// SaveCurrent implements ConfigRepo with optimistic concurrency checking.
func (r *LocalRepo) SaveCurrent(_ context.Context, cfg compiler.GatewayConfig, expectedRev *uint64) (StoredConfig, error) {
	if cfg.TenantID == "" {
		cfg.TenantID = "default"
	}
	r.mu.Lock()
	defer r.mu.Unlock()

	st := r.ensureThingLocked(cfg.TenantID, cfg.Thing)
	var curRev uint64
	if st.Current != nil {
		curRev = st.Current.Revision
	}
	if expectedRev != nil && *expectedRev != curRev {
		return StoredConfig{}, fmt.Errorf("%w: expected rev-%d, current is rev-%d", ErrRevisionConflict, *expectedRev, curRev)
	}

	// Enforce append-only ALIASES immutability before mutating anything.
	uuidToAlias := make(map[string]uint32, len(st.Aliases))
	for alias, uuid := range st.Aliases {
		uuidToAlias[uuid] = alias
		if alias >= cfg.NextAlias {
			cfg.NextAlias = alias + 1
		}
	}
	for _, t := range cfg.Tags {
		if t.Alias > 0 && t.TagUUID != "" {
			if existingUUID, ok := st.Aliases[t.Alias]; ok && existingUUID != t.TagUUID {
				return StoredConfig{}, fmt.Errorf("%w: alias %d is already permanently mapped to %s", ErrAliasConflict, t.Alias, existingUUID)
			}
			if existingAlias, ok := uuidToAlias[t.TagUUID]; ok && existingAlias != t.Alias {
				return StoredConfig{}, fmt.Errorf("%w: tag_uuid %s is already permanently mapped to alias %d", ErrAliasConflict, t.TagUUID, existingAlias)
			}
		}
	}
	for _, t := range cfg.Tags {
		if t.Alias > 0 && t.TagUUID != "" {
			st.Aliases[t.Alias] = t.TagUUID
		}
		if t.Alias >= cfg.NextAlias {
			cfg.NextAlias = t.Alias + 1
		}
	}

	next := StoredConfig{
		Revision: curRev + 1,
		Config:   cfg,
		Updated:  nowRFC3339(),
	}
	next.Config.Tags = append([]compiler.TagConfig(nil), cfg.Tags...)
	st.Current = &next

	if err := r.persistLocked(); err != nil {
		return StoredConfig{}, err
	}
	return cloneStored(next), nil
}

// SaveVersion stores snap and prunes versions beyond MaxVersionSnapshots.
func (r *LocalRepo) SaveVersion(_ context.Context, snap VersionSnapshot) error {
	tenantID := snap.Config.TenantID
	if tenantID == "" {
		tenantID = "default"
	}
	r.mu.Lock()
	defer r.mu.Unlock()

	st := r.ensureThingLocked(tenantID, snap.Config.Thing)
	snapCopy := snap
	snapCopy.Config.Tags = append([]compiler.TagConfig(nil), snap.Config.Tags...)
	st.Versions[snap.Version] = snapCopy

	// Append aliases from snapshot as well.
	for _, t := range snap.Config.Tags {
		if t.Alias > 0 && t.TagUUID != "" {
			st.Aliases[t.Alias] = t.TagUUID
		}
	}

	// Prune snapshots older than the newest MaxVersionSnapshots.
	if len(st.Versions) > MaxVersionSnapshots {
		vs := make([]uint32, 0, len(st.Versions))
		for v := range st.Versions {
			vs = append(vs, v)
		}
		slices.Sort(vs)
		for _, oldV := range vs[:len(vs)-MaxVersionSnapshots] {
			delete(st.Versions, oldV)
		}
	}
	return r.persistLocked()
}

// ListVersions returns version summaries newest-first.
func (r *LocalRepo) ListVersions(_ context.Context, tenantID, thing string) ([]VersionSummary, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	r.mu.RLock()
	defer r.mu.RUnlock()

	tm := r.data.Tenants[tenantID]
	if tm == nil || tm[thing] == nil {
		return []VersionSummary{}, nil
	}
	out := make([]VersionSummary, 0, len(tm[thing].Versions))
	for _, snap := range tm[thing].Versions {
		out = append(out, snap.VersionSummary)
	}
	slices.SortFunc(out, func(a, b VersionSummary) int {
		if a.Version > b.Version {
			return -1
		}
		if a.Version < b.Version {
			return 1
		}
		return 0
	})
	return out, nil
}

// GetVersion loads a specific deployed snapshot.
func (r *LocalRepo) GetVersion(_ context.Context, tenantID, thing string, version uint32) (VersionSnapshot, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	r.mu.RLock()
	defer r.mu.RUnlock()

	tm := r.data.Tenants[tenantID]
	if tm == nil || tm[thing] == nil {
		return VersionSnapshot{}, ErrNotFound
	}
	snap, ok := tm[thing].Versions[version]
	if !ok {
		return VersionSnapshot{}, ErrNotFound
	}
	snap.Config.Tags = append([]compiler.TagConfig(nil), snap.Config.Tags...)
	return snap, nil
}

// GetAliases returns a copy of the append-only (alias -> tag_uuid) map.
func (r *LocalRepo) GetAliases(_ context.Context, tenantID, thing string) (map[uint32]string, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	r.mu.RLock()
	defer r.mu.RUnlock()

	out := make(map[uint32]string)
	tm := r.data.Tenants[tenantID]
	if tm == nil || tm[thing] == nil {
		return out, nil
	}
	for k, v := range tm[thing].Aliases {
		out[k] = v
	}
	return out, nil
}

// ListThings returns sorted known thing names for tenantID.
func (r *LocalRepo) ListThings(_ context.Context, tenantID string) ([]string, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	r.mu.RLock()
	defer r.mu.RUnlock()

	tm := r.data.Tenants[tenantID]
	out := make([]string, 0, len(tm))
	for thing := range tm {
		out = append(out, thing)
	}
	slices.Sort(out)
	return out, nil
}
