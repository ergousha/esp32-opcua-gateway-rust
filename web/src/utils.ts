import type { EnrichedRow } from "./types";

export const DEFAULT_BATCH_MAX_BYTES = 3700;
export const FIREHOSE_UNIT_BYTES = 5120;

const NUMERIC_DATA_TYPES = new Set(["SByte", "Byte", "Int16", "UInt16", "Int32", "UInt32", "Int64", "UInt64", "Float", "Double"]);

export function isNumericDataType(dataType?: string): boolean {
  if (!dataType) return false;
  return NUMERIC_DATA_TYPES.has(dataType.trim());
}

export function isNonNumericDataType(dataType?: string): boolean {
  if (!dataType || dataType.trim() === "") return false;
  return !isNumericDataType(dataType);
}

/**
 * Mirrors gateway_core::batcher::firehose_record_bytes:
 * ceil(wireBytes / 3) * 4 + thingLen + 44
 */
export function firehoseRecordBytes(gzipWireBytes: number, thingLen: number): number {
  return Math.ceil(gzipWireBytes / 3) * 4 + thingLen + 44;
}

export function firehoseUnits(gzipWireBytes: number, thingLen: number): number {
  const rec = firehoseRecordBytes(gzipWireBytes, thingLen);
  return Math.max(1, Math.ceil(rec / FIREHOSE_UNIT_BYTES));
}

export function basicIngestTopic(thing: string): string {
  return `$aws/rules/gateway_opcua_telemetry_ingest/${thing}`;
}

export function standardMqttTopic(thing: string): string {
  return `dt/${thing}/opcua`;
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
}

export function formatStatusHex(status: number): string {
  if (status === 0) return "Good (0x00000000)";
  return `0x${(status >>> 0).toString(16).toUpperCase().padStart(8, "0")}`;
}

export function parseNdjsonText(text: string): EnrichedRow[] {
  const rows: EnrichedRow[] = [];
  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    try {
      const parsed = JSON.parse(trimmed) as EnrichedRow;
      if (typeof parsed.alias === "number" && typeof parsed.ts_ms === "number") {
        rows.push(parsed);
      }
    } catch {
      // Skip malformed line.
    }
  }
  return rows;
}

/**
 * Decompresses a gzipped NDJSON stream directly in the browser via standard
 * Web DecompressionStream('gzip') for zero-server historical analytics.
 */
export async function gunzipNdjsonBytes(data: Uint8Array): Promise<EnrichedRow[]> {
  if (typeof DecompressionStream === "undefined") {
    throw new Error("Browser does not support DecompressionStream('gzip')");
  }
  const copy = new Uint8Array(data.byteLength);
  copy.set(data);
  const stream = new Blob([copy]).stream().pipeThrough(new DecompressionStream("gzip"));
  const text = await new Response(stream).text();
  return parseNdjsonText(text);
}

export interface NumericStats {
  count: number;
  min: number;
  max: number;
  avg: number;
  latest: number;
}

export function computeNumericStats(rows: EnrichedRow[]): NumericStats | null {
  const nums: number[] = [];
  for (const r of rows) {
    if (typeof r.value === "number" && Number.isFinite(r.value)) {
      nums.push(r.value);
    }
  }
  if (nums.length === 0) return null;
  let min = nums[0] as number;
  let max = nums[0] as number;
  let sum = 0;
  for (const v of nums) {
    if (v < min) min = v;
    if (v > max) max = v;
    sum += v;
  }
  return {
    count: nums.length,
    min,
    max,
    avg: sum / nums.length,
    latest: nums[nums.length - 1] as number,
  };
}
