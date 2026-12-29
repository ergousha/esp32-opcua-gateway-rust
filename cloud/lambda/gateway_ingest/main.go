package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"strings"
	"time"

	"github.com/aws/aws-lambda-go/events"
	"github.com/aws/aws-lambda-go/lambda"
	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/config"
	"github.com/aws/aws-sdk-go-v2/service/dynamodb"
	"github.com/aws/aws-sdk-go-v2/service/firehose"
	fhtypes "github.com/aws/aws-sdk-go-v2/service/firehose/types"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/ingest"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/repo"
)

// Lambda synchronous invoke responses are capped at 6 MB. Keep a 500 KB margin
// below 6,291,456 B so the Firehose transform response never fails wholesale.
const defaultMaxResponseBytes = 5_500_000

// FirehosePutBatchAPI is the minimal Firehose API used to re-ingest overflow records.
type FirehosePutBatchAPI interface {
	PutRecordBatch(ctx context.Context, params *firehose.PutRecordBatchInput, optFns ...func(*firehose.Options)) (*firehose.PutRecordBatchOutput, error)
}

// firehoseEnvelope matches the IoT Rule SQL output:
// SELECT encode(*, 'base64') AS gz, clientid() AS thing, timestamp() AS ts FROM 'dt/+/opcua'
type firehoseEnvelope struct {
	GZ       string `json:"gz"`
	Thing    string `json:"thing"`
	TenantID string `json:"tenant_id,omitempty"`
	TS       int64  `json:"ts"`
}

type processor struct {
	decoder          *ingest.Decoder
	defaultTenant    string
	reingester       FirehosePutBatchAPI
	deliveryStream   string
	maxResponseBytes int
}

func newProcessor(lookup ingest.AliasLookup, defaultTenant string) *processor {
	if defaultTenant == "" {
		defaultTenant = "default"
	}
	return &processor{
		decoder:          ingest.NewDecoder(lookup),
		defaultTenant:    defaultTenant,
		maxResponseBytes: defaultMaxResponseBytes,
	}
}

// estimatedRecordWireBytes computes the serialized JSON size of one
// KinesisFirehoseResponseRecord (data is base64-encoded by encoding/json).
func estimatedRecordWireBytes(rec events.KinesisFirehoseResponseRecord) int {
	b64Len := ((len(rec.Data) + 2) / 3) * 4
	return len(rec.RecordID) + len(rec.Result) + b64Len + 48
}

func streamNameFromARN(arn string) string {
	if idx := strings.LastIndex(arn, "/"); idx >= 0 && idx+1 < len(arn) {
		return arn[idx+1:]
	}
	return arn
}

