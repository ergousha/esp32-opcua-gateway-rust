//! `rumqttc`-backed [`MqttTransport`] with a simulated device-SDK rolling
//! publish limiter.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use gateway_runtime::{MqttTransport, PublishLimiter, PublishLimits, QoS};
use rumqttc::{AsyncClient, Event, Incoming, MqttOptions, QoS as RumqttQoS};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::task::JoinHandle;

#[derive(Debug)]
pub enum MqttEvent {
    Connected,
    Disconnected,
    Message { topic: String, data: Vec<u8> },
}

pub struct RumqttcTransport {
    client: AsyncClient,
    connected: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    limiter: Arc<Mutex<PublishLimiter>>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl RumqttcTransport {
    pub fn connect(
        client_id: &str,
        host: &str,
        port: u16,
        max_packet_bytes: usize,
        limits: PublishLimits,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> (Self, UnboundedReceiver<MqttEvent>, JoinHandle<()>) {
        let mut opts = MqttOptions::new(client_id, host, port);
        opts.set_keep_alive(Duration::from_secs(30));
        // Reserve headroom for the MQTT topic and fixed/variable headers.
        let packet_cap = max_packet_bytes.saturating_add(1_024).max(65_536 + 1_024);
        opts.set_max_packet_size(packet_cap, packet_cap);

        let (client, mut eventloop) = AsyncClient::new(opts, 128);
        let (tx, rx) = mpsc::unbounded_channel();
        let connected = Arc::new(AtomicBool::new(false));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let connected_task = Arc::clone(&connected);
        let shutting_down_task = Arc::clone(&shutting_down);

        let task = tokio::spawn(async move {
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                        connected_task.store(true, Ordering::SeqCst);
                        let _ = tx.send(MqttEvent::Connected);
                    }
                    Ok(Event::Incoming(Incoming::Publish(p))) => {
                        let _ = tx.send(MqttEvent::Message {
                            topic: p.topic,
                            data: p.payload.to_vec(),
                        });
                    }
                    Ok(Event::Outgoing(rumqttc::Outgoing::Disconnect))
                        if shutting_down_task.load(Ordering::SeqCst) =>
                    {
                        connected_task.store(false, Ordering::SeqCst);
                        break;
                    }
                    Ok(Event::Incoming(Incoming::Disconnect)) => {
                        if connected_task.swap(false, Ordering::SeqCst) {
                            let _ = tx.send(MqttEvent::Disconnected);
                        }
                        if shutting_down_task.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if connected_task.swap(false, Ordering::SeqCst) {
                            let _ = tx.send(MqttEvent::Disconnected);
                        }
                        if shutting_down_task.load(Ordering::SeqCst) {
                            break;
                        }
                        log::warn!("MQTT eventloop error: {e}; retrying in 2 s");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });

        let transport = Self {
            client,
            connected,
            shutting_down,
            limiter: Arc::new(Mutex::new(PublishLimiter::new(limits))),
            clock,
        };
        (transport, rx, task)
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Requests a clean MQTT DISCONNECT and waits up to `timeout` for the
    /// event loop to flush queued packets before aborting it.
    pub async fn disconnect_and_drain(&mut self, mut task: JoinHandle<()>, timeout: Duration) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let _ = self.client.disconnect().await;
        if tokio::time::timeout(timeout, &mut task).await.is_err() {
            log::warn!("MQTT drain timed out after {timeout:?}; aborting event loop");
            task.abort();
        }
    }

    pub fn limiter_snapshot(&self, now_ms: i64) -> (u32, u64) {
        let mut guard = self.limiter.lock().unwrap_or_else(|e| e.into_inner());
        (guard.available(now_ms), guard.refused_total())
    }
}

fn map_qos(qos: QoS) -> RumqttQoS {
    match qos {
        QoS::AtMostOnce => RumqttQoS::AtMostOnce,
        QoS::AtLeastOnce => RumqttQoS::AtLeastOnce,
    }
}

impl MqttTransport for RumqttcTransport {
    fn publish(&mut self, topic: &str, qos: QoS, retain: bool, payload: &[u8]) -> Result<()> {
        if !self.is_connected() {
            return Err(anyhow!("MQTT broker disconnected"));
        }
        let now_ms = (self.clock)();
        {
            let mut limiter = self.limiter.lock().unwrap_or_else(|e| e.into_inner());
            limiter
                .admit(payload.len(), now_ms)
                .map_err(|r| anyhow!("{r}"))?;
        }
        self.client
            .try_publish(topic, map_qos(qos), retain, payload.to_vec())
            .map_err(|e| anyhow!("MQTT publish to {topic} failed: {e}"))
    }

    fn subscribe(&mut self, topic: &str, qos: QoS) -> Result<()> {
        self.client
            .try_subscribe(topic, map_qos(qos))
            .map_err(|e| anyhow!("MQTT subscribe to {topic} failed: {e}"))
    }

    fn unsubscribe(&mut self, topic: &str) -> Result<()> {
        self.client
            .try_unsubscribe(topic)
            .map_err(|e| anyhow!("MQTT unsubscribe from {topic} failed: {e}"))
    }
}
