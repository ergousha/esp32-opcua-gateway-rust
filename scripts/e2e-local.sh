#!/usr/bin/env bash
# End-to-end 250-tag local verification suite for Phase 3.
# Runs Mosquitto, opcua-test-server (250-tag perf profile), gateway-host,
# gateway-api (--local), and web (nginx SPA) in Docker Compose at $0 AWS cost.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

API_URL="${API_URL:-http://127.0.0.1:8080}"
WEB_URL="${WEB_URL:-http://127.0.0.1:3000}"
OPCUA_CTRL_URL="${OPCUA_CTRL_URL:-http://127.0.0.1:8090}"
METRICS_URL="${METRICS_URL:-http://127.0.0.1:8081/metrics}"
THING="${THING:-local-gw}"
KEEP_UP="${KEEP_UP:-0}"
SKIP_BUILD="${SKIP_BUILD:-0}"

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$TMP_DIR"
  if [[ "$KEEP_UP" != "1" ]]; then
    docker compose down -v >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

log() {
  printf '\n[%s] %s\n' "$(date +%H:%M:%S)" "$*"
}

wait_http() {
  local url="$1"
  local label="$2"
  local timeout="${3:-60}"
  local deadline=$((SECONDS + timeout))
  while (( SECONDS < deadline )); do
    if curl -fsS "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "ERROR: timed out waiting for $label ($url)" >&2
  docker compose logs --tail=60 >&2 || true
  return 1
}

wait_shadow_state() {
  local want_state="$1"
  local want_cfg_v="${2:-}"
  local want_applied="${3:-}"
  local timeout="${4:-90}"
  local deadline=$((SECONDS + timeout))
  while (( SECONDS < deadline )); do
    local body
    body="$(curl -fsS "$API_URL/api/things/$THING/config" 2>/dev/null || true)"
    if [[ -n "$body" ]]; then
      if python3 - "$body" "$want_state" "$want_cfg_v" "$want_applied" <<'PY'
import json, sys
doc = json.loads(sys.argv[1])
rep = doc.get("reported") or {}
want_state, want_v, want_app = sys.argv[2], sys.argv[3], sys.argv[4]
if rep.get("state") != want_state:
    sys.exit(1)
if want_v and str(rep.get("cfg_v")) != want_v:
    sys.exit(1)
if want_app and str(rep.get("applied")) != want_app:
    sys.exit(1)
sys.exit(0)
PY
      then
        return 0
      fi
    fi
    sleep 1
  done
  echo "ERROR: timed out waiting for state=$want_state cfg_v=$want_cfg_v applied=$want_applied" >&2
  curl -sS "$API_URL/api/things/$THING/config" | head -c 1000 >&2 || true
  echo "" >&2
  docker compose logs --tail=60 gateway-host gateway-api >&2 || true
  return 1
}

log "Step 0: Starting clean Docker Compose stack"
docker compose down -v >/dev/null 2>&1 || true
if [[ "$SKIP_BUILD" == "1" ]]; then
  docker compose up -d
else
  docker compose up -d --build
fi

wait_http "$API_URL/healthz" "gateway-api" 90
wait_http "$OPCUA_CTRL_URL/stats" "opcua-test-server control HTTP" 60
wait_http "$METRICS_URL" "gateway-host metrics" 60
wait_http "$WEB_URL/" "web SPA" 60
wait_http "$WEB_URL/api/things" "web nginx /api proxy" 30

log "Step 1: Verify local PLC auto-browse + 250-tag CSV export parity"
curl -fsS "$OPCUA_CTRL_URL/export-tags?format=csv" -o "$TMP_DIR/tags_250.csv"
curl -fsS -X POST "$API_URL/api/things/$THING/browse" \
  -H "Content-Type: application/json" \
  -d '{"endpoint":"opc.tcp://opcua-test-server:4855/ergousha/test","default_scan_ms":1000}' \
  -o "$TMP_DIR/browse.json"

python3 - "$TMP_DIR/tags_250.csv" "$TMP_DIR/browse.json" <<'PY'
import csv, json, sys
with open(sys.argv[1], newline="") as f:
    csv_rows = list(csv.DictReader(f))
