//! Minimal, upload-only WebDAV client used by the "WebDAV 同步" task.
//!
//! Supports MKCOL, HEAD/PROPFIND existence checks and streaming PUT with Basic
//! auth. It never deletes remote files. Redirects are disabled on purpose so
//! credentials cannot be forwarded to another host.

use crate::models::WebDavSpec;
use crate::process::CancelToken;
use base64::Engine as _;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct RemoteFile {
    pub local: PathBuf,
    /// Slash-separated path relative to the source root.
    pub relative: String,
    pub size: u64,
    pub skip_in_batch: bool,
}

#[derive(Debug)]
pub enum WebDavError {
    Cancelled,
    Failed(String),
}

impl From<String> for WebDavError {
    fn from(value: String) -> Self {
        WebDavError::Failed(value)
    }
}

pub enum UploadEvent {
    FileStart { index: usize, total: usize, relative: String, size: u64 },
    FileSkipped { relative: String },
    FileUploaded { relative: String, url: String },
}

/// RFC 3986 percent-encoding for one path segment (UTF-8 aware).
pub fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len() + 8);
    for byte in segment.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(*byte as char),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn auth_header(spec: &WebDavSpec) -> Result<Option<String>, String> {
    let username = spec.username.trim();
    let password = if let Some(id) = &spec.credential_id {
        let base = url::Url::parse(&spec.base_url).map_err(|_| "WebDAV 地址无效")?;
        if base.scheme() != "https" || !base.username().is_empty() || base.password().is_some() {
            return Err("保存的 WebDAV 凭据只能用于 HTTPS 集合地址".into());
        }
        crate::webdav_credentials::read(id, &spec.base_url, username)?
    } else if spec.password.is_empty() && spec.use_environment_password {
        std::env::var("BLT_WEBDAV_PASSWORD").unwrap_or_default()
    } else {
        spec.password.clone()
    };
    if username.is_empty() && password.is_empty() {
        return Ok(None);
    }
    let token = format!("{username}:{password}");
    Ok(Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(token.as_bytes()))))
}

pub fn check_saved_credential(spec: &WebDavSpec) -> Result<(), String> {
    if spec.credential_id.is_some() {
        auth_header(spec)?;
    }
    Ok(())
}

/// Check the base collection without creating a remote directory.
pub fn probe_connection(spec: &WebDavSpec) -> Result<(), String> {
    crate::models::validate_spec(&crate::models::TaskSpec::Webdav(spec.clone()))?;
    if !spec.password.is_empty()
        && url::Url::parse(&spec.base_url).ok().is_none_or(|url| url.scheme() != "https")
    {
        return Err("带密码的连接测试需要 HTTPS".into());
    }
    let auth = auth_header(spec)?;
    match remote_exists(&agent(), &auth, &base_url(spec)) {
        Ok(true) => Ok(()),
        Ok(false) => Err("找不到 WebDAV 集合，请检查服务地址".into()),
        Err(WebDavError::Failed(message)) => Err(message),
        Err(WebDavError::Cancelled) => Err("连接测试已取消".into()),
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .timeout_write(Duration::from_secs(120))
        .redirects(0)
        .user_agent("BiliLiveLoom-CPUI/0.2 WebDAV upload")
        .build()
}

fn base_url(spec: &WebDavSpec) -> String {
    spec.base_url.trim().trim_end_matches('/').to_string()
}

fn remote_segments(spec: &WebDavSpec) -> Vec<String> {
    spec.remote_dir
        .trim()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(encode_segment)
        .collect()
}

fn url_join(base: &str, segments: &[String]) -> String {
    if segments.is_empty() {
        base.to_string()
    } else {
        format!("{base}/{}", segments.join("/"))
    }
}

fn status_of(err: &ureq::Error) -> Option<u16> {
    match err {
        ureq::Error::Status(code, _) => Some(*code),
        _ => None,
    }
}

fn describe_http(method: &str, url: &str, err: &ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => match *code {
            301 | 302 | 303 | 307 | 308 => format!("{method} {url} 被重定向（HTTP {code}）；请直接填写最终集合地址，出于凭据安全不跟随跨站重定向"),
            401 => format!("{method} {url} 认证失败（HTTP 401），请检查 WebDAV 用户名/密码"),
            403 => format!("{method} {url} 被拒绝（HTTP 403），请检查该账号的写入权限"),
            404 => format!("{method} {url} 返回 404（集合或文件不存在）"),
            409 => format!("{method} {url} 返回 409（父集合不存在或路径冲突）"),
            507 => format!("{method} {url} 返回 507（远端空间不足）"),
            code => format!("{method} {url} 返回 HTTP {code}"),
        },
        ureq::Error::Transport(t) => format!("{method} {url} 网络错误：{t}"),
    }
}

