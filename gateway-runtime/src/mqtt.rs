//! Minimal MQTT abstraction implemented by both `device-sdk` (ESP32-S3) and
//! `rumqttc` (`gateway-host`).

use anyhow::Result;

/// MQTT QoS levels supported by AWS IoT Core (no QoS 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QoS {
    /// Fire-and-forget (QoS 0).
    AtMostOnce,
    /// At-least-once delivery (QoS 1).
    AtLeastOnce,
}

/// Convenience constant matching the control-plane QoS.
pub const QOS1: QoS = QoS::AtLeastOnce;

/// The only MQTT operations the config plane and telemetry publisher need.
pub trait MqttTransport {
    /// Publishes a payload. Errors are recoverable; the caller decides whether
    /// to retry, buffer, or drop.
    fn publish(&mut self, topic: &str, qos: QoS, retain: bool, payload: &[u8]) -> Result<()>;
    /// Subscribes to a topic filter.
    fn subscribe(&mut self, topic: &str, qos: QoS) -> Result<()>;
    /// Drops a subscription so versioned bundle topics do not leak.
    fn unsubscribe(&mut self, topic: &str) -> Result<()>;
}
