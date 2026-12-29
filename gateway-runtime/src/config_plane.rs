//! The configuration plane: AWS IoT Device Shadow plus the out-of-band tag
//! bundle, with offline-PLC shadow flapping hysteresis and persisted disable
//! handling.

use anyhow::Result;
use gateway_core::health::DriverState;
use gateway_core::settings::DesiredSettings;
use gateway_core::shadow::{self, ShadowTopics};
use gateway_core::DeviceLimits;
use gateway_opcua::{AppliedConfig, Client};

use crate::mqtt::{MqttTransport, QoS, QOS1};
use crate::store::{ConfigStore, StoredState};

/// Longest gap between `reported` updates while nothing changes (6 hours).
pub const REPORT_INTERVAL_MS: i64 = 6 * 3600 * 1000;

/// Repeat floor for unchanged `Error` shadow reports during offline-PLC
/// reconnect loops (30 minutes).
pub const ERROR_REPORT_INTERVAL_MS: i64 = 30 * 60 * 1000;

/// Minimum delay before retrying a failed shadow report publish.
const REPORT_ERROR_BACKOFF_MS: i64 = 5_000;

/// Transition emitted to the main loop after a desired shadow change.
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigUpdate {
    /// A new configuration was validated and applied to the OPC UA driver.
    Applied(Box<DesiredSettings>),
    /// The operator disabled the gateway (`enabled: false`).
    Disabled,
}

type ReportedSignature = (DriverState, u32, usize, usize, Option<String>);

/// Drives the `opcua` named shadow conversation and hands validated configs to
/// the OPC UA driver.
pub struct ConfigPlane {
    topics: ShadowTopics,
    opcua: Client,
    limits: DeviceLimits,
    free_heap: Box<dyn Fn() -> u32 + Send>,
    /// Validated settings waiting for a bundle that matches `cfg.sha256`.
    pending: Option<DesiredSettings>,
    /// Bundle topic we are currently subscribed to, if any.
    subscribed_bundle_topic: Option<String>,
    /// Version currently applied to the driver (0 when idle/disabled).
    applied_version: u32,
    /// Pending transition for the main loop to rebuild or drop its publisher.
    pending_update: Option<ConfigUpdate>,
    /// When `Some(min_ver)`, a `shadow/get` request failed (e.g. publish
    /// limiter full) and must be retried until a `get/accepted` document with
    /// `version >= min_ver` arrives (`Some(0)` covers an initial `start()` get).
    pending_get_min_version: Option<u64>,
    last_get_error_ms: Option<i64>,
    last_report_ms: Option<i64>,
    last_reported_state: Option<ReportedSignature>,
    last_report_error_ms: Option<i64>,
    report_failing: bool,
}

impl ConfigPlane {
    /// Creates the config plane for `thing_name`, driving `opcua`.
    pub fn new(
        thing_name: &str,
        opcua: Client,
        limits: DeviceLimits,
        free_heap: Box<dyn Fn() -> u32 + Send>,
    ) -> Self {
        Self {
            topics: ShadowTopics::new(thing_name),
            opcua,
            limits,
            free_heap,
            pending: None,
            subscribed_bundle_topic: None,
            applied_version: 0,
            pending_update: None,
            pending_get_min_version: None,
            last_get_error_ms: None,
            last_report_ms: None,
            last_reported_state: None,
            last_report_error_ms: None,
            report_failing: false,
        }
    }

    /// Shadow topics used by this config plane.
    pub fn topics(&self) -> &ShadowTopics {
        &self.topics
    }

    /// Subscribes to the shadow topics and requests the current document.
    ///
    /// Safe to call again after a reconnect: MQTT subscriptions do not survive
    /// a dropped session.
    pub fn start(&mut self, client: &mut impl MqttTransport) -> Result<()> {
        self.last_report_error_ms = None;
        self.report_failing = false;
        self.last_get_error_ms = None;
        for topic in self.topics.subscriptions() {
            client.subscribe(topic, QOS1)?;
        }
        if let Some(topic) = self.subscribed_bundle_topic.clone() {
            client.subscribe(&topic, QOS1)?;
        }
        match client.publish(&self.topics.get, QOS1, false, b"") {
            Ok(()) => {
                // Only clear an unversioned start retry; preserve any higher
                // delta version requirement until get/accepted confirms it.
                if self.pending_get_min_version == Some(0) {
                    self.pending_get_min_version = None;
                }
                log::info!("requested {}", self.topics.get);
            }
            Err(e) => {
                self.pending_get_min_version = Some(self.pending_get_min_version.unwrap_or(0));
                log::warn!("initial {} publish deferred: {e:#}", self.topics.get);
            }
        }
        Ok(())
    }

