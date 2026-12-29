package repo

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/feature/dynamodb/attributevalue"
	"github.com/aws/aws-sdk-go-v2/service/dynamodb"
	ddbtypes "github.com/aws/aws-sdk-go-v2/service/dynamodb/types"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
)

// DynamoAPI is the minimal DynamoDB subset required by DynamoRepo.
type DynamoAPI interface {
	GetItem(ctx context.Context, params *dynamodb.GetItemInput, optFns ...func(*dynamodb.Options)) (*dynamodb.GetItemOutput, error)
	PutItem(ctx context.Context, params *dynamodb.PutItemInput, optFns ...func(*dynamodb.Options)) (*dynamodb.PutItemOutput, error)
	DeleteItem(ctx context.Context, params *dynamodb.DeleteItemInput, optFns ...func(*dynamodb.Options)) (*dynamodb.DeleteItemOutput, error)
	Query(ctx context.Context, params *dynamodb.QueryInput, optFns ...func(*dynamodb.Options)) (*dynamodb.QueryOutput, error)
}

// DynamoRepo implements ConfigRepo on DynamoDB `gateway-configs`:
// pk = TENANT#<tenant_id>#THING#<thing>
// slot = CURRENT | ALIASES | VERSION#<06d>
type DynamoRepo struct {
	ddb   DynamoAPI
	table string
}

// NewDynamoRepo constructs a DynamoDB-backed ConfigRepo.
func NewDynamoRepo(ddb DynamoAPI, table string) *DynamoRepo {
	return &DynamoRepo{ddb: ddb, table: table}
}

type ddbCurrentItem struct {
	PK            string                   `dynamodbav:"pk"`
	Slot          string                   `dynamodbav:"slot"`
	TenantID      string                   `dynamodbav:"tenant_id"`
	Thing         string                   `dynamodbav:"thing"`
	Revision      uint64                   `dynamodbav:"revision"`
	Enabled       bool                     `dynamodbav:"enabled"`
	ActiveVersion uint32                   `dynamodbav:"active_version"`
	NextAlias     uint32                   `dynamodbav:"next_alias"`
	InstanceJSON  string                   `dynamodbav:"instance_json"`
	TelemetryJSON string                   `dynamodbav:"telemetry_json"`
	TagsGz        []byte                   `dynamodbav:"tags_gz"`
	UpdatedAt     string                   `dynamodbav:"updated_at"`
	Instance      *compiler.InstanceConfig `dynamodbav:"-"`
}

type ddbAliasesItem struct {
	PK        string `dynamodbav:"pk"`
	Slot      string `dynamodbav:"slot"`
	AliasesGz []byte `dynamodbav:"aliases_gz"`
	UpdatedAt string `dynamodbav:"updated_at"`
}

type ddbVersionItem struct {
	PK            string `dynamodbav:"pk"`
	Slot          string `dynamodbav:"slot"`
	Version       uint32 `dynamodbav:"version"`
	DeployedAt    string `dynamodbav:"deployed_at"`
	DeployedBy    string `dynamodbav:"deployed_by,omitempty"`
	TagCount      int    `dynamodbav:"tag_count"`
	BundleBytes   int    `dynamodbav:"bundle_bytes"`
	SHA256        string `dynamodbav:"sha256"`
	Topic         string `dynamodbav:"topic"`
	TenantID      string `dynamodbav:"tenant_id"`
	Thing         string `dynamodbav:"thing"`
	Enabled       bool   `dynamodbav:"enabled"`
	NextAlias     uint32 `dynamodbav:"next_alias"`
	InstanceJSON  string `dynamodbav:"instance_json"`
	TelemetryJSON string `dynamodbav:"telemetry_json"`
	TagsGz        []byte `dynamodbav:"tags_gz"`
}

// GetCurrent implements ConfigRepo.
func (d *DynamoRepo) GetCurrent(ctx context.Context, tenantID, thing string) (StoredConfig, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	out, err := d.ddb.GetItem(ctx, &dynamodb.GetItemInput{
		TableName:      aws.String(d.table),
		ConsistentRead: aws.Bool(true),
		Key: map[string]ddbtypes.AttributeValue{
			"pk":   &ddbtypes.AttributeValueMemberS{Value: PartitionKey(tenantID, thing)},
			"slot": &ddbtypes.AttributeValueMemberS{Value: "CURRENT"},
		},
	})
	if err != nil {
		return StoredConfig{}, fmt.Errorf("dynamodb GetItem CURRENT: %w", err)
	}
	if len(out.Item) == 0 {
		return StoredConfig{}, ErrNotFound
	}
	var item ddbCurrentItem
	if err := attributevalue.UnmarshalMap(out.Item, &item); err != nil {
		return StoredConfig{}, fmt.Errorf("unmarshaling CURRENT item: %w", err)
	}
	cfg, err := decodeConfigFields(item.TenantID, item.Thing, item.Enabled, item.ActiveVersion, item.NextAlias, item.InstanceJSON, item.TelemetryJSON, item.TagsGz)
	if err != nil {
		return StoredConfig{}, err
	}
	return StoredConfig{
		Revision: item.Revision,
		Config:   cfg,
		Updated:  item.UpdatedAt,
	}, nil
}

