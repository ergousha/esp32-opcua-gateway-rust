# cloud/

The gateway's own AWS resources, outside the platform's state (`iot-device-sdk`
`PLATFORM.md` §10). State: `products/gateway/cloud.tfstate` in the platform's
state bucket. Applied by the owner locally; CI checks formatting, validation,
`tflint` (with the platform's OPA policies), and Go unit tests.

## Resources

| Resource | Purpose |
|---|---|
| `gateway-configs` (DynamoDB) | `PAY_PER_REQUEST`, capped at 10 RRU / 25 WRU. Stores `CURRENT` (with `revision` ETag), `ALIASES` (`alias_u32 -> UUIDv7`), and the last 10 `VERSION#<06d>` snapshots (`tags_gz` compressed). |
| `gateway-api` (Lambda + `AWS_IAM` Function URL) | Go `provided.al2023` (128 MB) control API for the web SPA. Enforces `owner` / `viewer` roles from `/iot-platform/portal/auth`, writes `opcua` shadow and retained bundles, reads `platform` shadow read-only, and returns `StartAfter`-cursored S3 presigned URLs. |
| `gateway_opcua_telemetry_ingest` (IoT Rule) | Routes Basic Ingest (`$aws/rules/gateway_opcua_telemetry_ingest/<thing>`) and `dt/+/opcua` gzipped batches to Firehose (`killable = "true"`). \$0.00 idle while `platform` shadow `telemetry.enabled = false`. |
| `gateway-telemetry` (Firehose) + `gateway-ingest` (Lambda) | Transforms base64+gzip batches (`dt_ms` delta timestamps + `alias -> UUIDv7`) into Hive-partitioned `.ndjson.gz` objects (`telemetry/dt=YYYY-MM-DD/hr=HH/`). Buffers `300 s` by default (`-var firehose_buffer_interval_s=60` during HIL). |
| `gateway-telemetry-<account>` (S3) | Private bucket with 30-day lifecycle expiry (`var.telemetry_retention_days`) and strict CloudFront-origin `GET`/`HEAD` CORS for zero-server browser decompression. |
| `gateway-web-<account>` (S3) + CloudFront + Free Plan | Static SPA hosting using account CloudFront Free flat-rate plan slot **3 of 3** (`prevent_destroy = true`), OAC, CSP viewer-response function, and SSM `/iot-platform/products/gateway/web`. |

## Bootstrap & Deploy

> Complete the Section 1 AWS Cost Gate in `docs/LOCAL_E2E_AND_WEB_CONFIG_PLAN.md`
> before applying Terraform or enabling `desired.telemetry.enabled = true`.

1. Apply `iot-platform-infra` first (with default `gateway_web_origin = ""`) to
   publish `/iot-platform/portal/auth` and grant `gateway-api` Function URL IAM.
2. Apply `cloud/` here:
   ```sh
   cd cloud
   aws-vault exec <owner-profile> -- terraform init
   aws-vault exec <owner-profile> -- terraform apply
   ```
3. Register the created `web_url` (without trailing `/`) and `web_distribution_arn`
   in `iot-platform-infra` (`gateway_web_origin` and
   `product_cloudfront_distributions = { "gateway-web" = "<arn>" }`) and apply
   `iot-platform-infra` so Cognito creates `esp32-ztp-gateway-web` and
   `ota_controller` monitors the 3rd CloudFront Free plan hourly.
4. Re-apply `cloud/` so `s3://gateway-web-<account>/config.json` gets the new
   `clientId`, then deploy the SPA:
   ```sh
   aws-vault exec <owner-profile> -- ./scripts/web-deploy.sh
   ```
5. For an active `gateway-hil` run, temporarily lower Firehose buffering to 60 s
   and restore 300 s immediately after:
   ```sh
   aws-vault exec <owner-profile> -- terraform -chdir=cloud apply -var firehose_buffer_interval_s=60
   # ... run gateway-hil ...
   aws-vault exec <owner-profile> -- terraform -chdir=cloud apply
   ```