    /// Applies the persisted configuration from `store`, if enabled.
    ///
    /// An explicitly disabled store keeps the driver `Idle` across reboots.
    pub fn bootstrap(&mut self, store: &impl ConfigStore) {
        match store.load_state() {
            StoredState::Empty => {
                log::info!("no cached OPC UA configuration; waiting for the shadow");
            }
            StoredState::Disabled => {
                log::info!("cached OPC UA config is disabled; staying idle");
                self.applied_version = 0;
            }
            StoredState::Enabled(cached) => {
                match AppliedConfig::new_with_limits(cached.settings, &cached.bundle, self.limits) {
                    Ok(config) => {
                        log::info!(
                            "booting with cached OPC UA config v{} ({} tags)",
                            config.settings.cfg.v,
                            config.tags.len()
                        );
                        self.dispatch(config);
                    }
                    Err(e) => log::warn!("cached bundle rejected: {e}"),
                }
            }
        }
    }

    /// Handles one MQTT message. Never fails the caller: a bad document is
    /// logged and reported, not fatal.
    pub fn handle(
        &mut self,
        topic: &str,
        payload: &[u8],
        client: &mut impl MqttTransport,
        store: &mut impl ConfigStore,
    ) {
        if topic == self.topics.get_accepted {
            self.on_desired(payload, client, store);
        } else if topic == self.topics.get_rejected {
            if self.pending_get_min_version == Some(0) {
                self.pending_get_min_version = None;
                self.last_get_error_ms = None;
            }
            let err = shadow::parse_rejected(payload);
            log::warn!("shadow get rejected: {err}");
        } else if topic == self.topics.update_delta {
            match shadow::is_relevant_delta(payload) {
                Ok((version, true)) => {
                    log::info!("shadow delta v{version}; re-reading the document");
                    let min_ver = self.pending_get_min_version.unwrap_or(0).max(version);
                    if let Err(e) = client.publish(&self.topics.get, QOS1, false, b"") {
                        log::warn!("shadow get after delta v{version} deferred: {e:#}");
                        self.pending_get_min_version = Some(min_ver);
                        self.last_get_error_ms = None;
                    } else if self.pending_get_min_version.is_some() {
                        // A retry was already pending; keep waiting until get/accepted >= min_ver.
                        self.pending_get_min_version = Some(min_ver);
                    }
                }
                Ok((_, false)) => {}
                Err(e) => log::warn!("unparseable shadow delta: {e}"),
            }
        } else if topic == self.topics.update_rejected {
            log::warn!(
                "shadow update rejected: {}",
                shadow::parse_rejected(payload)
            );
        } else if self.subscribed_bundle_topic.as_deref() == Some(topic) {
            self.on_bundle(payload, store);
        }
    }

