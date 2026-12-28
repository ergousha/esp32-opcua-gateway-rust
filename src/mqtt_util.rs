//! Adapter implementing [`gateway_runtime::MqttTransport`] on the platform
//! SDK's MQTT client. Every publish passes the SDK's limiter.

use anyhow::{anyhow, Result};
use gateway_runtime::{MqttTransport, QoS};

/// Local newtype around `&device_sdk::Mqtt` satisfying Rust's orphan rules.
///
/// Tracks connection state explicitly because `esp_mqtt_client_publish` queues
/// QoS 1 messages into its own 30 s outbox while disconnected instead of
/// returning an error, which would bypass `Publisher`'s 512 KiB ring buffer.
pub struct SdkMqtt<'a> {
    /// Underlying platform SDK MQTT client.
    pub mqtt: &'a device_sdk::Mqtt,
    /// True when the MQTT session is currently connected.
    pub connected: bool,
}

impl MqttTransport for SdkMqtt<'_> {
    fn publish(&mut self, topic: &str, qos: QoS, retain: bool, payload: &[u8]) -> Result<()> {
        if !self.connected {
            return Err(anyhow!("MQTT session disconnected"));
        }
        let qos = match qos {
            QoS::AtMostOnce => 0,
            QoS::AtLeastOnce => 1,
        };
        self.mqtt.publish_message(&device_sdk::mqtt::Message {
            topic,
            payload,
            qos,
            retain,
        })
    }

    // Subscriptions are always QoS 1: AWS IoT has no QoS 2.
    fn subscribe(&mut self, topic: &str, _qos: QoS) -> Result<()> {
        device_sdk::Mqtt::subscribe(self.mqtt, topic)
    }

    fn unsubscribe(&mut self, topic: &str) -> Result<()> {
        device_sdk::Mqtt::unsubscribe(self.mqtt, topic)
    }
}
