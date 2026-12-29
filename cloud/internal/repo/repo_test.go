package repo

import (
	"context"
	"errors"
	"fmt"
	"path/filepath"
	"testing"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
)

func TestTagsAndAliasesBinaryCompressionRoundTrip(t *testing.T) {
	tags := make([]compiler.TagConfig, 250)
	aliases := make(map[uint32]string, 250)
	db := 0.5
	for i := range 250 {
		u, err := compiler.NewUUIDv7()
		if err != nil {
			t.Fatalf("NewUUIDv7: %v", err)
		}
		alias := uint32(i + 1)
		tags[i] = compiler.TagConfig{
			TagUUID:     u.String(),
			Alias:       alias,
			Address:     fmt.Sprintf("Chan1.Dev1.Tag%04d", i+1),
			ScanRateMs:  1000,
			Deadband:    &db,
			IDType:      "s",
			DataType:    "Double",
			Label:       fmt.Sprintf("Temperature %d", i+1),
			Unit:        "C",
			Description: "Industrial sensor point",
			Enabled:     true,
		}
		aliases[alias] = u.String()
	}

	tagsGz, err := EncodeTagsGz(tags)
	if err != nil {
		t.Fatalf("EncodeTagsGz: %v", err)
	}
	// 250 tags compressed with 16-byte raw UUIDs should stay very small (~6 KB -> ~6 WRUs).
	if len(tagsGz) > 12*1024 {
		t.Fatalf("tags_gz too large: %d B", len(tagsGz))
	}
	decodedTags, err := DecodeTagsGz(tagsGz)
	if err != nil {
		t.Fatalf("DecodeTagsGz: %v", err)
	}
	if len(decodedTags) != 250 || decodedTags[0].TagUUID != tags[0].TagUUID || decodedTags[249].Alias != 250 {
		t.Fatalf("decoded tags mismatch: len=%d first=%+v", len(decodedTags), decodedTags[0])
	}

	aliasesGz, err := EncodeAliasesGz(aliases)
	if err != nil {
		t.Fatalf("EncodeAliasesGz: %v", err)
	}
	decodedAliases, err := DecodeAliasesGz(aliasesGz)
	if err != nil {
		t.Fatalf("DecodeAliasesGz: %v", err)
	}
	if len(decodedAliases) != 250 || decodedAliases[1] != aliases[1] || decodedAliases[250] != aliases[250] {
		t.Fatalf("decoded aliases mismatch")
	}
}

func TestLocalRepoOptimisticConcurrencyAndVersionPruning(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "state.json")
	r, err := NewLocalRepo(path)
	if err != nil {
		t.Fatalf("NewLocalRepo: %v", err)
	}

	cfg := compiler.DefaultConfig("default", "local-gw", true)
	u1, _ := compiler.NewUUIDv7()
	cfg.Tags = []compiler.TagConfig{{
		TagUUID:    u1.String(),
		Alias:      1,
		Address:    "Tag1",
		ScanRateMs: 1000,
		Enabled:    true,
	}}
	cfg.NextAlias = 2

	zero := uint64(0)
	s1, err := r.SaveCurrent(ctx, cfg, &zero)
	if err != nil {
		t.Fatalf("SaveCurrent rev 0->1: %v", err)
	}
	if s1.Revision != 1 {
		t.Fatalf("expected rev 1, got %d", s1.Revision)
	}

	// Stale expectedRev=0 must fail with ErrRevisionConflict.
	if _, err := r.SaveCurrent(ctx, cfg, &zero); !errors.Is(err, ErrRevisionConflict) {
		t.Fatalf("expected ErrRevisionConflict, got %v", err)
	}

	// Matching rev=1 succeeds -> rev=2.
	one := uint64(1)
	s2, err := r.SaveCurrent(ctx, cfg, &one)
	if err != nil || s2.Revision != 2 {
		t.Fatalf("SaveCurrent rev 1->2: s=%+v err=%v", s2, err)
	}

	// Save 12 versions -> only newest 10 should remain.
	for v := uint32(1); v <= 12; v++ {
		if err := r.SaveVersion(ctx, VersionSnapshot{
			VersionSummary: VersionSummary{
				Version:     v,
				DeployedAt:  nowRFC3339(),
				TagCount:    1,
				BundleBytes: 64,
				SHA256:      "abc",
				Topic:       compiler.BundleTopic("local-gw", v),
			},
			Config: cfg,
		}); err != nil {
			t.Fatalf("SaveVersion %d: %v", v, err)
		}
	}
	list, err := r.ListVersions(ctx, "default", "local-gw")
	if err != nil {
		t.Fatalf("ListVersions: %v", err)
	}
	if len(list) != MaxVersionSnapshots || list[0].Version != 12 || list[len(list)-1].Version != 3 {
		t.Fatalf("unexpected pruned version list: %+v", list)
	}

	// Reload from disk to verify persistence.
	r2, err := NewLocalRepo(path)
	if err != nil {
		t.Fatalf("reload LocalRepo: %v", err)
	}
	got, err := r2.GetCurrent(ctx, "default", "local-gw")
	if err != nil || got.Revision != 2 {
		t.Fatalf("reloaded current: got=%+v err=%v", got, err)
	}
	aliases, err := r2.GetAliases(ctx, "default", "local-gw")
	if err != nil || aliases[1] != u1.String() {
		t.Fatalf("reloaded aliases: %v %v", aliases, err)
	}
}