assert len(csv_rows) == 250, f"expected 250 CSV rows, got {len(csv_rows)}"
for r in csv_rows:
    if r["data_type"] in ("Boolean", "String", "ByteString"):
        assert r["deadband"] == "", f"non-numeric tag had deadband: {r}"

with open(sys.argv[2]) as f:
    b = json.load(f)
assert b["count"] >= 250, f"browse returned {b['count']} tags, expected >= 250"
for t in b["tags"]:
    if t.get("data_type") in ("Boolean", "String", "ByteString"):
        assert not t.get("deadband"), f"browsed non-numeric tag had deadband: {t}"
print(f"OK: CSV export={len(csv_rows)} tags, PLC browse={b['count']} tags (non-numeric deadband clean)")
PY

log "Step 2: Import 250 tags, verify ETag optimistic lock (412), and deploy v1 via Basic Ingest"
ETAG0="$(curl -fsSI "$API_URL/api/things/$THING/config" | awk 'tolower($1)=="etag:"{gsub(/\r/,"",$2); print $2}')"
echo "Initial ETag: $ETAG0"

# Dry-run preview
curl -fsS -X POST "$API_URL/api/things/$THING/import?dry_run=true&mode=replace&format=csv" \
  -H "Content-Type: text/csv" \
  --data-binary "@$TMP_DIR/tags_250.csv" -o "$TMP_DIR/dry_run.json"
python3 - "$TMP_DIR/dry_run.json" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
assert not r.get("errors"), f"dry-run errors: {r.get('errors')}"
assert r["enabled_tags"] == 250, r
assert r["bundle_bytes"] < 10240, f"bundle too big: {r['bundle_bytes']}"
assert r["cost_estimate"]["firehose_units_per_batch"] == 1, r["cost_estimate"]
print(f"OK: dry-run 250 tags, bundle={r['bundle_bytes']} B, 1 Firehose unit")
PY

# Persist import with ETag0
IMPORT_HEADERS="$TMP_DIR/import.hdr"
curl -fsS -D "$IMPORT_HEADERS" -X POST "$API_URL/api/things/$THING/import?dry_run=false&mode=replace&format=csv" \
  -H "Content-Type: text/csv" \
  -H "If-Match: $ETAG0" \
  --data-binary "@$TMP_DIR/tags_250.csv" -o "$TMP_DIR/import_ok.json"
ETAG1="$(awk 'tolower($1)=="etag:"{gsub(/\r/,"",$2); print $2}' "$IMPORT_HEADERS")"
echo "Post-import ETag: $ETAG1"

# Verify stale ETag0 returns 412 Precondition Failed
STATUS_412="$(curl -sS -o /dev/null -w '%{http_code}' -X POST "$API_URL/api/things/$THING/deploy" -H "If-Match: $ETAG0")"
if [[ "$STATUS_412" != "412" ]]; then
  echo "ERROR: expected 412 on stale ETag, got $STATUS_412" >&2
  exit 1
fi
echo "OK: stale If-Match rejected with HTTP 412"

# Deploy v1 with Basic Ingest topic ($aws/rules/gateway_opcua_telemetry_ingest/local-gw)
DEPLOY1_HDR="$TMP_DIR/deploy1.hdr"
curl -fsS -D "$DEPLOY1_HDR" -X POST "$API_URL/api/things/$THING/deploy" \
  -H "If-Match: $ETAG1" -o "$TMP_DIR/deploy1.json"
ETAG2="$(awk 'tolower($1)=="etag:"{gsub(/\r/,"",$2); print $2}' "$DEPLOY1_HDR")"
python3 - "$TMP_DIR/deploy1.json" "$THING" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["version"] == 1, d
assert d["enabled_tags"] == 250, d
assert d["desired"]["telemetry"]["topic"] == f"$aws/rules/gateway_opcua_telemetry_ingest/{sys.argv[2]}", d["desired"]
print(f"OK: deployed v1 ({d['bundle_bytes']} B, sha256={d['sha256'][:12]}..., Basic Ingest)")
PY

