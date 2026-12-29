# Local E2E Dev Loop, 250-Tag Performance & Web Config Manager — Implementation Plan

**Status:** Approved & ready for execution
**Target scale:** **250 industrial OPC UA tags** (default profile: `gateway_core::MAX_TAGS = 250`, `MAX_BUNDLE_BYTES = 10 KiB`, `DEFAULT_QUEUE_CAPACITY = 500`, `STORE_FORWARD_CAP_BYTES = 512 KiB` PSRAM ring buffer) on **ESP32-S3R8 with 8 MB Octal PSRAM enabled** (hardware-verified: `free_heap = 8.58 MB` at boot), **future-proofed for 500–1,000+ tags & multi-tenant cloud storage** via `UUIDv7` (16-byte cloud identity) + monotonic `u32` wire aliases + **`dt_ms` delta-encoded `json+gzip` compressed telemetry (`<= 3,700 B` Firehose-aligned batches)** + per-device capability limits (`reported.caps`)
**Guiding principle:** Build, test, and profile everything **locally first** (Rust host + Go local HTTP + React Vite + Mosquitto + `opcua-test-server` in Docker Compose at \$0 cost), and touch AWS or the ESP32-S3 only for the final verification pass — gated by a mandatory AWS cost estimate and explicit owner approval.

---

## 1. Non-Negotiable Guardrails (AWS Cost & Safety Gate)

> [!CAUTION]
> **Hard Gate — Read Before Executing Any AWS Step**
>
> This repository runs on a single-owner AWS account (`eu-central-1`) whose primary threat model is **denial of wallet** (`iot-device-sdk/PLATFORM.md` §10). Any future AI agent session executing this plan **MUST** enforce the following rules without exception:
>
> 1. **Mandatory Cost Estimate + Explicit Human Approval:** Before modifying *any* AWS-affecting limit (`platform.toml` `[limits]`, `PUBLISH_BATCH_BYTES`, `MIN_PUBLISH_BATCH_AGE_MS`, DynamoDB throughput caps, Firehose buffer/Lambda config, IoT rules), running `terraform apply`, toggling `platform` shadow `desired.telemetry.enabled=true`, or executing *any* test that sends traffic to AWS, you **MUST** first present an itemized cost estimate to the user and wait for explicit approval.
> 2. **Mandatory Guard & Budget Sync (`iot-platform-infra/guard.tf`):** If any rate/throughput limit is raised (even temporarily for a test), you **MUST** evaluate and—with owner approval—update the corresponding CloudWatch guard alarms and AWS Budgets in `../iot-platform-infra/guard.tf` so that (a) normal test traffic does not trip the kill switch unexpectedly and (b) runaway protection remains proportionate to the new ceiling.
> 3. **Prefer Basic Ingest for Telemetry:** Default AWS telemetry topics to `$aws/rules/gateway_opcua_telemetry_ingest/<thing>` rather than `dt/<thing>/opcua` whenever telemetry hits an IoT rule. Basic Ingest avoids the \$1.00/1M messaging fee *and* avoids double-counting in `esp32-ztp-guard-publish-*` (which sums `PublishIn.Success` + `RulesExecuted`; see `../iot-platform-infra/guard.tf`). Note: AWS IoT skips evaluating a rule's `FROM 'dt/+/opcua'` filter on Basic Ingest publishes, so the `gateway_opcua_telemetry_ingest` SQL works for both Basic Ingest and `dt/<thing>/opcua`.
> 4. **Zero New Paid Alarms & Track CloudFront Free-Plan Quota (3/3):**
>    * `../iot-platform-infra/guard.tf` already uses all 10 free-tier CloudWatch alarm metrics. Do not add extra CloudWatch alarms without flagging the \$0.10/month/metric recurring cost.
>    * AWS limits CloudFront **Free flat-rate plans (\$0/month)** to **3 per AWS account**. `iot-platform-infra` already uses 2 (`firmware` and `portal`). `gateway-web` is approved to consume the **3rd and final** Free plan slot in the account and **must** be subscribed via `aws_pricingplanmanager_subscription` (`plan_tier = "FREE"`, `prevent_destroy = true`) and registered with `ota_controller`'s hourly `checkPricingPlans` check.
> 5. **Mandatory Post-Test Teardown:** Immediately after any AWS test run completes (or fails), disable `desired.telemetry.enabled=false` (via Platform Portal/CLI), restore any temporarily relaxed limits/budgets, clear test retained bundles, and verify zero lingering telemetry traffic (while `telemetry.enabled=false`, the Firehose + Lambda + S3 ingest pipeline has **\$0.00** idle cost).

### 1.1 Required Cost-Estimate Template (eu-central-1)

Include a filled-out table like this before asking the user for approval on any AWS action:

| Cost item | Unit rate (eu-central-1, indicative) | Planned volume / duration | Expected cost | Worst-case runaway ceiling (before guard trips) |
|---|---|---|---|---|
| AWS IoT Core Messaging (5 KB increments) | ~\$1.00 / 1M messages (skipped with Basic Ingest) | e.g., `X` batches over `Y` min | \$… | Bounded by `guard-publish-5m` (1,000 / 5 min) |
| AWS IoT Rules + Action (Basic Ingest) | ~\$0.36 / 1M rules+actions | `X` executions | \$… | Disabled on `traffic` scope trip |
| AWS IoT Device Shadow operations (1 KB increments) | ~\$1.25 / 1M ops | `N` get/update calls | \$… | Debounced (`Connecting ↔ Error` hysteresis: 30m repeat cap; 6h steady) |
| Amazon Data Firehose (`gateway-telemetry`) | ~\$0.035 / GB ingested (\$0 fixed when idle, **5 KB rounded/record**; `<= 3,700 B` wire keeps Base64+JSON `< 5,120 B` = 1 unit) | `M` MB | \$… | Disabled via `gateway_opcua_telemetry_ingest` on `traffic` scope trip |
| Lambda (`gateway-api` + `gateway-ingest`, 128 MB) | Free tier (1M req / 400k GB-s; Firehose batches reduce calls) | `N` requests | \$0.00 | Account concurrency cap = 10 |
| S3 (`gateway-telemetry-<account>`, gzipped NDJSON) | ~\$0.023 / GB-mo + ~\$0.0054 / 1k PUTs (30d lifecycle; `300 s` prod buffer, `60 s` HIL only) | `P` PUTs / `M` MB | \$0.00 | Bounded by Firehose `300 s` buffer + `StartAfter` cursor reads + `traffic` trip |
| DynamoDB (`gateway-configs`, on-demand, capped ≤ 25 RRU / ≤ 50 WRU) | Free tier / ~\$0.25–1.25 per 1M req (\$0 fixed) | `N` ops | \$0.00 | Hard-capped by `on_demand_throughput` (`cloud.rego` extended rule) |
| S3 + CloudFront (`web/`, Free flat-rate plan slot **3 of 3**) | \$0 flat-rate plan + negligible S3 KB | Static SPA | \$0.00 | Verified hourly by `ota_controller` (`CLOUDFRONT_DISTRIBUTIONS`) |

### 1.2 Current Platform Guard & Budget Baselines (`../iot-platform-infra/guard.tf`)

| Control | Current default | Action on trip |
|---|---|---|
| `esp32-ztp-guard-publish-5m` | `var.guard_publish_per_5min` = **1,000** (`PublishIn.Success` + `RulesExecuted`) per 5 min | `traffic` scope: disables presence rules + all enabled `gateway_*` rules |
| `esp32-ztp-guard-publish-30m` | **1,000** per 5 min for 6 consecutive periods (30 min) | `fleet` scope: attaches `deny-all` policy to fleet groups |
| `esp32-ztp-guard-traffic` (Budget) | `var.guard_budget_traffic_usd` = **\$10 / month** (email at 50% actual, 100% forecasted) | `traffic` scope at 100/150/200/300/500% actual |
| `esp32-ztp-guard-fleet` (Budget) | `var.guard_budget_fleet_usd` = **\$25 / month** | `fleet` scope at 100/150/200/300/500% actual |
| Device SDK publish limiter (`platform.toml` `[limits]`) | **10 publishes/min**, **5,120 bytes/publish** (`gateway-core` defaults compressed batches to `DEFAULT_BATCH_BYTES = 3_700` [hard cap `PUBLISH_BATCH_BYTES = 5_000`], `MIN_PUBLISH_BATCH_AGE_MS = 10_000`) | Refuses publishes exceeding budget on-device; offline PSRAM backlog drains strictly via paced tokens |

**250-tag math check under default limits (with `u32` wire aliases + `dt_ms` delta timestamps + `3,700 B` Firehose-aligned `json+gzip`):**
* **Why `3,700 B` default compressed wire target instead of `5,000 B`:** While AWS IoT Rules meter `5,000 B` as a single 5 KB unit, the rule SQL `SELECT encode(*, 'base64') AS gz, clientid() AS thing, timestamp() AS ts` expands a `5,000 B` binary payload by `4/3` to `~6,750 B` — crossing Amazon Data Firehose's **5 KB (5,120 B) per-record rounding boundary** and billing **10 KB (2× Firehose cost)** per batch. Clamping default compressed batches to **`3,700 B`** (`3,700 × 4/3 + ~80 B JSON ≈ 5,013 B < 5,120 B`) keeps **both** AWS IoT Rules and Firehose inside a **single 5 KB billing unit (50% Firehose cost reduction)** while still accepting up to `5,000 B` when explicitly configured.
* **Intra-batch `dt_ms` delta encoding (`[alias_u32, dt_ms, value]` where `dt_ms = ts_ms - batch.t`):** Replacing repeated 13-digit epoch timestamps with 1–4 digit relative offsets shrinks raw JSON from `~26 B/row` to **`~16–17 B/row` (~35% smaller before gzip)** and improves `gzip` repetition matching across co-sampled tags:
  * Default effective telemetry ceiling: **6 live batches/min × 3,700 B = 22.2 KB/min** wire budget (leaving 2–4 publishes/min headroom inside the 10/min limiter for paced store-and-forward catch-up and shadow updates).
  * **Single wire format — Compressed `json+gzip` + `dt_ms` (enabled by 8 MB PSRAM):** Packing ~13–16 KiB of delta-encoded JSON rows into each `<= 3,700 B` gzip-compressed batch achieves **~600–850 samples/batch** or **~3,600–5,100 samples/min (~60–85 samples/sec)** inside a single 5 KB IoT + 5 KB Firehose billing unit per batch.
  * **Hourly steady-tag checkpoint (`max_silence_s = 3_600`):** Emitting 1 refresh sample/hour for unchanged tags adds at most 250 rows/hour (~half of a single `3,700 B` batch = `+720` batches/month ≈ **\$0.0003/month**), making every hourly S3 partition self-contained without multi-day S3 backfill `GET` scans.
* Combined with **report-by-exception + per-tag scan rates + OPC UA absolute deadband**, 250 industrial tags fit comfortably inside the default platform limits without raising `guard.tf` ceilings. Measuring the exact throughput, compression ratio, and `dropped`/`coalesced` curves locally in Phase 2 will confirm exact margins.

---

## 2. Locked Architectural Decisions

These decisions were reviewed and locked by the repository owner and aligned with `../iot-device-sdk/PLATFORM.md`:

| # | Decision | Rationale & Codebase Grounding |
|---|---|---|
| **D1** | **Target scale: 250 tags default on ESP32-S3R8 (8 MB Octal PSRAM enabled), future-proofed via per-device `DeviceLimits` (`500–1,000+` tags).** | Waveshare ESP32-S3-ETH carries an **ESP32-S3R8** with **8 MB Octal PSRAM** (`esptool.py flash_id`: `Embedded PSRAM 8MB (AP_3v3)`; hardware-verified in `sdkconfig.defaults` with `CONFIG_SPIRAM=y`, `CONFIG_SPIRAM_MODE_OCT=y`, `CONFIG_SPIRAM_SPEED_80M=y`, `CONFIG_SPIRAM_MALLOC_ALWAYSINTERNAL=4096`, `CONFIG_SPIRAM_MALLOC_RESERVE_INTERNAL=65536` ⇒ `SPI SRAM memory test OK`, `free_heap = 8,579,232 B` at boot, zero GPIO conflict with W5500/SD/UART). Default profile keeps `MAX_TAGS = 250`, `MAX_BUNDLE_BYTES = 10 KiB` (~6.2–7.7 KiB for 250 grouped tags + `u32` aliases), and `DEFAULT_QUEUE_CAPACITY = 500` (comfortably raisable with PSRAM). To support `500–2,000+` tags / 64 KiB bundles on ESP32-S3R8 PSRAM, ESP32-P4, or Linux `gateway-host` with **zero protocol redesign**, `gateway-core` parameterizes `DeviceLimits { max_tags: u32, max_bundle_bytes: u32 }` and reports `caps: [max_tags, max_bundle_bytes]` in `Reported` so `gateway-api` and `web/` dynamically validate against each device's hardware tier. |
| **D2** | **Platform-standard repository layout (`web/` + `cloud/`) + multi-tenant-ready DynamoDB schema with optimistic locking (`ETag`/`revision`) & extended `cloud.rego` cap.** | Per `iot-device-sdk/PLATFORM.md` §10: `cloud/` holds the product Terraform root (`products/gateway/cloud.tfstate`, `Product = "gateway"`) plus Go Lambda source (`cloud/go.mod`, `cloud/lambda/gateway_api/`, matching `esp32-display-vaktus-salat-rust/cloud/`). `web/` holds the static SPA (React 19 + TypeScript + Vite + Vitest + Biome), served from its **own** CloudFront distribution using the account's **3rd/final Free flat-rate plan** (monitored hourly by `ota_controller`). Because DynamoDB counts `1 WRU = 1 KB` and rejects any single `PutItem` exceeding `max_write_request_units` (`ThrottlingException: MaxOnDemandThroughputExceeded`), we will (a) extend `iot-device-sdk/tflint/policies/cloud.rego` to allow `on_demand_throughput` up to `25 RRU / 50 WRU` (still `PAY_PER_REQUEST`, \$0 fixed cost) and (b) partition `gateway-configs` with explicit `tenant_id` scoping (default `"default"` in single-owner mode, derived strictly from auth/IoT principal — never payload) and `slot` (`CURRENT`, `ALIASES`, and `VERSION#<06d>` keeping last 10 versions) with gzip-compressed tag lists (`tags_gz`), raw 16-byte binary `UUIDv7` keys (~3–6 WRUs per 250-tag write), and a monotonic **`revision` (`ETag` / `If-Match` + DynamoDB `ConditionExpression`)** preventing concurrent multi-tab draft overwrites or `next_alias` races at zero extra RRU/WRU cost. |
| **D3** | **Report-by-exception + per-tag scan rate (1:1 subscription publishing) + OPC UA deadband + hourly steady-tag checkpoint (`max_silence_s`).** | Because `ITEM_QUEUE_SIZE = 1` on ESP32 (`gateway-opcua/src/session.rs`), each distinct `scan_rate_ms` creates 1 OPC UA subscription with `publishing_interval == scan_rate_ms`. `InstanceSettings.publish_ms` is kept as a defaulted (`1000`) wire-compatibility field only and **hidden in the Web UI**, while `reported.srv_publish_ms` is fixed to report the actual server-revised minimum publishing interval across active subscriptions (`0` when idle). `TagSpec.deadband` (`d`) is wired to `DataChangeFilter` (`DeadbandType::Absolute`) for `deadband > 0.0`, canonicalizing `0.0` → `None` (omitted on wire), rejecting `NaN`/`Inf`/negative values, and restricting `deadband > 0` to numeric tags (since OPC UA servers reject deadband filters on `Boolean`/`String`/`ByteString` nodes with `BadFilterNotAllowed`). To eliminate report-by-exception "silence ambiguity" (*steady tag vs frozen PLC*) and avoid multi-day S3 backfill `GET` scans, active tags that have not emitted a sample within `max_silence_s` (default `3_600` s = 1 hour) emit a periodic last-known-good checkpoint sample so every hourly S3 `hr=HH` partition is self-contained (`< \$0.0003/month`). |
| **D4** | **Auth integrated with existing platform Cognito + read-only `platform` shadow visibility + zero-server client-side S3 historical analytics.** | Reuses `iot-platform-infra`'s Cognito User Pool (`esp32-ztp-portal`, Essentials tier, TOTP MFA, Managed Login v2) and Identity Pool (`esp32_ztp_portal`, `owner` & `viewer` groups/roles), while keeping `web/` on its **own** CloudFront origin with its own CSP headers (`PLATFORM.md` §10). Browser signs requests with SigV4 against `gateway-api`'s `AWS_IAM` Function URL (`viewer` = read-only, `owner` = write/deploy). Respecting `PLATFORM.md` §6, `gateway-api` **never writes** `shadow/name/platform`, **but reads it** (`iot:GetThingShadow`) so `web/` can warn the operator whenever `platform` shadow `telemetry.enabled == false`. For historical trend charts & ad-hoc queries, `gateway-api` returns `StartAfter`-cursored metadata + short-lived **S3 Presigned `GET` URLs** so `web/` decompresses `.ndjson.gz` directly in the browser via `DecompressionStream('gzip')` (and optional lazy-loaded DuckDB-Wasm) — achieving **\$0 Athena, \$0 database, and \$0 Lambda decompression cost**. |
| **D5** | **Two-plane config protocol + Split Tag Identity (`UUIDv7` in cloud, monotonic `u32` alias on wire) + `dt_ms` delta-encoded `json+gzip` (`<= 3,700 B` Firehose-aligned) + real S3/Firehose/Lambda ingest + clean `disable`/reboot + retained pruning.** | **Canonical cloud tag identity is an immutable, opaque RFC 9562 `UUIDv7`** minted once by `gateway-api` on tag creation (stored as **16-byte raw binary** in DB/DynamoDB/Parquet for B-tree/row-group locality and compact storage; formatted as standard UUIDv7 or 26-char Crockford Base32 in APIs/CSV; **never** packs `tenant_id` bits inside the UUID so devices/tags remain portable across tenant transfers, while renaming a PLC `address` preserves historical time-series continuity). **On the MQTT wire & ESP32 runtime**, every tag receives a never-reused per-device monotonic **`alias: u32` (`1..=u32::MAX`)** mapped 1:1 to `tag_uuid`: `TagGroup` carries parallel `"id": [u32, ...]` alongside `"a": [String, ...]` (~+0.9 KiB at 250 tags, staying well inside `10 KiB`), and telemetry `Sample` rows encode **`[<alias_u32>, <dt_ms>, <value>(, <status>)]`** where **`dt_ms = ts_ms - batch.t`** (eliminating per-sample heap `String` clones on ESP32, saving ~12–18 KiB in `SampleQueue`, cutting raw JSON ~35% before gzip, speeding overflow coalescing to a `u32` compare, and allowing version-independent `(tenant_id, thing, alias_u32) -> tag_uuid` decoding even after `VERSION#<v>` pruning). **Single-Format Compressed Telemetry (`json+gzip`, `<= 3,700 B` default wire target) + Real Ingest:** Every telemetry batch across local, AWS, and HIL is unconditionally **RFC 1952 `gzip`-compressed JSON** (`flate2`/`miniz_oxide` fast level `1`–`3` in 8 MB PSRAM), targeting `<= 3,700 B` default wire size (`<= 5,000 B` max) so IoT SQL `encode(*, 'base64')` stays `< 5,120 B` (1× 5 KB Firehose unit) and Firehose buffers `300 s` in prod (`60 s` in HIL) to minimize S3 `PUT`s. The temporary CloudWatch Logs debug rule (`gateway_opcua_telemetry_to_logs` / `/esp32-ztp/opcua-telemetry`) is **removed completely** and replaced by Basic Ingest `$aws/rules/gateway_opcua_telemetry_ingest/<thing>` → **Amazon Data Firehose (`gateway-telemetry`)** → **Go Transform Lambda (`gateway-ingest`)** (gunzips + reconstructs `ts_ms = batch.t + dt_ms` + resolves `alias_u32 -> tag_uuid` via cached DynamoDB `ALIASES`) → **private S3 (`gateway-telemetry-<account>`)** as gzipped, Hive-partitioned NDJSON (`telemetry/dt=YYYY-MM-DD/hr=HH/`). On deploy, `gateway-api` compiles canonical `{"v":N,"g":[...]}`, publishes it **retained** to `cmd/<thing>/opcua/tags/v<N>`, updates `opcua` shadow `state.desired`, and **prunes retained messages older than the last 2 versions** (`v <= N-2`) via 0-byte retained publishes. On `enabled: false` (`POST /disable`), `gateway-core` accepts minimal `{"enabled": false}`, persists disabled state to `ConfigStore` (rebooting stays `Idle`), resets `applied_version`, and flushes/clears `Publisher`. |
| **D6** | **Industrial edge resilience & cost-leak protection: PSRAM Store-and-Forward (`512 KiB`) with paced drain, Shadow reconnect flapping hysteresis, and local OPC UA Auto-Browse.** | **(a) PSRAM Store-and-Forward + Paced Drain:** Replaces the 2-batch (~20 s) send queue with a bounded **`512 KiB` PSRAM ring buffer** (~135–140 compressed batches ≈ **20–25 min WAN outage survival** with zero NVS/Flash wear); on MQTT reconnect, queued batches drain through `PublishLimiter` using reserved catch-up tokens (e.g., max 2–3 backlog batches/min alongside live batches) so reconnect bursts **never** trip `esp32-ztp-guard-publish-5m`. **(b) Shadow Flapping Hysteresis:** Fixes `Connecting ↔ Error` shadow spam when a PLC is powered off by atomically updating `(state, last_error)` and suppressing transient `Connecting` / repeated identical-error shadow publishes (`30 min` repeat floor, immediate report on recovery to `Running`, `Idle`, or new error/version). **(c) Local OPC UA Auto-Browse:** Adds `gateway-host browse` (and local Web UI discovery) using `gateway-opcua` to crawl real PLCs' address spaces (`NodeId`, `DisplayName`, `DataType`, `EngineeringUnits`), auto-omitting deadband on non-numeric nodes before import at **\$0 cloud cost**. |

---

## 3. Target Architecture (Local vs AWS/Device Parity)

