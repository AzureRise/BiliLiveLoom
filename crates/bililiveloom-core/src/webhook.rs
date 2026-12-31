//! Minimal loopback HTTP server for BililiveRecorder WebHook events.
//! It only accepts small JSON POSTs on known webhook paths and never exposes a
//! general-purpose network service.

use crate::models::WebhookStatus;
use crate::events::EventSource;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Canonical BililiveRecorder WebHook endpoint (same spelling as upstream).
pub const WEBHOOK_PATH: &str = "/webhook/bililiverecorder";
/// Earlier CPUI builds registered this misspelled path; keep accepting it so
/// existing engine configs do not silently break.
pub const LEGACY_WEBHOOK_PATH: &str = "/webhook/biloliverecorder";
pub const CUSTOM_WEBHOOK_PATH: &str = "/webhook/custom";
pub const BLREC_WEBHOOK_PATH: &str = "/webhook/blrec";
pub const DDTV_WEBHOOK_PATH: &str = "/webhook/ddtv";
pub const ONELIVEREC_WEBHOOK_PATH: &str = "/webhook/oneliverec";

/// Canonical public provider endpoints shown as ingress hints in the desktop
/// UI (label, path), in display order. Kept next to [`WEBHOOK_ROUTES`] so the
/// advertised URLs and the accepted routes cannot drift apart.
pub const PUBLIC_WEBHOOK_HINTS: &[(&str, &str)] = &[
    ("custom", CUSTOM_WEBHOOK_PATH),
    ("blrec", BLREC_WEBHOOK_PATH),
    ("ddtv", DDTV_WEBHOOK_PATH),
    ("oneliverec", ONELIVEREC_WEBHOOK_PATH),
];

/// Single source of truth for WebHook route acceptance and ingress hints.
#[derive(Debug, Clone, Copy)]
pub struct WebhookRoute {
    pub path: &'static str,
    pub source: EventSource,
    pub public: bool,
}

pub const WEBHOOK_ROUTES: &[WebhookRoute] = &[
    WebhookRoute { path: WEBHOOK_PATH, source: EventSource::BililiveRecorder, public: true },
    WebhookRoute { path: LEGACY_WEBHOOK_PATH, source: EventSource::BililiveRecorder, public: true },
    WebhookRoute { path: "/webhook", source: EventSource::BililiveRecorder, public: true },
    WebhookRoute { path: "/webhooks/bililiverecorder", source: EventSource::BililiveRecorder, public: true },
    WebhookRoute { path: "/webhooks/biloliverecorder", source: EventSource::BililiveRecorder, public: true },
    WebhookRoute { path: CUSTOM_WEBHOOK_PATH, source: EventSource::Custom, public: true },
    WebhookRoute { path: BLREC_WEBHOOK_PATH, source: EventSource::Blrec, public: true },
    WebhookRoute { path: DDTV_WEBHOOK_PATH, source: EventSource::Ddtv, public: true },
    WebhookRoute { path: ONELIVEREC_WEBHOOK_PATH, source: EventSource::OneliveRec, public: true },
    WebhookRoute { path: "/webhook/internal-ffmpeg", source: EventSource::FfmpegInternal, public: false },
];

/// Source hint for a publicly reachable WebHook route.
pub fn public_webhook_source(path: &str) -> Option<EventSource> {
    WEBHOOK_ROUTES
        .iter()
        .find(|route| route.public && route.path == path)
        .map(|route| route.source)
}

/// Source hint for any route accepted by in-process ingestion.
pub fn ingest_source(path: &str) -> Option<EventSource> {
    WEBHOOK_ROUTES
        .iter()
        .find(|route| route.path == path)
        .map(|route| route.source)
}
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;

pub struct WebhookCounters {
    pub received: AtomicU64,
    pub rejected: AtomicU64,
    pub last_error: Mutex<Option<String>>,
}

