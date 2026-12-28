//! Lightweight opt-in HTTP control & stats server for `opcua-test-server`.
//!
//! Zero extra HTTP crate dependencies: plain `tokio::net::TcpListener` serving:
//!
//! * `GET  /stats`                   — active sessions, writes/s, fault/freeze/churn, tag count
//! * `POST /fault`                   — `{"enabled": true|false}`
//! * `POST /freeze`                  — `{"enabled": true|false}`
//! * `POST /churn`                   — `{"preset": "steady"|"normal"|"burst"}`
//! * `GET  /export-tags?format=csv|json`

use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::export;
use crate::perf::Churn;
use crate::server::{ServerStats, SharedControl};

const MAX_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
struct BoolBody {
    enabled: bool,
}

#[derive(Deserialize)]
struct ChurnBody {
    preset: String,
}

#[derive(Serialize)]
struct OkResponse<'a> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<ServerStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

pub(crate) fn spawn(
    listener: TcpListener,
    control: Arc<SharedControl>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let ctrl = Arc::clone(&control);
                    tokio::spawn(async move {
                        if let Err(e) = handle_connection(stream, &ctrl).await {
                            log::debug!("control HTTP error: {e}");
                        }
                    });
                }
                Err(e) => {
                    log::debug!("control HTTP listener stopped: {e}");
                    break;
                }
            }
        }
    })
}

async fn handle_connection(mut stream: TcpStream, control: &SharedControl) -> Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_REQUEST_BYTES {
            write_response(
                &mut stream,
                431,
                "application/json",
                br#"{"ok":false,"error":"request too large"}"#,
            )
            .await?;
            return Ok(());
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        write_response(
            &mut stream,
            400,
            "application/json",
            br#"{"ok":false,"error":"bad request"}"#,
        )
        .await?;
        return Ok(());
    };

    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_len > MAX_REQUEST_BYTES {
        write_response(
            &mut stream,
            413,
            "application/json",
            br#"{"ok":false,"error":"body too large"}"#,
        )
        .await?;
        return Ok(());
    }

    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = &buf[body_start..(body_start + content_len).min(buf.len())];

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (status, content_type, resp_body) = route(method, path, query, body, control);
    write_response(&mut stream, status, content_type, &resp_body).await
}

fn route(
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    control: &SharedControl,
) -> (u16, &'static str, Vec<u8>) {
    match (method, path) {
        ("GET", "/stats") => {
            let stats = control.stats();
            (
                200,
                "application/json",
                serde_json::to_vec(&stats).unwrap_or_default(),
            )
        }
        ("POST", "/fault") => match serde_json::from_slice::<BoolBody>(body) {
            Ok(req) => {
                control.set_fault(req.enabled);
                ok_stats(control)
            }
            Err(_) => err_json(400, "expected {\"enabled\": true|false}"),
        },
        ("POST", "/freeze") => match serde_json::from_slice::<BoolBody>(body) {
            Ok(req) => {
                control.set_frozen(req.enabled);
                ok_stats(control)
            }
            Err(_) => err_json(400, "expected {\"enabled\": true|false}"),
        },
        ("POST", "/churn") => match serde_json::from_slice::<ChurnBody>(body) {
            Ok(req) => match req.preset.parse::<Churn>() {
                Ok(churn) => {
                    control.set_churn(churn);
                    ok_stats(control)
                }
                Err(_) => err_json(400, "preset must be steady, normal, or burst"),
            },
            Err(_) => err_json(
                400,
                "expected {\"preset\": \"steady\"|\"normal\"|\"burst\"}",
            ),
        },
        ("GET", "/export-tags") => {
            let format = query_param(query, "format").unwrap_or("csv");
            match format.to_ascii_lowercase().as_str() {
                "json" => match export::format_json(&control.export_tags) {
                    Ok(json) => (200, "application/json", json.into_bytes()),
                    Err(_) => err_json(500, "failed to serialize tags"),
                },
                "csv" => (
                    200,
                    "text/csv; charset=utf-8",
                    export::format_csv(&control.export_tags).into_bytes(),
                ),
                _ => err_json(400, "format must be csv or json"),
            }
        }
        _ => err_json(404, "not found"),
    }
}

fn ok_stats(control: &SharedControl) -> (u16, &'static str, Vec<u8>) {
    let body = serde_json::to_vec(&OkResponse {
        ok: true,
        stats: Some(control.stats()),
        error: None,
    })
    .unwrap_or_default();
    (200, "application/json", body)
}

fn err_json(status: u16, msg: &'static str) -> (u16, &'static str, Vec<u8>) {
    let body = serde_json::to_vec(&OkResponse {
        ok: false,
        stats: None,
        error: Some(msg),
    })
    .unwrap_or_default();
    (status, "application/json", body)
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}