// SaveCurrent writes CURRENT with ConditionExpression optimistic locking and merges ALIASES.
func (d *DynamoRepo) SaveCurrent(ctx context.Context, cfg compiler.GatewayConfig, expectedRev *uint64) (StoredConfig, error) {
	if cfg.TenantID == "" {
		cfg.TenantID = "default"
	}

	// Read existing aliases so NextAlias never regresses and ALIASES stays strictly append-only.
	aliases, err := d.GetAliases(ctx, cfg.TenantID, cfg.Thing)
	if err != nil {
		return StoredConfig{}, err
	}
	uuidToAlias := make(map[string]uint32, len(aliases))
	for alias, uuid := range aliases {
		uuidToAlias[uuid] = alias
		if alias >= cfg.NextAlias {
			cfg.NextAlias = alias + 1
		}
	}
	for _, t := range cfg.Tags {
		if t.Alias > 0 && t.TagUUID != "" {
			if existingUUID, ok := aliases[t.Alias]; ok && existingUUID != t.TagUUID {
				return StoredConfig{}, fmt.Errorf("%w: alias %d is already permanently mapped to %s", ErrAliasConflict, t.Alias, existingUUID)
			}
			if existingAlias, ok := uuidToAlias[t.TagUUID]; ok && existingAlias != t.Alias {
				return StoredConfig{}, fmt.Errorf("%w: tag_uuid %s is already permanently mapped to alias %d", ErrAliasConflict, t.TagUUID, existingAlias)
			}
		}
	}
	aliasesChanged := false
	for _, t := range cfg.Tags {
		if t.Alias > 0 && t.TagUUID != "" {
			if _, exists := aliases[t.Alias]; !exists {
				aliases[t.Alias] = t.TagUUID
				aliasesChanged = true
			}
		}
		if t.Alias >= cfg.NextAlias {
			cfg.NextAlias = t.Alias + 1
		}
	}

	var nextRev uint64 = 1
	if expectedRev != nil {
		nextRev = *expectedRev + 1
	} else {
		cur, err := d.GetCurrent(ctx, cfg.TenantID, cfg.Thing)
		if err == nil {
			nextRev = cur.Revision + 1
		} else if !errors.Is(err, ErrNotFound) {
			return StoredConfig{}, err
		}
	}

	instJSON, err := json.Marshal(cfg.Instance)
	if err != nil {
		return StoredConfig{}, err
	}
	telJSON, err := json.Marshal(cfg.Telemetry)
	if err != nil {
		return StoredConfig{}, err
	}
	tagsGz, err := EncodeTagsGz(cfg.Tags)
	if err != nil {
		return StoredConfig{}, err
	}
	now := nowRFC3339()

	item := ddbCurrentItem{
		PK:            PartitionKey(cfg.TenantID, cfg.Thing),
		Slot:          "CURRENT",
		TenantID:      cfg.TenantID,
		Thing:         cfg.Thing,
		Revision:      nextRev,
		Enabled:       cfg.Enabled,
		ActiveVersion: cfg.ActiveVersion,
		NextAlias:     cfg.NextAlias,
		InstanceJSON:  string(instJSON),
		TelemetryJSON: string(telJSON),
		TagsGz:        tagsGz,
		UpdatedAt:     now,
	}
	av, err := attributevalue.MarshalMap(item)
	if err != nil {
		return StoredConfig{}, err
	}

	putIn := &dynamodb.PutItemInput{
		TableName: aws.String(d.table),
		Item:      av,
	}
	if expectedRev != nil {
		if *expectedRev == 0 {
			putIn.ConditionExpression = aws.String("attribute_not_exists(revision) OR revision = :expected")
		} else {
			putIn.ConditionExpression = aws.String("revision = :expected")
		}
		putIn.ExpressionAttributeValues = map[string]ddbtypes.AttributeValue{
			":expected": &ddbtypes.AttributeValueMemberN{Value: fmt.Sprintf("%d", *expectedRev)},
		}
	}

	if _, err := d.ddb.PutItem(ctx, putIn); err != nil {
		var condErr *ddbtypes.ConditionalCheckFailedException
		if errors.As(err, &condErr) {
			return StoredConfig{}, fmt.Errorf("%w: concurrent config update detected", ErrRevisionConflict)
		}
		return StoredConfig{}, fmt.Errorf("dynamodb PutItem CURRENT: %w", err)
	}

	if aliasesChanged {
		if err := d.putAliases(ctx, cfg.TenantID, cfg.Thing, aliases); err != nil {
			return StoredConfig{}, err
		}
	}

	return StoredConfig{
		Revision: nextRev,
		Config:   cfg,
		Updated:  now,
	}, nil
}