fn mkcol(agent: &ureq::Agent, auth: &Option<String>, url: &str) -> Result<(), WebDavError> {
    let mut req = agent.request("MKCOL", url);
    if let Some(auth) = auth {
        req = req.set("Authorization", auth);
    }
    match req.call() {
        Ok(resp) if matches!(resp.status(), 200 | 201 | 204 | 405) => Ok(()),
        Ok(resp) => Err(WebDavError::Failed(format!("MKCOL {url} 返回 HTTP {}", resp.status()))),
        Err(ureq::Error::Status(405, _)) => Ok(()), // already exists
        Err(ureq::Error::Status(201, _)) => Ok(()),
        Err(err) => Err(WebDavError::Failed(describe_http("MKCOL", url, &err))),
    }
}

fn ensure_remote_dirs(
    agent: &ureq::Agent,
    auth: &Option<String>,
    base: &str,
    root_segments: &[String],
    made: &mut HashSet<String>,
) -> Result<(), WebDavError> {
    // Build cumulative URLs for the configured remote_dir.
    for depth in 1..=root_segments.len() {
        let url = url_join(base, &root_segments[..depth]);
        if made.insert(url.clone()) {
            mkcol(agent, auth, &url)?;
        }
    }
    Ok(())
}

/// HEAD, with PROPFIND fallback for servers that reject HEAD on collections.
fn remote_exists(agent: &ureq::Agent, auth: &Option<String>, url: &str) -> Result<bool, WebDavError> {
    let mut req = agent.head(url);
    if let Some(auth) = auth {
        req = req.set("Authorization", auth);
    }
    match req.call() {
        Ok(resp) if (200..300).contains(&resp.status()) => return Ok(true),
        Ok(resp) if resp.status() == 404 => return Ok(false),
        Ok(resp) if resp.status() == 405 => {}
        Ok(resp) => return Err(WebDavError::Failed(format!("HEAD {url} 返回 HTTP {}", resp.status()))),
        Err(err) if status_of(&err) == Some(404) => return Ok(false),
        Err(err) if status_of(&err) == Some(405) => {}
        Err(err) => return Err(WebDavError::Failed(describe_http("HEAD", url, &err))),
    }
    let mut req = agent.request("PROPFIND", url).set("Depth", "0");
    if let Some(auth) = auth {
        req = req.set("Authorization", auth);
    }
    match req.call() {
        Ok(resp) if resp.status() == 207 || (200..300).contains(&resp.status()) => Ok(true),
        Ok(resp) if resp.status() == 404 => Ok(false),
        Ok(resp) => Err(WebDavError::Failed(format!("PROPFIND {url} 返回 HTTP {}", resp.status()))),
        Err(err) if status_of(&err) == Some(404) => Ok(false),
        Err(err) => Err(WebDavError::Failed(describe_http("PROPFIND", url, &err))),
    }
}

/// A reader that aborts the HTTP body once cancellation is requested. ureq
/// pulls the body in small chunks, so a large PUT stops shortly after cancel
/// rather than waiting for the whole file/timeout.
struct CancelReader<'a> {
    file: File,
    cancel: &'a CancelToken,
}

impl Read for CancelReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "WebDAV upload cancelled"));
        }
        self.file.read(buf)
    }
}