    fn on_desired(
        &mut self,
        payload: &[u8],
        client: &mut impl MqttTransport,
        store: &mut impl ConfigStore,
    ) {
        let doc = match shadow::parse_get_accepted(payload) {
            Ok(doc) => doc,
            Err(e) => {
                log::warn!("shadow document unusable: {e}");
                self.opcua.update_reported(|r| r.set_error(e.to_string()));
                return;
            }
        };

        if let Some(min_ver) = self.pending_get_min_version {
            if doc.version >= min_ver {
                self.pending_get_min_version = None;
                self.last_get_error_ms = None;
            }
        }

        if let Err(e) = doc.settings.validate_with_limits(self.limits) {
            log::error!("shadow v{} rejected: {e}", doc.version);
            self.opcua.update_reported(|r| r.set_error(e.to_string()));
            return;
        }

        if !doc.settings.enabled {
            // Keep this exact log line for `gateway-hil`'s restore matcher.
            log::info!(
                "shadow v{}: config v{}: OPC UA disabled",
                doc.version,
                doc.settings.cfg.v
            );
            if let Err(e) = store.save_disabled() {
                log::warn!("could not persist disabled OPC UA state: {e:#}");
            }
            if let Some(old) = self.subscribed_bundle_topic.take() {
                if let Err(e) = client.unsubscribe(&old) {
                    log::warn!("could not unsubscribe from {old}: {e:#}");
                }
            }
            self.pending = None;
            self.applied_version = 0;
            self.pending_update = Some(ConfigUpdate::Disabled);
            if self.opcua.disable().is_err() {
                log::error!("OPC UA task is gone; disable not applied");
            }
            // Let the driver clear counts and errors atomically when it enters
            // `Idle`; only clear a stale error here if it is already idle.
            self.opcua.update_reported(|r| {
                if r.state == DriverState::Idle {
                    r.applied = 0;
                    r.failed = 0;
                    r.failed_sample.clear();
                    r.srv_publish_ms = 0;
                    r.last_error = None;
                }
            });
            return;
        }

        if self.applied_version != 0 && doc.settings.cfg.v == self.applied_version {
            log::debug!(
                "shadow v{}: config v{} already applied",
                doc.version,
                self.applied_version
            );
            return;
        }

        log::info!(
            "shadow v{}: config v{} with {} tags from {}",
            doc.version,
            doc.settings.cfg.v,
            doc.settings.cfg.n,
            doc.settings.cfg.topic
        );

        if let Some(cached) = store.load() {
            if cached
                .settings
                .cfg
                .sha256
                .eq_ignore_ascii_case(&doc.settings.cfg.sha256)
            {
                if let Ok(config) = AppliedConfig::new_with_limits(
                    doc.settings.clone(),
                    &cached.bundle,
                    self.limits,
                ) {
                    log::info!(
                        "cached bundle already matches config v{}",
                        doc.settings.cfg.v
                    );
                    let _ = store.save(&config.settings, &cached.bundle);
                    self.dispatch(config);
                    return;
                }
            }
        }

        self.subscribe_bundle(&doc.settings.cfg.topic, client);
        self.pending = Some(doc.settings);
    }

    fn subscribe_bundle(&mut self, topic: &str, client: &mut impl MqttTransport) {
        if self.subscribed_bundle_topic.as_deref() == Some(topic) {
            return;
        }
        if let Some(old) = self.subscribed_bundle_topic.take() {
            if let Err(e) = client.unsubscribe(&old) {
                log::warn!("could not unsubscribe from {old}: {e:#}");
            }
        }
        match client.subscribe(topic, QoS::AtLeastOnce) {
            Ok(()) => {
                log::info!("waiting for the retained tag bundle on {topic}");
                self.subscribed_bundle_topic = Some(topic.to_string());
            }
            Err(e) => log::error!("could not subscribe to {topic}: {e:#}"),
        }
    }

    fn on_bundle(&mut self, payload: &[u8], store: &mut impl ConfigStore) {
        let Some(settings) = self.pending.clone() else {
            log::debug!("tag bundle arrived with no pending configuration");
            return;
        };

        let config = match AppliedConfig::new_with_limits(settings, payload, self.limits) {
            Ok(config) => config,
            Err(e) => {
                log::error!("tag bundle rejected: {e}");
                self.opcua.update_reported(|r| r.set_error(e.to_string()));
                return;
            }
        };

        if let Err(e) = store.save(&config.settings, payload) {
            log::warn!("could not cache OPC UA config: {e:#}");
        }

        self.pending = None;
        self.dispatch(config);
    }

    fn dispatch(&mut self, config: AppliedConfig) {
        self.applied_version = config.settings.cfg.v;
        self.pending_update = Some(ConfigUpdate::Applied(Box::new(config.settings.clone())));
        if self.opcua.apply(config).is_err() {
            log::error!("OPC UA task is gone; configuration not applied");
        }
    }

    /// Yields the latest configuration transition once so the main loop can
    /// rebuild or drop its telemetry publisher.
    pub fn take_update(&mut self) -> Option<ConfigUpdate> {
        self.pending_update.take()
    }

