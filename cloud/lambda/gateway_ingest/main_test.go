package main

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/base64"
	"encoding/json"
	"testing"

	"github.com/aws/aws-lambda-go/events"
	"github.com/aws/aws-sdk-go-v2/service/firehose"
	fhtypes "github.com/aws/aws-sdk-go-v2/service/firehose/types"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/ingest"
)

type stubLookup map[uint32]string

func (s stubLookup) GetAliases(_ context.Context, _, _ string) (map[uint32]string, error) {
	return s, nil
}

func TestFirehoseTransformSuccessAndMalformedFailure(t *testing.T) {
	var gz bytes.Buffer
	zw := gzip.NewWriter(&gz)
	_, _ = zw.Write([]byte(`{"t":1753660800000,"v":3,"d":[[1,-100,22.5],[2,25,true,2153775104]]}`))
	_ = zw.Close()

	goodEnv, _ := json.Marshal(firehoseEnvelope{
		GZ:    base64.StdEncoding.EncodeToString(gz.Bytes()),
		Thing: "gw-1",
		TS:    1753660800500,
	})

	proc := newProcessor(stubLookup{
		1: "01950000-0000-7000-8000-000000000001",
		2: "01950000-0000-7000-8000-000000000002",
	}, "default")

	resp, err := proc.handle(context.Background(), events.KinesisFirehoseEvent{
		Records: []events.KinesisFirehoseEventRecord{
			{RecordID: "rec-ok", Data: goodEnv},
			{RecordID: "rec-bad", Data: []byte(`{"thing":"gw-1","gz":"not-valid-base64!"}`)},
		},
	})
	if err != nil {
		t.Fatalf("handle error: %v", err)
	}
	if len(resp.Records) != 2 {
		t.Fatalf("expected 2 records, got %d", len(resp.Records))
	}
	if resp.Records[0].Result != events.KinesisFirehoseTransformedStateOk {
		t.Fatalf("rec-ok got %s", resp.Records[0].Result)
	}
	if resp.Records[1].Result != events.KinesisFirehoseTransformedStateProcessingFailed {
		t.Fatalf("rec-bad got %s", resp.Records[1].Result)
	}

	lines := bytes.Split(bytes.TrimSpace(resp.Records[0].Data), []byte("\n"))
	if len(lines) != 2 {
		t.Fatalf("expected 2 NDJSON lines, got %d: %s", len(lines), string(resp.Records[0].Data))
	}
	var row0, row1 ingest.EnrichedRow
	if err := json.Unmarshal(lines[0], &row0); err != nil {
		t.Fatalf("unmarshal row0: %v", err)
	}
	if err := json.Unmarshal(lines[1], &row1); err != nil {
		t.Fatalf("unmarshal row1: %v", err)
	}
	if row0.TsMs != 1753660799900 || row0.TagUUID != "01950000-0000-7000-8000-000000000001" || row0.RxTsMs != 1753660800500 {
		t.Fatalf("unexpected row0: %+v", row0)
	}
	if row1.TsMs != 1753660800025 || row1.Status != 2153775104 || row1.TagUUID != "01950000-0000-7000-8000-000000000002" {
		t.Fatalf("unexpected row1: %+v", row1)
	}
}

type stubFirehose struct {
	reingested [][]byte
}

func (s *stubFirehose) PutRecordBatch(_ context.Context, in *firehose.PutRecordBatchInput, _ ...func(*firehose.Options)) (*firehose.PutRecordBatchOutput, error) {
	out := &firehose.PutRecordBatchOutput{
		RequestResponses: make([]fhtypes.PutRecordBatchResponseEntry, len(in.Records)),
	}
	for _, r := range in.Records {
		s.reingested = append(s.reingested, r.Data)
	}
	return out, nil
}

func TestFirehoseResponseSizeLimitReingestsOverflow(t *testing.T) {
	var gz bytes.Buffer
	zw := gzip.NewWriter(&gz)
	_, _ = zw.Write([]byte(`{"t":1753660800000,"v":1,"d":[[1,0,1.5],[1,10,2.5],[1,20,3.5]]}`))
	_ = zw.Close()

	env, _ := json.Marshal(firehoseEnvelope{
		GZ:    base64.StdEncoding.EncodeToString(gz.Bytes()),
		Thing: "gw-1",
		TS:    1753660800500,
	})

	fh := &stubFirehose{}
	proc := newProcessor(stubLookup{1: "01950000-0000-7000-8000-000000000001"}, "default")
	proc.reingester = fh
	proc.maxResponseBytes = 1500 // Only enough room for 1 transformed record.

	resp, err := proc.handle(context.Background(), events.KinesisFirehoseEvent{
		DeliveryStreamArn: "arn:aws:firehose:eu-central-1:123456789012:deliverystream/gateway-telemetry",
		Records: []events.KinesisFirehoseEventRecord{
			{RecordID: "r1", Data: env},
			{RecordID: "r2", Data: env},
			{RecordID: "r3", Data: env},
		},
	})
	if err != nil {
		t.Fatalf("handle: %v", err)
	}
	if resp.Records[0].Result != events.KinesisFirehoseTransformedStateOk {
		t.Fatalf("expected r1 Ok, got %s", resp.Records[0].Result)
	}
	if resp.Records[1].Result != events.KinesisFirehoseTransformedStateDropped ||
		resp.Records[2].Result != events.KinesisFirehoseTransformedStateDropped {
		t.Fatalf("expected overflow records Dropped after re-ingest, got %s %s", resp.Records[1].Result, resp.Records[2].Result)
	}
	if len(fh.reingested) != 2 {
		t.Fatalf("expected 2 re-ingested records, got %d", len(fh.reingested))
	}
	rawResp, _ := json.Marshal(resp)
	if len(rawResp) > proc.maxResponseBytes {
		t.Fatalf("response exceeded maxResponseBytes: %d > %d", len(rawResp), proc.maxResponseBytes)
	}
}

func TestFirehoseSingleRecordLargerThanBudgetFailsWithoutReingestLoop(t *testing.T) {
	var gz bytes.Buffer
	zw := gzip.NewWriter(&gz)
	_, _ = zw.Write([]byte(`{"t":1753660800000,"v":1,"d":[[1,0,1.5],[1,10,2.5],[1,20,3.5]]}`))
	_ = zw.Close()

	env, _ := json.Marshal(firehoseEnvelope{
		GZ:    base64.StdEncoding.EncodeToString(gz.Bytes()),
		Thing: "gw-1",
		TS:    1753660800500,
	})

	fh := &stubFirehose{}
	proc := newProcessor(stubLookup{1: "01950000-0000-7000-8000-000000000001"}, "default")
	proc.reingester = fh
	// Budget smaller than this single transformed record -> must NEVER re-ingest!
	proc.maxResponseBytes = 400

	resp, err := proc.handle(context.Background(), events.KinesisFirehoseEvent{
		DeliveryStreamArn: "arn:aws:firehose:eu-central-1:123456789012:deliverystream/gateway-telemetry",
		Records: []events.KinesisFirehoseEventRecord{
			{RecordID: "huge-1", Data: env},
		},
	})
	if err != nil {
		t.Fatalf("handle: %v", err)
	}
	if resp.Records[0].Result != events.KinesisFirehoseTransformedStateProcessingFailed {
		t.Fatalf("expected ProcessingFailed for single oversized record, got %s", resp.Records[0].Result)
	}
	if len(fh.reingested) != 0 {
		t.Fatalf("single oversized record must not be re-ingested (endless loop), got %d re-ingests", len(fh.reingested))
	}
}