impl Default for WebhookCounters {
    fn default() -> Self {
        Self {
            received: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }
}

pub struct WebhookServer {
    accepting: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    pub port: u16,
    pub counters: Arc<WebhookCounters>,
}

impl WebhookServer {
    pub fn start<F>(port: u16, handler: F) -> Result<Self, String>
    where
        F: Fn(&str, Value) -> Result<String, String> + Send + Sync + 'static,
    {
        let server = Self::prepare(port, handler)?;
        server.activate();
        Ok(server)
    }

    pub(crate) fn activate(&self) {
        self.accepting.store(true, Ordering::Release);
    }

    /// Bind and allocate the worker first. A failed configuration commit drops
    /// this listener without handling an uncommitted event.
    pub(crate) fn prepare<F>(port: u16, handler: F) -> Result<Self, String>
    where
        F: Fn(&str, Value) -> Result<String, String> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("无法监听 WebHook 端口 127.0.0.1:{port}：{e}"))?;
        let local_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("无法设置 WebHook 监听模式：{e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let accepting = Arc::new(AtomicBool::new(false));
        let ready = accepting.clone();
        let counters = Arc::new(WebhookCounters::default());
        let counters_flag = counters.clone();
        let handler = Arc::new(handler);
        let join = thread::Builder::new()
            .name("blt-webhook".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::SeqCst) {
                    if !ready.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let _ = handle_connection(stream, handler.as_ref(), &counters_flag);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(40));
                        }
                        Err(_) => thread::sleep(Duration::from_millis(100)),
                    }
                }
            })
            .map_err(|e| format!("无法启动 WebHook 线程：{e}"))?;
        Ok(Self {
            accepting,
            stop,
            join: Some(join),
            port: local_port,
            counters,
        })
    }

    pub fn status(&self) -> WebhookStatus {
        WebhookStatus {
            running: !self.stop.load(Ordering::SeqCst),
            address: format!("http://127.0.0.1:{}{WEBHOOK_PATH}", self.port),
            received: self.counters.received.load(Ordering::SeqCst),
            rejected: self.counters.rejected.load(Ordering::SeqCst),
            last_error: self.counters.last_error.lock().ok().and_then(|v| v.clone()),
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

fn find_header_end(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

fn read_request(stream: &mut TcpStream) -> Result<Option<Request>, String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        if let Some(pos) = find_header_end(&data) {
            header_end = pos;
            break;
        }
        if data.len() > MAX_HEADER_BYTES {
            return Err("请求头过大".into());
        }
        let n = stream.read(&mut chunk).map_err(|e| format!("读取请求失败：{e}"))?;
        if n == 0 {
            if data.is_empty() {
                return Ok(None);
            }
            return Err("请求在头部结束前断开".into());
        }
        data.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&data[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().ok_or_else(|| "缺少请求行".to_string())?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("").to_string();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-length" {
                content_length = value.parse::<usize>().ok();
            } else if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let mut body = data[header_end + 4..].to_vec();
    if chunked {
        let mut raw = body;
        loop {
            if raw.windows(5).any(|w| w == b"0\r\n\r\n") {
                break;
            }
            if raw.len() > MAX_BODY_BYTES + 64 * 1024 {
                return Err("请求体过大".into());
            }
            let n = stream.read(&mut chunk).map_err(|e| format!("读取请求体失败：{e}"))?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        body = decode_chunked(&raw)?;
    } else {
        let expected = content_length.unwrap_or(0);
        if expected > MAX_BODY_BYTES {
            return Err("请求体超过 2 MiB 上限".into());
        }
        while body.len() < expected {
            let n = stream.read(&mut chunk).map_err(|e| format!("读取请求体失败：{e}"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
            if body.len() > MAX_BODY_BYTES {
                return Err("请求体超过 2 MiB 上限".into());
            }
        }
        body.truncate(expected.max(0));
    }
    Ok(Some(Request { method, path, body }))
}

fn decode_chunked(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    loop {
        let Some(rel) = raw[cursor..].windows(2).position(|w| w == b"\r\n") else {
            return Err("chunked 请求体不完整".into());
        };
        let line_end = cursor + rel;
        let size_text = String::from_utf8_lossy(&raw[cursor..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "chunked 长度无效".to_string())?;
        cursor = line_end + 2;
        if size == 0 {
            break;
        }
        if cursor + size > raw.len() || out.len() + size > MAX_BODY_BYTES {
            return Err("chunked 请求体过大或不完整".into());
        }
        out.extend_from_slice(&raw[cursor..cursor + size]);
        cursor += size;
        if raw.get(cursor..cursor + 2) == Some(b"\r\n") {
            cursor += 2;
        } else {
            return Err("chunked 分隔符缺失".into());
        }
    }
    Ok(out)
}

fn respond(stream: &mut TcpStream, status: u16, reason: &str, body: &Value) {
    let payload = body.to_string();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

fn handle_connection<F>(mut stream: TcpStream, handler: &F, counters: &WebhookCounters) -> Result<(), String>
where
    F: Fn(&str, Value) -> Result<String, String>,
{
    let result = read_request(&mut stream);
    let request = match result {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err(err) => {
            counters.rejected.fetch_add(1, Ordering::SeqCst);
            *counters.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(err.clone());
            respond(&mut stream, 400, "Bad Request", &json!({"ok": false, "error": err}));
            return Ok(());
        }
    };
    if request.method == "GET" && (request.path == "/" || request.path == "/healthz" || request.path == WEBHOOK_PATH) {
        respond(
            &mut stream,
            200,
            "OK",
            &json!({
                "ok": true,
                "service": "BiliLiveLoom WebHook",
                "received": counters.received.load(Ordering::SeqCst),
                "rejected": counters.rejected.load(Ordering::SeqCst)
            }),
        );
        return Ok(());
    }
    if request.method != "POST" {
        respond(&mut stream, 405, "Method Not Allowed", &json!({"ok": false, "error": "only POST is accepted"}));
        return Ok(());
    }
    if public_webhook_source(&request.path).is_none() {
        counters.rejected.fetch_add(1, Ordering::SeqCst);
        let msg = format!("unknown webhook path: {}", request.path);
        *counters.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg.clone());
        respond(&mut stream, 404, "Not Found", &json!({"ok": false, "error": msg, "address": WEBHOOK_PATH}));
        return Ok(());
    }
    let value: Value = match serde_json::from_slice(&request.body) {
        Ok(v) => v,
        Err(err) => {
            counters.rejected.fetch_add(1, Ordering::SeqCst);
            let msg = format!("invalid JSON: {err}");
            *counters.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg.clone());
            respond(&mut stream, 400, "Bad Request", &json!({"ok": false, "error": msg}));
            return Ok(());
        }
    };
    match handler(&request.path, value) {
        Ok(message) => {
            counters.received.fetch_add(1, Ordering::SeqCst);
            respond(&mut stream, 200, "OK", &json!({"ok": true, "message": message}));
        }
        Err(err) => {
            counters.rejected.fetch_add(1, Ordering::SeqCst);
            *counters.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(err.clone());
            respond(&mut stream, 400, "Bad Request", &json!({"ok": false, "error": err}));
        }
    }
    Ok(())
}

/// Post a JSON payload over loopback. Used by tests and a few local health checks.
pub fn post_local(address: SocketAddr, path: &str, payload: &Value) -> Result<(u16, Value), String> {
    let body = payload.to_string();
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .map_err(|e| format!("连接 WebHook 失败：{e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(4))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(4))).ok();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).map_err(|e| format!("写入请求失败：{e}"))?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| format!("读取响应失败：{e}"))?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| "HTTP 响应不完整".to_string())?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn free_port() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn server_accepts_webhook_and_rejects_bad_paths_and_json() {
        let port = free_port();
        let mut server = WebhookServer::start(port, |_path, value| {
            Ok(format!("got {}", value["type"].as_str().unwrap_or("?")))
        })
        .unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let (status, body) = post_local(addr, WEBHOOK_PATH, &json!({"type":"recording.output.closed"})).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body["ok"], true);
        assert_eq!(body["message"], "got recording.output.closed");
        let (status, body) = post_local(addr, "/nope", &json!({})).unwrap();
        assert_eq!(status, 404);
        assert_eq!(body["ok"], false);
        // Malformed body.
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(b"POST /webhook HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{bad").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 400"));
        let status = server.status();
        assert_eq!(status.received, 1);
        assert_eq!(status.rejected, 2);
        assert!(status.running);
        server.stop();
        assert!(!server.status().running);
    }

    #[test]
    fn chunked_body_is_decoded() {
        assert_eq!(decode_chunked(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n").unwrap(), b"Wikipedia");
        assert!(decode_chunked(b"zz\r\n").is_err());
    }

    #[test]
    fn accepted_public_routes_share_one_source_table_and_never_expose_internal_ingress() {
        for route in WEBHOOK_ROUTES.iter().filter(|route| route.public) {
            assert_eq!(public_webhook_source(route.path), Some(route.source));
            assert_eq!(ingest_source(route.path), Some(route.source));
        }
        assert_eq!(public_webhook_source("/webhook/ddtv"), Some(EventSource::Ddtv));
        assert_eq!(public_webhook_source("/webhook/oneliverec"), Some(EventSource::OneliveRec));
        assert_eq!(ingest_source("/webhook/ddtv"), Some(EventSource::Ddtv));
        assert_eq!(ingest_source("/webhook/oneliverec"), Some(EventSource::OneliveRec));
        assert_eq!(EventSource::Ddtv.as_str(), "ddtv");
        assert_eq!(EventSource::OneliveRec.as_str(), "oneliverec");
        // Advertised ingress hints are canonical public routes. The recorder
        // itself is always shown from the server status address.
        for (label, path) in PUBLIC_WEBHOOK_HINTS {
            assert!(public_webhook_source(path).is_some(), "hint {label} is not a public route: {path}");
            assert!(!path.contains("biloliverecorder"), "hints must not advertise the legacy misspelling");
            assert!(!path.contains("bililiverecorder"), "the recorder address is shown from the status");
        }
        for (label, path) in [
            ("custom", CUSTOM_WEBHOOK_PATH),
            ("blrec", BLREC_WEBHOOK_PATH),
            ("ddtv", DDTV_WEBHOOK_PATH),
            ("oneliverec", ONELIVEREC_WEBHOOK_PATH),
        ] {
            assert!(
                PUBLIC_WEBHOOK_HINTS.iter().any(|(hint, hint_path)| *hint == label && *hint_path == path),
                "UI hints must list {label} at {path}"
            );
        }
        assert_eq!(public_webhook_source("/webhook/internal-ffmpeg"), None);
        assert_eq!(
            ingest_source("/webhook/internal-ffmpeg"),
            Some(EventSource::FfmpegInternal)
        );
        assert_eq!(public_webhook_source("/not-a-route"), None);
    }

    #[test]
    fn new_provider_routes_accept_post_and_reject_get_and_unknown_paths() {
        let port = free_port();
        let mut server = WebhookServer::start(port, |path, _| Ok(format!("accepted {path}"))).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        for path in [DDTV_WEBHOOK_PATH, ONELIVEREC_WEBHOOK_PATH] {
            let (status, body) = post_local(addr, path, &json!({"cmd": "RecordingEnd"})).unwrap();
            assert_eq!(status, 200, "{path}: {body}");
            assert_eq!(body["ok"], true);
            assert_eq!(body["message"], format!("accepted {path}"));
        }
        // The two new routes are POST-only like the rest of the public surface.
        for path in [DDTV_WEBHOOK_PATH, ONELIVEREC_WEBHOOK_PATH] {
            let mut stream = TcpStream::connect(addr).unwrap();
            write!(stream, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            assert!(reply.starts_with("HTTP/1.1 405"), "GET {path} must be rejected: {reply}");
        }
        let (status, _) = post_local(addr, "/webhook/not-a-provider", &json!({})).unwrap();
        assert_eq!(status, 404);
        server.stop();
    }
}
