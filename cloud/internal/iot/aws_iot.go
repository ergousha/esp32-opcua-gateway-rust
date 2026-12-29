package iot

import (
	"bufio"
	"compress/gzip"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"regexp"
	"slices"
	"strings"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	v4 "github.com/aws/aws-sdk-go-v2/aws/signer/v4"
	awsiot "github.com/aws/aws-sdk-go-v2/service/iot"
	"github.com/aws/aws-sdk-go-v2/service/iotdataplane"
	iotdatatypes "github.com/aws/aws-sdk-go-v2/service/iotdataplane/types"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	s3types "github.com/aws/aws-sdk-go-v2/service/s3/types"

	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/compiler"
	"github.com/ergousha/esp32-opcua-gateway-rust/cloud/internal/ingest"
)

const (
	maxS3ListPages = 50
	maxArchiveKeys = 500
)

// S3TelemetryAPI is the minimal S3 subset needed for telemetry reads & listings.
type S3TelemetryAPI interface {
	ListObjectsV2(ctx context.Context, params *s3.ListObjectsV2Input, optFns ...func(*s3.Options)) (*s3.ListObjectsV2Output, error)
	GetObject(ctx context.Context, params *s3.GetObjectInput, optFns ...func(*s3.Options)) (*s3.GetObjectOutput, error)
}

// S3PresignAPI is the minimal S3 presign subset needed for archive URLs.
type S3PresignAPI interface {
	PresignGetObject(ctx context.Context, params *s3.GetObjectInput, optFns ...func(*s3.PresignOptions)) (*v4.PresignedHTTPRequest, error)
}

var thingNamePattern = regexp.MustCompile(`^[A-Za-z0-9_:-]{1,128}$`)

// AWSClientOptions configures AWSIoTClient for Lambda execution.
type AWSClientOptions struct {
	IoT             *awsiot.Client
	IoTData         *iotdataplane.Client
	S3              S3TelemetryAPI
	S3Presign       S3PresignAPI
	FleetGroup      string
	ExcludedGroup   string
	TelemetryBucket string
}

// AWSIoTClient implements Client against AWS IoT Core, IoT Data Plane, and S3 telemetry.
type AWSIoTClient struct {
	iot             *awsiot.Client
	iotData         *iotdataplane.Client
	s3              S3TelemetryAPI
	presign         S3PresignAPI
	fleetGroup      string
	excludedGroup   string
	telemetryBucket string
}

// NewAWSIoTClient constructs an AWS-backed Client.
func NewAWSIoTClient(opts AWSClientOptions) *AWSIoTClient {
	presign := opts.S3Presign
	if presign == nil {
		if concrete, ok := opts.S3.(*s3.Client); ok && concrete != nil {
			presign = s3.NewPresignClient(concrete)
		}
	}
	return &AWSIoTClient{
		iot:             opts.IoT,
		iotData:         opts.IoTData,
		s3:              opts.S3,
		presign:         presign,
		fleetGroup:      opts.FleetGroup,
		excludedGroup:   opts.ExcludedGroup,
		telemetryBucket: opts.TelemetryBucket,
	}
}

func (a *AWSIoTClient) groupThings(ctx context.Context, group string, recursive bool) ([]string, error) {
	if group == "" || a.iot == nil {
		return nil, nil
	}
	var things []string
	pg := awsiot.NewListThingsInThingGroupPaginator(a.iot, &awsiot.ListThingsInThingGroupInput{
		ThingGroupName: aws.String(group),
		Recursive:      recursive,
	})
	for pg.HasMorePages() {
		page, err := pg.NextPage(ctx)
		if err != nil {
			return nil, fmt.Errorf("listing group %s: %w", group, err)
		}
		things = append(things, page.Things...)
	}
	return things, nil
}

// ListThings lists all things in the gateway fleet and excluded groups.
func (a *AWSIoTClient) ListThings(ctx context.Context) ([]string, error) {
	seen := make(map[string]struct{})
	for _, g := range []struct {
		name      string
		recursive bool
	}{{a.fleetGroup, true}, {a.excludedGroup, false}} {
		if g.name == "" {
			continue
		}
		items, err := a.groupThings(ctx, g.name, g.recursive)
		if err != nil {
			return nil, err
		}
		for _, t := range items {
			seen[t] = struct{}{}
		}
	}
	out := make([]string, 0, len(seen))
	for t := range seen {
		out = append(out, t)
	}
	slices.Sort(out)
	return out, nil
}

// VerifyThing confirms thing belongs to the gateway product groups.
func (a *AWSIoTClient) VerifyThing(ctx context.Context, thing string) error {
	if !thingNamePattern.MatchString(thing) {
		return fmt.Errorf("%q is not a valid thing name", thing)
	}
	things, err := a.ListThings(ctx)
	if err != nil {
		return err
	}
	if !slices.Contains(things, thing) {
		return fmt.Errorf("%s is not a gateway device", thing)
	}
	return nil
}