```mermaid
flowchart LR
    subgraph ui["Web Config App (web/)"]
        spa["React 19 + TS + Vite<br/>Tag editor (ETag/If-Match) · CSV/JSON & Auto-Browse<br/>Size & cost preview · Live status<br/>Client-side Gunzip/DuckDB-Wasm trends"]
    end

    subgraph backend["Control API (cloud/lambda/gateway_api, Go)"]
        api["HTTP Handler + UUIDv7/u32 Compiler<br/>Same validation & SHA-256 as gateway-core"]
        store["ConfigRepo interface<br/>Local: JSON/SQLite · AWS: DynamoDB (CURRENT + ALIASES + VERSION#v, gzipped + revision)"]
        iot["IoTClient interface<br/>Local: Mosquitto + Shadow shim<br/>AWS: IoT Data Plane + retained pruning"]
    end

    subgraph bus["MQTT + Named Shadows"]
        mqtt["Local: Mosquitto (Docker, dt/+ & $aws/rules/#)<br/>AWS: AWS IoT Core (opcua RW + platform RO, flapping-debounced)"]
    end

    subgraph ingest["Telemetry Ingest Pipeline (dt_ms + json+gzip <= 3.7 KB)"]
        pipe["Local: shared cloud/internal/ingest in gateway-api<br/>AWS: IoT Rule -> Firehose (300s prod / 60s HIL) -> gateway-ingest -> S3 (NDJSON.gz)"]
    end

    subgraph edge["Gateway Runtime (Rust)"]
        gw["Local: gateway-host (+ browse CLI)<br/>Device: esp32-opcua-gateway (ESP32-S3R8, 8 MB PSRAM, 512 KB Store-and-Forward)<br/>Shared: gateway-core + gateway-opcua + gateway-runtime"]
    end

    subgraph ot["OPC UA Server (PLC / opcua-test-server)"]
        plc["15-tag contract catalogue<br/>+ 250-tag perf profile<br/>+ OPC UA Browse + CSV/JSON export"]
    end

    spa <-->|"Local: localhost HTTP<br/>AWS: SigV4 -> Lambda Function URL (AWS_IAM)"| api
    spa -.->|"Presigned GET (Zero-server client gunzip)"| pipe
    api --- store
    api --- iot
    iot <-->|"opcua shadow desired/reported<br/>+ platform shadow read-only<br/>+ retained bundle (last 2 kept)"| mqtt
    mqtt -->|"json+gzip batches (Basic Ingest)"| pipe
    pipe --- store
    mqtt <-->|"MQTT (Paced drain)"| gw
    gw <-->|"opc.tcp subscriptions + Browse<br/>+ Absolute deadband + 1h checkpoint"| plc
```

### Parity Matrix

| Layer | Local Dev / Docker Compose (\$0) | Production / AWS + Hardware |
|---|---|---|
| OPC UA Server & Tag Discovery | `opcua-test-server --profile perf --tags 250` + `gateway-host browse` / `/export-tags` | Real PLC (`gateway-host browse` on factory LAN → CSV/JSON) or `opcua-test-server` |
| OPC UA Client + Core | `gateway-core` + `gateway-opcua` + `gateway-runtime` (`preload_types()`, hourly `max_silence_s` checkpoint) | **Exact same crates** |
| Gateway Shell & Offline Buffer | `gateway-host` (`rumqttc`, file `ConfigStore`, `512 KiB` store-and-forward ring buffer + simulated SDK paced `PublishLimiter`, shadow flapping hysteresis) | `src/` (`device-sdk`, ESP32-S3R8 8 MB Octal PSRAM `512 KiB` store-and-forward ring buffer + real SDK paced limiter, NVS `opcua` partition, shadow flapping hysteresis) |
| MQTT & Shadow | `eclipse-mosquitto` + Go local Named Shadow shim (`opcua` + `platform`) | AWS IoT Core |
| Telemetry Format & Default Topic | Always `dt_ms` delta-encoded `json+gzip` (`<= 3,700 B` default wire target, `<= 5,000 B` max); `$aws/rules/gateway_opcua_telemetry_ingest/<thing>` or `dt/<thing>/opcua` (shim subscribes to both) | Always `dt_ms` delta-encoded `json+gzip` (`<= 3,700 B` default wire target keeping Base64+JSON `< 5,120 B` = 1 Firehose 5 KB unit); `$aws/rules/gateway_opcua_telemetry_ingest/<thing>` (Basic Ingest default; `dt/<thing>/opcua` selectable) |
| Telemetry Ingest & Verification | Shared `cloud/internal/ingest` inside `gateway-api --local` (gunzip + `batch.t + dt_ms` + `alias_u32 -> tag_uuid` + live inspector) | IoT Rule `gateway_opcua_telemetry_ingest` → Firehose (`gateway-telemetry`, `300 s` prod / `60 s` HIL buffer) → `gateway-ingest` Lambda (shared `cloud/internal/ingest`) → private S3 (`gateway-telemetry-<account>`) gzipped NDJSON (`StartAfter` cursor + Presigned S3 client-side gunzip/DuckDB-Wasm); verified directly from S3 by `gateway-hil` |
| Config API | `gateway_api --local` (standard Go HTTP server, `ETag`/`If-Match` revision check, local PLC browse endpoint, no AWS creds) | `gateway-api` Lambda (`provided.al2023`, `AWS_IAM` Function URL, `ETag`/`If-Match` DynamoDB `ConditionExpression`) |
| Config Persistence | Local JSON file / SQLite (`revision` counter) | DynamoDB `gateway-configs` (`PAY_PER_REQUEST`, ≤ 25 RRU / ≤ 50 WRU, `pk = TENANT#<tenant>#THING#<thing>`, `CURRENT` [with `revision`] + `ALIASES` + last 10 `VERSION#<v>`) |
| Web UI | `vite dev` / Docker nginx pointing to local `gateway_api` | Private S3 + CloudFront (3rd/last Free flat-rate plan, OAC + CSP allowing presigned telemetry S3 `GET`) + Cognito auth |

---

## 4. Phased Implementation Plan

Execute phases in order. Every phase ends with a runnable, verifiable artifact **locally** (and green CI rules) before moving on.

---

### Phase 1 — `u32` Tag Aliases, Per-Device Limits, Clean Disable/Reboot, `gateway-runtime` & Local Docker Loop

**Goal:** Switch the edge wire/runtime telemetry key from heap `String` addresses to monotonic `u32` tag aliases + configurable `DeviceLimits`, fix `ConfigPlane` disable/reboot/re-enable edge cases, extract platform-neutral runtime logic into `gateway-runtime`, and run the complete gateway pipeline locally in Docker against Mosquitto and `opcua-test-server`.

#### Tasks

1. **Introduce `u32` Wire Tag Aliases & Per-Device `DeviceLimits` (`gateway-core` + `gateway-opcua` + fixtures):**
   * In `gateway-core/src/lib.rs` & `health.rs`:
     * Add `DeviceLimits { pub max_tags: u32, pub max_bundle_bytes: u32 }` with `ESP32S3_LIMITS = { max_tags: 250, max_bundle_bytes: 10_240 }` (keeping `MAX_TAGS` / `MAX_BUNDLE_BYTES` as the default ESP32-S3 constants while adding `parse_and_verify_with_limits` / `expand_with_limits` for 500–2,000+ tag future hardware and `gateway-host`).
     * Add `caps: [u32; 2]` (`[max_tags, max_bundle_bytes]`) to `Reported` and `id: u32` to `FailedTag { id: u32, a: String, s: u32 }` (staying `< 1 KiB` worst-case shadow size).
   * In `gateway-core/src/bundle.rs`, `diff.rs`, `batcher.rs`, & `queue.rs`:
     * Extend `TagGroup` with `id: Vec<u32>` parallel to `a: Vec<String>`; validate `id.len() == a.len()` (`BundleError::IdCountMismatch`), non-zero `id >= 1` (`BundleError::ZeroTagId`), and global uniqueness across all groups (`BundleError::DuplicateId(u32)`) alongside `DuplicateAddress`.
     * Add `pub id: u32` to `TagSpec`. Key `diff::diff` by `tag.id: u32` (`DiffPlan.remove: Vec<u32>`) so fixing/renaming a tag's PLC `address` under the same `id` (and `UUIDv7`) is reconciled cleanly as a `modify`.
     * Replace `Sample.address: String` with `Sample.id: u32` (in-memory `Sample` retains exact `ts_ms: i64`, while `Batch` wire serialization emits relative **`[id, dt_ms, value(, status)]`** where **`dt_ms = sample.ts_ms - batch.t`**; `Sample::estimated_bytes` computes decimal digit length of `id: u32` and compact `dt_ms` offset), and update `SampleQueue::push` overflow coalescing to `s.id == sample.id` (eliminating per-sample `String` heap allocations on ESP32 and shrinking raw JSON rows by ~35% before gzip).
   * In `gateway-opcua/src/driver.rs`, `opcua-test-server/src/documents.rs`, `gateway-opcua/tests/scenario.rs`, & `gateway-hil`:
     * Change `handles` in `driver.rs` from `HashMap<u32, String>` to `HashMap<u32, u32>` (`client_handle -> tag.id`), removing 250 `String` clones per sync and per-sample `String` clones in `make_sink`.
     * **Atomic Error Reporting in `driver.rs`:** Update `DriverState::Error` and `r.set_error(...)` inside a **single** `shared.with_reported(...)` lock acquisition (replacing the two separate lock calls in `driver.rs`) so the 50 ms main loop can never observe an intermediate `(Error, stale_error)` snapshot.
     * Update `opcua-test-server::documents::bundle` (assigning deterministic `1..=N` `u32` IDs), `scenario.rs`, and `gateway-hil` batch decoders/assertions to match `[id_u32, dt_ms, value]` (`ts_ms = batch.t + dt_ms`).

2. **Fix `enabled: false` (`disable`) validation & lifecycle bugs (`gateway-core` + runtime):**
   * In `gateway-core/src/settings.rs`:
     * Add `#[serde(default)]` defaults on `DesiredSettings.instance` and `DesiredSettings.cfg` (or make `DesiredSettings::validate()` short-circuit with `Ok(())` when `!self.enabled`), so a minimal `{"enabled": false}` shadow document validates cleanly even on a device that has never been configured yet — while staying 100% compatible with existing full documents (such as `gateway-hil --restore`) that send `enabled: false` alongside previous `instance`/`telemetry`/`cfg` fields.
   * In `ConfigPlane` & `ConfigStore` (moving into `gateway-runtime` below):
     * Extend `ConfigStore` so disabled state is persisted across reboots (e.g., `clear()` or storing `enabled: false` in `settings` with an empty bundle) — `bootstrap()` **must** stay `Idle` after rebooting a disabled gateway rather than re-applying a stale `enabled: true` NVS cache.
     * On `enabled: false` in `ConfigPlane::on_desired`:
       * Persist disabled state to `ConfigStore`.
       * Unsubscribe any `subscribed_bundle_topic` and clear `self.pending`.
       * Reset `self.applied_version = 0` so re-enabling with the **same** `cfg.v` applies immediately instead of hitting the idempotent early return.
       * Emit a disable transition to the main loop (e.g., `ConfigUpdate::Disabled` vs `ConfigUpdate::Applied(DesiredSettings)`) so the main loop flushes/drops any active `Publisher` (`publisher = None`).
       * Update `reported` (`cfg_v = 0` or current state `Idle`, `applied = 0`, `failed = 0`, `srv_publish_ms = 0`) so `reported` immediately reflects the idle state.

