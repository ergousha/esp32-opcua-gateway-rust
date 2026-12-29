import { describe, expect, it } from "vitest";
import { parseConfig } from "./config";
import {
  computeNumericStats,
  DEFAULT_BATCH_MAX_BYTES,
  FIREHOSE_UNIT_BYTES,
  firehoseRecordBytes,
  firehoseUnits,
  gunzipNdjsonBytes,
  isNonNumericDataType,
  isNumericDataType,
  parseNdjsonText,
} from "./utils";

describe("parseConfig", () => {
  it("parses local mode cleanly", () => {
    const cfg = parseConfig({ mode: "local", apiUrl: "http://localhost:8080/" });
    expect(cfg).toEqual({ mode: "local", apiUrl: "http://localhost:8080" });
  });

  it("validates required https fields in aws mode", () => {
    expect(() => parseConfig({ mode: "aws", region: "eu-central-1" })).toThrow();
    const ok = parseConfig({
      mode: "aws",
      region: "eu-central-1",
      userPoolId: "eu-central-1_abc",
      userPoolEndpoint: "cognito-idp.eu-central-1.amazonaws.com/eu-central-1_abc",
      clientId: "client123",
      authOrigin: "https://auth.example.com/",
      identityPoolId: "eu-central-1:1234",
      apiUrl: "https://api.lambda-url.eu-central-1.on.aws/",
    });
    expect(ok.mode).toBe("aws");
    expect(ok.apiUrl).toBe("https://api.lambda-url.eu-central-1.on.aws");
  });
});

describe("Firehose 5 KB billing math & deadband type checks", () => {
  it("keeps 3,700 B default wire batches inside 1 Firehose 5 KB unit", () => {
    expect(firehoseRecordBytes(DEFAULT_BATCH_MAX_BYTES, 32)).toBeLessThan(FIREHOSE_UNIT_BYTES);
    expect(firehoseUnits(DEFAULT_BATCH_MAX_BYTES, 32)).toBe(1);
    expect(firehoseUnits(5000, 32)).toBe(2);
  });

  it("identifies numeric vs non-numeric OPC UA types for deadband validation", () => {
    expect(isNumericDataType("Double")).toBe(true);
    expect(isNumericDataType("Int32")).toBe(true);
    expect(isNonNumericDataType("Boolean")).toBe(true);
    expect(isNonNumericDataType("String")).toBe(true);
    expect(isNonNumericDataType("")).toBe(false);
  });
});

describe("Zero-server client-side gunzip NDJSON analytics", () => {
  it("decompresses gzipped NDJSON via DecompressionStream and computes stats", async () => {
    const ndjson = [
      JSON.stringify({
        tenant_id: "default",
        thing: "local-gw",
        tag_uuid: "01950000-0000-7000-8000-000000000001",
        alias: 1,
        cfg_v: 1,
        batch_ts_ms: 1753660800000,
        ts_ms: 1753660799900,
        rx_ts_ms: 1753660800100,
        value: 20.5,
        status: 0,
      }),
      JSON.stringify({
        tenant_id: "default",
        thing: "local-gw",
        tag_uuid: "01950000-0000-7000-8000-000000000001",
        alias: 1,
        cfg_v: 1,
        batch_ts_ms: 1753660810000,
        ts_ms: 1753660810000,
        rx_ts_ms: 1753660810100,
        value: 24.5,
        status: 0,
      }),
    ].join("\n");

    expect(parseNdjsonText(ndjson)).toHaveLength(2);

    const compressedStream = new Blob([ndjson]).stream().pipeThrough(new CompressionStream("gzip"));
    const gz = new Uint8Array(await new Response(compressedStream).arrayBuffer());
    const rows = await gunzipNdjsonBytes(gz);
    expect(rows).toHaveLength(2);
    expect(rows[0]?.value).toBe(20.5);
    expect(rows[1]?.ts_ms).toBe(1753660810000);

    const stats = computeNumericStats(rows);
    expect(stats).toEqual({
      count: 2,
      min: 20.5,
      max: 24.5,
      avg: 22.5,
      latest: 24.5,
    });
  });
});