// GetShadow reads opcua shadow AND read-only platform shadow (never writes platform).
func (a *AWSIoTClient) GetShadow(ctx context.Context, thing string) (ShadowState, error) {
	var st ShadowState

	// 1. Read opcua shadow.
	out, err := a.iotData.GetThingShadow(ctx, &iotdataplane.GetThingShadowInput{
		ThingName:  aws.String(thing),
		ShadowName: aws.String("opcua"),
	})
	if err != nil {
		var missing *iotdatatypes.ResourceNotFoundException
		if !errors.As(err, &missing) {
			return ShadowState{}, fmt.Errorf("GetThingShadow opcua: %w", err)
		}
	} else if len(out.Payload) > 0 {
		var env struct {
			State struct {
				Desired  json.RawMessage `json:"desired"`
				Reported *ReportedShadow `json:"reported"`
			} `json:"state"`
			Version uint64 `json:"version"`
		}
		if err := json.Unmarshal(out.Payload, &env); err == nil {
			st.Desired = env.State.Desired
			st.Reported = env.State.Reported
			st.Version = env.Version
		}
	}

	// 2. Read-only check of platform shadow telemetry.enabled.
	pOut, err := a.iotData.GetThingShadow(ctx, &iotdataplane.GetThingShadowInput{
		ThingName:  aws.String(thing),
		ShadowName: aws.String("platform"),
	})
	if err == nil && len(pOut.Payload) > 0 {
		var pEnv struct {
			State struct {
				Desired struct {
					Telemetry *struct {
						Enabled *bool `json:"enabled"`
					} `json:"telemetry"`
				} `json:"desired"`
			} `json:"state"`
		}
		if json.Unmarshal(pOut.Payload, &pEnv) == nil &&
			pEnv.State.Desired.Telemetry != nil &&
			pEnv.State.Desired.Telemetry.Enabled != nil {
			v := *pEnv.State.Desired.Telemetry.Enabled
			st.PlatformTelemetryEnabled = &v
		}
	}
	return st, nil
}

// PublishBundle publishes a retained bundle to topic and prunes v <= version-2 via 0-byte retained publish.
func (a *AWSIoTClient) PublishBundle(ctx context.Context, thing string, version uint32, topic string, payload []byte) error {
	if _, err := a.iotData.Publish(ctx, &iotdataplane.PublishInput{
		Topic:   aws.String(topic),
		Qos:     1,
		Retain:  true,
		Payload: payload,
	}); err != nil {
		return fmt.Errorf("publishing retained bundle to %s: %w", topic, err)
	}
	if version >= 3 {
		oldTopic := compiler.BundleTopic(thing, version-2)
		_, _ = a.iotData.Publish(ctx, &iotdataplane.PublishInput{
			Topic:   aws.String(oldTopic),
			Qos:     1,
			Retain:  true,
			Payload: []byte{},
		})
	}
	return nil
}

// UpdateDesired updates opcua shadow state.desired (never touches platform shadow).
func (a *AWSIoTClient) UpdateDesired(ctx context.Context, thing string, desired any) error {
	payload, err := json.Marshal(map[string]any{
		"state": map[string]any{
			"desired": desired,
		},
	})
	if err != nil {
		return err
	}
	_, err = a.iotData.UpdateThingShadow(ctx, &iotdataplane.UpdateThingShadowInput{
		ThingName:  aws.String(thing),
		ShadowName: aws.String("opcua"),
		Payload:    payload,
	})
	if err != nil {
		return fmt.Errorf("UpdateThingShadow opcua: %w", err)
	}
	return nil
}

// GetTelemetry uses a StartAfter-cursored ListObjectsV2 anchored to the latest
// UTC hour key so manual refresh performs at most 1 LIST + 1 GET.
func (a *AWSIoTClient) GetTelemetry(ctx context.Context, thing string, limit int) (TelemetrySnapshot, error) {
	if limit <= 0 || limit > maxRecentRows {
		limit = 200
	}
	snap := TelemetrySnapshot{
		Thing:         thing,
		Mode:          "aws",
		RecentBatches: []BatchStat{},
		Rows:          []ingest.EnrichedRow{},
	}
	if a.s3 == nil || a.telemetryBucket == "" {
		return snap, nil
	}

	// Anchor StartAfter to 1 hour ago and paginate to the newest object so
	// > 100 objects in the recent window never pin GetTelemetry to stale keys.
	anchor := time.Now().UTC().Add(-time.Hour)
	startAfter := fmt.Sprintf("telemetry/dt=%s/hr=%02d/", anchor.Format("2006-01-02"), anchor.Hour())
	var latest *s3types.Object
	var token *string
	for pageNum := 0; pageNum < maxS3ListPages; pageNum++ {
		out, err := a.s3.ListObjectsV2(ctx, &s3.ListObjectsV2Input{
			Bucket:            aws.String(a.telemetryBucket),
			Prefix:            aws.String("telemetry/"),
			StartAfter:        aws.String(startAfter),
			ContinuationToken: token,
			MaxKeys:           aws.Int32(1000),
		})
		if err != nil {
			return snap, fmt.Errorf("listing telemetry objects: %w", err)
		}
		if len(out.Contents) > 0 {
			last := out.Contents[len(out.Contents)-1]
			latest = &last
		}
		if !aws.ToBool(out.IsTruncated) || out.NextContinuationToken == nil {
			break
		}
		token = out.NextContinuationToken
	}
	if latest == nil {
		return snap, nil
	}
	key := aws.ToString(latest.Key)
	snap.SourceKey = key

	obj, err := a.s3.GetObject(ctx, &s3.GetObjectInput{
		Bucket: aws.String(a.telemetryBucket),
		Key:    aws.String(key),
	})
	if err != nil {
		return snap, fmt.Errorf("getting telemetry object %s: %w", key, err)
	}
	defer obj.Body.Close()

	var reader io.Reader = io.LimitReader(obj.Body, 4*1024*1024)
	if strings.HasSuffix(key, ".gz") {
		zr, err := gzip.NewReader(reader)
		if err != nil {
			return snap, fmt.Errorf("gunzip %s: %w", key, err)
		}
		defer zr.Close()
		reader = io.LimitReader(zr, 8*1024*1024)
	}

	sc := bufio.NewScanner(reader)
	sc.Buffer(make([]byte, 0, 64*1024), 1024*1024)
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if line == "" {
			continue
		}
		var row ingest.EnrichedRow
		if err := json.Unmarshal([]byte(line), &row); err != nil {
			continue
		}
		if row.Thing != thing {
			continue
		}
		snap.Rows = append(snap.Rows, row)
	}
	snap.RowsTotal = uint64(len(snap.Rows))
	if len(snap.Rows) > limit {
		snap.Rows = snap.Rows[len(snap.Rows)-limit:]
	}
	return snap, nil
}