    /// Publishes `reported` when the state changes significantly or the
    /// appropriate keep-alive interval elapses.
    ///
    /// Hysteresis prevents offline-PLC `Connecting ↔ Error` retry loops from
    /// spamming the shadow API: once `Error` has been reported, transient
    /// `Connecting`/`Syncing` retries with the same error metadata are
    /// suppressed, identical `Error` reports are capped at
    /// [`ERROR_REPORT_INTERVAL_MS`] (30 min), and transitions to `Running` or
    /// `Idle` (or any changed error/version/counts) report immediately.
    pub fn report(&mut self, client: &mut impl MqttTransport, now_ms: i64) {
        if self.pending_get_min_version.is_some() {
            let retry_due = self
                .last_get_error_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= REPORT_ERROR_BACKOFF_MS);
            if retry_due {
                match client.publish(&self.topics.get, QOS1, false, b"") {
                    Ok(()) => {
                        // Record the publish time so we do not re-publish every
                        // tick while waiting for `get/accepted` to satisfy
                        // `pending_get_min_version`.
                        self.last_get_error_ms = Some(now_ms);
                        log::info!("retried {}", self.topics.get);
                    }
                    Err(e) => {
                        log::debug!("shadow get retry still failing: {e:#}");
                        self.last_get_error_ms = Some(now_ms);
                    }
                }
            }
        }

        let heap = (self.free_heap)();
        let (payload, state) = self.opcua.update_reported(|r| {
            r.free_heap = heap;
            let significant = (r.state, r.cfg_v, r.applied, r.failed, r.last_error.clone());
            (shadow::encode_reported(r), significant)
        });

        let should_publish = match (&self.last_reported_state, self.last_report_ms) {
            (None, _) | (_, None) => true,
            (Some(prev), Some(last_ms)) => {
                if *prev == state {
                    let interval = if state.0 == DriverState::Error {
                        ERROR_REPORT_INTERVAL_MS
                    } else {
                        REPORT_INTERVAL_MS
                    };
                    now_ms.saturating_sub(last_ms) >= interval
                } else if prev.0 == DriverState::Error
                    && matches!(state.0, DriverState::Connecting | DriverState::Syncing)
                    && prev.1 == state.1
                    && prev.2 == state.2
                    && prev.3 == state.3
                    && prev.4 == state.4
                {
                    // Suppress transient retry states during offline-PLC backoff.
                    false
                } else {
                    true
                }
            }
        };

        if !should_publish {
            return;
        }
        if let Some(last_err) = self.last_report_error_ms {
            if now_ms.saturating_sub(last_err) < REPORT_ERROR_BACKOFF_MS {
                return;
            }
        }