log "Step 3: Wait for gateway-host running with 250/250 tags and verify gzip telemetry + archives"
wait_shadow_state "running" "1" "250" 90
python3 - "$(curl -fsS "$API_URL/api/things/$THING/config")" <<'PY'
import json, sys
rep = json.loads(sys.argv[1])["reported"]
assert rep["failed"] == 0, rep
assert rep["srv_publish_ms"] > 0, rep
print(f"OK: reported state=running cfg_v=1 applied=250 failed=0 srv_publish_ms={rep['srv_publish_ms']}")
PY

# Wait for at least one telemetry batch to arrive (min batch age is 10s).
DEADLINE=$((SECONDS + 45))
while (( SECONDS < DEADLINE )); do
  curl -fsS "$API_URL/api/things/$THING/telemetry?limit=200" -o "$TMP_DIR/tel1.json"
  if python3 - "$TMP_DIR/tel1.json" <<'PY'
import json, sys
t = json.load(open(sys.argv[1]))
if t["batches_total"] >= 1 and len(t["rows"]) > 0:
    b = t["recent_batches"][-1]
    assert b["cfg_v"] == 1, b
    assert b["wire_bytes"] <= 3700, f"wire_bytes {b['wire_bytes']} > 3700"
    assert b["firehose_record_bytes"] < 5120, f"firehose_record_bytes {b['firehose_record_bytes']} >= 5120"
    assert b["firehose_units"] == 1, b
    r = t["rows"][-1]
    assert r["tag_uuid"] and len(r["tag_uuid"]) == 36, f"missing UUIDv7 on enriched row: {r}"
    assert r["ts_ms"] > 1700000000000, r
    print(f"OK: telemetry batch wire={b['wire_bytes']} B raw={b['raw_bytes']} B ratio={b['compression_ratio']}x fh={b['firehose_record_bytes']} B (1u), rows={t['rows_total']}")
    sys.exit(0)
sys.exit(1)
PY
  then
    break
  fi
  sleep 2
done
if ! python3 -c "import json; d=json.load(open('$TMP_DIR/tel1.json')); assert d['batches_total']>=1"; then
  echo "ERROR: no telemetry batches received for v1" >&2
  exit 1
fi

# Verify local .ndjson.gz archive download + gunzip parity via BOTH direct API and nginx proxy (:3000 keeps port in URL)
curl -fsS "$WEB_URL/api/things/$THING/telemetry/archives" -o "$TMP_DIR/archives.json"
python3 - "$TMP_DIR/archives.json" "$WEB_URL" <<'PY'
import gzip, json, sys, urllib.request
a = json.load(open(sys.argv[1]))
assert len(a["archives"]) >= 1, a
url = a["archives"][-1]["url"]
assert url.startswith(sys.argv[2] + "/api/"), f"expected proxied archive URL preserving port ({sys.argv[2]}), got {url}"
raw_gz = urllib.request.urlopen(url).read()
assert raw_gz[:2] == b"\x1f\x8b", "archive is not gzip"
lines = [l for l in gzip.decompress(raw_gz).decode().splitlines() if l.strip()]
assert len(lines) >= 1
row = json.loads(lines[0])
assert row["tag_uuid"], row
print(f"OK: archive {a['archives'][-1]['key']} via nginx ({url}) gunzipped to {len(lines)} enriched NDJSON rows")
PY

log "Step 4: Deploy v2 (drop 50, edit 20, rename 1 keeping UUIDv7+alias, add 10) and v3 + verify retained v1 pruned"
curl -fsS "$API_URL/api/things/$THING/config" -o "$TMP_DIR/cfg_v1.json"
python3 - "$TMP_DIR/cfg_v1.json" "$TMP_DIR/cfg_v2.json" <<'PY'
import json, sys
doc = json.load(open(sys.argv[1]))
cfg = doc["config"]
tags = cfg["tags"]
assert len(tags) == 250
# Keep first 200 tags (drop 50).
kept = tags[:200]
# Change scan rate on 20 tags.
for i in range(20):
    kept[i]["scan_rate_ms"] = 2000