// ListArchives returns StartAfter-bounded S3 presigned GET URLs for browser-side gunzip analytics.
func (a *AWSIoTClient) ListArchives(ctx context.Context, _ string, from, to time.Time, _ string) ([]ArchiveObject, error) {
	if a.s3 == nil || a.presign == nil || a.telemetryBucket == "" {
		return []ArchiveObject{}, nil
	}
	if from.IsZero() {
		from = time.Now().UTC().Add(-6 * time.Hour)
	}
	if to.IsZero() {
		to = time.Now().UTC()
	}
	startAfter := fmt.Sprintf("telemetry/dt=%s/hr=%02d/", from.UTC().Format("2006-01-02"), from.UTC().Hour())
	endKey := fmt.Sprintf("telemetry/dt=%s/hr=%02d/~", to.UTC().Format("2006-01-02"), to.UTC().Hour())

	// Paginate until endKey (or end of listing) and keep the newest keys if
	// capped so "Last 24 hours" always includes the most recent partitions.
	var matched []s3types.Object
	var token *string
	for pageNum := 0; pageNum < maxS3ListPages; pageNum++ {
		out, err := a.s3.ListObjectsV2(ctx, &s3.ListObjectsV2Input{
			Bucket:            aws.String(a.telemetryBucket),
			Prefix:            aws.String("telemetry/"),
			StartAfter:        aws.String(startAfter),
			ContinuationToken: token,
			MaxKeys:           aws.Int32(1000),
		})
		if err != nil {
			return nil, fmt.Errorf("listing archives: %w", err)
		}
		reachedEnd := false
		for _, obj := range out.Contents {
			key := aws.ToString(obj.Key)
			if key > endKey {
				reachedEnd = true
				break
			}
			matched = append(matched, obj)
		}
		if reachedEnd || !aws.ToBool(out.IsTruncated) || out.NextContinuationToken == nil {
			break
		}
		token = out.NextContinuationToken
	}

	if len(matched) > maxArchiveKeys {
		matched = matched[len(matched)-maxArchiveKeys:]
	}

	archives := make([]ArchiveObject, 0, len(matched))
	for _, obj := range matched {
		key := aws.ToString(obj.Key)
		signed, err := a.presign.PresignGetObject(ctx, &s3.GetObjectInput{
			Bucket: aws.String(a.telemetryBucket),
			Key:    aws.String(key),
		}, func(po *s3.PresignOptions) {
			po.Expires = 10 * time.Minute
		})
		if err != nil {
			return nil, fmt.Errorf("presigning %s: %w", key, err)
		}
		archives = append(archives, ArchiveObject{
			Key:          key,
			Size:         aws.ToInt64(obj.Size),
			LastModified: aws.ToTime(obj.LastModified).UTC().Format(time.RFC3339),
			URL:          signed.URL,
		})
	}
	return archives, nil
}

// ReadLocalArchive is unsupported in AWS mode (clients fetch S3 presigned URLs directly).
func (a *AWSIoTClient) ReadLocalArchive(_ context.Context, _, _ string) ([]byte, error) {
	return nil, errors.New("ReadLocalArchive is only available in local mode")
}

// SetLocalPlatformTelemetry is strictly forbidden in AWS mode (PLATFORM.md §6).
func (a *AWSIoTClient) SetLocalPlatformTelemetry(_ context.Context, _ string, _ bool) error {
	return errors.New("platform shadow is read-only in AWS mode; toggle telemetry in the Platform Portal or CLI")
}

// Close implements Client.
func (a *AWSIoTClient) Close() error { return nil }