        match client.publish(&self.topics.update, QOS1, false, &payload) {
            Ok(()) => {
                self.last_report_ms = Some(now_ms);
                self.last_reported_state = Some(state);
                self.last_report_error_ms = None;
                self.report_failing = false;
            }
            Err(e) => {
                if self.report_failing {
                    log::debug!("shadow report still failing: {e:#}");
                } else {
                    log::warn!("could not report shadow state: {e:#}");
                    self.report_failing = true;
                }
                self.last_report_error_ms = Some(now_ms);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use gateway_core::ESP32S3_LIMITS;
    use sha2::{Digest, Sha256};

    use super::*;

    #[derive(Default)]
    struct MemStore {
        state: Option<StoredState>,
        save_disabled_calls: usize,
    }

    impl MemStore {
        fn with_state(state: StoredState) -> Self {
            Self {
                state: Some(state),
                save_disabled_calls: 0,
            }
        }
    }

    impl ConfigStore for MemStore {
        fn load_state(&self) -> StoredState {
            self.state.clone().unwrap_or(StoredState::Empty)
        }

        fn save(&mut self, settings: &DesiredSettings, bundle: &[u8]) -> Result<()> {
            self.state = Some(StoredState::Enabled(Box::new(crate::store::CachedConfig {
                settings: settings.clone(),
                bundle: bundle.to_vec(),
            })));
            Ok(())
        }

        fn save_disabled(&mut self) -> Result<()> {
            self.save_disabled_calls += 1;
            self.state = Some(StoredState::Disabled);
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeMqtt {
        published: Vec<(String, Vec<u8>)>,
        subscribed: Vec<String>,
        unsubscribed: Vec<String>,
    }

    impl MqttTransport for FakeMqtt {
        fn publish(&mut self, topic: &str, _qos: QoS, _retain: bool, payload: &[u8]) -> Result<()> {
            self.published.push((topic.to_string(), payload.to_vec()));
            Ok(())
        }

        fn subscribe(&mut self, topic: &str, _qos: QoS) -> Result<()> {
            self.subscribed.push(topic.to_string());
            Ok(())
        }

        fn unsubscribe(&mut self, topic: &str) -> Result<()> {
            self.unsubscribed.push(topic.to_string());
            Ok(())
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn bundle_v(v: u32) -> Vec<u8> {
        format!(r#"{{"v":{v},"g":[{{"r":1000,"id":[1],"a":["Line1.Temp"]}}]}}"#).into_bytes()
    }

    fn desired_doc(shadow_v: u64, cfg_v: u32, bundle: &[u8], enabled: bool) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": shadow_v,
            "state": {
                "desired": {
                    "enabled": enabled,
                    "instance": {
                        "endpoint": "opc.tcp://127.0.0.1:4840",
                        "ns": 2,
                        "id_type": "s",
                        "sec_mode": "None",
                        "sec_policy": "None"
                    },
                    "telemetry": {
                        "topic": "dt/gw-1/opcua",
                        "qos": 1,
                        "batch_max_items": 100,
                        "batch_max_bytes": 4000,
                        "batch_max_age_ms": 10000
                    },
                    "cfg": {
                        "v": cfg_v,
                        "n": 1,
                        "sha256": sha256_hex(bundle),
                        "topic": format!("cmd/gw-1/opcua/tags/v{cfg_v}")
                    }
                }
            }
        }))
        .unwrap()
    }

    fn setup() -> (ConfigPlane, Client, FakeMqtt) {
        let (client, _driver) = gateway_opcua::new(gateway_opcua::Options::new("test"));
        let plane = ConfigPlane::new("gw-1", client.clone(), ESP32S3_LIMITS, Box::new(|| 123_456));
        (plane, client, FakeMqtt::default())
    }

    #[test]
    fn boots_from_enabled_cache() {
        let (mut plane, _client, _mqtt) = setup();
        let bundle = bundle_v(1);
        let settings: DesiredSettings = serde_json::from_value(
            serde_json::from_slice::<serde_json::Value>(&desired_doc(1, 1, &bundle, true)).unwrap()
                ["state"]["desired"]
                .clone(),
        )
        .unwrap();
        let store =
            MemStore::with_state(StoredState::Enabled(Box::new(crate::store::CachedConfig {
                settings,
                bundle,
            })));
        plane.bootstrap(&store);
        assert!(matches!(plane.take_update(), Some(ConfigUpdate::Applied(s)) if s.cfg.v == 1));
    }

    #[test]
    fn boots_from_disabled_cache_stays_idle() {
        let (mut plane, _client, _mqtt) = setup();
        let store = MemStore::with_state(StoredState::Disabled);
        plane.bootstrap(&store);
        assert!(plane.take_update().is_none());
        assert_eq!(plane.applied_version, 0);
    }

    #[test]
    fn minimal_disable_on_unconfigured_device_persists_disabled() {
        let (mut plane, client, mut mqtt) = setup();
        let mut store = MemStore::default();
        let get_accepted = plane.topics().get_accepted.clone();
        plane.handle(
            &get_accepted,
            br#"{"version":1,"state":{"desired":{"enabled":false}}}"#,
            &mut mqtt,
            &mut store,
        );
        assert_eq!(store.load_state(), StoredState::Disabled);
        assert_eq!(store.save_disabled_calls, 1);
        assert_eq!(plane.take_update(), Some(ConfigUpdate::Disabled));
        assert_eq!(client.reported().state, DriverState::Idle);
    }

    #[test]
    fn enable_v1_disable_reenable_v1_applies_cleanly() {
        let (mut plane, _client, mut mqtt) = setup();
        let mut store = MemStore::default();
        let get_accepted = plane.topics().get_accepted.clone();
        let b1 = bundle_v(1);

        // Enable v1.
        plane.handle(
            &get_accepted,
            &desired_doc(1, 1, &b1, true),
            &mut mqtt,
            &mut store,
        );
        assert!(mqtt
            .subscribed
            .contains(&"cmd/gw-1/opcua/tags/v1".to_string()));
        plane.handle("cmd/gw-1/opcua/tags/v1", &b1, &mut mqtt, &mut store);
        assert!(matches!(plane.take_update(), Some(ConfigUpdate::Applied(s)) if s.cfg.v == 1));

        // Idempotent re-delivery while enabled is a no-op.
        plane.handle(
            &get_accepted,
            &desired_doc(2, 1, &b1, true),
            &mut mqtt,
            &mut store,
        );
        assert!(plane.take_update().is_none());

        // Disable persists Disabled, resets applied_version, emits Disabled.
        plane.handle(
            &get_accepted,
            br#"{"version":3,"state":{"desired":{"enabled":false}}}"#,
            &mut mqtt,
            &mut store,
        );
        assert_eq!(store.load_state(), StoredState::Disabled);
        assert_eq!(plane.take_update(), Some(ConfigUpdate::Disabled));

        // Re-enable with the SAME version v1 must apply (not be skipped).
        plane.handle(
            &get_accepted,
            &desired_doc(4, 1, &b1, true),
            &mut mqtt,
            &mut store,
        );
        plane.handle("cmd/gw-1/opcua/tags/v1", &b1, &mut mqtt, &mut store);
        assert!(matches!(plane.take_update(), Some(ConfigUpdate::Applied(s)) if s.cfg.v == 1));
    }

    #[test]
    fn delta_triggers_get_and_bad_digest_or_security_are_rejected() {
        let (mut plane, client, mut mqtt) = setup();
        let mut store = MemStore::default();
        let delta_topic = plane.topics().update_delta.clone();
        let get_topic = plane.topics().get.clone();
        let get_accepted = plane.topics().get_accepted.clone();

        plane.handle(
            &delta_topic,
            br#"{"version":2,"state":{"cfg":{"v":1}}}"#,
            &mut mqtt,
            &mut store,
        );
        assert!(mqtt.published.iter().any(|(t, _)| t == &get_topic));

        // Digest mismatch rejected.
        let b1 = bundle_v(1);
        plane.handle(
            &get_accepted,
            &desired_doc(2, 1, &b1, true),
            &mut mqtt,
            &mut store,
        );
        plane.handle("cmd/gw-1/opcua/tags/v1", b"tampered", &mut mqtt, &mut store);
        assert!(client.reported().last_error.unwrap().contains("sha256"));
        assert!(plane.take_update().is_none());

        // Non-None security rejected.
        let bad_sec = serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "state": {
                "desired": {
                    "enabled": true,
                    "instance": {
                        "endpoint": "opc.tcp://127.0.0.1:4840",
                        "sec_policy": "Basic256Sha256",
                        "sec_mode": "SignAndEncrypt"
                    },
                    "telemetry": { "topic": "dt/gw-1/opcua" },
                    "cfg": { "v": 2, "n": 1, "sha256": sha256_hex(&b1), "topic": "cmd/gw-1/opcua/tags/v2" }
                }
            }
        }))
        .unwrap();
        plane.handle(&get_accepted, &bad_sec, &mut mqtt, &mut store);
        assert!(client
            .reported()
            .last_error
            .unwrap()
            .contains("Basic256Sha256"));
    }