# Rename address on tag 1 while keeping its tag_uuid & alias (preserving tag 0 for /fault injection).
dropped_addr = tags[200]["address"]
kept_uuid = kept[1]["tag_uuid"]
kept_alias = kept[1]["alias"]
kept[1]["address"] = dropped_addr
# Keep deadband consistent with the target tag's data_type (omit if non-numeric).
kept[1]["data_type"] = tags[200].get("data_type", "")
kept[1]["deadband"] = tags[200].get("deadband")
# Add 10 new tags (also from dropped perf tags 201..210) with blank tag_uuid & alias=0 so next_alias increments cleanly past 250!
for j in range(10):
    src = tags[201 + j]
    kept.append({
        "tag_uuid": "",
        "alias": 0,
        "address": src["address"],
        "scan_rate_ms": src["scan_rate_ms"],
        "deadband": src.get("deadband"),
        "id_type": src.get("id_type", "s"),
        "data_type": src.get("data_type", ""),
        "label": src.get("label", ""),
        "unit": src.get("unit", ""),
        "description": src.get("description", ""),
        "enabled": True,
    })
cfg["tags"] = kept
json.dump(cfg, open(sys.argv[2], "w"))
print(f"Prepared v2 config: {len(kept)} tags, renamed alias={kept_alias} uuid={kept_uuid} -> {dropped_addr}")
PY

PUT2_HDR="$TMP_DIR/put2.hdr"
curl -fsS -D "$PUT2_HDR" -X PUT "$API_URL/api/things/$THING/config" \
  -H "Content-Type: application/json" \
  -H "If-Match: $ETAG2" \
  --data-binary "@$TMP_DIR/cfg_v2.json" -o "$TMP_DIR/put2.json"
ETAG3="$(awk 'tolower($1)=="etag:"{gsub(/\r/,"",$2); print $2}' "$PUT2_HDR")"

python3 - "$TMP_DIR/put2.json" <<'PY'
import json, sys
saved = json.load(open(sys.argv[1]))["config"]
assert len(saved["tags"]) == 210
# Verify new aliases started at 251 (never reused deleted 201..250).
new_aliases = [t["alias"] for t in saved["tags"][200:]]
assert new_aliases == list(range(251, 261)), f"expected monotonic aliases 251..260, got {new_aliases}"
assert saved["next_alias"] == 261
print("OK: monotonic aliases 251..260 allocated without reusing deleted aliases")
PY

DEPLOY2_HDR="$TMP_DIR/deploy2.hdr"
curl -fsS -D "$DEPLOY2_HDR" -X POST "$API_URL/api/things/$THING/deploy" \
  -H "If-Match: $ETAG3" -o "$TMP_DIR/deploy2.json"
ETAG4="$(awk 'tolower($1)=="etag:"{gsub(/\r/,"",$2); print $2}' "$DEPLOY2_HDR")"
wait_shadow_state "running" "2" "210" 90

# Deploy v3 (which must prune retained bundle v1 on Mosquitto).
DEPLOY3_HDR="$TMP_DIR/deploy3.hdr"
curl -fsS -D "$DEPLOY3_HDR" -X POST "$API_URL/api/things/$THING/deploy" \
  -H "If-Match: $ETAG4" -o "$TMP_DIR/deploy3.json"
ETAG5="$(awk 'tolower($1)=="etag:"{gsub(/\r/,"",$2); print $2}' "$DEPLOY3_HDR")"
wait_shadow_state "running" "3" "210" 90

# Check retained bundle v1 was cleared on Mosquitto while v3 is retained.
V1_RETAINED="$(docker compose exec -T mosquitto mosquitto_sub -h 127.0.0.1 -t "cmd/$THING/opcua/tags/v1" -W 2 -C 1 2>/dev/null || true)"
V3_RETAINED="$(docker compose exec -T mosquitto mosquitto_sub -h 127.0.0.1 -t "cmd/$THING/opcua/tags/v3" -W 3 -C 1 2>/dev/null || true)"
if [[ -n "$V1_RETAINED" ]]; then
  echo "ERROR: retained bundle v1 was NOT pruned: $V1_RETAINED" >&2
  exit 1
fi
if [[ -z "$V3_RETAINED" ]]; then
  echo "ERROR: retained bundle v3 missing on Mosquitto" >&2
  exit 1