fn put_file(agent: &ureq::Agent, auth: &Option<String>, url: &str, file: &RemoteFile, cancel: &CancelToken, create_only: bool) -> Result<bool, WebDavError> {
    let handle = File::open(&file.local).map_err(|e| WebDavError::Failed(format!("无法打开 {}：{e}", file.local.display())))?;
    let reader = CancelReader { file: handle, cancel };
    let mut req = agent
        .put(url)
        .set("Content-Type", "application/octet-stream")
        .set("Content-Length", &file.size.to_string());
    if let Some(auth) = auth {
        req = req.set("Authorization", auth);
    }
    if create_only {
        req = req.set("If-None-Match", "*");
    }
    match req.send(reader) {
        Ok(resp) if matches!(resp.status(), 200 | 201 | 204) => Ok(true),
        Ok(resp) => Err(WebDavError::Failed(format!("PUT {url} 返回 HTTP {}", resp.status()))),
        Err(err) if status_of(&err) == Some(201) || status_of(&err) == Some(204) => Ok(true),
        Err(err) if create_only && status_of(&err) == Some(412) => Ok(false),
        Err(_) if cancel.is_cancelled() => Err(WebDavError::Cancelled),
        Err(err) => Err(WebDavError::Failed(describe_http("PUT", url, &err))),
    }
}

/// Collect source files. Symlinks are ignored so a sync cannot escape the
/// selected tree. The result is deterministic (sorted by slash-separated path).
pub fn collect_files(spec: &WebDavSpec) -> Result<Vec<RemoteFile>, String> {
    let mut files = Vec::new();
    let mut originals = HashSet::new();
    let mut remote_files = HashSet::new();
    let mut remote_dirs = HashSet::new();
    let excluded: HashSet<_> = spec.retry_skip_sources.iter().filter_map(|path| fs::canonicalize(path).ok()).collect();
    for source in std::iter::once(&spec.source).chain(&spec.additional_sources) {
        for mut file in collect_source(Path::new(source.trim()), spec.recursive)? {
            let normalized = fs::canonicalize(&file.local).map_err(|err| format!("无法解析同步源：{err}"))?;
            if excluded.contains(&normalized) || !originals.insert(normalized) {
                continue;
            }
            if files.len() >= 10_000 {
                return Err("WebDAV 同步一次最多处理 10000 个文件".into());
            }
            let key = file.relative.to_lowercase();
            let parents: Vec<_> = key.match_indices('/').map(|(index, _)| &key[..index]).collect();
            if remote_dirs.contains(&key) || parents.iter().any(|parent| remote_files.contains(*parent)) {
                return Err(format!("远端文件和目录重名：{}", file.relative));
            }
            if remote_files.contains(&key) {
                if !spec.skip_existing {
                    return Err(format!("多个输入会覆盖同一远端目标：{}", file.relative));
                }
                file.skip_in_batch = true;
            } else {
                remote_dirs.extend(parents.into_iter().map(str::to_owned));
                remote_files.insert(key);
            }
            files.push(file);
        }
    }
    Ok(files)
}

fn collect_source(source: &Path, recursive: bool) -> Result<Vec<RemoteFile>, String> {
    if source.as_os_str().is_empty() {
        return Err("请选择 WebDAV 同步源".into());
    }
    let meta = fs::metadata(source).map_err(|e| format!("WebDAV 同步源不可读取 {}：{e}", source.display()))?;
    if !meta.is_file() && !meta.is_dir() {
        return Err(format!("WebDAV 同步源不是普通文件或目录：{}", source.display()));
    }
    let mut out = Vec::new();
    if source.is_file() {
        let name = source
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .ok_or_else(|| "无法取得源文件名".to_string())?;
        let size = fs::metadata(source).map_err(|e| format!("无法读取 {}：{e}", source.display()))?.len();
        out.push(RemoteFile { local: source.to_path_buf(), relative: name, size, skip_in_batch: false });
        return Ok(out);
    }
    fn walk(dir: &Path, prefix: &str, recursive: bool, out: &mut Vec<RemoteFile>) -> Result<(), String> {
        let entries = fs::read_dir(dir).map_err(|e| format!("无法读取目录 {}：{e}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if ft.is_dir() {
                if recursive {
                    walk(&path, &relative, recursive, out)?;
                }
            } else if ft.is_file() {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(RemoteFile { local: path, relative, size, skip_in_batch: false });
                if out.len() > 10_000 {
                    return Err("WebDAV 同步一次最多处理 10000 个文件，请选择更小的目录".into());
                }
            }
        }
        Ok(())
    }
    walk(source, "", recursive, &mut out)?;
    out.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(out)
}