    #[test]
    fn offline_plc_flapping_is_suppressed_and_recovery_reports_immediately() {
        let (mut plane, client, mut mqtt) = setup();
        let update_topic = plane.topics().update.clone();

        // Simulate 1 hour of 60 s offline-PLC retry cycles (Error <-> Connecting).
        client.update_reported(|r| {
            r.state = DriverState::Error;
            r.cfg_v = 1;
            r.set_error("could not connect to opc.tcp://plc:4840: refused");
        });
        plane.report(&mut mqtt, 0);
        assert_eq!(mqtt.published.len(), 1);

        for minute in 1..=60i64 {
            let t = minute * 60_000;
            // Transient Connecting retry with same error metadata.
            client.update_reported(|r| r.state = DriverState::Connecting);
            plane.report(&mut mqtt, t - 5_000);
            // Back to Error with identical message.
            client.update_reported(|r| {
                r.state = DriverState::Error;
                r.set_error("could not connect to opc.tcp://plc:4840: refused");
            });
            plane.report(&mut mqtt, t);
        }

        let error_reports = mqtt
            .published
            .iter()
            .filter(|(t, _)| t == &update_topic)
            .count();
        assert!(
            error_reports <= 3,
            "expected <= 3 shadow updates over 1h of flapping, got {error_reports}"
        );

        // Recovery to Running reports immediately.
        let before = mqtt.published.len();
        client.update_reported(|r| {
            r.state = DriverState::Running;
            r.applied = 250;
            r.failed = 0;
            r.last_error = None;
        });
        plane.report(&mut mqtt, 60 * 60_000 + 5_000);
        assert_eq!(mqtt.published.len(), before + 1);
    }

