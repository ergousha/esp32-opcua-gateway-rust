import { useState } from "react";
import type { ApiClient } from "../api";
import type { ImportResult } from "../types";
import { formatBytes } from "../utils";

interface ImportModalProps {
  api: ApiClient;
  thing: string;
  mode: "local" | "aws";
  defaultEndpoint: string;
  etag: string;
  onClose: () => void;
  onApplied: (newEtag: string, deployImmediately: boolean) => void;
}

interface BrowseWarning {
  truncated: boolean;
  visitedNodes: number;
  failedNodes: number;
}

export function ImportModal({ api, thing, mode, defaultEndpoint, etag, onClose, onApplied }: ImportModalProps) {
  const [rawText, setRawText] = useState("");
  const [format, setFormat] = useState<"csv" | "json" | "">("");
  const [importMode, setImportMode] = useState<"merge" | "replace">("merge");
  const [browseEndpoint, setBrowseEndpoint] = useState(defaultEndpoint || "opc.tcp://opcua-test-server:4855/ergousha/test");
  const [browseWarning, setBrowseWarning] = useState<BrowseWarning | null>(null);
  const [browseSuggestions, setBrowseSuggestions] = useState(false);
  const [confirmIncompleteReplace, setConfirmIncompleteReplace] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [preview, setPreview] = useState<ImportResult | null>(null);

  const runDryRun = async (text = rawText, fmt = format, m = importMode, preserveExisting = browseSuggestions) => {
    if (!text.trim()) {
      setError("Paste CSV/JSON, upload a file, or browse a local PLC first.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const res = await api.importDryRun(thing, text, fmt, m, preserveExisting);
      setPreview(res);
    } catch (e) {
      setPreview(null);
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleFile = async (file: File | undefined) => {
    if (!file) return;
    const text = await file.text();
    const fmt = file.name.toLowerCase().endsWith(".json") ? "json" : "csv";
    const looksLikeBrowseCsv = fmt === "csv" && text.split(/\r?\n/, 1)[0]?.toLowerCase().includes("namespace_index");
    setRawText(text);
    setFormat(fmt);
    setBrowseWarning(null);
    setBrowseSuggestions(Boolean(looksLikeBrowseCsv));
    setConfirmIncompleteReplace(false);
    setPreview(null);
    await runDryRun(text, fmt, importMode, Boolean(looksLikeBrowseCsv));
  };

  const handleBrowse = async () => {
    setBusy(true);
    setError(null);
    setPreview(null);
    setConfirmIncompleteReplace(false);
    try {
      const res = await api.browsePlc(thing, { endpoint: browseEndpoint, default_scan_ms: 1000 });
      const incomplete = res.truncated || res.failed_nodes > 0;
      const nextMode = incomplete ? "merge" : importMode;
      if (incomplete) {
        setImportMode("merge");
        setBrowseWarning({
          truncated: res.truncated,
          visitedNodes: res.visited_nodes,
          failedNodes: res.failed_nodes,
        });
      } else {
        setBrowseWarning(null);
      }
      setBrowseSuggestions(true);
      const jsonText = JSON.stringify(res.tags, null, 2);
      setRawText(jsonText);
      setFormat("json");
      const dry = await api.importDryRun(thing, jsonText, "json", nextMode, true);
      setPreview(dry);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleApply = async (deployAfter: boolean) => {
    setBusy(true);
    setError(null);
    try {
      const res = await api.importApply(thing, rawText, format, importMode, etag, browseSuggestions);
      onApplied(res.etag, deployAfter);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const hasErrors = (preview?.errors?.length ?? 0) > 0;
  const blockedByIncompleteBrowse = browseWarning !== null && importMode === "replace" && !confirmIncompleteReplace;

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-label="Import or Browse Tags">
      <div className="modal">
        <div className="section-header">
          <h3>Batch Import &amp; PLC Auto-Browse</h3>
          <button type="button" className="btn btn-secondary btn-sm" onClick={onClose}>
            Close
          </button>
        </div>

        {mode === "local" && (
          <div className="browse-bar">
            <input
              type="text"
              value={browseEndpoint}
              onChange={(e) => setBrowseEndpoint(e.target.value)}
              placeholder="opc.tcp://opcua-test-server:4855/ergousha/test"
            />
            <button type="button" className="btn btn-primary btn-sm" disabled={busy} onClick={handleBrowse}>
              {busy ? "Browsing..." : "Browse Local PLC"}
            </button>
          </div>
        )}

        {browseWarning && (
          <div className="banner banner-warn" role="alert">
            <div>
              <strong>Incomplete PLC browse:</strong> visited {browseWarning.visitedNodes} nodes
              {browseWarning.truncated ? ", truncated at max_nodes limit" : ""}
              {browseWarning.failedNodes > 0 ? `, ${browseWarning.failedNodes} node(s) failed to browse` : ""}. Mode switched to{" "}
              <strong>Merge</strong> to avoid deleting tags under unbrowsed folders.
              {importMode === "replace" && (
                <label className="inline-check">
                  <input
                    type="checkbox"
                    checked={confirmIncompleteReplace}
                    onChange={(e) => setConfirmIncompleteReplace(e.target.checked)}
                  />
                  I understand Replace may remove tags omitted from this incomplete browse
                </label>
              )}
            </div>
          </div>
        )}

        <div className="toolbar">
          <input type="file" accept=".csv,.json,text/csv,application/json" onChange={(e) => handleFile(e.target.files?.[0])} />
          <select
            value={importMode}
            onChange={(e) => {
              const nextMode = e.target.value as "merge" | "replace";
              setImportMode(nextMode);
              // Invalidate stale preview whenever mode changes so operator must re-validate.
              setPreview(null);
            }}
          >
            <option value="merge">Merge into existing tags (preserve untouched tags)</option>
            <option value="replace">Replace tag list (preserve matching UUIDs/addresses)</option>
          </select>
          <button type="button" className="btn btn-secondary btn-sm" disabled={busy} onClick={() => runDryRun()}>
            Validate Preview
          </button>
          <label className="inline-check">
            <input
              type="checkbox"
              checked={browseSuggestions}
              onChange={(e) => {
                setBrowseSuggestions(e.target.checked);
                setPreview(null);
              }}
            />
            Keep existing tag settings (browse/discovery suggestions)
          </label>
        </div>

        <textarea
          className="import-textarea mono"
          rows={8}
          placeholder="Paste CSV (tag_uuid,address,scan_rate_ms,deadband,id_type,data_type,label,unit,description) or JSON array..."
          value={rawText}
          onChange={(e) => {
            setRawText(e.target.value);
            setFormat("");
            setBrowseWarning(null);
            setConfirmIncompleteReplace(false);
            // Invalidate stale preview whenever text changes.
            setPreview(null);
          }}
        />

        {error && <div className="banner banner-error">{error}</div>}

        {preview && (
          <div className="preview-box">
            <div className="kpi-grid">
              <div className="kpi">
                <span className="kpi-label">Tags</span>
                <strong>
                  {preview.enabled_tags} / {preview.max_tags}
                </strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">Wire Bundle Size</span>
                <strong>
                  {formatBytes(preview.bundle_bytes)} / {formatBytes(preview.max_bundle_bytes)}
                </strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">New / Preserved</span>
                <strong>
                  +{preview.new_tags} / {preview.preserved_by_uuid + preview.preserved_by_address}
                </strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">Removed Tags</span>
                <strong>{preview.removed_tags}</strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">Scan Subscriptions</span>
                <strong>{preview.distinct_scan_rates}</strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">Est. Firehose Units</span>
                <strong>
                  {preview.cost_estimate.firehose_units_per_batch}&times; 5KB ({preview.cost_estimate.est_batches_per_min}/min)
                </strong>
              </div>
            </div>

            {preview.warnings && preview.warnings.length > 0 && (
              <div className="banner banner-warn">
                <ul>
                  {preview.warnings.slice(0, 8).map((w) => (
                    <li key={w}>{w}</li>
                  ))}
                </ul>
              </div>
            )}

            {preview.errors && preview.errors.length > 0 && (
              <div className="banner banner-error">
                <ul>
                  {preview.errors.slice(0, 10).map((e, i) => (
                    <li key={`${e.row}-${i}`}>
                      {e.row > 0 ? `Row ${e.row}` : "Validation"}
                      {e.address ? ` (${e.address})` : ""}: {e.message}
                    </li>
                  ))}
                </ul>
              </div>
            )}
          </div>
        )}

        <div className="modal-footer">
          <button type="button" className="btn btn-secondary" onClick={onClose}>
            Cancel
          </button>
          <button
            type="button"
            className="btn btn-secondary"
            disabled={busy || !preview || hasErrors || blockedByIncompleteBrowse}
            onClick={() => handleApply(false)}
          >
            Save Draft
          </button>
          <button
            type="button"
            className="btn btn-primary"
            disabled={busy || !preview || hasErrors || blockedByIncompleteBrowse}
            onClick={() => handleApply(true)}
          >
            Save &amp; Deploy
          </button>
        </div>
      </div>
    </div>
  );
}
