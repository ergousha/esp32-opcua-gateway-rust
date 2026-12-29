import type { User, UserManager } from "oidc-client-ts";
import { useCallback, useEffect, useMemo, useState } from "react";
import { ApiClient, ConflictError } from "./api";
import { createUserManager, isAuthCallback, signOutAws, userName, userRole } from "./auth";
import { ImportModal } from "./components/ImportModal";
import { LiveStatusPanel } from "./components/LiveStatusPanel";
import { SettingsPanel } from "./components/SettingsPanel";
import { StatusBanner } from "./components/StatusBanner";
import { TagTable } from "./components/TagTable";
import { TelemetryPanel } from "./components/TelemetryPanel";
import { type AppConfig, loadConfig } from "./config";
import type { ConfigResponse, GatewayConfig, TelemetrySnapshot, ThingSummary } from "./types";

export function App() {
  const [appCfg, setAppCfg] = useState<AppConfig | null>(null);
  const [cfgErr, setCfgErr] = useState<string | null>(null);
  const [userMgr, setUserMgr] = useState<UserManager | null>(null);
  const [user, setUser] = useState<User | null>(null);

  const [things, setThings] = useState<ThingSummary[]>([]);
  const [selectedThing, setSelectedThing] = useState<string>("");
  const [data, setData] = useState<ConfigResponse | null>(null);
  const [draft, setDraft] = useState<GatewayConfig | null>(null);
  const [dirty, setDirty] = useState(false);
  const [telemetry, setTelemetry] = useState<TelemetrySnapshot | null>(null);

  const [activeTab, setActiveTab] = useState<"tags" | "settings" | "status" | "telemetry">("tags");
  const [showImport, setShowImport] = useState(false);
  const [autoRefresh, setAutoRefresh] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [errMsg, setErrMsg] = useState<string | null>(null);
  const [conflict, setConflict] = useState<ConflictError | null>(null);

  useEffect(() => {
    loadConfig()
      .then((c) => {
        setAppCfg(c);
        if (c.mode === "aws") {
          const um = createUserManager(c);
          setUserMgr(um);
          if (isAuthCallback(window.location.search)) {
            um.signinRedirectCallback()
              .then((u) => {
                setUser(u);
                window.history.replaceState({}, "", "/");
              })
              .catch((e) => setCfgErr(e instanceof Error ? e.message : String(e)));
          } else {
            um.getUser().then((u) => setUser(u));
          }
        }
      })
      .catch((e) => setCfgErr(e instanceof Error ? e.message : String(e)));
  }, []);

  const api = useMemo(() => {
    if (!appCfg) return null;
    if (appCfg.mode === "aws") {
      if (!user?.id_token) return null;
      return new ApiClient(appCfg, user.id_token);
    }
    return new ApiClient(appCfg);
  }, [appCfg, user]);

  const role = appCfg?.mode === "local" ? "owner" : user ? userRole(user) : "none";
  const readOnly = role !== "owner";

  const refreshThings = useCallback(async () => {
    if (!api) return;
    try {
      const res = await api.listThings();
      setThings(res.things);
      if (!selectedThing && res.things.length > 0) {
        setSelectedThing(res.things[0]?.thing ?? "");
      }
    } catch (e) {
      setErrMsg(e instanceof Error ? e.message : String(e));
    }
  }, [api, selectedThing]);

  const refreshThingData = useCallback(
    async (thing: string, preserveDraft = false) => {
      if (!api || !thing) return;
      try {
        const res = await api.getConfig(thing);
        setData(res);
        setConflict(null);
        if (!preserveDraft) {
          setDraft(res.config);
          setDirty(false);
        }
      } catch (e) {
        setErrMsg(e instanceof Error ? e.message : String(e));
      }
    },
    [api],
  );

  const refreshTelemetry = useCallback(
    async (thing: string) => {
      if (!api || !thing) return;
      try {
        const snap = await api.getTelemetry(thing, 200);
        setTelemetry(snap);
      } catch (e) {
        setErrMsg(e instanceof Error ? e.message : String(e));
      }
    },
    [api],
  );

  useEffect(() => {
    if (api) {
      void refreshThings();
    }
  }, [api, refreshThings]);

  useEffect(() => {
    if (api && selectedThing) {
      void refreshThingData(selectedThing, false);
      void refreshTelemetry(selectedThing);
    }
  }, [api, selectedThing, refreshThingData, refreshTelemetry]);

  // Optional auto-refresh <= 60s only while tab is visible (PLATFORM.md §10).
  useEffect(() => {
    if (!autoRefresh || !selectedThing) return;
    const id = window.setInterval(() => {
      if (document.visibilityState === "visible") {
        void refreshThingData(selectedThing, dirty);
        void refreshTelemetry(selectedThing);
      }
    }, 30_000);
    return () => window.clearInterval(id);
  }, [autoRefresh, selectedThing, dirty, refreshThingData, refreshTelemetry]);

  const handleSaveDraft = async (): Promise<string | null> => {
    if (!api || !draft || !data || !selectedThing) return null;
    setBusy(true);
    setErrMsg(null);
    setNotice(null);
    try {
      const saved = await api.saveConfig(selectedThing, draft, data.etag);
      setDraft(saved.config);
      setDirty(false);
      setNotice(`Saved draft (${saved.etag}).`);
      await refreshThingData(selectedThing, false);
      return saved.etag;
    } catch (e) {
      if (e instanceof ConflictError) {
        setConflict(e);
      } else {
        setErrMsg(e instanceof Error ? e.message : String(e));
      }
      return null;
    } finally {
      setBusy(false);
    }
  };

  const handleDeploy = async (etagOverride?: string, rollbackVersion?: number) => {
    if (!api || !data || !selectedThing) return;
    setBusy(true);
    setErrMsg(null);
    setNotice(null);
    try {
      let currentEtag = etagOverride ?? data.etag;
      if (dirty && !rollbackVersion && draft && !etagOverride) {
        const saved = await api.saveConfig(selectedThing, draft, currentEtag);
        currentEtag = saved.etag;
        setDirty(false);
      }
      const dep = await api.deploy(selectedThing, currentEtag, rollbackVersion);
      setNotice(
        `Deployed v${dep.version} (${dep.enabled_tags} tags, ${dep.bundle_bytes} B, sha256 ${dep.sha256.slice(0, 12)}…).`,
      );
      await refreshThingData(selectedThing, false);
    } catch (e) {
      if (e instanceof ConflictError) {
        setConflict(e);
      } else {
        setErrMsg(e instanceof Error ? e.message : String(e));
      }
    } finally {
      setBusy(false);
    }
  };

  const handleDisable = async () => {
    if (!api || !data || !selectedThing) return;
    setBusy(true);
    setErrMsg(null);
    setNotice(null);
    try {
      await api.disable(selectedThing, data.etag);
      setNotice("Sent disable command (desired.enabled = false). Gateway will transition to Idle.");
      await refreshThingData(selectedThing, false);
    } catch (e) {
      setErrMsg(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleExport = async (format: "csv" | "json") => {
    if (!api || !selectedThing) return;
    try {
      const content = await api.exportTags(selectedThing, format);
      const blob = new Blob([content], { type: format === "csv" ? "text/csv" : "application/json" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `${selectedThing}-tags.${format}`;
      a.click();
      URL.revokeObjectURL(url);
    } catch (e) {
      setErrMsg(e instanceof Error ? e.message : String(e));
    }
  };

  const handleToggleLocalPlatformTelemetry = async (enabled: boolean) => {
    if (!api || !selectedThing) return;
    try {
      await api.setLocalPlatformTelemetry(selectedThing, enabled);
      await refreshThingData(selectedThing, dirty);
    } catch (e) {
      setErrMsg(e instanceof Error ? e.message : String(e));
    }
  };

  if (cfgErr) {
    return (
      <main className="container">
        <div className="banner banner-error">Failed to initialize app: {cfgErr}</div>
      </main>
    );
  }
  if (!appCfg) {
    return <main className="container">Loading configuration...</main>;
  }
  if (appCfg.mode === "aws" && !user) {
    return (
      <main className="container auth-card">
        <h1>OPC UA Gateway Config Manager</h1>
        <p className="muted">Sign in with your platform Cognito account to view or manage OPC UA gateways.</p>
        <button type="button" className="btn btn-primary" onClick={() => userMgr?.signinRedirect()}>
          Sign In
        </button>
      </main>
    );
  }

  return (
    <div className="app-shell">
      <header className="topbar">
        <div className="topbar-left">
          <h1>OPC UA Gateway Manager</h1>
          <span className="badge badge-muted">{appCfg.mode.toUpperCase()}</span>
          <select value={selectedThing} onChange={(e) => setSelectedThing(e.target.value)} aria-label="Select gateway thing">
            {things.map((t) => (
              <option key={t.thing} value={t.thing}>
                {t.thing} ({t.state})
              </option>
            ))}
          </select>
        </div>

        <div className="topbar-right">
          {data && <span className="mono muted">{data.etag}</span>}
          {!readOnly && draft && (
            <>
              <button type="button" className="btn btn-secondary btn-sm" disabled={busy || !dirty} onClick={handleSaveDraft}>
                Save Draft
              </button>
              <button type="button" className="btn btn-primary btn-sm" disabled={busy} onClick={() => handleDeploy()}>
                {busy ? "Working..." : "Deploy"}
              </button>
            </>
          )}
          {appCfg.mode === "aws" && user && userMgr && (
            <button type="button" className="btn btn-secondary btn-sm" onClick={() => signOutAws(userMgr, appCfg)}>
              Sign out ({userName(user)})
            </button>
          )}
        </div>
      </header>

      <main className="container">
        {data && (
          <StatusBanner
            mode={appCfg.mode}
            platformTelemetryEnabled={data.platform_telemetry_enabled}
            conflict={conflict}
            onReloadAfterConflict={() => refreshThingData(selectedThing, false)}
            onToggleLocalPlatformTelemetry={appCfg.mode === "local" ? handleToggleLocalPlatformTelemetry : undefined}
          />
        )}

        {notice && <div className="banner banner-ok">{notice}</div>}
        {errMsg && <div className="banner banner-error">{errMsg}</div>}

        <nav className="tabs main-tabs">
          <button
            type="button"
            className={`tab ${activeTab === "tags" ? "tab-active" : ""}`}
            onClick={() => setActiveTab("tags")}
          >
            Tags ({draft?.tags.length ?? 0})
          </button>
          <button
            type="button"
            className={`tab ${activeTab === "settings" ? "tab-active" : ""}`}
            onClick={() => setActiveTab("settings")}
          >
            Connection &amp; Batching
          </button>
          <button
            type="button"
            className={`tab ${activeTab === "status" ? "tab-active" : ""}`}
            onClick={() => setActiveTab("status")}
          >
            Live Status &amp; History
          </button>
          <button
            type="button"
            className={`tab ${activeTab === "telemetry" ? "tab-active" : ""}`}
            onClick={() => setActiveTab("telemetry")}
          >
            Telemetry &amp; Trends
          </button>
        </nav>

        {data && draft && activeTab === "tags" && (
          <TagTable
            tags={draft.tags}
            limits={data.limits}
            readOnly={readOnly}
            onChange={(nextTags) => {
              setDraft({ ...draft, tags: nextTags });
              setDirty(true);
            }}
            onOpenImport={() => setShowImport(true)}
            onExport={handleExport}
          />
        )}

        {data && draft && activeTab === "settings" && (
          <SettingsPanel
            config={draft}
            readOnly={readOnly}
            onChange={(next) => {
              setDraft(next);
              setDirty(true);
            }}
          />
        )}

        {data && activeTab === "status" && (
          <LiveStatusPanel
            reported={data.reported}
            limits={data.limits}
            preview={data.compile_preview}
            compileError={data.compile_error}
            versions={data.versions}
            readOnly={readOnly}
            autoRefresh={autoRefresh}
            onToggleAutoRefresh={setAutoRefresh}
            onRefresh={() => refreshThingData(selectedThing, dirty)}
            onRollback={(v) => handleDeploy(data.etag, v)}
            onDisable={handleDisable}
          />
        )}

        {api && data && draft && activeTab === "telemetry" && (
          <TelemetryPanel
            api={api}
            thing={selectedThing}
            tags={draft.tags}
            telemetry={telemetry}
            onRefreshLive={() => refreshTelemetry(selectedThing)}
          />
        )}

        {showImport && api && data && draft && (
          <ImportModal
            api={api}
            thing={selectedThing}
            mode={appCfg.mode}
            defaultEndpoint={draft.instance.endpoint}
            etag={data.etag}
            onClose={() => setShowImport(false)}
            onApplied={(newEtag, deployNow) => {
              setShowImport(false);
              if (deployNow) {
                void handleDeploy(newEtag);
              } else {
                setNotice(`Imported tags (${newEtag}).`);
                void refreshThingData(selectedThing, false);
              }
            }}
          />
        )}
      </main>
    </div>
  );
}