    #[test]
    fn failed_report_backs_off_instead_of_spamming_every_tick() {
        struct FailingMqtt {
            attempts: usize,
        }
        impl MqttTransport for FailingMqtt {
            fn publish(
                &mut self,
                _topic: &str,
                _qos: QoS,
                _retain: bool,
                _payload: &[u8],
            ) -> Result<()> {
                self.attempts += 1;
                Err(anyhow::anyhow!("broker unreachable"))
            }
            fn subscribe(&mut self, _topic: &str, _qos: QoS) -> Result<()> {
                Ok(())
            }
            fn unsubscribe(&mut self, _topic: &str) -> Result<()> {
                Ok(())
            }
        }

        let (mut plane, _client, _) = setup();
        let mut mqtt = FailingMqtt { attempts: 0 };
        for i in 0..100i64 {
            plane.report(&mut mqtt, i * 50);
        }
        // 100 ticks over ~5 s should only attempt once.
        assert_eq!(mqtt.attempts, 1);
        plane.report(&mut mqtt, 5_000);
        assert_eq!(mqtt.attempts, 2);
    }

    #[test]
    fn delta_get_failure_retries_on_subsequent_report_tick() {
        struct FlakyGetMqtt {
            fail_get: bool,
            gets: usize,
        }
        impl MqttTransport for FlakyGetMqtt {
            fn publish(
                &mut self,
                topic: &str,
                _qos: QoS,
                _retain: bool,
                _payload: &[u8],
            ) -> Result<()> {
                if topic.ends_with("/get") {
                    self.gets += 1;
                    if self.fail_get {
                        return Err(anyhow::anyhow!("publish limit reached"));
                    }
                }
                Ok(())
            }
            fn subscribe(&mut self, _topic: &str, _qos: QoS) -> Result<()> {
                Ok(())
            }
            fn unsubscribe(&mut self, _topic: &str) -> Result<()> {
                Ok(())
            }
        }

        let (mut plane, _client, _) = setup();
        let mut store = MemStore::default();
        let mut mqtt = FlakyGetMqtt {
            fail_get: true,
            gets: 0,
        };

        let delta_topic = plane.topics().update_delta.clone();
        plane.handle(
            &delta_topic,
            br#"{"version":5,"state":{"cfg":{"v":3}}}"#,
            &mut mqtt,
            &mut store,
        );
        assert_eq!(mqtt.gets, 1);

        // First retry attempt still fails -> backs off 5 s.
        plane.report(&mut mqtt, 1_000);
        assert_eq!(mqtt.gets, 2);
        plane.report(&mut mqtt, 3_000);
        assert_eq!(mqtt.gets, 2);

        // Once limiter frees up, retry succeeds; an older get/accepted (v4 < v5)
        // must NOT cancel the pending retry, whereas v5 clears it.
        mqtt.fail_get = false;
        plane.report(&mut mqtt, 6_000);
        assert_eq!(mqtt.gets, 3);

        // Stale get/accepted v4 arrives (older than delta v5) -> retry remains armed.
        let get_accepted = plane.topics().get_accepted.clone();
        plane.handle(
            &get_accepted,
            br#"{"version":4,"state":{"desired":{"enabled":false}}}"#,
            &mut mqtt,
            &mut store,
        );
        plane.report(&mut mqtt, 12_000);
        assert_eq!(mqtt.gets, 4);

        // Authoritative get/accepted v5 arrives -> cancels pending retry.
        plane.handle(
            &get_accepted,
            br#"{"version":5,"state":{"desired":{"enabled":false}}}"#,
            &mut mqtt,
            &mut store,
        );
        plane.report(&mut mqtt, 18_000);
        assert_eq!(mqtt.gets, 4);
    }
}
