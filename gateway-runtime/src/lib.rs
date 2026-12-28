//! Platform-neutral runtime shared by the ESP32-S3 firmware and `gateway-host`.
//!
//! Nothing here depends on `esp-idf-*`, so the entire configuration plane,
//! offline-PLC shadow hysteresis, store-and-forward ring buffer, and paced
//! publish limiter are unit-tested on the development host.

pub mod config_plane;
pub mod limiter;
pub mod mqtt;
pub mod publisher;
pub mod store;

pub use config_plane::{ConfigPlane, ConfigUpdate, ERROR_REPORT_INTERVAL_MS, REPORT_INTERVAL_MS};
pub use limiter::{PublishLimiter, PublishLimits, Refusal};
pub use mqtt::{MqttTransport, QoS, QOS1};
pub use publisher::{Publisher, STORE_FORWARD_CAP_BYTES};
pub use store::{CachedConfig, ConfigStore, StoredState};