/// Upload files to `<base_url>/<remote_dir>/<relative path>`.
#[derive(Debug, Clone, Default)]
pub struct UploadOutcome {
    /// Remote URLs successfully uploaded before any failure/cancellation.
    pub outputs: Vec<String>,
    /// Present when a file failed after some earlier files had succeeded.
    pub failure: Option<String>,
}

/// Upload tasks with partial-result reporting. A root/setup/cancellation error
/// is an `Err`; a per-file failure returns `Ok(UploadOutcome { failure: Some(..),
/// outputs: [already uploaded URLs] })`.
pub fn upload_all_report<F: FnMut(UploadEvent)>(
    spec: &WebDavSpec,
    cancel: &CancelToken,
    on_event: &mut F,
) -> Result<UploadOutcome, WebDavError> {
    let files = collect_files(spec)?;
    let auth = auth_header(spec)?;
    let base = base_url(spec);
    let root = remote_segments(spec);
    let agent = agent();
    let mut made: HashSet<String> = HashSet::new();
    // Ensure the configured root collection chain exists even if the source is empty.
    ensure_remote_dirs(&agent, &auth, &base, &root, &mut made)?;
    let mut outputs: Vec<String> = Vec::new();
    let total = files.len();
    for (i, file) in files.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(WebDavError::Cancelled);
        }
        if file.skip_in_batch {
            on_event(UploadEvent::FileSkipped { relative: file.relative.clone() });
            continue;
        }
        on_event(UploadEvent::FileStart { index: i, total, relative: file.relative.clone(), size: file.size });
        let rel_segments: Vec<String> = file.relative.split('/').map(encode_segment).collect();
        let parent_count = rel_segments.len().saturating_sub(1);
        let mut target_segments = root.clone();
        let mut failure: Option<String> = None;
        // Create parent collections for nested files.
        for depth in 1..=parent_count {
            target_segments.push(rel_segments[depth - 1].clone());
            let dir_url = url_join(&base, &target_segments);
            if made.insert(dir_url.clone()) {
                if let Err(err) = mkcol(&agent, &auth, &dir_url) {
                    match err {
                        WebDavError::Cancelled => return Err(WebDavError::Cancelled),
                        WebDavError::Failed(msg) => {
                            failure = Some(msg);
                            break;
                        }
                    }
                }
            }
        }
        let url = url_join(&base, &rel_segments_with_root(&root, &rel_segments));
        if failure.is_none() && spec.skip_existing {
            match remote_exists(&agent, &auth, &url) {
                Ok(true) => {
                    on_event(UploadEvent::FileSkipped { relative: file.relative.clone() });
                    continue;
                }
                Ok(false) => {}
                Err(WebDavError::Cancelled) => return Err(WebDavError::Cancelled),
                Err(WebDavError::Failed(msg)) => failure = Some(msg),
            }
        }
        if failure.is_none() {
            if cancel.is_cancelled() {
                return Err(WebDavError::Cancelled);
            }
            match put_file(&agent, &auth, &url, file, cancel, spec.skip_existing) {
                Ok(true) => {}
                Ok(false) => {
                    on_event(UploadEvent::FileSkipped { relative: file.relative.clone() });
                    continue;
                }
                Err(WebDavError::Cancelled) => return Err(WebDavError::Cancelled),
                Err(WebDavError::Failed(msg)) => failure = Some(msg),
            }
        }
        if let Some(msg) = failure {
            return Ok(UploadOutcome {
                outputs,
                failure: Some(format!("{}：{msg}", file.relative)),
            });
        }
        outputs.push(url.clone());
        on_event(UploadEvent::FileUploaded { relative: file.relative.clone(), url });
    }
    Ok(UploadOutcome { outputs, failure: None })
}

