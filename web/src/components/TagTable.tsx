import { useId, useMemo, useState } from "react";
import type { DeviceLimits, TagConfig } from "../types";
import { isNonNumericDataType } from "../utils";

const SCAN_PRESETS = [250, 1000, 5000, 10000, 60000];

interface TagTableProps {
  tags: TagConfig[];
  limits: DeviceLimits;
  readOnly: boolean;
  onChange: (nextTags: TagConfig[]) => void;
  onOpenImport: () => void;
  onExport: (format: "csv" | "json") => void;
}

export function TagTable({ tags, limits, readOnly, onChange, onOpenImport, onExport }: TagTableProps) {
  const presetsId = useId();
  const [search, setSearch] = useState("");
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [bulkScan, setBulkScan] = useState("1000");
  const [bulkDeadband, setBulkDeadband] = useState("");
  const [copiedUuid, setCopiedUuid] = useState<string | null>(null);

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return tags.map((tag, index) => ({ tag, index }));
    return tags
      .map((tag, index) => ({ tag, index }))
      .filter(({ tag }) => {
        return (
          tag.address.toLowerCase().includes(q) ||
          tag.tag_uuid.toLowerCase().includes(q) ||
          String(tag.alias).includes(q) ||
          (tag.label ?? "").toLowerCase().includes(q) ||
          (tag.data_type ?? "").toLowerCase().includes(q)
        );
      });
  }, [tags, search]);

  const enabledCount = useMemo(() => tags.filter((t) => t.enabled).length, [tags]);

  const updateTag = (index: number, patch: Partial<TagConfig>) => {
    const next = tags.map((t, i) => (i === index ? { ...t, ...patch } : t));
    onChange(next);
  };

  const addTag = () => {
    const next: TagConfig = {
      tag_uuid: "",
      alias: 0,
      address: `Tag_${tags.length + 1}`,
      scan_rate_ms: 1000,
      deadband: null,
      id_type: "",
      data_type: "Double",
      label: "",
      unit: "",
      description: "",
      enabled: true,
    };
    onChange([...tags, next]);
  };

  const removeTag = (index: number) => {
    const removed = tags[index];
    onChange(tags.filter((_, i) => i !== index));
    if (removed?.tag_uuid) {
      setSelected((prev) => {
        const next = new Set(prev);
        next.delete(removed.tag_uuid);
        return next;
      });
    }
  };

  const toggleAllVisible = () => {
    const keys = filtered.map(({ tag, index }) => tag.tag_uuid || `idx-${index}`);
    const allSelected = keys.length > 0 && keys.every((k) => selected.has(k));
    if (allSelected) {
      setSelected(new Set());
    } else {
      setSelected(new Set(keys));
    }
  };

  const applyBulkEdit = () => {
    if (selected.size === 0) return;
    const scanVal = Number(bulkScan);
    const applyScan = Number.isFinite(scanVal) && scanVal >= 50;
    const clearDb = bulkDeadband.trim() === "clear";
    const dbNum = Number(bulkDeadband);
    const applyDb = bulkDeadband.trim() !== "" && !clearDb && Number.isFinite(dbNum) && dbNum >= 0;

    const next = tags.map((t, idx) => {
      const key = t.tag_uuid || `idx-${idx}`;
      if (!selected.has(key)) return t;
      const updated = { ...t };
      if (applyScan) updated.scan_rate_ms = scanVal;
      if (clearDb) {
        updated.deadband = null;
      } else if (applyDb) {
        updated.deadband = isNonNumericDataType(t.data_type) ? null : dbNum === 0 ? null : dbNum;
      }
      return updated;
    });
    onChange(next);
  };

  const copyUuid = async (uuid: string) => {
    if (!uuid) return;
    try {
      await navigator.clipboard.writeText(uuid);
      setCopiedUuid(uuid);
      window.setTimeout(() => setCopiedUuid(null), 1500);
    } catch {
      // Clipboard unavailable.
    }
  };

  return (
    <section className="card">
      <div className="section-header">
        <div>
          <h3>
            OPC UA Tags ({enabledCount} / {limits.max_tags} enabled, {tags.length} total)
          </h3>
          <p className="muted">
            Renaming an <code>address</code> keeps its immutable <code>UUIDv7</code> and wire <code>alias</code> intact for
            continuous time-series history.
          </p>
        </div>
        <div className="row-actions">
          <button type="button" className="btn btn-secondary btn-sm" onClick={() => onExport("csv")}>
            Export CSV
          </button>
          <button type="button" className="btn btn-secondary btn-sm" onClick={() => onExport("json")}>
            Export JSON
          </button>
          {!readOnly && (
            <>
              <button type="button" className="btn btn-secondary btn-sm" onClick={onOpenImport}>
                Import / Browse PLC
              </button>
              <button type="button" className="btn btn-primary btn-sm" onClick={addTag}>
                + Add Tag
              </button>
            </>
          )}
        </div>
      </div>

      <div className="toolbar">
        <input
          type="search"
          className="search-input"
          placeholder="Filter by address, UUID, alias, label, or DataType..."
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />

        {!readOnly && selected.size > 0 && (
          <div className="bulk-bar">
            <span>{selected.size} selected:</span>
            <select value={bulkScan} onChange={(e) => setBulkScan(e.target.value)} aria-label="Bulk scan rate">
              {SCAN_PRESETS.map((r) => (
                <option key={r} value={r}>
                  {r} ms
                </option>
              ))}
            </select>
            <input
              type="text"
              className="input-sm"
              placeholder="deadband or 'clear'"
              value={bulkDeadband}
              onChange={(e) => setBulkDeadband(e.target.value)}
            />
            <button type="button" className="btn btn-secondary btn-sm" onClick={applyBulkEdit}>
              Apply Bulk
            </button>
          </div>
        )}
      </div>

      <div className="table-wrap">
        <table className="data-table">
          <thead>
            <tr>
              {!readOnly && (
                <th>
                  <input type="checkbox" onChange={toggleAllVisible} aria-label="Select all visible tags" />
                </th>
              )}
              <th>On</th>
              <th>Alias</th>
              <th>Tag UUID (UUIDv7)</th>
              <th>Address</th>
              <th>Scan (ms)</th>
              <th>Deadband</th>
              <th>ID</th>
              <th>DataType</th>
              <th>Label / Unit</th>
              {!readOnly && <th />}
            </tr>
          </thead>
          <tbody>
            {filtered.length === 0 ? (
              <tr>
                <td colSpan={readOnly ? 9 : 11} className="empty-cell">
                  No tags configured yet. Use <strong>Import / Browse PLC</strong> or <strong>+ Add Tag</strong>.
                </td>
              </tr>
            ) : (
              filtered.map(({ tag, index }) => {
                const rowKey = tag.tag_uuid || `idx-${index}`;
                const nonNum = isNonNumericDataType(tag.data_type);
                const badDeadband = nonNum && tag.deadband !== null && tag.deadband !== undefined && tag.deadband > 0;
                return (
                  <tr key={rowKey} className={badDeadband ? "row-warn" : undefined}>
                    {!readOnly && (
                      <td>
                        <input
                          type="checkbox"
                          checked={selected.has(rowKey)}
                          onChange={(e) => {
                            const next = new Set(selected);
                            if (e.target.checked) next.add(rowKey);
                            else next.delete(rowKey);
                            setSelected(next);
                          }}
                          aria-label={`Select ${tag.address}`}
                        />
                      </td>
                    )}
                    <td>
                      <input
                        type="checkbox"
                        checked={tag.enabled}
                        disabled={readOnly}
                        onChange={(e) => updateTag(index, { enabled: e.target.checked })}
                      />
                    </td>
                    <td className="mono">{tag.alias > 0 ? `#${tag.alias}` : "new"}</td>
                    <td className="mono uuid-cell">
                      {tag.tag_uuid ? (
                        <button
                          type="button"
                          className="link-btn mono"
                          title={tag.tag_uuid}
                          onClick={() => copyUuid(tag.tag_uuid)}
                        >
                          {copiedUuid === tag.tag_uuid ? "copied!" : `${tag.tag_uuid.slice(0, 13)}…`}
                        </button>
                      ) : (
                        <span className="muted">auto UUIDv7</span>
                      )}
                    </td>
                    <td>
                      <input
                        type="text"
                        className="cell-input"
                        value={tag.address}
                        disabled={readOnly}
                        onChange={(e) => updateTag(index, { address: e.target.value })}
                      />
                    </td>
                    <td>
                      <input
                        type="number"
                        className="cell-input input-num"
                        min={50}
                        max={3600000}
                        value={tag.scan_rate_ms}
                        disabled={readOnly}
                        list={presetsId}
                        onChange={(e) => updateTag(index, { scan_rate_ms: Number(e.target.value) })}
                      />
                    </td>
                    <td>
                      <div className="deadband-cell">
                        <input
                          type="number"
                          className="cell-input input-num"
                          step="any"
                          min={0}
                          value={tag.deadband ?? ""}
                          disabled={readOnly}
                          placeholder={nonNum ? "n/a" : "off"}
                          onChange={(e) => {
                            const raw = e.target.value.trim();
                            updateTag(index, { deadband: raw === "" ? null : Number(raw) });
                          }}
                        />
                        {badDeadband && !readOnly && (
                          <button
                            type="button"
                            className="btn-clear-db"
                            title="OPC UA rejects deadband on non-numeric tags (BadFilterNotAllowed)"
                            onClick={() => updateTag(index, { deadband: null })}
                          >
                            Clear!
                          </button>
                        )}
                      </div>
                    </td>
                    <td>
                      <select
                        className="cell-input"
                        value={tag.id_type ?? ""}
                        disabled={readOnly}
                        onChange={(e) => updateTag(index, { id_type: e.target.value })}
                      >
                        <option value="">auto</option>
                        <option value="s">s</option>
                        <option value="i">i</option>
                        <option value="g">g</option>
                        <option value="b">b</option>
                      </select>
                    </td>
                    <td>
                      <input
                        type="text"
                        className="cell-input input-dt"
                        value={tag.data_type ?? ""}
                        disabled={readOnly}
                        placeholder="Double"
                        onChange={(e) => updateTag(index, { data_type: e.target.value })}
                      />
                    </td>
                    <td>
                      <div className="label-unit">
                        <input
                          type="text"
                          className="cell-input"
                          value={tag.label ?? ""}
                          disabled={readOnly}
                          placeholder="Label"
                          onChange={(e) => updateTag(index, { label: e.target.value })}
                        />
                        <input
                          type="text"
                          className="cell-input input-unit"
                          value={tag.unit ?? ""}
                          disabled={readOnly}
                          placeholder="Unit"
                          onChange={(e) => updateTag(index, { unit: e.target.value })}
                        />
                      </div>
                    </td>
                    {!readOnly && (
                      <td>
                        <button
                          type="button"
                          className="btn btn-danger btn-xs"
                          onClick={() => removeTag(index)}
                          title="Delete tag"
                        >
                          &times;
                        </button>
                      </td>
                    )}
                  </tr>
                );
              })
            )}
          </tbody>
        </table>
      </div>

      <datalist id={presetsId}>
        {SCAN_PRESETS.map((r) => (
          <option key={r} value={r} />
        ))}
      </datalist>
    </section>
  );
}
