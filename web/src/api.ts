import { Sha256 } from "@aws-crypto/sha256-js";
import { fromCognitoIdentityPool } from "@aws-sdk/credential-provider-cognito-identity";
import { HttpRequest } from "@smithy/protocol-http";
import { SignatureV4 } from "@smithy/signature-v4";
import type { AppConfig } from "./config";
import type {
  ArchiveObject,
  ConfigResponse,
  DeployResponse,
  GatewayConfig,
  ImportResult,
  ImportRow,
  TelemetrySnapshot,
  ThingSummary,
} from "./types";
import { gunzipNdjsonBytes } from "./utils";

export class ConflictError extends Error {
  readonly currentRevision: number;
  readonly currentEtag: string;

  constructor(message: string, currentRevision: number, currentEtag: string) {
    super(message);
    this.name = "ConflictError";
    this.currentRevision = currentRevision;
    this.currentEtag = currentEtag;
  }
}

export class ApiClient {
  private readonly cfg: AppConfig;
  private readonly getIdToken?: () => string | undefined;
  private cachedToken?: string;
  private cachedSigner?: SignatureV4;

  constructor(cfg: AppConfig, getIdToken?: string | (() => string | undefined)) {
    this.cfg = cfg;
    if (typeof getIdToken === "function") {
      this.getIdToken = getIdToken;
    } else if (typeof getIdToken === "string") {
      const staticToken = getIdToken;
      this.getIdToken = () => staticToken;
    }
  }

  private getSigner(): SignatureV4 | undefined {
    if (this.cfg.mode !== "aws") return undefined;
    const token = this.getIdToken?.();
    if (!token) return undefined;
    if (this.cachedSigner && this.cachedToken === token) {
      return this.cachedSigner;
    }
    const provider = fromCognitoIdentityPool({
      clientConfig: { region: this.cfg.region },
      identityPoolId: this.cfg.identityPoolId,
      logins: { [this.cfg.userPoolEndpoint]: token },
    });
    let cachedCreds: ReturnType<typeof provider> | undefined;
    const cachedProvider = async () => {
      if (cachedCreds) {
        const c = await cachedCreds.catch(() => undefined);
        if (c && (!c.expiration || c.expiration.getTime() - Date.now() > 5 * 60_000)) {
          return c;
        }
      }
      cachedCreds = provider();
      return cachedCreds;
    };
    this.cachedToken = token;
    this.cachedSigner = new SignatureV4({
      service: "lambda",
      region: this.cfg.region,
      credentials: cachedProvider,
      sha256: Sha256,
    });
    return this.cachedSigner;
  }

  private async request(
    path: string,
    init: { method?: string; headers?: Record<string, string>; body?: string } = {},
  ): Promise<Response> {
    const method = init.method ?? "GET";
    const headers: Record<string, string> = { ...(init.headers ?? {}) };
    if (init.body !== undefined && !headers["content-type"] && !headers["Content-Type"]) {
      headers["content-type"] = "application/json";
    }

    const fullUrl = `${this.cfg.apiUrl}${path}`;
    const signer = this.getSigner();
    if (this.cfg.mode === "aws" && signer) {
      const parsed = new URL(fullUrl);
      const query: Record<string, string> = {};
      parsed.searchParams.forEach((v, k) => {
        query[k] = v;
      });
      const signed = await signer.sign(
        new HttpRequest({
          method,
          protocol: parsed.protocol,
          hostname: parsed.hostname,
          port: parsed.port ? Number(parsed.port) : undefined,
          path: parsed.pathname,
          query,
          headers: { ...headers, host: parsed.hostname },
          body: init.body,
        }),
      );
      const outHeaders: Record<string, string> = { ...signed.headers };
      delete outHeaders.host;
      return fetch(fullUrl, {
        method,
        headers: outHeaders,
        body: init.body,
        credentials: "omit",
        cache: "no-store",
      });
    }

    return fetch(fullUrl, {
      method,
      headers,
      body: init.body,
      cache: "no-store",
    });
  }

  private async json<T>(path: string, init?: { method?: string; headers?: Record<string, string>; body?: string }): Promise<T> {
    const res = await this.request(path, init);
    const text = await res.text();
    let parsed: Record<string, unknown> = {};
    if (text) {
      try {
        parsed = JSON.parse(text) as Record<string, unknown>;
      } catch {
        // Non-JSON error body.
      }
    }
    if (res.status === 412) {
      throw new ConflictError(
        typeof parsed.error === "string" ? parsed.error : "Configuration changed in another session",
        typeof parsed.current_revision === "number" ? parsed.current_revision : 0,
        typeof parsed.current_etag === "string" ? parsed.current_etag : (res.headers.get("ETag") ?? ""),
      );
    }
    if (!res.ok) {
      throw new Error(typeof parsed.error === "string" ? parsed.error : `HTTP ${res.status}: ${text.slice(0, 200)}`);
    }
    return parsed as unknown as T;
  }

