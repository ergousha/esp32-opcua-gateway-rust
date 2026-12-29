import type { ConflictError } from "../api";

interface StatusBannerProps {
  mode: "local" | "aws";
  platformTelemetryEnabled: boolean | null;
  conflict: ConflictError | null;
  onReloadAfterConflict: () => void;
  onToggleLocalPlatformTelemetry?: (enabled: boolean) => void;
}

export function StatusBanner({
  mode,
  platformTelemetryEnabled,
  conflict,
  onReloadAfterConflict,
  onToggleLocalPlatformTelemetry,
}: StatusBannerProps) {
  return (
    <>
      {platformTelemetryEnabled === false && (
        <div className="banner banner-warn" role="alert">
          <div>
            <strong>Platform telemetry gate is OFF.</strong> OPC UA driver can connect and monitor tags, but telemetry publishing
            is currently switched OFF in the device&apos;s <code>platform</code> shadow. Enable telemetry in the Platform Portal /
            CLI only when a rule consumes it.
          </div>
          {mode === "local" && onToggleLocalPlatformTelemetry && (
            <button type="button" className="btn btn-secondary" onClick={() => onToggleLocalPlatformTelemetry(true)}>
              Enable Locally
            </button>
          )}
        </div>
      )}

      {conflict && (
        <div className="banner banner-error" role="alert">
          <div>
            <strong>Concurrent edit conflict (412 Precondition Failed):</strong> {conflict.message}. Another tab or operator saved
            revision <code>{conflict.currentEtag || `rev-${conflict.currentRevision}`}</code>.
          </div>
          <button type="button" className="btn btn-primary" onClick={onReloadAfterConflict}>
            Reload Latest Config
          </button>
        </div>
      )}
    </>
  );
}