func (d *DynamoRepo) putAliases(ctx context.Context, tenantID, thing string, aliases map[uint32]string) error {
	gz, err := EncodeAliasesGz(aliases)
	if err != nil {
		return err
	}
	av, err := attributevalue.MarshalMap(ddbAliasesItem{
		PK:        PartitionKey(tenantID, thing),
		Slot:      "ALIASES",
		AliasesGz: gz,
		UpdatedAt: nowRFC3339(),
	})
	if err != nil {
		return err
	}
	_, err = d.ddb.PutItem(ctx, &dynamodb.PutItemInput{
		TableName: aws.String(d.table),
		Item:      av,
	})
	if err != nil {
		return fmt.Errorf("dynamodb PutItem ALIASES: %w", err)
	}
	return nil
}

// SaveVersion writes VERSION#<06d> and deletes snapshots beyond MaxVersionSnapshots.
func (d *DynamoRepo) SaveVersion(ctx context.Context, snap VersionSnapshot) error {
	tenantID := snap.Config.TenantID
	if tenantID == "" {
		tenantID = "default"
	}
	instJSON, err := json.Marshal(snap.Config.Instance)
	if err != nil {
		return err
	}
	telJSON, err := json.Marshal(snap.Config.Telemetry)
	if err != nil {
		return err
	}
	tagsGz, err := EncodeTagsGz(snap.Config.Tags)
	if err != nil {
		return err
	}
	item := ddbVersionItem{
		PK:            PartitionKey(tenantID, snap.Config.Thing),
		Slot:          VersionSlot(snap.Version),
		Version:       snap.Version,
		DeployedAt:    snap.DeployedAt,
		DeployedBy:    snap.DeployedBy,
		TagCount:      snap.TagCount,
		BundleBytes:   snap.BundleBytes,
		SHA256:        snap.SHA256,
		Topic:         snap.Topic,
		TenantID:      tenantID,
		Thing:         snap.Config.Thing,
		Enabled:       snap.Config.Enabled,
		NextAlias:     snap.Config.NextAlias,
		InstanceJSON:  string(instJSON),
		TelemetryJSON: string(telJSON),
		TagsGz:        tagsGz,
	}
	av, err := attributevalue.MarshalMap(item)
	if err != nil {
		return err
	}
	if _, err := d.ddb.PutItem(ctx, &dynamodb.PutItemInput{
		TableName: aws.String(d.table),
		Item:      av,
	}); err != nil {
		return fmt.Errorf("dynamodb PutItem %s: %w", item.Slot, err)
	}

	// Prune snapshots older than last MaxVersionSnapshots.
	versions, err := d.ListVersions(ctx, tenantID, snap.Config.Thing)
	if err != nil {
		return err
	}
	if len(versions) > MaxVersionSnapshots {
		for _, old := range versions[MaxVersionSnapshots:] {
			_, _ = d.ddb.DeleteItem(ctx, &dynamodb.DeleteItemInput{
				TableName: aws.String(d.table),
				Key: map[string]ddbtypes.AttributeValue{
					"pk":   &ddbtypes.AttributeValueMemberS{Value: PartitionKey(tenantID, snap.Config.Thing)},
					"slot": &ddbtypes.AttributeValueMemberS{Value: VersionSlot(old.Version)},
				},
			})
		}
	}
	return nil
}

// ListVersions queries VERSION# slots newest-first.
func (d *DynamoRepo) ListVersions(ctx context.Context, tenantID, thing string) ([]VersionSummary, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	out, err := d.ddb.Query(ctx, &dynamodb.QueryInput{
		TableName:              aws.String(d.table),
		KeyConditionExpression: aws.String("pk = :pk AND begins_with(slot, :prefix)"),
		ExpressionAttributeValues: map[string]ddbtypes.AttributeValue{
			":pk":     &ddbtypes.AttributeValueMemberS{Value: PartitionKey(tenantID, thing)},
			":prefix": &ddbtypes.AttributeValueMemberS{Value: "VERSION#"},
		},
		ProjectionExpression: aws.String("version, deployed_at, deployed_by, tag_count, bundle_bytes, sha256, topic"),
		ScanIndexForward:     aws.Bool(false),
	})
	if err != nil {
		return nil, fmt.Errorf("dynamodb Query VERSION#: %w", err)
	}
	var items []ddbVersionItem
	if err := attributevalue.UnmarshalListOfMaps(out.Items, &items); err != nil {
		return nil, err
	}
	summaries := make([]VersionSummary, len(items))
	for i, it := range items {
		summaries[i] = VersionSummary{
			Version:     it.Version,
			DeployedAt:  it.DeployedAt,
			DeployedBy:  it.DeployedBy,
			TagCount:    it.TagCount,
			BundleBytes: it.BundleBytes,
			SHA256:      it.SHA256,
			Topic:       it.Topic,
		}
	}
	return summaries, nil
}