  async listThings(): Promise<{ mode: "local" | "aws"; role: string; things: ThingSummary[] }> {
    return this.json("/api/things");
  }

  async getConfig(thing: string): Promise<ConfigResponse> {
    return this.json(`/api/things/${encodeURIComponent(thing)}/config`);
  }

  async saveConfig(
    thing: string,
    cfg: GatewayConfig,
    etag: string,
  ): Promise<{ revision: number; etag: string; config: GatewayConfig; warnings?: string[] }> {
    return this.json(`/api/things/${encodeURIComponent(thing)}/config`, {
      method: "PUT",
      headers: { "If-Match": etag },
      body: JSON.stringify(cfg),
    });
  }

  async importDryRun(
    thing: string,
    data: string,
    format: "csv" | "json" | "",
    mode: "merge" | "replace",
    browseSuggestions = false,
  ): Promise<ImportResult> {
    const q = new URLSearchParams({ dry_run: "true", mode });
    if (format) q.set("format", format);
    if (browseSuggestions) q.set("source", "browse");
    return this.json(`/api/things/${encodeURIComponent(thing)}/import?${q.toString()}`, {
      method: "POST",
      headers: { "content-type": format === "json" ? "application/json" : "text/plain" },
      body: data,
    });
  }

  async importApply(
    thing: string,
    data: string,
    format: "csv" | "json" | "",
    mode: "merge" | "replace",
    etag: string,
    browseSuggestions = false,
  ): Promise<{ revision: number; etag: string; import: ImportResult; config: GatewayConfig }> {
    const q = new URLSearchParams({ dry_run: "false", mode });
    if (format) q.set("format", format);
    if (browseSuggestions) q.set("source", "browse");
    return this.json(`/api/things/${encodeURIComponent(thing)}/import?${q.toString()}`, {
      method: "POST",
      headers: {
        "content-type": format === "json" ? "application/json" : "text/plain",
        "If-Match": etag,
      },
      body: data,
    });
  }

  async browsePlc(
    thing: string,
    req: { endpoint: string; root?: string; max_depth?: number; max_nodes?: number; default_scan_ms?: number },
  ): Promise<{
    endpoint: string;
    count: number;
    tags: ImportRow[];
    truncated: boolean;
    visited_nodes: number;
    failed_nodes: number;
  }> {
    return this.json(`/api/things/${encodeURIComponent(thing)}/browse`, {
      method: "POST",
      body: JSON.stringify(req),
    });
  }

  async deploy(thing: string, etag: string, rollbackVersion?: number): Promise<DeployResponse> {
    return this.json(`/api/things/${encodeURIComponent(thing)}/deploy`, {
      method: "POST",
      headers: { "If-Match": etag },
      body: rollbackVersion ? JSON.stringify({ rollback_version: rollbackVersion }) : "{}",
    });
  }

  async disable(thing: string, etag?: string): Promise<{ ok: boolean; revision: number; etag: string }> {
    const headers: Record<string, string> = {};
    if (etag) headers["If-Match"] = etag;
    return this.json(`/api/things/${encodeURIComponent(thing)}/disable`, {
      method: "POST",
      headers,
      body: "{}",
    });
  }

  async setLocalPlatformTelemetry(
    thing: string,
    enabled: boolean,
  ): Promise<{ ok: boolean; platform_telemetry_enabled: boolean }> {
    return this.json(`/api/things/${encodeURIComponent(thing)}/platform-telemetry`, {
      method: "POST",
      body: JSON.stringify({ enabled }),
    });
  }

  async exportTags(thing: string, format: "csv" | "json"): Promise<string> {
    const res = await this.request(`/api/things/${encodeURIComponent(thing)}/export?format=${format}`);
    if (!res.ok) {
      throw new Error(`Export failed: HTTP ${res.status}`);
    }
    return res.text();
  }

  async getTelemetry(thing: string, limit = 200): Promise<TelemetrySnapshot> {
    return this.json(`/api/things/${encodeURIComponent(thing)}/telemetry?limit=${limit}`);
  }

  async listArchives(thing: string, fromIso: string, toIso: string): Promise<{ archives: ArchiveObject[] }> {
    const q = new URLSearchParams({ from: fromIso, to: toIso });
    return this.json(`/api/things/${encodeURIComponent(thing)}/telemetry/archives?${q.toString()}`);
  }

  async fetchAndGunzipArchive(archiveUrl: string) {
    // S3 presigned URLs are fetched directly without Lambda SigV4 headers.
    const res = await fetch(archiveUrl, { credentials: "omit", cache: "no-store" });
    if (!res.ok) {
      throw new Error(`Archive fetch failed: HTTP ${res.status}`);
    }
    const buf = new Uint8Array(await res.arrayBuffer());
    return gunzipNdjsonBytes(buf);
  }
}