3. **Extract `gateway-runtime` crate** (workspace member, zero `esp-idf-*` dependency):
   * Move platform-neutral logic out of `src/`:
     * `MqttTransport` + own `QoS` enum (`AtMostOnce`, `AtLeastOnce`) from `src/mqtt_util.rs`.
     * `ConfigStore` trait (`load() -> Option<CachedConfig>`, `save(&DesiredSettings, &[u8]) -> Result<()>`, `save_disabled() -> Result<()>`) abstracting `src/settings_store.rs`.
     * `ConfigPlane` from `src/shadow.rs` (injecting a `free_heap: impl Fn() -> u32` provider instead of calling `esp_get_free_heap_size()` directly) **with Offline-PLC Shadow Flapping Hysteresis**:
       * Prevent `Connecting ↔ Error` reconnect loops (when a factory PLC is powered off or unreachable) from bypassing `REPORT_INTERVAL_MS` (`6 h`) and emitting ~2,880 shadow updates/day: suppress transient `Connecting` shadow updates during active backoff retries, report the **first** entry into `Error` (or any **changed** `last_error` / `cfg_v` / `applied` / `failed`) immediately, throttle repeated identical `Error` reports to `ERROR_REPORT_INTERVAL_MS = 30 * 60 * 1000` (30 min), and **always** report transitions to `Running` or `Idle` immediately.
     * `Publisher` from `src/telemetry/publisher.rs` (using `gateway_runtime::QoS`) **upgraded with PSRAM Store-and-Forward Ring Buffer & Paced Drain**:
       * Replace the fixed `MAX_PENDING_BATCHES = 2` (~20 s) queue with a **byte-bounded compressed-batch ring buffer** (`store_forward_max_bytes`, defaulting to **`512 KiB`** — ~135–140 compressed batches ≈ **20–25 minutes of WAN outage survival** inside ESP32-S3R8's 8 MB Octal PSRAM with zero Flash/NVS wear; evicts oldest compressed batch only when byte cap is reached and increments `dropped_batches`).
       * **Guard-Safe Paced Drain:** Integrate `PublishLimiter` (token-bucket matching `device-sdk`'s default `10 publishes/min` and `5,120 bytes/publish`) directly with `Publisher::tick` so that after a WAN reconnect, queued offline batches drain gradually using **paced catch-up tokens** (e.g., reserving headroom for live batches and capping total live + backlog publishes strictly inside `limiter_per_min`, e.g., `<= 8–9/min`) — guaranteeing that a reconnect after a 20-minute outage **never** bursts and trips `esp32-ztp-guard-publish-5m`.
   * Update `src/` firmware crate to delegate to `gateway-runtime` (implementing `MqttTransport` for `&device_sdk::Mqtt`, `ConfigStore` for NVS `SettingsStore` without unnecessary flash rewrites when already disabled, and `free_heap` via `esp_get_free_heap_size`).
   * Add unit tests in `gateway-runtime` covering:
     * `ConfigPlane`: boot from enabled cache, **boot from disabled cache (stays `Idle`)**, minimal `{"enabled": false}` on unconfigured device, **enable `v1` → disable → re-enable `v1` (same version applies cleanly)**, delta → get → bundle → apply, digest/security rejection, idempotent re-delivery while enabled, **`Connecting ↔ Error` reconnect flapping suppression (1 hour of 60 s offline-PLC retries emits `<= 3` shadow updates, followed by immediate report on recovery to `Running`)**.
     * `Publisher` + `PublishLimiter`: `512 KiB` store-and-forward ring-buffer retention across simulated 15-min disconnect, **paced drain after reconnect without exceeding `10 publishes/min`**, oldest-batch byte-cap eviction, `max_bytes` drop, and flush/clear on reconfig and disable.

4. **Fix host-side workspace patches for clean Linux/Docker execution:**
   * In `crates/signal-hook-registry/src/lib.rs`, keep the stub only under `#[cfg(target_os = "espidf")]` (or forward/use target-appropriate signal handling on Unix) so Linux Docker containers handle `SIGTERM`/`SIGINT` cleanly.
   * In `crates/gethostname/src/lib.rs`, return `"esp32-opcua-gateway"` on `target_os = "espidf"` and the real OS hostname on non-`espidf` targets.

5. **Create `gateway-host` binary crate + Local OPC UA Auto-Browse CLI** (workspace member, host-only):
   * Call `gateway_opcua::preload_types()` at startup (matching `src/main.rs` so the ~9 KB OPC UA `ExtensionObject` type table is initialized identically on host and device).
   * **`gateway-host run` (default daemon mode):** CLI flags / env vars: `--thing <name>`, `--mqtt-host`, `--mqtt-port`, `--state-dir` (file-based `ConfigStore`), `--max-tags` (default `250`, configurable e.g. `1000` to test future-hardware profiles), `--max-bundle-bytes` (default `10240`, configurable e.g. `65536`), `--store-forward-bytes` (default `524288` [`512 KiB`]), `--telemetry-enabled` (default `true` locally; also subscribes to local `platform` shadow `desired.telemetry.enabled` overrides), `--limiter-per-min` (default `10`), `--limiter-max-bytes` (default `5120`), `--metrics-port` (optional JSON `/metrics` endpoint exposing queue counters, store-and-forward buffered bytes/batches, heap/RSS, batch/drop stats).
   * **`gateway-host browse` (zero-cloud-cost real PLC tag discovery subcommand):**
     * `gateway-host browse --endpoint <opc.tcp://...> [--root <NodeId>] [--max-depth <N>] [--max-nodes <M>] [--default-scan-ms 1000] --format <csv|json> [--out <path>]`
     * Reuses `gateway-opcua` to connect to any real industrial PLC (Siemens S7-1500, Beckhoff TwinCAT, Kepware, etc.) or `opcua-test-server`, recursively browses `Variable` nodes (bounded by `max_depth` and `max_nodes`), reads `NodeId`, `DisplayName`, `Description`, **`DataType`** (resolving numeric vs `Boolean`/`String`/`ByteString`), and `EngineeringUnits` / `EURange` properties, and emits an import-ready CSV/JSON (`tag_uuid` empty for fresh minting, `data_type` populated, and **`deadband` automatically omitted on non-numeric tags** so operators never hit `BadFilterNotAllowed` on import).
   * Uses `rumqttc` implementing `gateway_runtime::MqttTransport` + `PublishLimiter`.
   * Runs the same 50 ms main loop structure as `src/telemetry/mod.rs` + dedicated `gateway_opcua::spawn_thread`.

6. **Dockerize host components & update CI (`.github/workflows/ci.yml`):**
   * Multi-stage `Dockerfile` (builder: `rust:stable`, runtime: `debian:bookworm-slim`) building `opcua-test-server` and `gateway-host` (`RUSTUP_TOOLCHAIN=stable cargo build --release -p opcua-test-server -p gateway-host --target host-tuple`).
   * Add `docker-compose.yml` starting `mosquitto` + `opcua-test-server` + `gateway-host`.
   * Update `.github/workflows/ci.yml` so `firmware_ci` triggers on `gateway-runtime/*` and `host_tests` builds/tests/clippys/docs `-p gateway-runtime -p gateway-host` alongside existing host crates.

#### Acceptance Criteria (Phase 1)
* `RUSTUP_TOOLCHAIN=stable cargo test -p gateway-core -p gateway-runtime -p gateway-opcua -p opcua-test-server -p gateway-host --target host-tuple` passes with 0 warnings (`clippy -D warnings` + `doc`).
* Existing ESP32 firmware compiles cleanly (`Firmware CI`) using `gateway-runtime`.
* `docker compose up` starts Mosquitto, `opcua-test-server`, and `gateway-host`; publishing a retained bundle + shadow doc brings `gateway-host` to `state=running`, `applied=14`, `failed=1`, emits valid telemetry JSON batches, and `{"enabled": false}` cleanly transitions to `state=idle` (and stays `idle` across container restart).

---

### Phase 2 — OPC UA Deadband, `dt_ms` + `3,700 B` Firehose-Aligned `json+gzip`, Hourly Checkpoint, `srv_publish_ms` Fix & 250-Tag Benchmark

**Goal:** Implement OPC UA absolute deadband filtering with canonical wire validation, implement `dt_ms` delta-encoded `json+gzip` telemetry batch compression aligned to Firehose's 5 KB Base64 billing boundary (`<= 3,700 B` default), add hourly steady-tag checkpointing (`max_silence_s`), fix `reported.srv_publish_ms`, add a realistic 250-tag industrial workload + exporter to `opcua-test-server`, and quantify throughput, compression ratio, drops, and memory footprint locally.

#### Tasks

1. **Implement Single-Format `dt_ms` Delta-Encoded `json+gzip` Compressed Telemetry (`gateway-core` + `gateway-runtime`):**
   * In `gateway-core/src/settings.rs` & `batcher.rs` (using pure-Rust `flate2` with `rust_backend` / `miniz_oxide`, fast compression level `1`–`3` — zero C deps, identical on ESP32-S3R8 PSRAM and host):
     * **Firehose-Safe `3,700 B` Default Batch Cap:** Set `DEFAULT_BATCH_MAX_BYTES = 3_700` (while keeping hard ceiling `PUBLISH_BATCH_BYTES = 5_000` inside `device-sdk`'s `5,120 B` publish limit) so that after AWS IoT Rule SQL `encode(*, 'base64')` (`4/3` expansion) + JSON wrapper (`{"gz":"...","thing":"...","ts":...}\n`), the Firehose record stays **`< 5,120 B` (1× 5 KB Firehose billing unit instead of 10 KB)**.
     * **Intra-Batch Relative Timestamp (`dt_ms`) Encoding:** Always encode `Batch` as RFC 1952 `gzip` over `{"t": <batch_ts_ms>, "v": <cfg_v>, "d": [[alias_u32, dt_ms, value(, status)], ...]}` where **`dt_ms = sample.ts_ms - batch.t`** (no dual `encoding` toggle — single tested wire path across local, AWS, and HIL).
     * Size the uncompressed staging cap at ~`4×` `batch_max_bytes` (~`14.8 KiB` raw / ~600–850 delta-encoded rows for `3,700 B` wire target) while guaranteeing the **final gzipped payload** stays `<= batch_max_bytes` (splitting cleanly if incompressible data exceeds `batch_max_bytes`).
     * Add unit tests verifying gzip magic bytes (`0x1f 0x8b`), `dt_ms` negative/zero/positive offset round-trip equality (`batch.t + dt_ms == sample.ts_ms`), Base64+JSON envelope `< 5,120 B` assertion at `3,700 B`, incompressible-payload split guarantee (`compressed.len() <= batch_max_bytes`), and version-boundary separation.

2. **Implement OPC UA Absolute Deadband, Hourly Steady-Tag Checkpoint (`max_silence_s`) & Fix `srv_publish_ms` (`gateway-core` + `gateway-opcua`):**
   * In `gateway-core/src/bundle.rs`:
     * Reject non-finite (`NaN`, `Inf`) or negative (`< 0.0`) `TagGroup.d` values with a dedicated `BundleError::BadDeadband(String)` error.
     * Normalize `Some(0.0)` → `None` during expansion (`TagSpec.deadband = group.d.filter(|&d| d > 0.0)`) so `d: 0.0` and omitted `d` have identical runtime and `diff` semantics while keeping existing wire bundles with `"d": 0.0` valid.
   * In `gateway-opcua/src/session.rs` (`create_items`):
     * When `item.tag.deadband` is `Some(value)` (`value > 0.0`), attach `DataChangeFilter` (`trigger: DataChangeTrigger::StatusValue`, `deadband_type: DeadbandType::Absolute as u32`, `deadband_value: value`) wrapped via `ExtensionObject::from_message(...)` to `MonitoringParameters.filter`.
   * **Hourly Steady-Tag Checkpoint (`max_silence_s`, default `3_600` s):**
     * In `gateway-opcua/src/driver.rs` (while `DriverState::Running`), track `(last_emitted_ms, last_good_sample)` per active subscribed `tag.id: u32` (`250 × ~32 B ≈ 8 KiB` in PSRAM).
     * Periodically (e.g., every 60 s tick while session is healthy), re-emit the last-known value (stamped with current `clock` timestamp) for any active tag that has remained silent for `>= max_silence_s` (default `3,600` s = 1 hour; configurable in `TelemetrySettings` or runtime, `0` disables). This resolves report-by-exception silence ambiguity (*steady value vs frozen subscription*) and ensures every hourly Hive S3 partition (`hr=HH`) contains at least one data point per active tag without multi-day S3 backfill reads.
   * In `gateway-opcua/src/session.rs` & `driver.rs` (`srv_publish_ms` fix):
     * Keep subscription publishing interval `1:1` with `subscription.scan_rate_ms` (required because `ITEM_QUEUE_SIZE = 1`).
     * Populate `reported.srv_publish_ms` with the actual server-revised minimum publishing interval across active subscriptions (from `session.create_subscription` / subscription state, or fastest active `scan_rate_ms` if unrevised; reset to `0` when `Idle`), rather than echoing the legacy `instance.publish_ms` field.
   * Add loopback integration tests in `gateway-opcua/tests/scenario.rs`:
     * Numeric analog tag with `deadband: Some(0.5)`: fluctuations within `±0.5` are suppressed by `async-opcua-server`, step changes `> 0.5` are delivered.
     * Steady tag under deadband suppression emits a checkpoint sample once `max_silence_s` (e.g., `2 s` in test) elapses while the session is alive, and stops emitting checkpoints immediately if the session drops.
     * Non-numeric tag (`Boolean` or `String`) with `deadband: Some(1.0)`: verify server returns `BadFilterNotAllowed` (`failed += 1` in `reported.failed_sample`) without breaking numeric tags in the same session.
     * Live reconfiguration modifying only `deadband` on an existing tag triggers resync and applies the updated deadband.

3. **Extend `opcua-test-server` for 250-tag industrial performance testing:**
   * Add `--profile perf --tags 250` (configurable `--tags N`, default `--profile contract` with 15 tags so all existing tests stay untouched):
     * Realistic industrial mix across 250 tags:
       * **Fast tier (~10%, 25 tags, 250–1000 ms):** numeric motor current/speed/pressure ramps + counters (optional deadband).
       * **Medium tier (~30%, 75 tags, 2000–5000 ms):** numeric temperatures/levels with small sensor noise (`±0.1`) + periodic step changes (`≥ 1.0`), paired with suggested `deadband = 0.5` to prove deadband noise suppression.
       * **Slow / Status tier (~60%, 150 tags, 5000–10000 ms):** steady numeric setpoints, boolean states, strings, infrequent transitions (**`deadband` omitted on all `Boolean`/`String`/`ByteString` tags** so `CreateMonitoredItems` succeeds for all 250 tags).
     * Configurable `--churn <steady|normal|burst>` preset to stress different change rates.
   * **Tag-list exporter for Web UI batch import:**
     * `--dump-tags <path.csv|path.json>` CLI option AND HTTP `GET /export-tags?format=csv|json` exporting all 250 (or `--tags N`) tags (`tag_uuid,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description`, where `tag_uuid` is empty on raw PLC discovery exports so `gateway-api` mints fresh `UUIDv7`s on first import).
   * **Lightweight HTTP control & stats server** (`--control-port 8090`, opt-in so stdin mode and existing tests stay unaffected):
     * `GET /stats`: active sessions, total value writes/sec, current fault/freeze/churn state, tag count.
     * `POST /fault` (`{"enabled": true|false}`), `POST /freeze` (`{"enabled": true|false}`), `POST /churn` (`{"preset": "steady"|"normal"|"burst"}`).
     * `GET /export-tags?format=csv|json`.

4. **Local 250-Tag Performance Benchmark Harness:**
   * Add an automated host benchmark runner (calling `gateway_opcua::preload_types()` first to match ESP32 boot) that runs 250 tags for a configurable window (e.g., 60 s) and reports:
     * Subscription sync time (`Connecting → Running` across chunked `CreateMonitoredItems` + `NodeClass` reads).
     * Compiled bundle wire size (bytes vs `MAX_BUNDLE_BYTES = 10 KiB`).
     * Peak and steady-state heap allocations on host (via a counting `#[global_allocator]` wrapper in the bench binary) to estimate ESP32 PSRAM/DRAM footprint early.
     * Samples ingested/sec, `SampleQueue` `coalesced` & `dropped` counts.
     * Telemetry batches/min, average/max compressed & raw batch bytes, Base64-expanded Firehose record bytes (`< 5,120 B` verification), `dt_ms` + gzip compression ratio, compression CPU time, store-and-forward ring-buffer drain curve, and `PublishLimiter` rejections under:
       * **Profile A (Default Firehose-aligned limits, `dt_ms` + `json+gzip`, no deadband):** `3,700 B` wire cap (`< 5,120 B` Base64 Firehose unit), `min age 10 s`, `10 publishes/min`.
       * **Profile B (Default Firehose-aligned limits, `dt_ms` + `json+gzip`, deadband + checkpoint enabled):** quantifying exact 5 KB IoT + 5 KB Firehose single-unit density (~600–850 samples/batch) + deadband noise suppression.
       * **Profile C (5,000 B wire cap vs 3,700 B & relaxed limiter simulation, local only):** quantifying unthrottled throughput and exact Firehose 5 KB vs 10 KB cost/density trade-off.
   * Record measured findings in `docs/OPCUA_INTEGRATION_TEST.md` (new 250-tag benchmark section).

#### Acceptance Criteria (Phase 2)
* `dt_ms` delta-encoding + `json+gzip` (`<= 3,700 B` Firehose-safe default) compression/split unit tests pass in `gateway-core`.
* Deadband (numeric suppression + non-numeric `BadFilterNotAllowed`), `max_silence_s` steady-tag checkpoint, and `srv_publish_ms` tests pass in `gateway-opcua/tests/scenario.rs`.
* `opcua-test-server --profile perf --tags 250` runs cleanly, exports valid CSV/JSON for all 250 tags (with deadband only on numeric tags), and `gateway-host browse` discovers the same 250 tags with accurate `DataType`s.
* Local 250-tag benchmark passes with 0 panics, `applied=250`, `failed=0`, bundle `< 10 KiB`, Base64 Firehose envelope `< 5,120 B`, and produces a written `json+gzip` throughput/compression/drop/heap report.

---

### Phase 3 — Web Config Manager (`web/`) + Go API (`cloud/lambda/gateway_api`) & Full Local E2E

**Goal:** Build the platform-standard Web UI and Go backend so an operator can batch-import the 250-tag list from `opcua-test-server`, validate/preview bundle size & cost impact, deploy to `gateway-host` over local MQTT/Shadow, inspect platform telemetry gate status, and watch live health & telemetry — 100% locally in Docker Compose.

#### Tasks

1. **Go Backend (`cloud/go.mod`, `cloud/internal/ingest/`, `cloud/lambda/gateway_api/`, `cloud/lambda/gateway_ingest/`):**
   * Mirror `../esp32-display-vaktus-salat-rust/cloud/` Go structure (`provided.al2023`, standard library + `aws-sdk-go-v2`, unit tests in `*_test.go`).
   * **Shared `dt_ms` + `json+gzip` Ingest Decoder (`cloud/internal/ingest/` + `cloud/lambda/gateway_ingest/`):**
     * Shared Go decoder used identically by `gateway-api --local` (local Mosquitto E2E) and `gateway-ingest` (AWS Firehose Transform Lambda):
       * Gunzips RFC 1952 `json+gzip` batch payload (`{"t", "v", "d": [[alias_u32, dt_ms, value(, status)], ...]}`), with bounded decompression size limit to prevent zip-bomb OOM, and reconstructs exact source timestamp **`ts_ms = batch.t + dt_ms`**.
       * Resolves `(tenant_id, thing, alias_u32) -> tag_uuid` (RFC 9562 UUIDv7) using the `ALIASES` dictionary from `ConfigRepo` (cached in memory per `(tenant_id, thing)` and refreshed on cache miss for a newly added alias).
       * Emits canonical enriched NDJSON rows (`tenant_id`, `thing`, `tag_uuid`, `alias`, `cfg_v`, `batch_ts_ms`, `ts_ms`, `rx_ts_ms`, `value`, `status`) ready for S3 storage, browser-side `DecompressionStream`/DuckDB-Wasm analytics, or future Parquet compaction.
     * `cloud/lambda/gateway_ingest/`: Firehose transformation Lambda handler receiving batches of `{"gz": "<base64>", "thing": "<clientid>", "ts": <ms>}` records from `gateway_opcua_telemetry_ingest`, running `internal/ingest`, and returning transformed NDJSON records (`result: "Ok"`, or `"ProcessingFailed"` on malformed payloads so Firehose routes them to the S3 error prefix).
   * **Shared validation, `UUIDv7` + `u32` alias allocator & wire compiler (`compiler.go`):**
     * Multi-tenant-ready authoring model per `(tenant_id, thing)` (`tenant_id` defaults to `"default"` in single-owner mode and is always bound from the authenticated principal / IoT Thing policy boundary — never trusted from device payloads):
       * `next_alias` (`uint32`, starts at `1`, monotonically incremented per device and **never reused** across tag deletions)
       * `enabled` (`bool`)
       * `limits`: `{max_tags, max_bundle_bytes}` read from live `reported.caps` when available, defaulting to ESP32-S3 `[250, 10240]` (seamlessly scaling to `500–2,000+` tags on future hardware profiles)
       * `instance`: `endpoint`, `ns`, `ns_uri`, `id_type`, `session_timeout_ms`, `keepalive_ms` (`publish_ms` defaulted internally to `1000` for wire compatibility, not exposed as an authoring knob)
       * `telemetry`: `topic` (defaults to Basic Ingest `$aws/rules/gateway_opcua_telemetry_ingest/<thing>` in AWS mode, `dt/<thing>/opcua` or Basic Ingest in local mode; structured so multi-tenant rules can route `$aws/rules/gateway_telemetry/<tenant_id>/<thing>`), `qos`, `batch_max_items`, `batch_max_bytes` (defaults to `3_700` Firehose-safe single-5KB cap, max `5_000`), `batch_max_age_ms`, `max_silence_s` (defaults to `3_600` hourly steady-tag checkpoint) (wire format is always `dt_ms` + `json+gzip`)
       * `tags[]`: `tag_uuid` (**RFC 9562 `UUIDv7`**, opaque 128-bit ID with zero embedded tenant bits, minted automatically by `gateway-api` on tag creation; stored as **16-byte raw binary** in DB/Parquet and serialized as RFC 9562 UUIDv7 string—or 26-char Crockford Base32 where lexicographical string keys are needed—in JSON/CSV), `alias` (**`uint32`**, immutable 1:1 per-device wire key), `address`, `scan_rate_ms`, `deadband` (canonicalized: `<= 0` or omitted → `nil`), `id_type`, `data_type` (optional authoring hint: warns/blocks if `deadband > 0` on `Boolean`/`String`/`ByteString`), `label`, `unit`, `description`, `enabled`
     * Compiles enabled tags → grouped canonical wire bundle `{"v":N,"g":[{"r":...,"d":...,"i":...,"id":[...],"a":[...]}]}` (groups sorted deterministically by `(r, d, i)`, tags within each group ordered deterministically by `alias`, omitting `"d"` when `nil`/`0`, zero whitespace) + lowercase hex `sha256` + `desired` shadow document.
     * Enforces identical limits as `gateway-core` (device `limits.max_tags` & `limits.max_bundle_bytes` [default `250` / `10_240`], `MIN_SCAN_RATE_MS = 50`, `MAX_SCAN_RATE_MS = 3_600_000`, finite `deadband >= 0`, `sec_mode == "None"`, `sec_policy == "None"`, topic validation including Basic Ingest `$aws/rules/gateway_<rule>/...`, duplicate `address` / `tag_uuid` / `alias` rejection, valid NodeId checks).
     * **Cross-language contract test:** Shared golden test vectors (`testdata/golden_bundles.json`) verified by both `gateway-core` (Rust) and `gateway_api` (Go) so `id`/`a` ordering, SHA-256 digests, deadband canonicalization, and validation rules never drift.
   * **Batch Import / Export parser (`import.go`):**
     * Supports CSV (`tag_uuid,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description`, with `tag_uuid` column optional for raw PLC CSVs) and JSON array, plus round-trip CSV/JSON export including `tag_uuid` and `alias`.
     * Identity-preserving `merge` & `replace`: matches existing tags by `tag_uuid` first (so renaming/fixing a PLC `address` keeps the same `UUIDv7` and `alias: u32`), falls back to matching by `address` when `tag_uuid` is omitted, and mints `(UUIDv7, next_alias++)` for genuinely new tags.
     * `?dry_run=true` preview returns per-row errors, non-numeric deadband warnings, duplicate detection, new vs preserved `UUIDv7` counts, distinct scan-rate count (warning if `> 5` subscriptions), compiled wire bundle byte size vs `limits.max_bundle_bytes`, and estimated telemetry rate.
   * **Pluggable `ConfigRepo` with Optimistic Concurrency (`ETag` / `If-Match`) (Local JSON/SQLite ↔ AWS DynamoDB):**
     * Multi-tenant-ready partitioning scoped by `(tenant_id, thing)` (`PK` incorporates tenant scope or defaults cleanly in single-tenant mode) and `slot`:
       * `slot = "CURRENT"`: monotonic **`revision: uint64`** (returned as HTTP `ETag: "rev-<N>"` and checked via `If-Match` + DynamoDB `ConditionExpression: attribute_not_exists(revision) OR revision = :expected`, rejecting stale concurrent writes with `412 Precondition Failed` at zero extra RRU/WRU cost so two browser tabs never clobber 250-tag drafts or race `next_alias`) + `next_alias` (`u32`) + current draft + active deployed version metadata, with `tags` gzip-compressed (`tags_gz`, storing `tag_uuid` as 16 raw bytes internally) so a 250-tag write consumes ~3–6 WRUs (well inside the extended `on_demand_throughput` cap even with long descriptions).
       * `slot = "ALIASES"`: compact append-only gzipped binary dictionary of `(alias: u32 -> tag_uuid: [16]byte)` (`20 B × 1,000 tags = 20 KB` raw, `< 12 KB` gzipped) so cloud telemetry consumers resolve `(tenant_id, thing, alias_u32) -> tag_uuid` in $O(1)$ independently of `cfg_v` and even after old `VERSION#<v>` snapshots are pruned.
       * `slot = "VERSION#<06d>"`: immutable deploy snapshot; automatically prunes snapshots older than the **last 10 versions** per `(tenant_id, thing)`.
   * **Pluggable `IoTClient` (Local Mosquitto shim ↔ AWS IoT Data Plane):**
     * **Local mode (`--local`):**
       * Connects to Mosquitto, embeds a minimal AWS IoT Named Shadow responder for `opcua` (and read-only/testable `platform` shadow `telemetry.enabled`, defaulting to `true` locally), publishes retained bundles to `cmd/<thing>/opcua/tags/v<N>`, **clears retained bundles older than the last 2 versions (`v <= N-2`)** with a 0-byte retained publish, and subscribes explicitly to **both `dt/+/opcua` and `$aws/rules/#`** (since MQTT `#` does not match `$`-prefixed topics on Mosquitto), decoding incoming `json+gzip` batches through shared `cloud/internal/ingest` to cache recent enriched rows + compression stats for local E2E inspection.
     * **AWS mode (Lambda):**
       * Uses `iotdataplane`:
         * `GetThingShadow` on `opcua` (live `reported` + `desired`) **and read-only `GetThingShadow` on `platform`** (extracting `telemetry.enabled` — **never** updating `platform`).
         * `Publish` (`Retain: true`) to `cmd/<thing>/opcua/tags/v<N>`, plus 0-byte retained `Publish` (`Retain: true`) to `cmd/<thing>/opcua/tags/v<N-2>` (pruning old retained bundles so at most `v<N>` and `v<N-1>` remain retained on AWS IoT Core).
         * `UpdateThingShadow` on `opcua` (full `desired` on deploy, or `{"state":{"desired":{"enabled":false}}}` on `POST /disable`).
       * Verifies `thing` belongs to product `gateway` (`gateway` fleet or excluded groups) and enforces `owner` (write/deploy/disable) vs `viewer` (read-only) roles from `requestContext.authorizer.iam` (mirroring `../iot-platform-infra/lambda/ota_controller/admin.go`).
   * **API Routes:**
     * `GET /api/things` (list `gateway` devices & summary)
     * `GET /api/things/{thing}/config` (draft/active authoring config + `revision` / `ETag` header + version history list + live `opcua` `reported` shadow + read-only `platform_telemetry_enabled` flag)
     * `PUT /api/things/{thing}/config` (save draft authoring config; enforces `If-Match` optimistic concurrency check)
     * `POST /api/things/{thing}/import` (CSV/JSON batch import with `?dry_run=true` preview; enforces `If-Match` when persisting)
     * `POST /api/things/{thing}/browse` (**local mode `--local` only**: invokes `gateway-host browse` against the LAN OPC UA endpoint and returns discovered `NodeId`/`DataType`/`EngineeringUnits` rows directly into the UI import preview; disabled in AWS Lambda since PLCs sit on private OT LANs)
     * `POST /api/things/{thing}/deploy` (enforces `If-Match`, bumps version `v` & `revision`, compiles bundle, publishes retained `v<N>`, prunes retained `v <= N-2`, updates `opcua` shadow `desired`, saves `VERSION#<v>` snapshot, returns bundle size, `sha256`, & new `ETag`)
     * `POST /api/things/{thing}/disable` (update `opcua` shadow `desired.enabled = false`)
     * `GET /api/things/{thing}/telemetry` (local mode: recent enriched rows & compression/throughput stats from Mosquitto via `internal/ingest`; AWS mode: low-cost `ListObjectsV2` using **`StartAfter` cursor** anchored to the latest UTC hour key so manual refresh performs at most 1 `LIST` + 1 `GET` on `gateway-telemetry-<account>`)
     * `GET /api/things/{thing}/telemetry/archives?from=<iso>&to=<iso>` (AWS mode: `StartAfter`-bounded listing returning short-lived **S3 Presigned `GET` URLs** for matching `telemetry/dt=YYYY-MM-DD/hr=HH/*.gz` objects [local mode: serves local NDJSON.gz chunks], enabling zero-server browser-side decompression & historical charting with \$0 Lambda decompression and \$0 Athena/DB cost)

2. **Web Application (`web/`):**
   * Match `../iot-platform-infra/portal/` toolchain: **React 19 + TypeScript + Vite + Vitest + Biome** (`npm run typecheck`, `npm run test`, `npm run lint`, `npm run build`).
   * Runtime `config.json` pattern (like `portal.tf`):
     * Local dev: `mode: "local"`, `apiUrl: "http://localhost:8080"` (no Cognito required locally).
     * AWS prod: `mode: "aws"`, Cognito User Pool / Identity Pool / `authOrigin` / `clientId`, `apiUrl: "<lambda-function-url>"` with SigV4 signing (`@smithy/signature-v4` + `@aws-sdk/credential-provider-cognito-identity` + `oidc-client-ts`).
   * Core UI views:
     * **Platform Telemetry Gate Banner & `ETag` Conflict Guard:** Prominent read-only warning banner whenever `platform_telemetry_enabled === false` (*"OPC UA driver can connect and monitor tags, but telemetry publishing is currently switched OFF in the device's `platform` shadow. Enable telemetry in the Platform Portal / CLI only when a rule consumes it."*), plus automatic `If-Match` header tracking with a clear reload-diff prompt on `412 Precondition Failed` if another tab modified the config.
     * **Device & Connection Settings:** `endpoint`, `ns`, `ns_uri`, `id_type`, `keepalive_ms`, `session_timeout_ms` (`publish_ms` intentionally omitted — driven per tag by `scan_rate_ms`), telemetry topic selector (one-click preset for Basic Ingest `$aws/rules/gateway_opcua_telemetry_ingest/<thing>` vs `dt/<thing>/opcua`), batch & checkpoint settings (defaulting to `3,700 B` Firehose-safe single-5KB `json+gzip` wire cap, `10 s` min batch age, and `3,600 s` hourly steady-tag checkpoint, with live indicator warning if `batch_max_bytes > 3,700` crosses into 2× Firehose 5 KB billing units).
     * **Tag Table:** Add/edit/delete tags displaying immutable `tag_uuid` (`UUIDv7`, copyable) + wire `alias` (`u32`), editable `address` (renaming `address` preserves `tag_uuid` & `alias`), per-tag `scan_rate_ms` (presets `250`, `1000`, `5000`, `10000`, `60000` ms + custom), optional `deadband` (with inline warning/auto-clear if `data_type` is non-numeric), optional `id_type`, search/filter, CSV/JSON export (preserving `tag_uuid`), and bulk scan-rate/deadband edit.
     * **Batch Import & Local PLC Auto-Browse Modal/Page:** Upload CSV/JSON, paste text, **or click "Browse PLC" in local mode** (`gateway-host browse` output can also be uploaded directly in AWS mode) → `POST /import?dry_run=true` → displays row-level validation, new vs matched `UUIDv7` count, tag count (`N / max_tags`), distinct scan-rate / subscription count (warning if `> 5`), compiled bundle size (`B / max_bundle_bytes`), and estimated IoT + Firehose 5 KB unit rate → Apply Draft / Deploy.
     * **Live Gateway Status Panel:** Manual refresh (+ optional auto-refresh `<= 60 s` while tab is visible, per `PLATFORM.md` §10) showing `state`, `cfg_v`, `caps` (`max_tags` / `max_bundle_bytes`), `applied`, `failed`, `failed_sample`, `srv_publish_ms`, `dropped`, `coalesced`, `free_heap`, `last_error`, plus version history rollback selector.
     * **Telemetry Inspector & Zero-Server Historical Trends:**
       * *Live tab:* Batch rate, wire KB/min vs raw KB/min (`dt_ms` + gzip compression ratio & Firehose 5 KB unit indicator), and sample table resolving incoming `json+gzip` `[alias_u32, dt_ms, value]` rows back to `(tag_uuid, address, label, unit)`.
       * *History tab (Zero-Server Client-Side Analytics):* Fetches presigned `.ndjson.gz` URLs from `/telemetry/archives` for a selected hour range, decompresses directly in the browser using standard Web `DecompressionStream('gzip')` (with optional lazy-loaded DuckDB-Wasm for multi-hour tag filtering/aggregation), and plots tag time-series — leveraging the hourly `max_silence_s` checkpoint so any single-hour fetch renders complete state for all 250 tags at **\$0 backend compute cost**.

3. **Full Local E2E Test (Docker Compose + Automated Script + CI Jobs):**
   * Extend `docker-compose.yml` with `gateway-api` (`--local`) and `web`.
   * Update `.github/workflows/ci.yml`:
     * Extend `cloud` job (or add `cloud_go` job) to run `go vet ./... && go test ./...` in `cloud/`.
     * Add `web` job triggered on `web/*` changes running `npm ci && npm run typecheck && npm run lint && npm run test && npm run build`.
   * Write a repeatable local E2E script (`scripts/e2e-local.sh`):
     1. Run `gateway-host browse` against `opcua-test-server` (and cross-check `GET /export-tags?format=csv`) to auto-discover all 250 tags with accurate `DataType`s and non-numeric deadband omission.
     2. Upload via `POST /api/things/local-gw/import`, verify `ETag` optimistic locking (`412` on stale `If-Match`), and deploy (`v1`) using a Basic Ingest telemetry topic (`$aws/rules/gateway_opcua_telemetry_ingest/local-gw`) to verify `$aws/rules/#` + `dt_ms` + `json+gzip` parity locally.
     3. Wait for `gateway-host` `reported` shadow to reach `state="running"`, `cfg_v=1`, `applied=250`, `failed=0`, `srv_publish_ms > 0`.
     4. Verify `json+gzip` telemetry batches arrive (`0x1f 0x8b`, `<= 3,700 B` wire, Base64 envelope `< 5,120 B`), decompress cleanly via shared `cloud/internal/ingest` (`ts_ms = batch.t + dt_ms`) to `v=1` enriched rows with minted `UUIDv7`s, and show deadband suppression active.
     5. Deploy `v2` (drop 50 tags, change scan rate on 20 tags, rename an address while keeping its `tag_uuid` & `alias_u32`, add 10 new tags verifying `next_alias` increments without reusing deleted aliases) and `v3` → verify `cfg_v=3`, live resync without session reconnect, and verify retained topic `v1` on Mosquitto was pruned (cleared).
     6. Pause/block MQTT or `opcua-test-server` briefly: verify (a) offline batches buffer in `gateway-host`'s `512 KiB` store-and-forward ring buffer and drain via paced `PublishLimiter` tokens on reconnect without bursting, and (b) unreachable-PLC `Connecting ↔ Error` retries are debounced without spamming shadow updates; trigger `POST /fault` → verify `BadDeviceFailure` status code reaches telemetry.
     7. Trigger `POST /disable` → verify `state="idle"` and zero telemetry batches; restart `gateway-host` container → verify it boots straight into `state="idle"` (persisted disabled state); deploy/re-enable → verify it resumes `state="running"`.

#### Acceptance Criteria (Phase 3)
* `go vet ./... && go test ./...` in `cloud/` passes (including cross-language golden bundle/SHA-256/deadband tests).
* `npm run typecheck && npm run lint && npm run test && npm run build` in `web/` passes.
* Automated local 250-tag E2E script (`scripts/e2e-local.sh`) passes end-to-end in Docker Compose.

---

### Phase 4 — Policy & Cognito Integration, AWS `cloud/` Terraform & Final ESP32-S3 Verification

> [!WARNING]
> **STOP AND RUN THE SECTION 1 AWS COST GATE BEFORE APPLYING ANY TERRAFORM OR RUNNING ANY AWS/HIL TEST.**

**Goal:** Extend `cloud.rego` for DynamoDB item-size WRU ceilings, wire Cognito + the 3rd CloudFront Free plan monitoring into `iot-platform-infra`, replace the temporary CloudWatch debug telemetry rule with the real **IoT Rule → Firehose → `gateway-ingest` Lambda → S3** pipeline, deploy `cloud/` and `web/`, switch `gateway-hil` to verify real delivered S3 telemetry objects, and execute the final 250-tag E2E verification on real ESP32-S3R8 hardware.

#### Tasks

1. **Extend `../iot-device-sdk` `cloud.rego` DynamoDB ceiling (PR + `chore:` SDK pin bump if needed):**
   * In `../iot-device-sdk/tflint/policies/cloud.rego` (`units_capped`), extend allowed `on_demand_throughput` from `1..5` to `max_read_request_units = 1..25` and `max_write_request_units = 1..50` (still enforcing `billing_mode = "PAY_PER_REQUEST"` with mandatory explicit `on_demand_throughput` caps so tables remain \$0 fixed cost with a hard runaway ceiling, while accommodating multi-KB item writes since `1 WRU = 1 KB`).
   * Bump `Cargo.toml` `device-sdk` `rev` in a `chore:` commit (note: `release.yml` only requires `release_workflow_shas` when releasing firmware on `feat:`/`fix:`; keep `release.yml` workflow pin aligned with `PLATFORM.md` §1 if a firmware release follows).

2. **Minimal `../iot-platform-infra` integration PR (Cognito reuse + 3rd CloudFront Free-plan monitoring):**
   * Export existing portal Cognito public facts to SSM (`/iot-platform/portal/auth`: `user_pool_id`, `user_pool_endpoint`, `auth_origin`, `identity_pool_id`, `owner_role_name`, `viewer_role_name`) so product `cloud/` roots never read platform Terraform state directly.
   * Add a dedicated Cognito App Client (`esp32-ztp-gateway-web`, PKCE public client, Managed Login branding) + Identity Pool provider & Token role mapping for `gateway`'s CloudFront origin (callback/logout URL read from variable or `/iot-platform/products/gateway/web` once created), reusing the existing User Pool, TOTP MFA, and `owner`/`viewer` groups.
   * Grant `esp32-ztp-portal-owner` and `esp32-ztp-portal-viewer` IAM policies permission to invoke `arn:aws:lambda:<region>:<account>:function:gateway-api` via `lambda:InvokeFunctionUrl` (`AWS_IAM`) + `lambda:InvokeFunction` (`InvokedViaFunctionUrl = true`).
   * Add optional `product_cloudfront_distributions` (or read `/iot-platform/products/gateway/web` distribution ARN) into `ota_controller`'s `CLOUDFRONT_DISTRIBUTIONS` env var so `ota_controller` verifies all **3** Free flat-rate CloudFront plans (`firmware`, `portal`, `gateway-web`) hourly.

3. **`cloud/` Terraform in this repository (must pass `tflint` / `cloud.rego`):**
   * Read platform facts from SSM `/iot-platform/products/gateway/platform` and `/iot-platform/portal/auth`.
   * Provision:
     * `aws_dynamodb_table.configs` (`name = "gateway-configs"`, hash key `pk` [`TENANT#<tenant_id>#THING#<thing>`], range key `slot` [`CURRENT` | `ALIASES` | `VERSION#<06d>`], `billing_mode = "PAY_PER_REQUEST"`, `on_demand_throughput { max_read_request_units = 10, max_write_request_units = 25 }`).
     * `aws_lambda_function.api` (`function_name = "gateway-api"`, `provided.al2023`, 128 MB, no `reserved_concurrent_executions`, log group `/aws/lambda/gateway-api` with 3-day retention, `OWNER_ROLES` and `VIEWER_ROLES` JSON arrays set from `/iot-platform/portal/auth`).
     * `aws_lambda_function_url.api` (`authorization_type = "AWS_IAM"`, CORS pinned strictly to `web`'s CloudFront origin).
     * Least-privilege IAM role `gateway-api-role`:
       * DynamoDB `GetItem`/`PutItem`/`DeleteItem`/`Query` on `gateway-configs`.
       * `iot:GetThingShadow` & `iot:UpdateThingShadow` on `thing/*/opcua` (`shadow/name/opcua`).
       * **Read-only** `iot:GetThingShadow` on `thing/*/platform` (`shadow/name/platform` — never `UpdateThingShadow`).
       * `iot:Publish` & `iot:RetainPublish` on `topic/cmd/*/opcua/tags/*` (for publishing bundles and 0-byte retained pruning).
       * `iot:ListThingsInThingGroup` on `gateway`'s fleet/canary/excluded groups (for `productThing` ownership checks).
       * Read-only `s3:ListBucket` & `s3:GetObject` on `gateway-telemetry-<account>` (`telemetry/*`, for on-demand Web UI telemetry inspection).
       * CloudWatch Logs `CreateLogStream`/`PutLogEvents` on `/aws/lambda/gateway-api:*`.
     * **Real Telemetry Ingest Pipeline (replaces & removes `gateway_opcua_telemetry_to_logs`, `/esp32-ztp/opcua-telemetry`, `gateway-opcua-telemetry-rule`, and `var.debug_telemetry_logs`):**
       * Private S3 bucket `aws_s3_bucket.telemetry` (`gateway-telemetry-<account>`) with `aws_s3_bucket_public_access_block.telemetry` (all 4 `true`), `BucketOwnerEnforced`, `AES256`, 1-day `abort-incomplete-multipart-uploads`, lifecycle expiry (`var.telemetry_retention_days = 30`), and strict read-only `aws_s3_bucket_cors_configuration.telemetry` (`allowed_methods = ["GET", "HEAD"]`, `allowed_origins = [web CloudFront origin]`) enabling zero-server browser presigned fetches.
       * `aws_lambda_function.ingest` (`function_name = "gateway-ingest"`, `provided.al2023`, 128 MB, no `reserved_concurrent_executions`, log group `/aws/lambda/gateway-ingest` with 3-day retention) + IAM role `gateway-ingest-role` (read-only DynamoDB `GetItem` on `gateway-configs` for `ALIASES` resolution, `firehose:PutRecordBatch` scoped to `gateway-telemetry` for overflow re-ingest, + CloudWatch Logs `/aws/lambda/gateway-ingest:*`).
       * `aws_kinesis_firehose_delivery_stream.telemetry` (`name = "gateway-telemetry"`, `destination = "extended_s3"`, `buffering_size = 5` MB, `buffering_interval = var.firehose_buffer_interval_s` [**default `300` s (5 min; configurable up to `900` s) to cut steady-state S3 `PUT`/`LIST` requests 5×–15×; temporarily overridden to `60` s only during active `gateway-hil` runs**], `compression_format = "GZIP"`, `prefix = "telemetry/dt=!{timestamp:yyyy-MM-dd}/hr=!{timestamp:HH}/"`, `error_output_prefix = "errors/!{firehose:error-output-type}/dt=!{timestamp:yyyy-MM-dd}/"`, Dynamic Partitioning explicitly **off** to avoid the \$0.02/GB surcharge, processor calling `gateway-ingest` Lambda) + IAM role `gateway-firehose-role` (scoped to `gateway-telemetry-<account>` S3 writes + `gateway-ingest` Lambda invoke).
       * `aws_iot_topic_rule.opcua_telemetry_ingest` (`name = "gateway_opcua_telemetry_ingest"`, `enabled = true`, `tags = { killable = "true" }`, `sql = "SELECT encode(*, 'base64') AS gz, clientid() AS thing, timestamp() AS ts FROM 'dt/+/opcua'"`, `sql_version = "2016-03-23"`, `firehose` action with `separator = "\n"`) + IAM role `gateway-telemetry-rule` (`firehose:PutRecord`, confused-deputy guarded by `aws:SourceAccount` + `aws:SourceArn`). Works identically for Basic Ingest (`$aws/rules/gateway_opcua_telemetry_ingest/<thing>`) and `dt/<thing>/opcua`, passes all `cloud.rego` checks with zero `# tflint-ignore` exceptions, and incurs **\$0.00/month** while `platform` shadow `telemetry.enabled = false`.
     * `web/` hosting:
       * Private S3 bucket `gateway-web-<account>` (`aws_s3_bucket_public_access_block` all 4 `true`, `BucketOwnerEnforced`, `AES256`, 1-day `abort-incomplete-multipart-uploads`, TLS-only + CloudFront OAC bucket policy).
       * CloudFront distribution + OAC + viewer-response security-headers/CSP `aws_cloudfront_function` (`connect-src` restricted to `'self'`, Cognito `authOrigin`, `cognito-identity`, `*.lambda-url.<region>.on.aws`, and `https://gateway-telemetry-<account>.s3.<region>.amazonaws.com` for presigned read-only archive fetches).
       * `aws_pricingplanmanager_subscription.web` (`plan_family = "CloudFront"`, `plan_tier = "FREE"`, `prevent_destroy = true` — using account slot **3 of 3**).
       * `aws_ssm_parameter.web` (`/iot-platform/products/gateway/web` exporting `origin` and `distribution_arn` for `iot-platform-infra`), `config.json` S3 object, and `scripts/web-deploy.sh`.
   * **Switch `gateway-hil/src/cloud.rs` from CloudWatch Logs to S3 Ingest Verification:**
     * Replace `aws-sdk-cloudwatchlogs` (`FilterLogEvents` on `/esp32-ztp/opcua-telemetry`) with `aws-sdk-s3` (`StartAfter`-cursored `ListObjectsV2` + `GetObject`) reading delivered gzipped NDJSON objects from `gateway-telemetry-<account>` under `telemetry/dt=.../` with `LastModified >= t0`.
     * Filter rows strictly to `row["thing"] == self.thing && row["rx_ts_ms"] >= t0`, verifying `cfg_v`, `tag_uuid` (`UUIDv7`), `alias`, `ts_ms` (`batch.t + dt_ms`), `value`, and `status` through the real production ingest pipeline (set `firehose_buffer_interval_s = 60` during HIL runs with `~90 s` poll timeout, restoring `300 s` default on teardown).
   * Verify CI checks locally before any `apply`:
     ```sh
     cd cloud
     terraform fmt -check -recursive
     terraform init -backend=false -input=false
     terraform validate
     TFLINT_OPA_POLICY_DIR=../../iot-device-sdk/tflint/policies tflint --format compact
     ```

4. **Present Cost Estimate & Get Owner Approval (Section 1 Gate):**
   * Present filled-out Section 1.1 Cost-Estimate Table covering (a) `terraform apply` steady-state (\$0.00/month within free tiers + 3rd CloudFront Free plan) and (b) the planned 250-tag ESP32-S3 E2E test run.
   * If Phase 2 benchmarks suggest any change to `platform.toml` `[limits]` or `PUBLISH_BATCH_BYTES` / `MIN_PUBLISH_BATCH_AGE_MS`, include synchronized `../iot-platform-infra/guard.tf` alarm/budget proposals in the same approval package.

5. **Final ESP32-S3 Hardware 250-Tag E2E Verification & Teardown:**
   * Flash updated firmware (with Phase 1 `gateway-runtime` + disable persistence and Phase 2 deadband + `srv_publish_ms` fixes).
   * Run `opcua-test-server --profile perf --tags 250` on a reachable LAN host.
   * Sign in to deployed `web/` UI → confirm `platform` telemetry warning banner shows when `telemetry.enabled=false` → enable `telemetry.enabled=true` (after cost approval) → batch-import 250-tag CSV → Deploy (`Basic Ingest` `$aws/rules/gateway_opcua_telemetry_ingest/<thing>`) → confirm ESP32-S3R8 caches to `opcua` NVS and reaches `state=running`, `applied=250`, `failed=0`.
   * Measure hardware metrics from serial log & `reported` shadow:
     * `free_heap` steady-state & live reconfiguration peak with 8 MB Octal PSRAM enabled (baseline verified at `8,579,232 B` at boot; verify internal DMA/stack reserve remains healthy alongside PSRAM pool).
     * `StackProbe` headroom on the 40 KiB OPC UA task stack.
     * MQTT/OTA responsiveness while 250 tags are streaming.
     * Real ingested telemetry objects in **`s3://gateway-telemetry-<account>/telemetry/...`** (verifying end-to-end `json+gzip` → Basic Ingest → Firehose → `gateway-ingest` Lambda → enriched `UUIDv7` NDJSON.gz, deadband noise suppression, and drop/coalesce counts via `gateway-hil` and Web UI).
     * Disable via Web UI → reboot ESP32-S3R8 → verify it boots into `state=idle` from NVS.
   * Execute **Mandatory Post-Test Teardown**: set `platform` shadow `desired.telemetry.enabled=false`, restore/disable device config, verify 0 ongoing traffic (and confirm Firehose/Lambda/S3 return to \$0.00 idle).

---

## 5. Cross-Repository Reference Map (For Future Agent Sessions)

| Purpose | Exact Path |
|---|---|
| This repo workspace & crates | `Cargo.toml`, `gateway-core/`, `gateway-opcua/`, `opcua-test-server/`, `gateway-hil/`, `src/` |
| Existing OPC UA requirements & memory budget | `docs/OPCUA_CLIENT_REQUIREMENTS.md` |
| Existing test architecture & loopback scenarios | `docs/OPCUA_INTEGRATION_TEST.md`, `gateway-opcua/tests/scenario.rs` |
| Current tag/bundle/batch/queue/diff/health types | `gateway-core/src/lib.rs`, `gateway-core/src/settings.rs`, `gateway-core/src/bundle.rs`, `gateway-core/src/batcher.rs`, `gateway-core/src/queue.rs`, `gateway-core/src/diff.rs`, `gateway-core/src/plan.rs`, `gateway-core/src/health.rs`, `opcua-test-server/src/documents.rs` |
| OPC UA session, type preloading & deadband target | `gateway-opcua/src/session.rs` (`create_items`, `create_subscription`), `gateway-opcua/src/driver.rs`, `src/main.rs` (`preload_types`) |
| ESP32 firmware shell to extract into `gateway-runtime` | `src/shadow.rs`, `src/telemetry/publisher.rs`, `src/mqtt_util.rs`, `src/settings_store.rs`, `src/telemetry/mod.rs` |
| HIL S3 telemetry reader (`telemetry_since` target) | `gateway-hil/src/cloud.rs` (`telemetry_since`) |
| ESP32 board specs (ESP32-S3R8, 8 MB PSRAM) & sdkconfig | `hardware/README.md`, `sdkconfig.defaults`, `platform.toml`, `partitions.csv` |
| Product `cloud/` Terraform & CI | `cloud/main.tf`, `cloud/README.md`, `.github/workflows/ci.yml` |
| Platform contract (`cloud/`, `web/`, cost rules, topics) | `../iot-device-sdk/PLATFORM.md` |
| Enforced `tflint` OPA policies (`units_capped` to extend) | `../iot-device-sdk/tflint/policies/cloud.rego` |
| Reference Go Lambda + Terraform product `cloud/` | `../esp32-display-vaktus-salat-rust/cloud/main.tf` |
| Reference Cognito, CloudFront Free plans, & Guard/Budgets | `../iot-platform-infra/portal.tf`, `../iot-platform-infra/cloudfront.tf`, `../iot-platform-infra/guard.tf`, `../iot-platform-infra/ssm.tf`, `../iot-platform-infra/lambda/ota_controller/admin.go`, `../iot-platform-infra/lambda/ota_controller/pricingplan.go` |
| Reference Web SPA toolchain | `../iot-platform-infra/portal/package.json` |
| Commit/PR attribution rule | `CLAUDE.md` (no AI attribution trailers in commits/PRs) |

---

## 6. Progress Tracker

- [x] **Phase 1:** Enable & verify 8 MB Octal PSRAM in `sdkconfig.defaults` *(hardware-verified: `8,579,232 B` free heap at boot)*; add `u32` wire tag aliases (`TagGroup.id`, `Sample.id`) + per-device `DeviceLimits` (`Reported.caps`), fix `enabled: false` validation/NVS persistence/re-enable lifecycle, extract `gateway-runtime` with **offline-PLC shadow flapping hysteresis** + **`512 KiB` PSRAM store-and-forward ring buffer & paced `PublishLimiter` drain**, fix host patches, add `gateway-host` (`preload_types()` + **`gateway-host browse` real-PLC tag discovery CLI**), Docker Compose + CI updates
- [x] **Phase 2:** Implement **`dt_ms` delta-encoded `json+gzip`** compressed telemetry (**`<= 3,700 B` Firehose-safe single-5KB default cap**), implement OPC UA absolute deadband (canonicalize `0.0` → `None`, numeric-only perf tags) + **hourly `max_silence_s` steady-tag checkpoint**, fix `reported.srv_publish_ms`, add `opcua-test-server` 250-tag perf profile + CSV/JSON export + HTTP control, run local 250-tag benchmark
- [x] **Phase 3:** Build `cloud/internal/ingest/` + `cloud/lambda/gateway_ingest/` + `cloud/lambda/gateway_api/` (Go, `UUIDv7` 16B tag identity + monotonic `u32` alias map, multi-tenant `(tenant_id, thing, slot)` gzipped DynamoDB schema with **`ETag`/`If-Match` `revision` optimistic locking**, retained bundle pruning, read-only `platform` shadow check, `$aws/rules/#` + shared `dt_ms`/`json+gzip` decoder, **`StartAfter`-cursored S3 reads & Presigned `GET` archive URLs**, golden tests) + `web/` (React 19 + TS + Vite, identity-preserving batch import + local PLC Auto-Browse, telemetry inspector + **zero-server browser `DecompressionStream`/DuckDB-Wasm historical trends**, telemetry-off banner), pass full 250-tag local E2E + Go/Web CI jobs
- [ ] **Phase 4:** Extend `iot-device-sdk` `cloud.rego` DynamoDB cap, `iot-platform-infra` Cognito + 3rd CloudFront Free-plan check PR, replace CloudWatch debug rule with `gateway_opcua_telemetry_ingest` → Firehose (**`300 s` prod default / `60 s` HIL buffer**) → `gateway-ingest` Lambda → S3 (+ strict CloudFront-origin S3 CORS/CSP for presigned client analytics) in `cloud/` Terraform (passing `tflint` with zero ignores), switch `gateway-hil` to `StartAfter` S3 verification, **owner-approved AWS cost estimate**, ESP32-S3R8 (PSRAM) 250-tag hardware verification & teardown
