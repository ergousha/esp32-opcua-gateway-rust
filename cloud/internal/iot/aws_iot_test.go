package iot

import (
	"bytes"
	"compress/gzip"
	"context"
	"fmt"
	"io"
	"testing"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	v4 "github.com/aws/aws-sdk-go-v2/aws/signer/v4"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	s3types "github.com/aws/aws-sdk-go-v2/service/s3/types"
)

type stubS3 struct {
	pages   [][]s3types.Object
	objects map[string][]byte
}

func (s *stubS3) ListObjectsV2(_ context.Context, in *s3.ListObjectsV2Input, _ ...func(*s3.Options)) (*s3.ListObjectsV2Output, error) {
	pageIdx := 0
	if in.ContinuationToken != nil {
		_, _ = fmt.Sscanf(*in.ContinuationToken, "page-%d", &pageIdx)
	}
	if pageIdx >= len(s.pages) {
		return &s3.ListObjectsV2Output{}, nil
	}
	out := &s3.ListObjectsV2Output{
		Contents: s.pages[pageIdx],
	}
	if pageIdx+1 < len(s.pages) {
		out.IsTruncated = aws.Bool(true)
		out.NextContinuationToken = aws.String(fmt.Sprintf("page-%d", pageIdx+1))
	}
	return out, nil
}

func (s *stubS3) GetObject(_ context.Context, in *s3.GetObjectInput, _ ...func(*s3.Options)) (*s3.GetObjectOutput, error) {
	data := s.objects[aws.ToString(in.Key)]
	return &s3.GetObjectOutput{
		Body: io.NopCloser(bytes.NewReader(data)),
	}, nil
}

type stubPresign struct{}

func (stubPresign) PresignGetObject(_ context.Context, in *s3.GetObjectInput, _ ...func(*s3.PresignOptions)) (*v4.PresignedHTTPRequest, error) {
	return &v4.PresignedHTTPRequest{
		URL: "https://example.s3.amazonaws.com/" + aws.ToString(in.Key),
	}, nil
}

func TestAWSS3PaginationReturnsNewestObjectsAcrossPages(t *testing.T) {
	now := time.Now().UTC()
	day := now.Format("2006-01-02")
	hr := fmt.Sprintf("%02d", now.Hour())

	// Build two pages of 100 objects each (200 total).
	page1 := make([]s3types.Object, 100)
	page2 := make([]s3types.Object, 100)
	for i := range 100 {
		page1[i] = s3types.Object{
			Key:          aws.String(fmt.Sprintf("telemetry/dt=%s/hr=%s/part-%04d.ndjson.gz", day, hr, i)),
			Size:         aws.Int64(1024),
			LastModified: aws.Time(now),
		}
		page2[i] = s3types.Object{
			Key:          aws.String(fmt.Sprintf("telemetry/dt=%s/hr=%s/part-%04d.ndjson.gz", day, hr, 100+i)),
			Size:         aws.Int64(1024),
			LastModified: aws.Time(now),
		}
	}
	newestKey := aws.ToString(page2[99].Key)
	var gz bytes.Buffer
	zw := gzip.NewWriter(&gz)
	_, _ = zw.Write([]byte(`{"tenant_id":"default","thing":"gw-1","tag_uuid":"01950000-0000-7000-8000-000000000001","alias":1,"cfg_v":2,"batch_ts_ms":1753660800000,"ts_ms":1753660800000,"rx_ts_ms":1753660800100,"value":99.5,"status":0}` + "\n"))
	_ = zw.Close()

	cli := NewAWSIoTClient(AWSClientOptions{
		S3:              &stubS3{pages: [][]s3types.Object{page1, page2}, objects: map[string][]byte{newestKey: gz.Bytes()}},
		S3Presign:       stubPresign{},
		TelemetryBucket: "gateway-telemetry-test",
	})

	snap, err := cli.GetTelemetry(context.Background(), "gw-1", 50)
	if err != nil {
		t.Fatalf("GetTelemetry: %v", err)
	}
	if snap.SourceKey != newestKey || len(snap.Rows) != 1 {
		t.Fatalf("expected newest key %s with 1 row, got key=%s rows=%d", newestKey, snap.SourceKey, len(snap.Rows))
	}

	archives, err := cli.ListArchives(context.Background(), "gw-1", now.Add(-time.Hour), now.Add(time.Hour), "")
	if err != nil {
		t.Fatalf("ListArchives: %v", err)
	}
	if len(archives) != 200 || archives[199].Key != newestKey {
		t.Fatalf("expected all 200 archives ending at %s, got len=%d last=%q", newestKey, len(archives), archives[len(archives)-1].Key)
	}
}
