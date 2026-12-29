package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"time"

	"github.com/aws/aws-lambda-go/events"
	"github.com/aws/aws-lambda-go/lambda"
	"github.com/aws/aws-sdk-go-v2/config"
	"github.com/aws/aws-sdk-go-v2/service/dynamodb"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/ingest"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/repo"
)

// firehoseEnvelope matches the IoT Rule SQL output:
// SELECT encode(*, 'base64') AS gz, clientid() AS thing, timestamp() AS ts FROM 'dt/+/opcua'
type firehoseEnvelope struct {
	GZ       string `json:"gz"`
	Thing    string `json:"thing"`
	TenantID string `json:"tenant_id,omitempty"`
	TS       int64  `json:"ts"`
}

type processor struct {
	decoder       *ingest.Decoder
	defaultTenant string
}

func newProcessor(lookup ingest.AliasLookup, defaultTenant string) *processor {
	if defaultTenant == "" {
		defaultTenant = "default"
	}
	return &processor{
		decoder:       ingest.NewDecoder(lookup),
		defaultTenant: defaultTenant,
	}
}

func (p *processor) handle(ctx context.Context, ev events.KinesisFirehoseEvent) (events.KinesisFirehoseResponse, error) {
	out := events.KinesisFirehoseResponse{
		Records: make([]events.KinesisFirehoseResponseRecord, 0, len(ev.Records)),
	}
	for _, rec := range ev.Records {
		transformed, err := p.transformOne(ctx, rec.Data)
		if err != nil {
			slog.Warn("firehose record processing failed", "record_id", rec.RecordID, "err", err)
			out.Records = append(out.Records, events.KinesisFirehoseResponseRecord{
				RecordID: rec.RecordID,
				Result:   events.KinesisFirehoseTransformedStateProcessingFailed,
				Data:     rec.Data,
			})
			continue
		}
		out.Records = append(out.Records, events.KinesisFirehoseResponseRecord{
			RecordID: rec.RecordID,
			Result:   events.KinesisFirehoseTransformedStateOk,
			Data:     transformed,
		})
	}
	return out, nil
}

func (p *processor) transformOne(ctx context.Context, raw []byte) ([]byte, error) {
	var env firehoseEnvelope
	if err := json.Unmarshal(raw, &env); err != nil {
		return nil, fmt.Errorf("parsing firehose envelope: %w", err)
	}
	if env.Thing == "" || env.GZ == "" {
		return nil, errors.New("missing required 'thing' or 'gz' field")
	}
	gzBytes, err := base64.StdEncoding.DecodeString(env.GZ)
	if err != nil {
		return nil, fmt.Errorf("decoding base64 gz: %w", err)
	}
	tenantID := env.TenantID
	if tenantID == "" {
		tenantID = p.defaultTenant
	}
	rxTs := env.TS
	if rxTs == 0 {
		rxTs = time.Now().UnixMilli()
	}
	decoded, err := p.decoder.DecodeGzipBatch(ctx, tenantID, env.Thing, gzBytes, rxTs)
	if err != nil {
		return nil, err
	}
	return ingest.MarshalNDJSON(decoded.Rows)
}

func main() {
	ctx := context.Background()
	table := os.Getenv("CONFIG_TABLE")
	defaultTenant := os.Getenv("DEFAULT_TENANT_ID")

	var lookup ingest.AliasLookup
	if table != "" {
		awsCfg, err := config.LoadDefaultConfig(ctx)
		if err != nil {
			slog.Error("failed to load AWS config", "err", err)
			os.Exit(1)
		}
		lookup = repo.NewDynamoRepo(dynamodb.NewFromConfig(awsCfg), table)
	}

	proc := newProcessor(lookup, defaultTenant)
	lambda.Start(proc.handle)
}
