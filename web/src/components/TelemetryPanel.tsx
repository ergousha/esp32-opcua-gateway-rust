import { useEffect, useMemo, useRef, useState } from "react";
import type { ApiClient } from "../api";
import type { ArchiveObject, EnrichedRow, TagConfig, TelemetrySnapshot } from "../types";
import { computeNumericStats, formatBytes, formatStatusHex } from "../utils";

const MAX_ARCHIVE_FILES_PER_LOAD = 200;
const ARCHIVE_FETCH_CONCURRENCY = 6;

interface TelemetryPanelProps {
  api: ApiClient;
  thing: string;
  tags: TagConfig[];
  telemetry: TelemetrySnapshot | null;
  onRefreshLive: () => void;
}

export function TelemetryPanel({ api, thing, tags, telemetry, onRefreshLive }: TelemetryPanelProps) {
  const [tab, setTab] = useState<"live" | "history">("live");
  const [hoursBack, setHoursBack] = useState(2);
  const [archives, setArchives] = useState<ArchiveObject[]>([]);
  const [loadedArchiveCount, setLoadedArchiveCount] = useState(0);
  const [loadedSpan, setLoadedSpan] = useState<{ fromMs: number; toMs: number } | null>(null);
  const [historyRows, setHistoryRows] = useState<EnrichedRow[]>([]);
  const [selectedAlias, setSelectedAlias] = useState<string>("all");
  const [loadingHistory, setLoadingHistory] = useState(false);
  const [historyErr, setHistoryErr] = useState<string | null>(null);

  const loadSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      loadSeqRef.current++;
    };
  }, []);

  const tagByAlias = useMemo(() => {
    const m = new Map<number, TagConfig>();
    for (const t of tags) {
      if (t.alias > 0) m.set(t.alias, t);
    }
    return m;
  }, [tags]);

  const loadHistory = async () => {
    const seq = ++loadSeqRef.current;
    setLoadingHistory(true);
    setHistoryErr(null);
    try {
      const to = new Date();
      const from = new Date(to.getTime() - hoursBack * 3600_000);
      const { archives: list } = await api.listArchives(thing, from.toISOString(), to.toISOString());
      if (!mountedRef.current || seq !== loadSeqRef.current) return;
      setArchives(list);

      // Load newest files in the selected range with bounded concurrency.
      const toLoad = list.length > MAX_ARCHIVE_FILES_PER_LOAD ? list.slice(-MAX_ARCHIVE_FILES_PER_LOAD) : list;
      const allRows: EnrichedRow[] = [];
      let nextIdx = 0;

      const worker = async () => {
        while (nextIdx < toLoad.length) {
          if (!mountedRef.current || seq !== loadSeqRef.current) return;
          const idx = nextIdx++;
          const obj = toLoad[idx];
          if (!obj) continue;
          const rows = await api.fetchAndGunzipArchive(obj.url);
          for (const r of rows) {
            if (r.thing === thing) allRows.push(r);
          }
        }
      };

      const workers = Array.from({ length: Math.min(ARCHIVE_FETCH_CONCURRENCY, Math.max(1, toLoad.length)) }, () => worker());
      await Promise.all(workers);

      if (!mountedRef.current || seq !== loadSeqRef.current) return;
      allRows.sort((a, b) => a.ts_ms - b.ts_ms);
      setHistoryRows(allRows);
      setLoadedArchiveCount(toLoad.length);
      if (allRows.length > 0) {
        const first = allRows[0];
        const last = allRows[allRows.length - 1];
        if (first && last) {
          setLoadedSpan({ fromMs: first.ts_ms, toMs: last.ts_ms });
        }
      } else {
        setLoadedSpan(null);
      }
    } catch (e) {
      if (mountedRef.current && seq === loadSeqRef.current) {
        setHistoryErr(e instanceof Error ? e.message : String(e));
      }
    } finally {
      if (mountedRef.current && seq === loadSeqRef.current) {
        setLoadingHistory(false);
      }
    }
  };

  const filteredHistory = useMemo(() => {
    if (selectedAlias === "all") return historyRows;
    const aliasNum = Number(selectedAlias);
    return historyRows.filter((r) => r.alias === aliasNum);
  }, [historyRows, selectedAlias]);

  const numericPoints = useMemo(() => {
    return filteredHistory
      .filter((r) => typeof r.value === "number" && Number.isFinite(r.value))
      .map((r) => ({ ts: r.ts_ms, val: r.value as number }));
  }, [filteredHistory]);

  const stats = useMemo(() => computeNumericStats(filteredHistory), [filteredHistory]);

  const chartPath = useMemo(() => {
    if (numericPoints.length < 2) return "";
    const w = 680;
    const h = 180;
    const pad = 16;
    const minT = numericPoints[0]?.ts ?? 0;
    const maxT = numericPoints[numericPoints.length - 1]?.ts ?? minT + 1;
    let minV = numericPoints[0]?.val ?? 0;
    let maxV = minV;
    for (const p of numericPoints) {
      if (p.val < minV) minV = p.val;
      if (p.val > maxV) maxV = p.val;
    }
    const spanT = Math.max(1, maxT - minT);
    const spanV = Math.max(1e-6, maxV - minV);
    return numericPoints
      .map((p, i) => {
        const x = pad + ((p.ts - minT) / spanT) * (w - pad * 2);
        const y = h - pad - ((p.val - minV) / spanV) * (h - pad * 2);
        return `${i === 0 ? "M" : "L"}${x.toFixed(1)},${y.toFixed(1)}`;
      })
      .join(" ");
  }, [numericPoints]);

  const truncatedHistory = archives.length > loadedArchiveCount && loadedArchiveCount > 0;

  return (
    <section className="card">
      <div className="section-header">
        <div className="tabs">
          <button type="button" className={`tab ${tab === "live" ? "tab-active" : ""}`} onClick={() => setTab("live")}>
            Live Telemetry Inspector
          </button>
          <button type="button" className={`tab ${tab === "history" ? "tab-active" : ""}`} onClick={() => setTab("history")}>
            Historical Trends (Zero-Server Gunzip)
          </button>
        </div>
        {tab === "live" ? (
          <button type="button" className="btn btn-secondary btn-sm" onClick={onRefreshLive}>
            Refresh Telemetry
          </button>
        ) : (
          <div className="row-actions">
            <select value={hoursBack} onChange={(e) => setHoursBack(Number(e.target.value))}>
              <option value={1}>Last 1 hour</option>
              <option value={2}>Last 2 hours</option>
              <option value={6}>Last 6 hours</option>
              <option value={24}>Last 24 hours</option>
            </select>
            <button type="button" className="btn btn-primary btn-sm" disabled={loadingHistory} onClick={loadHistory}>
              {loadingHistory ? "Decompressing..." : "Load & Gunzip Archives"}
            </button>
          </div>
        )}
      </div>

      {tab === "live" ? (
        <>
          <div className="kpi-grid">
            <div className="kpi">
              <span className="kpi-label">Batches Total / Min</span>
              <strong>
                {telemetry?.batches_total ?? 0} ({telemetry?.batches_per_min ?? 0}/min)
              </strong>
            </div>
            <div className="kpi">
              <span className="kpi-label">Wire / Raw Rate</span>
              <strong>
                {telemetry?.wire_kb_per_min ?? 0} / {telemetry?.raw_kb_per_min ?? 0} KB/min
              </strong>
            </div>
            <div className="kpi">
              <span className="kpi-label">Gzip Compression Ratio</span>
              <strong>{telemetry?.avg_compression_ratio ?? 0}&times;</strong>
            </div>
            <div className="kpi">
              <span className="kpi-label">Enriched Rows</span>
              <strong>{telemetry?.rows_total ?? 0}</strong>
            </div>
          </div>

          {telemetry && telemetry.recent_batches.length > 0 && (
            <>
              <h4>Recent Gzip Batches</h4>
              <div className="table-wrap">
                <table className="data-table">
                  <thead>
                    <tr>
                      <th>Topic</th>
                      <th>Ver</th>
                      <th>Rows</th>
                      <th>Wire B</th>
                      <th>Raw B</th>
                      <th>Ratio</th>
                      <th>Firehose B / Units</th>
                    </tr>
                  </thead>
                  <tbody>
                    {[...telemetry.recent_batches]
                      .reverse()
                      .slice(0, 10)
                      .map((b, i) => (
                        <tr key={`${b.rx_ts_ms}-${i}`}>
                          <td className="mono">{b.topic}</td>
                          <td className="mono">v{b.cfg_v}</td>
                          <td>{b.row_count}</td>
                          <td>{b.wire_bytes}</td>
                          <td>{b.raw_bytes}</td>
                          <td>{b.compression_ratio}&times;</td>
                          <td>
                            {b.firehose_record_bytes} B{" "}
                            <span className={`badge ${b.firehose_units <= 1 ? "badge-ok" : "badge-warn"}`}>
                              {b.firehose_units}u
                            </span>
                          </td>
                        </tr>
                      ))}
                  </tbody>
                </table>
              </div>
            </>
          )}

          <h4>Recent Samples (Alias &rarr; Tag UUID &amp; Address)</h4>
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>Source Time</th>
                  <th>Alias</th>
                  <th>Address / Label</th>
                  <th>Tag UUID</th>
                  <th>Value</th>
                  <th>Status</th>
                </tr>
              </thead>
              <tbody>
                {!telemetry || telemetry.rows.length === 0 ? (
                  <tr>
                    <td colSpan={6} className="empty-cell">
                      No telemetry received yet. Deploy a config with telemetry enabled and click Refresh.
                    </td>
                  </tr>
                ) : (
                  [...telemetry.rows]
                    .reverse()
                    .slice(0, 50)
                    .map((r, i) => {
                      const meta = tagByAlias.get(r.alias);
                      return (
                        <tr key={`${r.ts_ms}-${r.alias}-${i}`}>
                          <td className="mono">{new Date(r.ts_ms).toISOString().slice(11, 23)}Z</td>
                          <td className="mono">#{r.alias}</td>
                          <td>
                            <strong>{meta?.address ?? `alias:${r.alias}`}</strong>
                            {meta?.label ? <span className="muted"> ({meta.label})</span> : null}
                          </td>
                          <td className="mono">{r.tag_uuid ? `${r.tag_uuid.slice(0, 13)}…` : "—"}</td>
                          <td className="mono">
                            {JSON.stringify(r.value)}
                            {meta?.unit ? ` ${meta.unit}` : ""}
                          </td>
                          <td className="mono">{formatStatusHex(r.status)}</td>
                        </tr>
                      );
                    })
                )}
              </tbody>
            </table>
          </div>
        </>
      ) : (
        <>
          <p className="muted">
            Fetches <code>.ndjson.gz</code> archive URLs and decompresses directly in your browser using{" "}
            <code>DecompressionStream(&apos;gzip&apos;)</code> ($0 Lambda decompression, $0 Athena).
          </p>
          {historyErr && <div className="banner banner-error">{historyErr}</div>}

          {truncatedHistory && (
            <div className="banner banner-warn">
              Loaded the newest {loadedArchiveCount} of {archives.length} archive files in the selected range (capped at{" "}
              {MAX_ARCHIVE_FILES_PER_LOAD} files per browser fetch).
              {loadedSpan
                ? ` Covered window: ${new Date(loadedSpan.fromMs).toISOString()} to ${new Date(loadedSpan.toMs).toISOString()}.`
                : ""}
            </div>
          )}

          <div className="toolbar">
            <label className="inline-check">
              <span>Filter Tag:</span>
              <select value={selectedAlias} onChange={(e) => setSelectedAlias(e.target.value)}>
                <option value="all">All tags ({historyRows.length} rows)</option>
                {tags
                  .filter((t) => t.alias > 0)
                  .map((t) => (
                    <option key={t.alias} value={String(t.alias)}>
                      #{t.alias} {t.address} {t.label ? `(${t.label})` : ""}
                    </option>
                  ))}
              </select>
            </label>
            <span className="muted">
              Loaded {loadedArchiveCount} / {archives.length} archive files (
              {formatBytes(archives.reduce((acc, a) => acc + a.size, 0))})
              {loadedSpan
                ? ` · ${new Date(loadedSpan.fromMs).toISOString().slice(11, 19)}Z–${new Date(loadedSpan.toMs).toISOString().slice(11, 19)}Z`
                : ""}
            </span>
          </div>

          {stats && (
            <div className="kpi-grid">
              <div className="kpi">
                <span className="kpi-label">Points</span>
                <strong>{stats.count}</strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">Min</span>
                <strong>{stats.min.toFixed(3)}</strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">Avg</span>
                <strong>{stats.avg.toFixed(3)}</strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">Max</span>
                <strong>{stats.max.toFixed(3)}</strong>
              </div>
              <div className="kpi">
                <span className="kpi-label">Latest</span>
                <strong>{stats.latest.toFixed(3)}</strong>
              </div>
            </div>
          )}

          {chartPath ? (
            <div className="chart-box">
              <svg viewBox="0 0 680 180" className="trend-svg" role="img" aria-label="Historical tag trend chart">
                <path d={chartPath} fill="none" stroke="currentColor" strokeWidth="2" />
              </svg>
            </div>
          ) : (
            <p className="muted">
              Click <strong>Load &amp; Gunzip Archives</strong> and choose a numeric tag to plot its trend.
            </p>
          )}
        </>
      )}
    </section>
  );
}
