//! Optional lightweight JSON `/metrics` and `/healthz` HTTP server.

use std::sync::{Arc, Mutex};

use gateway_core::health::Reported;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Serialize)]
pub struct StoreForwardMetrics {
    pub pending_batches: usize,
    pub pending_bytes: usize,
    pub cap_bytes: usize,
    pub dropped_batches: u64,
    pub published_batches: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LimiterMetrics {
    pub publishes_per_min: u32,
    pub max_message_bytes: usize,
    pub available: u32,
    pub refused_total: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsSnapshot {
    pub thing: String,
    pub mqtt_connected: bool,
    pub telemetry_enabled: bool,
    pub rss_bytes: u64,
    pub reported: Reported,
    pub store_forward: StoreForwardMetrics,
    pub limiter: LimiterMetrics,
}

pub fn spawn(port: u16, snapshot: Arc<Mutex<MetricsSnapshot>>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let addr = format!("0.0.0.0:{port}");
        let listener = match TcpListener::bind(&addr).await {
            Ok(l) => {
                log::info!("metrics server listening on http://{addr}/metrics");
                l
            }
            Err(e) => {
                log::error!("failed to bind metrics server on {addr}: {e}");
                return;
            }
        };

        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let snap = Arc::clone(&snapshot);
            tokio::spawn(async move {
                let mut req = [0u8; 1024];
                let n = stream.read(&mut req).await.unwrap_or(0);
                let first_line = std::str::from_utf8(&req[..n])
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = match path {
                    "/healthz" => ("200 OK", r#"{"status":"ok"}"#.to_string()),
                    "/metrics" | "/" => {
                        let data = snap.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        match serde_json::to_string(&data) {
                            Ok(json) => ("200 OK", json),
                            Err(e) => {
                                ("500 Internal Server Error", format!(r#"{{"error":"{e}"}}"#))
                            }
                        }
                    }
                    _ => ("404 Not Found", r#"{"error":"not found"}"#.to_string()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    })
}

/// Best-effort resident set size in bytes (Linux `/proc/self/statm`, 0 elsewhere).
pub fn rss_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/proc/self/statm") {
            if let Some(pages) = content
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
            {
                return pages * 4096;
            }
        }
    }
    0
}
