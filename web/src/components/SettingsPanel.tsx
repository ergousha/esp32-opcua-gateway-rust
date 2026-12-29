import type { GatewayConfig } from "../types";
import { basicIngestTopic, DEFAULT_BATCH_MAX_BYTES, firehoseRecordBytes, firehoseUnits, standardMqttTopic } from "../utils";

interface SettingsPanelProps {
  config: GatewayConfig;
  readOnly: boolean;
  onChange: (next: GatewayConfig) => void;
}

export function SettingsPanel({ config, readOnly, onChange }: SettingsPanelProps) {
  const { instance, telemetry } = config;
  const fhRecord = firehoseRecordBytes(Math.min(telemetry.batch_max_bytes, 5000), config.thing.length);
  const fhUnits = firehoseUnits(Math.min(telemetry.batch_max_bytes, 5000), config.thing.length);
  const exceedsSingleUnit = telemetry.batch_max_bytes > DEFAULT_BATCH_MAX_BYTES;
  const isBasicIngest = telemetry.topic.startsWith("$aws/rules/gateway_");

  const updateInstance = (patch: Partial<GatewayConfig["instance"]>) => {
    onChange({ ...config, instance: { ...instance, ...patch } });
  };

  const updateTelemetry = (patch: Partial<GatewayConfig["telemetry"]>) => {
    onChange({ ...config, telemetry: { ...telemetry, ...patch } });
  };

  return (
    <div className="grid-2">
      <section className="card">
        <h3>OPC UA Connection</h3>
        <p className="muted">
          Subscription publishing interval is driven 1:1 by each tag&apos;s <code>scan_rate_ms</code>.
        </p>

        <label className="field">
          <span>Endpoint URL</span>
          <input
            type="text"
            value={instance.endpoint}
            disabled={readOnly}
            placeholder="opc.tcp://192.168.1.50:4840"
            onChange={(e) => updateInstance({ endpoint: e.target.value })}
          />
        </label>

        <div className="grid-3">
          <label className="field">
            <span>Default NS</span>
            <input
              type="number"
              min={0}
              max={65535}
              value={instance.ns}
              disabled={readOnly}
              onChange={(e) => updateInstance({ ns: Number(e.target.value) })}
            />
          </label>
          <label className="field">
            <span>Default ID Type</span>
            <select
              value={instance.id_type}
              disabled={readOnly}
              onChange={(e) => updateInstance({ id_type: e.target.value as GatewayConfig["instance"]["id_type"] })}
            >
              <option value="s">s (String)</option>
              <option value="i">i (Numeric)</option>
              <option value="g">g (GUID)</option>
              <option value="b">b (Base64)</option>
            </select>
          </label>
          <label className="field">
            <span>Security</span>
            <input type="text" value="None / None" disabled />
          </label>
        </div>

        <label className="field">
          <span>Namespace URI (optional, overrides NS when server matches)</span>
          <input
            type="text"
            value={instance.ns_uri ?? ""}
            disabled={readOnly}
            placeholder="urn:example:opcua"
            onChange={(e) => updateInstance({ ns_uri: e.target.value || undefined })}
          />
        </label>

        <div className="grid-2">
          <label className="field">
            <span>Session Timeout (ms)</span>
            <input
              type="number"
              min={10000}
              max={600000}
              step={1000}
              value={instance.session_timeout_ms}
              disabled={readOnly}
              onChange={(e) => updateInstance({ session_timeout_ms: Number(e.target.value) })}
            />
          </label>
          <label className="field">
            <span>Keepalive (ms)</span>
            <input
              type="number"
              min={1000}
              max={60000}
              step={1000}
              value={instance.keepalive_ms}
              disabled={readOnly}
              onChange={(e) => updateInstance({ keepalive_ms: Number(e.target.value) })}
            />
          </label>
        </div>
      </section>

      <section className="card">
        <h3>Telemetry Batching &amp; Cost Controls</h3>
        <p className="muted">
          Single wire format: <code>dt_ms</code> delta-encoded <code>json+gzip</code>. Basic Ingest avoids the $1.00/1M messaging
          fee and double-counting in platform guards.
        </p>

        <label className="field">
          <span>MQTT Telemetry Topic</span>
          <input
            type="text"
            value={telemetry.topic}
            disabled={readOnly}
            onChange={(e) => updateTelemetry({ topic: e.target.value })}
          />
        </label>

        <div className="row-actions">
          <button
            type="button"
            className={`btn btn-sm ${isBasicIngest ? "btn-primary" : "btn-secondary"}`}
            disabled={readOnly}
            onClick={() => updateTelemetry({ topic: basicIngestTopic(config.thing) })}
          >
            Basic Ingest (Recommended)
          </button>
          <button
            type="button"
            className={`btn btn-sm ${!isBasicIngest ? "btn-primary" : "btn-secondary"}`}
            disabled={readOnly}
            onClick={() => updateTelemetry({ topic: standardMqttTopic(config.thing) })}
          >
            Standard dt/{config.thing}/opcua
          </button>
        </div>

        <div className="grid-2">
          <label className="field">
            <span>Max Wire Bytes (default 3,700 B)</span>
            <input
              type="number"
              min={512}
              max={5000}
              step={100}
              value={telemetry.batch_max_bytes}
              disabled={readOnly}
              onChange={(e) => updateTelemetry({ batch_max_bytes: Number(e.target.value) })}
            />
          </label>
          <label className="field">
            <span>Max Batch Age (ms, min effective 10,000)</span>
            <input
              type="number"
              min={1000}
              max={60000}
              step={1000}
              value={telemetry.batch_max_age_ms}
              disabled={readOnly}
              onChange={(e) => updateTelemetry({ batch_max_age_ms: Number(e.target.value) })}
            />
          </label>
        </div>

        <div className="grid-3">
          <label className="field">
            <span>Max Items / Batch</span>
            <input
              type="number"
              min={1}
              max={2000}
              value={telemetry.batch_max_items}
              disabled={readOnly}
              onChange={(e) => updateTelemetry({ batch_max_items: Number(e.target.value) })}
            />
          </label>
          <label className="field">
            <span>Steady Checkpoint (s)</span>
            <input
              type="number"
              min={0}
              max={86400}
              step={300}
              value={telemetry.max_silence_s}
              disabled={readOnly}
              onChange={(e) => updateTelemetry({ max_silence_s: Number(e.target.value) })}
            />
          </label>
          <label className="field">
            <span>MQTT QoS</span>
            <select value={telemetry.qos} disabled={readOnly} onChange={(e) => updateTelemetry({ qos: Number(e.target.value) })}>
              <option value={1}>QoS 1</option>
              <option value={0}>QoS 0</option>
            </select>
          </label>
        </div>

        <div className={`hint-box ${exceedsSingleUnit ? "hint-warn" : "hint-ok"}`}>
          {exceedsSingleUnit ? (
            <>
              <strong>2× Firehose unit warning:</strong> {telemetry.batch_max_bytes} B gzip expands to ~{fhRecord} B Base64+JSON (
              {fhUnits}× 5 KB Firehose units). Keep &le; 3,700 B to stay inside 1 Firehose 5 KB unit.
            </>
          ) : (
            <>
              <strong>Firehose-aligned:</strong> {telemetry.batch_max_bytes} B wire &rarr; ~{fhRecord} B Base64+JSON (&lt; 5,120 B
              = <strong>1 Firehose 5 KB unit</strong>).
            </>
          )}
        </div>
      </section>
    </div>
  );
}