fi
echo "OK: v3 live resync applied=210 and retained bundle v1 pruned from Mosquitto"

log "Step 5: Verify store-and-forward offline buffering + paced drain + fault injection"
REFUSED_BEFORE="$(python3 -c "import json,sys; print(json.loads(sys.argv[1])['limiter']['refused_total'])" "$(curl -fsS "$METRICS_URL")")"
docker compose stop mosquitto >/dev/null
sleep 14
METRICS_OFFLINE="$(curl -fsS "$METRICS_URL")"
python3 - "$METRICS_OFFLINE" <<'PY'
import json, sys
m = json.loads(sys.argv[1])
sf = m["store_forward"]
assert not m["mqtt_connected"], "expected mqtt_connected=false while mosquitto stopped"
assert sf["pending_batches"] >= 1 and sf["pending_bytes"] > 0, f"expected buffered batches: {sf}"
print(f"OK: offline store-and-forward buffered {sf['pending_batches']} batch(es), {sf['pending_bytes']} B")
PY

docker compose start mosquitto >/dev/null
sleep 8
METRICS_RECOVERED="$(curl -fsS "$METRICS_URL")"
python3 - "$METRICS_RECOVERED" "$REFUSED_BEFORE" <<'PY'
import json, sys
m = json.loads(sys.argv[1])
refused_before = int(sys.argv[2])
assert m["mqtt_connected"], "expected mqtt_connected=true after mosquitto restart"
assert m["limiter"]["refused_total"] == refused_before, f"paced drain exceeded limiter during reconnect: before={refused_before} after={m['limiter']}"
print(f"OK: reconnected with 0 new limiter refusals (published={m['store_forward']['published_batches']}, pending={m['store_forward']['pending_batches']})")
PY

# Inject OPC UA fault and verify BadDeviceFailure (0x808B0000 = 2156593152) reaches telemetry
curl -fsS -X POST "$OPCUA_CTRL_URL/fault" -H "Content-Type: application/json" -d '{"enabled":true}' >/dev/null
DEADLINE=$((SECONDS + 65))
FAULT_SEEN=0
while (( SECONDS < DEADLINE )); do
  curl -fsS "$API_URL/api/things/$THING/telemetry?limit=2000" -o "$TMP_DIR/tel_fault.json"
  if python3 - "$TMP_DIR/tel_fault.json" <<'PY'
import json, sys
t = json.load(open(sys.argv[1]))
bad = [r for r in t["rows"] if r.get("status", 0) == 2156593152]
if bad:
    print(f"OK: observed {len(bad)} BadDeviceFailure telemetry rows")
    sys.exit(0)
sys.exit(1)
PY
  then
    FAULT_SEEN=1
    break
  fi
  sleep 2
done
curl -fsS -X POST "$OPCUA_CTRL_URL/fault" -H "Content-Type: application/json" -d '{"enabled":false}' >/dev/null
if [[ "$FAULT_SEEN" != "1" ]]; then
  echo "ERROR: BadDeviceFailure status did not appear in telemetry" >&2
  exit 1
fi

log "Step 6: Verify disable -> idle -> container restart stays idle -> re-enable resumes running"
curl -fsS -X POST "$API_URL/api/things/$THING/disable" -H "If-Match: $ETAG5" -o "$TMP_DIR/disable.json"
ETAG6="$(python3 -c "import json; print(json.load(open('$TMP_DIR/disable.json'))['etag'])")"
wait_shadow_state "idle" "" "0" 30
echo "OK: gateway transitioned to idle on disable"

docker compose restart gateway-host >/dev/null
wait_http "$METRICS_URL" "gateway-host metrics after restart" 45
sleep 4
wait_shadow_state "idle" "" "0" 30
echo "OK: gateway-host booted directly into persisted idle state after restart"

curl -fsS -X POST "$API_URL/api/things/$THING/deploy" -H "If-Match: $ETAG6" -o "$TMP_DIR/deploy4.json"
wait_shadow_state "running" "4" "210" 90
echo "OK: re-enable deployed v4 and resumed running with 210 tags"

log "ALL PHASE 3 LOCAL E2E CHECKS PASSED!"
