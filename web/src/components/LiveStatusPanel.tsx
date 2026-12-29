import type { CompilePreview, DeviceLimits, ReportedShadow, VersionSummary } from "../types";
import { formatBytes, formatStatusHex } from "../utils";

interface LiveStatusPanelProps {
  reported?: ReportedShadow | null;
  limits: DeviceLimits;
  preview?: CompilePreview | null;
  compileError?: string;
  versions: VersionSummary[];
  readOnly: boolean;
  autoRefresh: boolean;
  onToggleAutoRefresh: (next: boolean) => void;
  onRefresh: () => void;
  onRollback: (version: number) => void;
  onDisable: () => void;
}

export function LiveStatusPanel({
  reported,
  limits,
  preview,
  compileError,
  versions,
  readOnly,
  autoRefresh,
  onToggleAutoRefresh,
  onRefresh,
  onRollback,
  onDisable,
}: LiveStatusPanelProps) {
  const state = reported?.state ?? "unknown";
  const badgeClass =
    state === "running" ? "badge-ok" : state === "error" ? "badge-error" : state === "idle" ? "badge-muted" : "badge-warn";

  return (
    <div className="grid-2">
      <section className="card">
        <div className="section-header">
          <div>
            <h3>
              Live Gateway Shadow <span className={`badge ${badgeClass}`}>{state}</span>
            </h3>
            <p className="muted">
              Firmware {reported?.fw ?? "—"} &middot; Caps {limits.max_tags} tags / {formatBytes(limits.max_bundle_bytes)}
            </p>
          </div>
          <div className="row-actions">
            <label className="inline-check">
              <input type="checkbox" checked={autoRefresh} onChange={(e) => onToggleAutoRefresh(e.target.checked)} />
              Auto (30s visible)
            </label>
            <button type="button" className="btn btn-secondary btn-sm" onClick={onRefresh}>
              Refresh
            </button>
            {!readOnly && (
              <button type="button" className="btn btn-danger btn-sm" onClick={onDisable}>
                Disable Gateway
              </button>
            )}
          </div>
        </div>

        <div className="kpi-grid">
          <div className="kpi">
            <span className="kpi-label">Applied Version</span>
            <strong>v{reported?.cfg_v ?? 0}</strong>
          </div>
          <div className="kpi">
            <span className="kpi-label">Applied / Failed</span>
            <strong>
              {reported?.applied ?? 0} / {reported?.failed ?? 0}
            </strong>
          </div>
          <div className="kpi">
            <span className="kpi-label">Server Publish</span>
            <strong>{reported?.srv_publish_ms ?? 0} ms</strong>
          </div>
          <div className="kpi">
            <span className="kpi-label">Dropped / Coalesced</span>
            <strong>
              {reported?.dropped ?? 0} / {reported?.coalesced ?? 0}
            </strong>
          </div>
          <div className="kpi">
            <span className="kpi-label">Free Heap</span>
            <strong>{reported ? formatBytes(reported.free_heap) : "—"}</strong>
          </div>
          <div className="kpi">
            <span className="kpi-label">Uptime</span>
            <strong>{reported ? `${reported.uptime_s} s` : "—"}</strong>
          </div>
        </div>

        {reported?.last_error && (
          <div className="banner banner-error">
            <strong>Last Error:</strong> {reported.last_error}
          </div>
        )}

        {reported?.failed_sample && reported.failed_sample.length > 0 && (
          <div className="failed-list">
            <h4>Failed Tag Sample</h4>
            <ul>
              {reported.failed_sample.map((f) => (
                <li key={`${f.id}-${f.a}`} className="mono">
                  #{f.id} {f.a} &rarr; {formatStatusHex(f.s)}
                </li>
              ))}
            </ul>
          </div>
        )}
      </section>

      <section className="card">
        <h3>Bundle Preview &amp; Version History</h3>
        {compileError ? (
          <div className="banner banner-warn">{compileError}</div>
        ) : preview ? (
          <div className="kpi-grid">
            <div className="kpi">
              <span className="kpi-label">Next Bundle Size</span>
              <strong>
                {formatBytes(preview.bundle_bytes)} / {formatBytes(limits.max_bundle_bytes)}
              </strong>
            </div>
            <div className="kpi">
              <span className="kpi-label">Groups / Subscriptions</span>
              <strong>
                {preview.group_count} / {preview.cost_estimate.distinct_scan_rates}
              </strong>
            </div>
            <div className="kpi">
              <span className="kpi-label">SHA-256</span>
              <strong className="mono">{preview.sha256.slice(0, 12)}&hellip;</strong>
            </div>
          </div>
        ) : (
          <p className="muted">Add or import tags to preview compiled bundle size.</p>
        )}

        <h4>Deployed Versions (Last 10)</h4>
        {versions.length === 0 ? (
          <p className="muted">No deployments yet.</p>
        ) : (
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>Ver</th>
                  <th>Tags</th>
                  <th>Size</th>
                  <th>Deployed</th>
                  {!readOnly && <th />}
                </tr>
              </thead>
              <tbody>
                {versions.map((v) => (
                  <tr key={v.version}>
                    <td className="mono">v{v.version}</td>
                    <td>{v.tag_count}</td>
                    <td>{formatBytes(v.bundle_bytes)}</td>
                    <td className="mono">{v.deployed_at.replace("T", " ").slice(0, 19)}Z</td>
                    {!readOnly && (
                      <td>
                        <button type="button" className="btn btn-secondary btn-xs" onClick={() => onRollback(v.version)}>
                          Rollback &amp; Deploy
                        </button>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>
    </div>
  );
}