func (p *processor) handle(ctx context.Context, ev events.KinesisFirehoseEvent) (events.KinesisFirehoseResponse, error) {
	out := events.KinesisFirehoseResponse{
		Records: make([]events.KinesisFirehoseResponseRecord, 0, len(ev.Records)),
	}
	maxBytes := p.maxResponseBytes
	if maxBytes <= 0 {
		maxBytes = defaultMaxResponseBytes
	}

	// Reserve envelope overhead (~32 bytes for `{"records":[]}`) plus small
	// overhead for every remaining record so overflow records can always be
	// marked Dropped or ProcessingFailed inside the 6 MB Lambda cap.
	usedBytes := 32 + len(ev.Records)*128
	var overflowIdx []int
	var overflowData [][]byte

	for _, rec := range ev.Records {
		transformed, err := p.transformOne(ctx, rec.Data)
		if err != nil {
			slog.Warn("firehose record processing failed", "record_id", rec.RecordID, "err", err)
			failedRec := events.KinesisFirehoseResponseRecord{
				RecordID: rec.RecordID,
				Result:   events.KinesisFirehoseTransformedStateProcessingFailed,
				Data:     rec.Data,
			}
			// If even returning raw input would blow the budget, drop data from the error echo.
			if usedBytes+estimatedRecordWireBytes(failedRec) > maxBytes {
				failedRec.Data = nil
			}
			usedBytes += estimatedRecordWireBytes(failedRec)
			out.Records = append(out.Records, failedRec)
			continue
		}

		okRec := events.KinesisFirehoseResponseRecord{
			RecordID: rec.RecordID,
			Result:   events.KinesisFirehoseTransformedStateOk,
			Data:     transformed,
		}
		recSize := estimatedRecordWireBytes(okRec)
		if 32+128+recSize > maxBytes {
			// Record cannot fit even in an otherwise empty Lambda response:
			// fail permanently instead of re-ingesting (prevents endless loop).
			slog.Error("single firehose record exceeds response size cap; marking ProcessingFailed without re-ingest",
				"record_id", rec.RecordID, "record_bytes", recSize, "max_bytes", maxBytes)
			out.Records = append(out.Records, events.KinesisFirehoseResponseRecord{
				RecordID: rec.RecordID,
				Result:   events.KinesisFirehoseTransformedStateProcessingFailed,
			})
			continue
		}
		if usedBytes+recSize > maxBytes {
			// Defer overflow record for re-ingestion (or ProcessingFailed if no re-ingester).
			overflowIdx = append(overflowIdx, len(out.Records))
			overflowData = append(overflowData, rec.Data)
			out.Records = append(out.Records, events.KinesisFirehoseResponseRecord{
				RecordID: rec.RecordID,
				Result:   events.KinesisFirehoseTransformedStateProcessingFailed,
			})
			continue
		}

		usedBytes += recSize
		out.Records = append(out.Records, okRec)
	}

	if len(overflowIdx) > 0 {
		stream := p.deliveryStream
		if stream == "" {
			stream = streamNameFromARN(ev.DeliveryStreamArn)
		}
		if p.reingester != nil && stream != "" {
			p.reingestOverflow(ctx, stream, overflowIdx, overflowData, out.Records)
		} else {
			slog.Warn("firehose response size limit reached without re-ingest client; marked overflow records ProcessingFailed",
				"overflow_count", len(overflowIdx), "used_bytes", usedBytes, "max_bytes", maxBytes)
		}
	}

	return out, nil
}

func (p *processor) reingestOverflow(
	ctx context.Context,
	stream string,
	indices []int,
	payloads [][]byte,
	records []events.KinesisFirehoseResponseRecord,
) {
	// PutRecordBatch accepts up to 500 records / 4 MB per call.
	const maxBatch = 200
	for start := 0; start < len(indices); start += maxBatch {
		end := min(start+maxBatch, len(indices))
		batch := make([]fhtypes.Record, 0, end-start)
		for i := start; i < end; i++ {
			batch = append(batch, fhtypes.Record{Data: payloads[i]})
		}
		resp, err := p.reingester.PutRecordBatch(ctx, &firehose.PutRecordBatchInput{
			DeliveryStreamName: aws.String(stream),
			Records:            batch,
		})
		if err != nil {
			slog.Error("firehose overflow re-ingest failed", "stream", stream, "count", len(batch), "err", err)
			continue
		}
		for j, entry := range resp.RequestResponses {
			recIdx := indices[start+j]
			if aws.ToString(entry.ErrorCode) == "" {
				// Successfully re-ingested into Firehose: mark Dropped in this
				// response so Firehose does not duplicate or route to errors/.
				records[recIdx].Result = events.KinesisFirehoseTransformedStateDropped
			} else {
				slog.Warn("firehose overflow record rejected", "record_id", records[recIdx].RecordID, "error_code", aws.ToString(entry.ErrorCode))
			}
		}
	}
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

	awsCfg, err := config.LoadDefaultConfig(ctx)
	if err != nil {
		slog.Error("failed to load AWS config", "err", err)
		os.Exit(1)
	}

	var lookup ingest.AliasLookup
	if table != "" {
		lookup = repo.NewDynamoRepo(dynamodb.NewFromConfig(awsCfg), table)
	}

	proc := newProcessor(lookup, defaultTenant)
	proc.reingester = firehose.NewFromConfig(awsCfg)
	proc.deliveryStream = os.Getenv("DELIVERY_STREAM")
	lambda.Start(proc.handle)
}