// GetVersion loads a specific VERSION#<06d> snapshot.
func (d *DynamoRepo) GetVersion(ctx context.Context, tenantID, thing string, version uint32) (VersionSnapshot, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	out, err := d.ddb.GetItem(ctx, &dynamodb.GetItemInput{
		TableName: aws.String(d.table),
		Key: map[string]ddbtypes.AttributeValue{
			"pk":   &ddbtypes.AttributeValueMemberS{Value: PartitionKey(tenantID, thing)},
			"slot": &ddbtypes.AttributeValueMemberS{Value: VersionSlot(version)},
		},
	})
	if err != nil {
		return VersionSnapshot{}, fmt.Errorf("dynamodb GetItem VERSION: %w", err)
	}
	if len(out.Item) == 0 {
		return VersionSnapshot{}, ErrNotFound
	}
	var item ddbVersionItem
	if err := attributevalue.UnmarshalMap(out.Item, &item); err != nil {
		return VersionSnapshot{}, err
	}
	cfg, err := decodeConfigFields(item.TenantID, item.Thing, item.Enabled, item.Version, item.NextAlias, item.InstanceJSON, item.TelemetryJSON, item.TagsGz)
	if err != nil {
		return VersionSnapshot{}, err
	}
	return VersionSnapshot{
		VersionSummary: VersionSummary{
			Version:     item.Version,
			DeployedAt:  item.DeployedAt,
			DeployedBy:  item.DeployedBy,
			TagCount:    item.TagCount,
			BundleBytes: item.BundleBytes,
			SHA256:      item.SHA256,
			Topic:       item.Topic,
		},
		Config: cfg,
	}, nil
}

// GetAliases reads the compact gzipped ALIASES slot.
func (d *DynamoRepo) GetAliases(ctx context.Context, tenantID, thing string) (map[uint32]string, error) {
	if tenantID == "" {
		tenantID = "default"
	}
	out, err := d.ddb.GetItem(ctx, &dynamodb.GetItemInput{
		TableName: aws.String(d.table),
		Key: map[string]ddbtypes.AttributeValue{
			"pk":   &ddbtypes.AttributeValueMemberS{Value: PartitionKey(tenantID, thing)},
			"slot": &ddbtypes.AttributeValueMemberS{Value: "ALIASES"},
		},
	})
	if err != nil {
		return nil, fmt.Errorf("dynamodb GetItem ALIASES: %w", err)
	}
	if len(out.Item) == 0 {
		return map[uint32]string{}, nil
	}
	var item ddbAliasesItem
	if err := attributevalue.UnmarshalMap(out.Item, &item); err != nil {
		return nil, err
	}
	return DecodeAliasesGz(item.AliasesGz)
}

// ListThings returns empty on DynamoRepo (AWS IoT groups are authoritative for thing discovery).
func (d *DynamoRepo) ListThings(_ context.Context, _ string) ([]string, error) {
	return []string{}, nil
}

func decodeConfigFields(tenantID, thing string, enabled bool, activeVersion, nextAlias uint32, instJSON, telJSON string, tagsGz []byte) (compiler.GatewayConfig, error) {
	var inst compiler.InstanceConfig
	if instJSON != "" {
		if err := json.Unmarshal([]byte(instJSON), &inst); err != nil {
			return compiler.GatewayConfig{}, fmt.Errorf("decoding instance_json: %w", err)
		}
	}
	var tel compiler.TelemetryConfig
	if telJSON != "" {
		if err := json.Unmarshal([]byte(telJSON), &tel); err != nil {
			return compiler.GatewayConfig{}, fmt.Errorf("decoding telemetry_json: %w", err)
		}
	}
	tags, err := DecodeTagsGz(tagsGz)
	if err != nil {
		return compiler.GatewayConfig{}, fmt.Errorf("decoding tags_gz: %w", err)
	}
	if slices.ContainsFunc(tags, func(t compiler.TagConfig) bool { return t.Alias >= nextAlias }) {
		for _, t := range tags {
			if t.Alias >= nextAlias {
				nextAlias = t.Alias + 1
			}
		}
	}
	return compiler.GatewayConfig{
		TenantID:      tenantID,
		Thing:         thing,
		Enabled:       enabled,
		ActiveVersion: activeVersion,
		NextAlias:     nextAlias,
		Instance:      inst,
		Telemetry:     tel,
		Tags:          tags,
	}, nil
}
