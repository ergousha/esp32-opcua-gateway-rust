//! Persistence trait for the last known-good configuration or disabled state.

use anyhow::Result;
use gateway_core::settings::DesiredSettings;

/// A validated configuration recovered from persistent storage.
#[derive(Debug, Clone, PartialEq)]
pub struct CachedConfig {
    /// The settings document, exactly as it was validated.
    pub settings: DesiredSettings,
    /// The raw bundle bytes, so the digest can be re-verified on load.
    pub bundle: Vec<u8>,
}

/// What persistent storage holds at boot.
#[derive(Debug, Clone, PartialEq)]
pub enum StoredState {
    /// No configuration has ever been saved (or the cache was discarded).
    Empty,
    /// The operator explicitly disabled the gateway; reboot must stay `Idle`.
    Disabled,
    /// An enabled configuration and its matching bundle.
    Enabled(Box<CachedConfig>),
}

/// Read/write access to the persisted gateway configuration.
pub trait ConfigStore {
    /// Loads the persisted state (`Empty`, `Disabled`, or `Enabled`).
    fn load_state(&self) -> StoredState;

    /// Convenience helper returning the cached enabled config, if any.
    fn load(&self) -> Option<CachedConfig> {
        match self.load_state() {
            StoredState::Enabled(cfg) => Some(*cfg),
            StoredState::Empty | StoredState::Disabled => None,
        }
    }

    /// Persists an enabled configuration and its bundle bytes.
    fn save(&mut self, settings: &DesiredSettings, bundle: &[u8]) -> Result<()>;

    /// Persists the explicitly disabled state so reboots remain `Idle`.
    fn save_disabled(&mut self) -> Result<()>;
}
