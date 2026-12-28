//! File-backed [`ConfigStore`] persisting settings and tag bundle atomically
//! inside `--state-dir` so disabled state and cached configs survive restarts.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use gateway_core::codec::{hex_eq_ignore_case, sha256_hex};
use gateway_core::settings::DesiredSettings;
use gateway_core::DeviceLimits;
use gateway_runtime::{CachedConfig, ConfigStore, StoredState};

const SETTINGS_FILE: &str = "settings.json";
const BUNDLE_FILE: &str = "bundle.json";
const DISABLED_SETTINGS_JSON: &[u8] = br#"{"enabled":false}"#;

pub struct FileConfigStore {
    dir: PathBuf,
    limits: DeviceLimits,
}

impl FileConfigStore {
    pub fn new(dir: PathBuf, limits: DeviceLimits) -> Result<Self> {
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating state dir {}", dir.display()))?;
        Ok(Self { dir, limits })
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join(SETTINGS_FILE)
    }

    fn bundle_path(&self) -> PathBuf {
        self.dir.join(BUNDLE_FILE)
    }

    fn try_load(&self) -> Result<StoredState> {
        let settings_path = self.settings_path();
        let raw_settings = match fs::read(&settings_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(StoredState::Empty),
            Err(e) => {
                return Err(e).with_context(|| format!("reading {}", settings_path.display()))
            }
        };

        let settings: DesiredSettings =
            serde_json::from_slice(&raw_settings).context("cached settings are not valid JSON")?;
        if !settings.enabled {
            return Ok(StoredState::Disabled);
        }

        let bundle_path = self.bundle_path();
        let bundle = match fs::read(&bundle_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(StoredState::Empty),
            Err(e) => return Err(e).with_context(|| format!("reading {}", bundle_path.display())),
        };
        if bundle.len() > self.limits.max_bundle_bytes as usize {
            return Err(anyhow!(
                "cached bundle is {} B, over the {} B limit",
                bundle.len(),
                self.limits.max_bundle_bytes
            ));
        }
        if !hex_eq_ignore_case(&sha256_hex(&bundle), &settings.cfg.sha256) {
            return Err(anyhow!("cached bundle does not match cached settings"));
        }
        settings
            .validate_with_limits(self.limits)
            .map_err(|e| anyhow!("cached settings are no longer valid: {e}"))?;

        Ok(StoredState::Enabled(Box::new(CachedConfig {
            settings,
            bundle,
        })))
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

impl ConfigStore for FileConfigStore {
    fn load_state(&self) -> StoredState {
        match self.try_load() {
            Ok(state) => state,
            Err(e) => {
                log::warn!("discarding unusable cached OPC UA config: {e:#}");
                StoredState::Empty
            }
        }
    }

    fn save(&mut self, settings: &DesiredSettings, bundle: &[u8]) -> Result<()> {
        let max_bytes = self.limits.max_bundle_bytes as usize;
        if bundle.len() > max_bytes {
            return Err(anyhow!(
                "bundle is {} B, cap is {max_bytes} B",
                bundle.len()
            ));
        }
        let raw_settings = serde_json::to_vec_pretty(settings)?;
        // Bundle first so settings never reference an uncommitted bundle.
        atomic_write(&self.bundle_path(), bundle)?;
        atomic_write(&self.settings_path(), &raw_settings)?;
        log::info!(
            "cached OPC UA config v{} ({} B bundle) to {}",
            settings.cfg.v,
            bundle.len(),
            self.dir.display()
        );
        Ok(())
    }

    fn save_disabled(&mut self) -> Result<()> {
        if matches!(self.try_load(), Ok(StoredState::Disabled)) {
            return Ok(());
        }
        atomic_write(&self.settings_path(), DISABLED_SETTINGS_JSON)?;
        log::info!("cached OPC UA disabled state to {}", self.dir.display());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_core::ESP32S3_LIMITS;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gateway-host-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn persists_enabled_disabled_and_reenabled_states() {
        let dir = temp_dir("lifecycle");
        let mut store = FileConfigStore::new(dir.clone(), ESP32S3_LIMITS).unwrap();
        assert_eq!(store.load_state(), StoredState::Empty);

        let bundle = br#"{"v":1,"g":[{"r":1000,"id":[1],"a":["Line1.Temp"]}]}"#;
        let settings: DesiredSettings = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "instance": {
                "endpoint": "opc.tcp://127.0.0.1:4840",
                "ns": 2,
                "id_type": "s",
                "sec_mode": "None",
                "sec_policy": "None"
            },
            "telemetry": {
                "topic": "dt/local-gw/opcua",
                "qos": 1,
                "batch_max_items": 100,
                "batch_max_bytes": 4000,
                "batch_max_age_ms": 10000
            },
            "cfg": {
                "v": 1,
                "n": 1,
                "sha256": sha256_hex(bundle),
                "topic": "cmd/local-gw/opcua/tags/v1"
            }
        }))
        .unwrap();

        store.save(&settings, bundle).unwrap();
        let reopened = FileConfigStore::new(dir.clone(), ESP32S3_LIMITS).unwrap();
        assert!(matches!(reopened.load_state(), StoredState::Enabled(_)));

        store.save_disabled().unwrap();
        let reopened = FileConfigStore::new(dir.clone(), ESP32S3_LIMITS).unwrap();
        assert_eq!(reopened.load_state(), StoredState::Disabled);

        store.save(&settings, bundle).unwrap();
        assert!(matches!(store.load_state(), StoredState::Enabled(_)));

        let _ = fs::remove_dir_all(&dir);
    }
}