/// Convenience wrapper for tests and callers that only need all-or-error.
pub fn upload_all<F: FnMut(UploadEvent)>(
    spec: &WebDavSpec,
    cancel: &CancelToken,
    on_event: &mut F,
) -> Result<Vec<String>, WebDavError> {
    let outcome = upload_all_report(spec, cancel, on_event)?;
    match outcome.failure {
        Some(message) => Err(WebDavError::Failed(message)),
        None => Ok(outcome.outputs),
    }
}

fn rel_segments_with_root(root: &[String], rel: &[String]) -> Vec<String> {
    let mut all = root.to_vec();
    all.extend(rel.iter().cloned());
    all
}

/// Test/support helper: produce the remote URL for a file without uploading.
pub fn target_url(spec: &WebDavSpec, relative: &str) -> String {
    let mut all = remote_segments(spec);
    all.extend(relative.split('/').filter(|s| !s.is_empty()).map(encode_segment));
    url_join(&base_url(spec), &all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn percent_encoding_and_urls_are_safe_for_unicode_and_spaces() {
        assert_eq!(encode_segment("a b"), "a%20b");
        assert_eq!(encode_segment("录播 2026.mp4"), "%E5%BD%95%E6%92%AD%202026.mp4");
        assert_eq!(encode_segment("../x"), "..%2Fx");
        let spec = WebDavSpec {
            base_url: "https://dav.example.com/base/".into(),
            remote_dir: "/备份/录播/".into(),
            ..WebDavSpec::default()
        };
        assert_eq!(
            target_url(&spec, "深夜/第 1 段.mp4"),
            "https://dav.example.com/base/%E5%A4%87%E4%BB%BD/%E5%BD%95%E6%92%AD/%E6%B7%B1%E5%A4%9C/%E7%AC%AC%201%20%E6%AE%B5.mp4"
        );
    }

    #[test]
    fn collect_files_is_recursive_sorted_and_skips_symlinks() {
        let dir = std::env::temp_dir().join(format!("blt-dav-collect-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("b.txt"), b"bb").unwrap();
        fs::write(dir.join("sub/a.txt"), b"aaa").unwrap();
        let mut spec = WebDavSpec { source: dir.to_string_lossy().into(), recursive: false, ..WebDavSpec::default() };
        let top = collect_files(&spec).unwrap();
        assert_eq!(top.iter().map(|f| f.relative.as_str()).collect::<Vec<_>>(), vec!["b.txt"]);
        spec.recursive = true;
        let all = collect_files(&spec).unwrap();
        assert_eq!(all.iter().map(|f| f.relative.as_str()).collect::<Vec<_>>(), vec!["b.txt", "sub/a.txt"]);
        assert_eq!(all.iter().map(|f| f.size).sum::<u64>(), 5);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_token_interrupts_upload_reader_between_chunks() {
        let dir = std::env::temp_dir().join(format!("blt-dav-cancel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("large.bin");
        fs::write(&path, vec![42u8; 128 * 1024]).unwrap();
        let token = CancelToken::new();
        token.cancel();
        let mut reader = CancelReader { file: File::open(&path).unwrap(), cancel: &token };
        let mut buf = [0u8; 64];
        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        let _ = fs::remove_dir_all(&dir);
    }

    struct MockState {
        files: Mutex<std::collections::HashMap<String, Vec<u8>>>,
        puts: AtomicUsize,
        fail_put_substring: Mutex<Option<String>>,
        race_on_put: AtomicBool,
    }

    fn mock_server(expected_auth: &'static str) -> (String, Arc<MockState>, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(MockState {
            files: Mutex::new(std::collections::HashMap::new()),
            puts: AtomicUsize::new(0),
            fail_put_substring: Mutex::new(None),
            race_on_put: AtomicBool::new(false),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let st = state.clone();
        let sp = stop.clone();
        let handle = thread::spawn(move || {
            while !sp.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let mut headers = std::collections::HashMap::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let mut body = Vec::new();
                if let Some(len) = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
                    body.resize(len, 0);
                    if reader.read_exact(&mut body).is_err() {
                        continue;
                    }
                }
                let (status, reason) = if headers.get("authorization").map(String::as_str) != Some(expected_auth) {
                    (401, "Unauthorized")
                } else {
                    match method.as_str() {
                        "MKCOL" => {
                            // 405 when the collection already exists (from a file prefix or prior call).
                            let files = st.files.lock().unwrap();
                            let exists = files.keys().any(|k| k.starts_with(&format!("{}/", target)));
                            drop(files);
                            if exists { (405, "Method Not Allowed") } else { (201, "Created") }
                        }
                        "HEAD" | "PROPFIND" => {
                            let files = st.files.lock().unwrap();
                            let exists = files.contains_key(&target) || files.keys().any(|k| k.starts_with(&format!("{}/", target)));
                            drop(files);
                            if method == "HEAD" { (if exists { 200 } else { 404 }, if exists { "OK" } else { "Not Found" }) } else if exists { (207, "Multi-Status") } else { (404, "Not Found") }
                        }
                        "PUT" => {
                            if headers.get("if-none-match").is_some_and(|value| value == "*")
                                && st.race_on_put.swap(false, Ordering::SeqCst)
                            {
                                st.files.lock().unwrap().insert(target.clone(), b"concurrent writer".to_vec());
                                let _ = write!(stream, "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                continue;
                            }
                            let fail = st
                                .fail_put_substring
                                .lock()
                                .unwrap()
                                .as_ref()
                                .is_some_and(|needle| target.contains(needle.as_str()));
                            if fail {
                                (500, "Internal Server Error")
                            } else {
                                st.files.lock().unwrap().insert(target.clone(), body);
                                st.puts.fetch_add(1, Ordering::SeqCst);
                                (201, "Created")
                            }
                        }
                        _ => (405, "Method Not Allowed"),
                    }
                };
                let _ = write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), state, stop, handle)
    }

    #[test]
    fn multi_source_webdav_skips_duplicate_target_and_refuses_batch_overwrite() {
        let dir = std::env::temp_dir().join(format!("blt-webdav-batch-{}", uuid::Uuid::new_v4()));
        let one = dir.join("one");
        let two = dir.join("two");
        fs::create_dir_all(&one).unwrap();
        fs::create_dir_all(&two).unwrap();
        fs::write(one.join("clip.mp4"), b"first input").unwrap();
        fs::write(two.join("clip.mp4"), b"second input").unwrap();
        let (base_url, state, stop, handle) = mock_server("Basic dTpw");
        let mut spec = WebDavSpec {
            source: one.to_string_lossy().into_owned(),
            additional_sources: vec![two.to_string_lossy().into_owned()],
            base_url, username: "u".into(), password: "p".into(),
            skip_existing: true, ..Default::default()
        };
        let files = collect_files(&spec).unwrap();
        assert!(!files[0].skip_in_batch && files[1].skip_in_batch);
        let outputs = upload_all(&spec, &CancelToken::new(), &mut |_| {}).unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(state.files.lock().unwrap()["/clip.mp4"], b"first input");
        spec.skip_existing = false;
        assert!(collect_files(&spec).unwrap_err().contains("覆盖同一远端目标"));
        assert_eq!(state.puts.load(Ordering::SeqCst), 1);
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_credential_reference_rejects_plain_http_before_reading() {
        let spec = WebDavSpec {
            base_url: "http://dav.example.com/".into(),
            credential_id: Some(uuid::Uuid::new_v4().to_string()),
            ..Default::default()
        };
        assert!(check_saved_credential(&spec).unwrap_err().contains("HTTPS"));
        let legacy: WebDavSpec = serde_json::from_str(r#"{"source":"video.mp4","password":"legacy"}"#).unwrap();
        assert_eq!(legacy.password, "legacy");
        assert!(legacy.use_environment_password);
        assert!(legacy.credential_id.is_none());
    }

    #[test]
    fn no_overwrite_protects_remote_file_created_between_probe_and_put() {
        let dir = std::env::temp_dir().join(format!("blt-webdav-race-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("test.txt");
        fs::write(&file, b"mine").unwrap();
        let (base_url, state, stop, handle) = mock_server("Basic dTpw");
        let spec = WebDavSpec {
            source: file.to_string_lossy().into_owned(),
            base_url, username: "u".into(), password: "p".into(),
            skip_existing: true, ..Default::default()
        };
        state.race_on_put.store(true, Ordering::SeqCst);
        let mut skipped = false;
        let out = upload_all(&spec, &CancelToken::new(), &mut |event| {
            skipped |= matches!(event, UploadEvent::FileSkipped { .. });
        }).unwrap();
        assert!(out.is_empty() && skipped);
        assert_eq!(state.files.lock().unwrap()["/test.txt"], b"concurrent writer");
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        fs::remove_file(file).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn uploads_with_auth_creates_dirs_skips_existing_and_overwrites_on_request() {
        let expected = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(b"tester:secret"));
        let (base, state, stop, handle) = mock_server(Box::leak(expected.into_boxed_str()));
        let dir = std::env::temp_dir().join(format!("blt-dav-upload-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a 一.txt"), b"first").unwrap();
        fs::write(dir.join("sub/b.txt"), b"second").unwrap();
        let spec = WebDavSpec {
            source: dir.to_string_lossy().into(),
            base_url: format!("{base}/dav"),
            username: "tester".into(),
            password: "secret".into(),
            remote_dir: "备份/录播".into(),
            recursive: true,
            skip_existing: true,
            ..Default::default()
        };
        let cancel = CancelToken::new();
        let mut events = Vec::new();
        let outputs = upload_all(&spec, &cancel, &mut |e| match e {
            UploadEvent::FileUploaded { relative, .. } => events.push(format!("up:{relative}")),
            UploadEvent::FileSkipped { relative } => events.push(format!("skip:{relative}")),
            _ => {}
        }).unwrap();
        assert_eq!(outputs.len(), 2);
        assert_eq!(events, vec!["up:a 一.txt", "up:sub/b.txt"]);
        assert_eq!(state.puts.load(Ordering::SeqCst), 2);
        let files = state.files.lock().unwrap();
        assert_eq!(files.get(&target_url(&spec, "a 一.txt").replace(&base, "")[..]).map(|v| v.as_slice()), Some(&b"first"[..]));
        assert!(files.values().any(|v| v.as_slice() == b"second"));
        drop(files);
        // Second pass skips both.
        let mut second = Vec::new();
        let out2 = upload_all(&spec, &cancel, &mut |e| if let UploadEvent::FileSkipped { relative } = e { second.push(relative) }).unwrap();
        assert!(out2.is_empty());
        assert_eq!(second.len(), 2);
        assert_eq!(state.puts.load(Ordering::SeqCst), 2);
        // Overwrite mode uploads again.
        let mut overwrite = spec.clone();
        overwrite.skip_existing = false;
        let out3 = upload_all(&overwrite, &cancel, &mut |_| {}).unwrap();
        assert_eq!(out3.len(), 2);
        assert_eq!(state.puts.load(Ordering::SeqCst), 4);
        // A failure on the second file preserves the first file's output in
        // the partial report (and the wrapper still reports an error).
        *state.fail_put_substring.lock().unwrap() = Some("b.txt".into());
        let report = upload_all_report(&overwrite, &cancel, &mut |_| {}).unwrap();
        assert_eq!(report.outputs.len(), 1);
        assert!(report.outputs[0].contains("a%20%E4%B8%80.txt"));
        let failure = report.failure.expect("second file should fail");
        assert!(failure.contains("500") && failure.contains("b.txt"), "{failure}");
        assert!(upload_all(&overwrite, &cancel, &mut |_| {}).is_err());
        *state.fail_put_substring.lock().unwrap() = None;
        // Wrong credentials fail and do not upload.
        let mut bad = spec.clone();
        bad.password = "wrong".into();
        let err = upload_all(&bad, &cancel, &mut |_| {}).unwrap_err();
        assert!(matches!(err, WebDavError::Failed(ref msg) if msg.contains("401")), "{err:?}");
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
