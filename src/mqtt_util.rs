//! Adapter implementing [`gateway_runtime::MqttTransport`] on the platform
//! SDK's MQTT client. Every publish passes the SDK's limiter.

use anyhow::Result;
use gateway_runtime::{MqttTransport, QoS};

/// Local newtype around `&device_sdk::Mqtt` satisfying Rust's orphan rules.
pub struct SdkMqtt<'a>(pub &'a device_sdk::Mqtt);

impl MqttTransport for SdkMqtt<'_> {
    fn publish(&mut self, topic: &str, qos: QoS, retain: bool, payload: &[u8]) -> Result<()> {
        let qos = match qos {
            QoS::AtMostOnce => 0,
            QoS::AtLeastOnce => 1,
        };
        self.0.publish_message(&device_sdk::mqtt::Message {
            topic,
            payload,
            qos,
            retain,
        })
    }

    // Subscriptions are always QoS 1: AWS IoT has no QoS 2.
    fn subscribe(&mut self, topic: &str, _qos: QoS) -> Result<()> {
        device_sdk::Mqtt::subscribe(self.0, topic)
    }

    fn unsubscribe(&mut self, topic: &str) -> Result<()> {
        device_sdk::Mqtt::unsubscribe(self.0, topic)
    }
}
