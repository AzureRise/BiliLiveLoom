//! Outbound notification channels.
//!
//! Covers the long-standing generic JSON webhook plus Telegram Bot, ServerChan,
//! ntfy, WeCom (企业微信群机器人), DingTalk (钉钉机器人), Bark and SMTP Email.
//! HTTP(S) channels use ureq; Email uses SMTP AUTH LOGIN over implicit TLS.
//! All run from a worker thread; errors never include tokens or full webhook
//! URLs (those often embed secrets).

use crate::models::{NotificationChannel, NotificationChannelKind};
use base64::Engine as _;
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(4))
        .timeout(Duration::from_secs(12))
        // Do not forward credentials/webhook paths to a redirect target.
        .redirects(0)
        .user_agent(concat!("BiliLiveLoom/",env!("CARGO_PKG_VERSION")," notifications"))
        .build()
}

/// Only scheme + host: safe to keep in logs/errors even when the full URL has
/// a secret path or query.
fn endpoint_label(url: &str) -> String {
    let trimmed = url.trim();
    match trimmed.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            // Strip `user:password@` so credentials embedded in a URL can never
            // leak through an error message or log line.
            let host = authority.rsplit('@').next().unwrap_or(authority);
            format!("{scheme}://{host}")
        }
        None => "通知地址".into(),
    }
}

fn describe_request_error(context: &str, err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("{context} 返回 HTTP {code}"),
        ureq::Error::Transport(_) => format!("{context} 网络错误或超时"),
    }
}

fn ensure_2xx(response: &ureq::Response, context: &str) -> Result<(), String> {
    let code = response.status();
    if (200..300).contains(&code) {
        Ok(())
    } else if (300..400).contains(&code) {
        Err(format!("{context} 返回 HTTP {code}；出于凭据安全不跟随重定向"))
    } else {
        Err(format!("{context} 返回 HTTP {code}"))
    }
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn clip_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut out = String::new();
    let budget = max_bytes.saturating_sub('…'.len_utf8());
    for ch in text.chars() {
        if out.len() + ch.len_utf8() > budget {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

fn single_line(text: &str) -> String {
    text.chars().map(|c| if c == '\r' || c == '\n' { ' ' } else { c }).collect()
}

fn numeric_code(value: &Value, key: &str) -> Option<i64> {
    let raw = value.get(key)?;
    raw.as_i64().or_else(|| raw.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

#[derive(Serialize)]
struct WebhookPayload<'a> {
    source: &'static str,
    title: &'a str,
    body: &'a str,
    occurred_at: chrono::DateTime<chrono::Utc>,
}

/// The original fixed JSON webhook contract.
pub fn send_generic_webhook(url: &str, title: &str, body: &str) -> Result<(), String> {
    let url = url.trim();
    let response = agent()
        .post(url)
        .set("Content-Type", "application/json")
        .send_json(WebhookPayload {
            source: "BiliLiveLoom",
            title,
            body,
            occurred_at: chrono::Utc::now(),
        })
        .map_err(|e| describe_request_error(&format!("发送到 {} 失败", endpoint_label(url)), e))?;
    ensure_2xx(&response, &format!("发送到 {} 失败", endpoint_label(url)))?;
    Ok(())
}

fn send_telegram(channel: &NotificationChannel, title: &str, body: &str) -> Result<(), String> {
    let base = if channel.url.trim().is_empty() {
        "https://api.telegram.org"
    } else {
        channel.url.trim()
    };
    let endpoint = format!("{}/bot{}/sendMessage", base.trim_end_matches('/'), channel.token.trim());
    let text = clip_chars(&format!("{title}\n{body}"), 3900);
    let response = agent()
        .post(&endpoint)
        .send_json(json!({"chat_id": channel.target.trim(), "text": text, "disable_web_page_preview": true}))
        .map_err(|e| describe_request_error("Telegram 请求失败", e))?;
    ensure_2xx(&response, "Telegram 请求失败")?;
    let value: Value = response.into_json().map_err(|_| "Telegram 返回了无法识别的响应（需要 JSON）".to_string())?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        let description = value.get("description").and_then(Value::as_str).unwrap_or("响应没有 ok=true");
        return Err(format!("Telegram 拒绝发送：{description}"));
    }
    Ok(())
}

fn send_serverchan(channel: &NotificationChannel, title: &str, body: &str) -> Result<(), String> {
    let title = single_line(title);
    let token = channel.token.trim();
    let url = channel.url.trim();
    let endpoint = if url.is_empty() {
        format!("https://sctapi.ftqq.com/{}.send", crate::webdav::encode_segment(token))
    } else if url.contains("{token}") {
        url.replace("{token}", &crate::webdav::encode_segment(token))
    } else {
        url.to_string()
    };
    let response = agent()
        .post(&endpoint)
        .send_form(&[("title", clip_chars(&title, 32).as_str()), ("desp", body)])
        .map_err(|e| describe_request_error("Server 酱请求失败", e))?;
    ensure_2xx(&response, "Server 酱请求失败")?;
    let value: Value = response.into_json().map_err(|_| "Server 酱返回了无法识别的响应（需要 JSON）".to_string())?;
    match numeric_code(&value, "code") {
        Some(0) => {}
        Some(code) => return Err(format!("Server 酱拒绝发送：code {code}")),
        None => return Err("Server 酱返回格式无法识别（缺少 code）".into()),
    }
    Ok(())
}

fn send_ntfy(channel: &NotificationChannel, title: &str, body: &str) -> Result<(), String> {
    let endpoint = channel.url.trim().trim_end_matches('/');
    let mut request = agent().post(endpoint).set("Content-Type", "application/json");
    let token = channel.token.trim();
    if !token.is_empty() {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let response = request
        .send_json(json!({
            "topic": channel.target.trim(),
            "title": title,
            "message": body,
            "priority": 3,
        }))
        .map_err(|e| describe_request_error("ntfy 请求失败", e))?;
    ensure_2xx(&response, "ntfy 请求失败")?;
    let value: Value = response.into_json().map_err(|_| "ntfy 返回了无法识别的响应（需要 JSON）".to_string())?;
    if !value.is_object() {
        return Err("ntfy 返回格式无法识别（不是 JSON 对象）".into());
    }
    Ok(())
}

fn group_bot_payload(
    kind: NotificationChannelKind,
    title: &str,
    body: &str,
    members: &[&str],
) -> Value {
    let mut content = format!("{title}\n{body}");
    if kind == NotificationChannelKind::Dingtalk && !members.is_empty() {
        let mentions = members.iter().map(|phone| format!("@{phone}")).collect::<Vec<_>>().join(" ");
        content = format!("{}\n{mentions}", clip_bytes(&content, 1799 - mentions.len()));
    }
    let mut payload = json!({"msgtype": "text", "text": {"content": clip_bytes(&content, 1800)}});
    if !members.is_empty() {
        match kind {
            NotificationChannelKind::Wecom => {
                payload["text"]["mentioned_mobile_list"] = json!(members);
            }
            NotificationChannelKind::Dingtalk => {
                payload["at"] = json!({"atMobiles": members, "isAtAll": false});
            }
            _ => {}
        }
    }
    payload
}

fn send_group_bot(channel: &NotificationChannel, url: &str, title: &str, body: &str) -> Result<(), String> {
    let label = channel.kind.label();
    let members = crate::models::notification_member_phones(&channel.target)?;
    let response = agent()
        .post(url)
        .send_json(group_bot_payload(channel.kind, title, body, &members))
        .map_err(|e| describe_request_error(&format!("{label} 请求失败"), e))?;
    ensure_2xx(&response, &format!("{label} 请求失败"))?;
    let value: Value = response.into_json().map_err(|_| format!("{label} 返回了无法识别的响应（需要 JSON）"))?;
    match numeric_code(&value, "errcode") {
        Some(0) => Ok(()),
        Some(code) => Err(format!("{label} 拒绝发送：errcode {code}")),
        None => Err(format!("{label} 返回格式无法识别（缺少 errcode）")),
    }
}

fn send_wecom_like(channel: &NotificationChannel, title: &str, body: &str) -> Result<(), String> {
    send_group_bot(channel, channel.url.trim(), title, body)
}

fn send_dingtalk(channel: &NotificationChannel, title: &str, body: &str) -> Result<(), String> {
    let url = dingtalk_signed_url(&channel.url, &channel.token, chrono::Utc::now().timestamp_millis());
    send_group_bot(channel, &url, title, body)
}

pub const TASK_TEMPLATE_VARIABLES: &[&str] = &["{{result}}", "{{task}}", "{{kind}}", "{{id}}", "{{error}}"];

/// Substitute from the template exactly once; metadata can contain braces verbatim.
pub fn render_task_template(template: &str, values: [&str; 5]) -> String {
    let mut rest = template;
    let mut result = String::new();
    while let Some(start) = rest.find("{{") {
        result.push_str(&rest[..start]);
        let token = &rest[start..];
        if let Some((index, key)) = TASK_TEMPLATE_VARIABLES.iter().enumerate().find(|(_, key)| token.starts_with(**key)) {
            result.push_str(values[index]);
            rest = &token[key.len()..];
        } else {
            result.push_str("{{");
            rest = &token[2..];
        }
    }
    result.push_str(rest);
    result
}

fn query_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Build the actual DingTalk webhook URL. With a non-empty signing secret
/// (`SEC…`, stored in the channel's optional token field) append
/// `timestamp=<ms>&sign=<urlencoded base64 HMAC-SHA256(secret, "timestamp\nsecret")>`.
/// Without a secret the base URL is used unchanged for keyword/IP allow-list bots.
/// Errors never embed this returned URL, so the signature/access token stay private.
pub(crate) fn dingtalk_signed_url(base: &str, secret: &str, timestamp_ms: i64) -> String {
    let base = base.trim();
    let secret = secret.trim();
    if secret.is_empty() {
        return base.to_string();
    }
    let string_to_sign = format!("{timestamp_ms}\n{secret}");
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let tag = ring::hmac::sign(&key, string_to_sign.as_bytes());
    let signature = base64::engine::general_purpose::STANDARD.encode(tag.as_ref());
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}timestamp={timestamp_ms}&sign={}", query_encode(&signature))
}

fn send_bark(channel: &NotificationChannel, title: &str, body: &str) -> Result<(), String> {
    let base = if channel.url.trim().is_empty() {
        "https://api.day.app"
    } else {
        channel.url.trim()
    };
    let endpoint = format!("{}/push", base.trim_end_matches('/'));
    let response = agent()
        .post(&endpoint)
        .send_json(json!({
            "device_key": channel.token.trim(),
            "title": title,
            "body": body,
            "group": "BiliLiveLoom",
        }))
        .map_err(|e| describe_request_error("Bark 请求失败", e))?;
    ensure_2xx(&response, "Bark 请求失败")?;
    let value: Value = response.into_json().map_err(|_| "Bark 返回了无法识别的响应（需要 JSON）".to_string())?;
    match numeric_code(&value, "code") {
        Some(200) => {}
        Some(code) => return Err(format!("Bark 拒绝发送：code {code}")),
        None => return Err("Bark 返回格式无法识别（缺少 code）".into()),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SMTP Email (implicit TLS, AUTH LOGIN)
// ---------------------------------------------------------------------------

fn smtp_read_response<S: Read>(stream: &mut S) -> Result<(u16, String), String> {
    let mut lines: Vec<String> = Vec::new();
    for _ in 0..64 {
        let mut line = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            match stream.read(&mut byte) {
                Ok(0) => return Err("SMTP 服务器提前关闭连接".into()),
                Ok(_) => {
                    line.push(byte[0]);
                    if byte[0] == b'\n' {
                        break;
                    }
                    if line.len() > 4096 {
                        return Err("SMTP 响应行过长".into());
                    }
                }
                Err(err) => return Err(format!("读取 SMTP 响应失败：{err}")),
            }
        }
        let text = String::from_utf8_lossy(&line).trim_end_matches(|c| c == '\r' || c == '\n').to_string();
        let code = text.get(..3).and_then(|part| part.parse::<u16>().ok()).ok_or_else(|| "SMTP 响应格式无法识别".to_string())?;
        let multiline = text.as_bytes().get(3) == Some(&b'-');
        lines.push(text);
        if !multiline {
            return Ok((code, lines.join(" ")));
        }
    }
    Err("SMTP 多行响应过长".into())
}

fn smtp_expect_text<S: Read + Write>(stream: &mut S, command: Option<&str>, expected: &[u16], stage: &str) -> Result<String, String> {
    if let Some(command) = command {
        stream
            .write_all(command.as_bytes())
            .and_then(|_| stream.write_all(b"\r\n"))
            .and_then(|_| stream.flush())
            .map_err(|err| format!("发送 SMTP 指令失败（{stage}）：{err}"))?;
    }
    let (code, text) = smtp_read_response(stream)?;
    if expected.contains(&code) {
        Ok(text)
    } else {
        Err(format!("SMTP {stage}失败：服务器返回 {code}（{}）", clip_chars(&text, 200)))
    }
}

fn smtp_expect<S: Read + Write>(stream: &mut S, command: Option<&str>, expected: &[u16], stage: &str) -> Result<(), String> {
    smtp_expect_text(stream, command, expected, stage).map(|_| ())
}

fn ehlo_advertises(ehlo: &str, capability: &str) -> bool {
    let capability = capability.to_ascii_uppercase();
    ehlo.split_whitespace().any(|token| {
        let token = token.to_ascii_uppercase();
        token == capability
            || (token.len() == capability.len() + 4 && token.as_bytes().get(3) == Some(&b'-') && token.get(4..).is_some_and(|rest| rest == capability))
    })
}

fn email_recipients(target: &str) -> Vec<&str> {
    target.split([',', ';']).map(str::trim).filter(|address| !address.is_empty()).collect()
}

fn build_email_message(username: &str, target: &str, title: &str, body: &str) -> String {
    // RFC 2047: each encoded-word is at most 75 characters. Keep UTF-8 chunks
    // at <=30 bytes (40 base64 chars + 12 wrapper chars) on character
    // boundaries and fold with CRLF+space.
    let clipped = clip_chars(if title.is_empty() { "通知" } else { title }, 120);
    let mut words: Vec<String> = Vec::new();
    let mut chunk = String::new();
    for ch in clipped.chars() {
        if !chunk.is_empty() && chunk.len() + ch.len_utf8() > 30 {
            words.push(format!("=?UTF-8?B?{}?=", base64::engine::general_purpose::STANDARD.encode(chunk.as_bytes())));
            chunk.clear();
        }
        chunk.push(ch);
    }
    if !chunk.is_empty() || words.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", base64::engine::general_purpose::STANDARD.encode(chunk.as_bytes())));
    }
    let subject = words.join("\r\n ");
    let encoded = base64::engine::general_purpose::STANDARD.encode(body.as_bytes());
    let wrapped = encoded.as_bytes().chunks(76).map(|chunk| String::from_utf8_lossy(chunk).into_owned()).collect::<Vec<_>>().join("\r\n");
    let to = email_recipients(target).iter().map(|address| format!("<{address}>")).collect::<Vec<_>>().join(",\r\n ");
    format!(
        "From: <{username}>\r\nTo: {to}\r\nSubject: {subject}\r\nDate: {}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{wrapped}\r\n",
        chrono::Utc::now().to_rfc2822()
    )
}

fn dot_stuff(message: &str) -> String {
    let mut out = String::with_capacity(message.len() + 16);
    let message = message.strip_suffix("\r\n").unwrap_or(message);
    for line in message.split("\r\n") {
        if line.starts_with('.') {
            out.push('.');
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out
}

/// Run the SMTP conversation on an already-established stream. Kept generic
/// so unit tests can drive it through a local plaintext mock; production only
/// calls it with a rustls TLS stream (`send_email`).
pub(crate) fn smtp_conversation<S: Read + Write>(stream: &mut S, username: &str, password: &str, target: &str, title: &str, body: &str) -> Result<(), String> {
    smtp_expect(stream, None, &[220], "连接")?;
    smtp_expect(stream, Some("EHLO blt.local"), &[250], "EHLO")?;
    smtp_send_after_ehlo(stream, username, password, target, title, body)
}

fn smtp_send_after_ehlo<S: Read + Write>(stream: &mut S, username: &str, password: &str, target: &str, title: &str, body: &str) -> Result<(), String> {
    smtp_expect(stream, Some("AUTH LOGIN"), &[334], "AUTH LOGIN")?;
    let encoded_user = base64::engine::general_purpose::STANDARD.encode(username.as_bytes());
    smtp_expect(stream, Some(&encoded_user), &[334], "发送用户名")?;
    let encoded_password = base64::engine::general_purpose::STANDARD.encode(password.as_bytes());
    smtp_expect(stream, Some(&encoded_password), &[235], "SMTP 登录")?;
    smtp_expect(stream, Some(&format!("MAIL FROM:<{username}>")), &[250], "MAIL FROM")?;
    let recipients = email_recipients(target);
    if recipients.is_empty() {
        return Err("邮件 SMTP 没有收件地址".into());
    }
    for recipient in &recipients {
        smtp_expect(stream, Some(&format!("RCPT TO:<{recipient}>")), &[250, 251, 252], "RCPT TO")?;
    }
    smtp_expect(stream, Some("DATA"), &[354], "DATA")?;
    let message = build_email_message(username, target, title, body);
    stream.write_all(dot_stuff(&message).as_bytes()).and_then(|_| stream.write_all(b".\r\n")).and_then(|_| stream.flush()).map_err(|err| format!("发送邮件正文失败：{err}"))?;
    smtp_expect(stream, None, &[250], "投递邮件")?;
    // Delivery already succeeded; a flaky QUIT must not turn it into a failure.
    let _ = smtp_expect(stream, Some("QUIT"), &[221], "QUIT");
    Ok(())
}

fn send_email(channel: &NotificationChannel, title: &str, body: &str) -> Result<(), String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    send_email_with_roots(channel, title, body, roots)
}

fn send_email_with_roots(channel: &NotificationChannel, title: &str, body: &str, roots: rustls::RootCertStore) -> Result<(), String> {
    let parsed = url::Url::parse(channel.url.trim()).map_err(|_| "邮件 SMTP 地址无效（需 smtps://隐式 TLS 或 smtp://STARTTLS）".to_string())?;
    let scheme = parsed.scheme();
    if scheme != "smtps" && scheme != "smtp" {
        return Err("邮件 SMTP 地址需使用 smtps://（隐式 TLS）或 smtp://（STARTTLS）".into());
    }
    let implicit_tls = scheme == "smtps";
    let host = parsed.host_str().filter(|h| !h.is_empty()).ok_or_else(|| "邮件 SMTP 地址缺少主机".to_string())?.to_string();
    let port = parsed.port().unwrap_or(if implicit_tls { 465 } else { 587 });
    let addresses = (host.as_str(), port).to_socket_addrs().map_err(|err| format!("解析 SMTP 服务器地址失败：{err}"))?;
    let mut last_error = None;
    let mut tcp = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, Duration::from_secs(8)) {
            Ok(stream) => { tcp = Some(stream); break; }
            Err(err) => last_error = Some(err),
        }
    }
    let tcp = tcp.ok_or_else(|| match last_error {
        Some(err) => format!("连接 SMTP 服务器失败：{err}"),
        None => "连接 SMTP 服务器失败：主机没有可用地址".to_string(),
    })?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(15)));
    #[allow(deprecated)]
    let config = std::sync::Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());
    let server_name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|_| "邮件 SMTP 主机名无效".to_string())?;
    let username = channel.username.trim();
    let password = channel.token.trim();
    let target = channel.target.trim();
    if implicit_tls {
        let connection = rustls::ClientConnection::new(config, server_name).map_err(|err| format!("初始化 SMTP TLS 失败：{err}"))?;
        let mut stream = rustls::StreamOwned::new(connection, tcp);
        smtp_conversation(&mut stream, username, password, target, title, body)
    } else {
        // STARTTLS: speak plain SMTP only through greeting/EHLO/STARTTLS, then
        // upgrade the same TCP stream and re-issue EHLO over TLS before AUTH.
        let mut plain = tcp;
        smtp_expect(&mut plain, None, &[220], "连接")?;
        let ehlo = smtp_expect_text(&mut plain, Some("EHLO blt.local"), &[250], "EHLO")?;
        if !ehlo_advertises(&ehlo, "STARTTLS") {
            return Err("SMTP 服务器未在 EHLO 中声明 STARTTLS；为保护凭据未发送认证信息".into());
        }
        smtp_expect(&mut plain, Some("STARTTLS"), &[220], "STARTTLS")?;
        let connection = rustls::ClientConnection::new(config, server_name).map_err(|err| format!("初始化 SMTP STARTTLS 失败：{err}"))?;
        let mut stream = rustls::StreamOwned::new(connection, plain);
        smtp_expect(&mut stream, Some("EHLO blt.local"), &[250], "EHLO（TLS）")?;
        smtp_send_after_ehlo(&mut stream, username, password, target, title, body)
    }
}

pub fn send_channel(channel: &NotificationChannel, title: &str, body: &str) -> Result<(), String> {
    channel.validate()?;
    match channel.kind {
        NotificationChannelKind::Webhook => send_generic_webhook(&channel.url, title, body),
        NotificationChannelKind::Telegram => send_telegram(channel, title, body),
        NotificationChannelKind::ServerChan => send_serverchan(channel, title, body),
        NotificationChannelKind::Ntfy => send_ntfy(channel, title, body),
        NotificationChannelKind::Wecom => send_wecom_like(channel, title, body),
        NotificationChannelKind::Dingtalk => send_dingtalk(channel, title, body),
        NotificationChannelKind::Bark => send_bark(channel, title, body),
        NotificationChannelKind::Email => send_email(channel, title, body),
    }
}

/// Send to the legacy generic webhook (if configured) and every enabled extra
/// channel. All enabled destinations are attempted even when one fails; the
/// returned error lists each failed channel by name/kind, never by token.
/// Returns how many destinations were attempted.
pub fn send_all(
    legacy_webhook: &str,
    channels: &[NotificationChannel],
    title: &str,
    body: &str,
) -> Result<usize, String> {
    let mut attempted = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let legacy = legacy_webhook.trim();
    if !legacy.is_empty() {
        attempted += 1;
        if let Err(err) = send_generic_webhook(legacy, title, body) {
            errors.push(format!("旧版出站 WebHook：{err}"));
        }
    }
    for channel in channels.iter().filter(|c| c.enabled) {
        attempted += 1;
        if let Err(err) = send_channel(channel, title, body) {
            errors.push(format!("{}（{}）：{err}", channel.name.trim(), channel.kind.label()));
        }
    }
    if errors.is_empty() {
        Ok(attempted)
    } else {
        Err(errors.join("；"))
    }
}

#[cfg(test)]
#[test]
fn member_payloads_and_task_substitution_are_scoped() {
    let members = crate::models::notification_member_phones("13800000000， 13800000000, 13900000000").unwrap();
    assert_eq!(members.len(), 2);
    assert!(crate::models::notification_member_phones("@all").is_err());
    let wecom = group_bot_payload(NotificationChannelKind::Wecom, "标题", "正文", &members);
    assert_eq!(wecom["text"]["mentioned_mobile_list"], json!(members));
    let ding = group_bot_payload(NotificationChannelKind::Dingtalk, "标题", "正文", &members);
    assert!(!ding["at"]["isAtAll"].as_bool().unwrap());
    assert!(ding["text"]["content"].as_str().unwrap().contains("@13900000000"));
    assert_eq!(render_task_template("{{result}} {{task}} {{id}} {{unknown}}",
        ["成功", "{{error}}", "压制", "t1", ""]), "成功 {{error}} t1 {{unknown}}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[derive(Clone, Debug)]
    struct Captured {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: String,
    }

    struct Receiver {
        base: String,
        captured: Arc<Mutex<Vec<Captured>>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Receiver {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let captured = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let cap = captured.clone();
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
                    let mut pieces = line.split_whitespace();
                    let method = pieces.next().unwrap_or("").to_string();
                    let target = pieces.next().unwrap_or("").to_string();
                    let mut headers = HashMap::new();
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let mut body = vec![0u8; headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0)];
                    if reader.read_exact(&mut body).is_err() {
                        continue;
                    }
                    let body = String::from_utf8_lossy(&body).into_owned();
                    cap.lock().unwrap().push(Captured { method, target: target.clone(), headers, body });
                    let (status, reason, payload, content_type) = if target.contains("/fail") {
                        (500, "Internal Server Error", "{\"ok\":false}".to_string(), "application/json")
                    } else if target.contains("/errcode") {
                        (200, "OK", "{\"errcode\":40001,\"errmsg\":\"bad token\"}".to_string(), "application/json")
                    } else if target.contains("/notjson") || target.contains("/html") {
                        (200, "OK", "<html>not a JSON API response</html>".to_string(), "text/html")
                    } else if target.contains("/bark400") {
                        (200, "OK", "{\"code\":400,\"message\":\"bad device key\"}".to_string(), "application/json")
                    } else if target.contains("sendMessage") {
                        (200, "OK", "{\"ok\":true,\"result\":{}}".to_string(), "application/json")
                    } else if target.contains("/send/") {
                        (200, "OK", "{\"code\":0,\"message\":\"success\"}".to_string(), "application/json")
                    } else if target.contains("/push") {
                        (200, "OK", "{\"code\":200,\"message\":\"success\"}".to_string(), "application/json")
                    } else if target.contains("/wecom") || target.contains("/ding") {
                        (200, "OK", "{\"errcode\":0,\"errmsg\":\"ok\"}".to_string(), "application/json")
                    } else if target == "/" || target.contains("blt-topic") {
                        (200, "OK", "{\"id\":\"demo-notification\",\"event\":\"message\"}".to_string(), "application/json")
                    } else {
                        (200, "OK", "{\"ok\":true}".to_string(), "application/json")
                    };
                    let _ = write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
                    let _ = stream.flush();
                }
            });
            Self { base, captured, stop, handle: Some(handle) }
        }

        fn finish(mut self) -> Vec<Captured> {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                h.join().unwrap();
            }
            let items = self.captured.lock().unwrap().clone();
            items
        }
    }

    #[test]
    fn channel_validation_requires_fields_and_rejects_newlines() {
        assert!(NotificationChannel::create(NotificationChannelKind::Webhook, "", "", "", "").validate().is_err());
        assert!(NotificationChannel::create(NotificationChannelKind::Telegram, "TG", "", "", "").validate().is_err());
        assert!(NotificationChannel::create(NotificationChannelKind::Telegram, "TG", "", "token", "chat").validate().is_ok());
        assert!(NotificationChannel::create(NotificationChannelKind::Ntfy, "ntfy", "https://ntfy.sh", "", "").validate().is_err());
        assert!(NotificationChannel::create(NotificationChannelKind::Ntfy, "ntfy", "https://ntfy.sh", "", "topic").validate().is_ok());
        assert!(NotificationChannel::create(NotificationChannelKind::ServerChan, "SC", "", "", "").validate().is_err());
        assert!(NotificationChannel::create(NotificationChannelKind::Bark, "Bark", "", "", "").validate().is_err());
        assert!(NotificationChannel::create(NotificationChannelKind::Wecom, "W", "file:///etc", "", "").validate().is_err());
        assert!(NotificationChannel::create(NotificationChannelKind::Webhook, "bad\nname", "https://example.com", "", "").validate().is_err());
        let mut settings = crate::models::Settings::for_dir(std::path::Path::new("C:/blt-notify-validation-only"));
        let channel = NotificationChannel::create(NotificationChannelKind::Webhook, "同名", "https://example.com/hook", "", "");
        settings.notification_channels = vec![channel.clone(), channel];
        let err = crate::backend::validate_settings(&settings).unwrap_err();
        assert!(err.contains("不能重复"), "{err}");
        for bad in ["http://:80", "http://host:bad", "http://host:99999", "https://", "ftp://example.com/hook", "http://exa mple.com/hook"] {
            assert!(NotificationChannel::create(NotificationChannelKind::Webhook, "bad-url", bad, "", "").validate().is_err(), "invalid endpoint accepted: {bad}");
            assert!(!crate::models::is_valid_http_url(bad), "invalid URL accepted by helper: {bad}");
        }
        for good in ["https://example.com/hook", "http://127.0.0.1:8080/hook?token=x", "https://user:pass@example.com:8443/base"] {
            assert!(NotificationChannel::create(NotificationChannelKind::Webhook, "good-url", good, "", "").validate().is_ok(), "valid endpoint rejected: {good}");
            assert!(crate::models::is_valid_http_url(good), "valid URL rejected by helper: {good}");
        }
        let mut legacy = crate::models::Settings::for_dir(std::path::Path::new("C:/blt-notify-validation-only"));
        legacy.notify_webhook_url = "http://host:bad".into();
        assert!(crate::backend::validate_settings(&legacy).unwrap_err().contains("出站通知"));
        legacy.notify_webhook_url = "http://:80".into();
        assert!(crate::backend::validate_settings(&legacy).unwrap_err().contains("出站通知"));
        legacy.notify_webhook_url = "https://example.com/hook".into();
        crate::backend::validate_settings(&legacy).unwrap();
    }

    #[test]
    fn all_channels_send_expected_http_requests() {
        let receiver = Receiver::start();
        let base = &receiver.base;
        let channels = vec![
            NotificationChannel::create(NotificationChannelKind::Webhook, "hook", &format!("{base}/hook"), "", ""),
            NotificationChannel::create(NotificationChannelKind::Telegram, "tg", base, "TG_TOKEN", "12345"),
            NotificationChannel::create(NotificationChannelKind::ServerChan, "sc", &format!("{base}/send/{{token}}.send"), "SC_KEY", ""),
            NotificationChannel::create(NotificationChannelKind::Ntfy, "ntfy", base, "NTFY_TOKEN", "blt-topic"),
            NotificationChannel::create(NotificationChannelKind::Wecom, "wecom", &format!("{base}/wecom"), "", ""),
            NotificationChannel::create(NotificationChannelKind::Dingtalk, "ding", &format!("{base}/ding"), "", ""),
            NotificationChannel::create(NotificationChannelKind::Bark, "bark", base, "BARK_KEY", ""),
            // Disabled channels must not be attempted.
            NotificationChannel { enabled: false, ..NotificationChannel::create(NotificationChannelKind::Webhook, "off", &format!("{base}/disabled"), "", "") },
        ];
        let attempted = send_all("", &channels, "标题", "内容 body").expect("all channels should send");
        assert_eq!(attempted, 7);
        let captured = receiver.finish();
        assert_eq!(captured.len(), 7);
        let find = |path: &str| captured.iter().find(|c| c.target == path).unwrap_or_else(|| panic!("missing request {path}; got {:?}", captured.iter().map(|c| &c.target).collect::<Vec<_>>()));
        let hook = find("/hook");
        assert_eq!(hook.method, "POST");
        assert!(hook.body.contains("\"title\":\"标题\"") && hook.body.contains("\"body\":\"内容 body\"") && hook.body.contains("\"source\":\"BiliLiveLoom\""));
        let tg = find("/botTG_TOKEN/sendMessage");
        assert!(tg.body.contains("\"chat_id\":\"12345\"") && tg.body.contains("标题\\n内容 body"));
        let sc = find("/send/SC_KEY.send");
        assert!(sc.headers.get("content-type").is_some_and(|v| v.contains("x-www-form-urlencoded")));
        assert!(sc.body.contains("title=") && sc.body.contains("desp="));
        let ntfy = find("/");
        assert_eq!(ntfy.headers.get("authorization").map(String::as_str), Some("Bearer NTFY_TOKEN"));
        assert!(ntfy.body.contains("\"topic\":\"blt-topic\"") && ntfy.body.contains("\"title\":\"标题\""));
        let wecom = find("/wecom");
        assert!(wecom.body.contains("\"msgtype\":\"text\"") && wecom.body.contains("标题\\n内容 body"));
        assert!(find("/ding").body.contains("\"msgtype\":\"text\""));
        let bark = find("/push");
        assert!(bark.body.contains("\"device_key\":\"BARK_KEY\"") && bark.body.contains("\"group\":\"BiliLiveLoom\""));
        assert!(!captured.iter().any(|c| c.target == "/disabled"));
    }

    #[test]
    fn failures_are_reported_by_channel_without_secrets_and_other_channels_still_send() {
        let receiver = Receiver::start();
        let base = &receiver.base;
        let channels = vec![
            NotificationChannel::create(NotificationChannelKind::Webhook, "成功一", &format!("{base}/ok1"), "", ""),
            NotificationChannel::create(NotificationChannelKind::Wecom, "坏渠道", &format!("{base}/fail?token=SHOULD_NOT_LEAK"), "", ""),
            NotificationChannel::create(NotificationChannelKind::Webhook, "成功二", &format!("{base}/ok2"), "", ""),
            NotificationChannel::create(NotificationChannelKind::Wecom, "错误码渠道", &format!("{base}/errcode"), "", ""),
        ];
        let err = send_all("", &channels, "T", "B").unwrap_err();
        assert!(err.contains("坏渠道") && err.contains("HTTP 500"), "{err}");
        assert!(err.contains("错误码渠道") && err.contains("errcode 40001"), "{err}");
        assert!(!err.contains("SHOULD_NOT_LEAK") && !err.contains("http://"), "error must not expose tokenised URLs: {err}");
        let captured = receiver.finish();
        let targets: Vec<&str> = captured.iter().map(|c| c.target.as_str()).collect();
        assert!(targets.contains(&"/ok1") && targets.contains(&"/ok2"), "other channels must still be attempted: {targets:?}");
        assert!(targets.iter().any(|t| t.starts_with("/fail?token=")));
        assert!(targets.contains(&"/errcode"));
    }

    #[test]
    fn legacy_webhook_counts_and_no_enabled_channels_is_zero() {
        let receiver = Receiver::start();
        let legacy = format!("{}/legacy", receiver.base);
        assert_eq!(send_all(&legacy, &[], "T", "B").unwrap(), 1);
        let captured = receiver.finish();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].target, "/legacy");
        assert_eq!(send_all("", &[], "T", "B").unwrap(), 0);
    }

    #[test]
    fn non_json_or_unexpected_success_bodies_fail_closed() {
        let receiver = Receiver::start();
        let bad = format!("{}/notjson", receiver.base);
        let channels = vec![
            NotificationChannel::create(NotificationChannelKind::Telegram, "TG", &bad, "TOKEN", "1"),
            NotificationChannel::create(NotificationChannelKind::ServerChan, "SC", &format!("{bad}/{{token}}.send"), "KEY", ""),
            NotificationChannel::create(NotificationChannelKind::Ntfy, "ntfy", &bad, "", "topic"),
            NotificationChannel::create(NotificationChannelKind::Wecom, "wecom", &format!("{bad}/wecom"), "", ""),
            NotificationChannel::create(NotificationChannelKind::Dingtalk, "ding", &format!("{bad}/ding"), "", ""),
            NotificationChannel::create(NotificationChannelKind::Bark, "bark", &bad, "KEY", ""),
        ];
        for channel in &channels {
            let err = send_channel(channel, "T", "B").unwrap_err();
            assert!(err.contains("无法识别") || err.contains("JSON"), "{:?} unexpectedly succeeded or unclear error: {err}", channel.kind);
        }
        let bark = NotificationChannel::create(NotificationChannelKind::Bark, "bark400", &format!("{}/bark400", receiver.base), "KEY", "");
        let err = send_channel(&bark, "T", "B").unwrap_err();
        assert!(err.contains("code 400"), "{err}");
        let captured = receiver.finish();
        assert_eq!(captured.len(), 7, "each call should have hit the local server");
        assert!(captured.iter().any(|c| c.body.contains("bad device")) || captured.iter().any(|c| c.target.ends_with("/bark400/push")));
    }

    #[test]
    fn long_unicode_payload_is_byte_clipped_for_wecom_limits() {
        let long = "汉".repeat(800);
        let clipped = clip_bytes(&long, 1800);
        assert!(clipped.len() <= 1800, "clipped bytes: {}", clipped.len());
        assert!(clipped.ends_with('…'));
        assert!(std::str::from_utf8(clipped.as_bytes()).is_ok());
        assert_eq!(clip_bytes("short", 1800), "short");
    }

    #[test]
    fn legacy_webhook_errors_never_expose_url_userinfo_or_tokens() {
        let err = send_all("http://alice:LEAKME_SECRET@127.0.0.1:9/hook", &[], "T", "B").unwrap_err();
        assert!(!err.contains("LEAKME_SECRET") && !err.contains("alice"), "leaked userinfo: {err}");
        assert!(err.contains("127.0.0.1:9"), "host label should still help diagnose: {err}");
    }

    #[test]
    fn backend_test_notifications_uses_draft_channels_and_saved_legacy_webhook() {
        let dir = std::env::temp_dir().join(format!("blt-notify-backend-{}", uuid::Uuid::new_v4()));
        let backend = open_backend_without_webhook(&dir);
        let receiver = Receiver::start();
        let channel = NotificationChannel::create(
            NotificationChannelKind::Webhook,
            "草稿渠道",
            &format!("{}/draft", receiver.base),
            "",
            "",
        );
        assert_eq!(backend.test_notifications("", &[channel]).unwrap(), 1);
        // Configure only the legacy webhook and verify the empty draft list
        // still uses it.
        let mut settings = backend.snapshot().settings;
        settings.notify_webhook_url = format!("{}/legacy", receiver.base);
        let legacy = settings.notify_webhook_url.clone();
        backend.save_settings(settings).unwrap();
        assert_eq!(backend.test_notifications(&legacy, &[]).unwrap(), 1);
        let captured = receiver.finish();
        assert_eq!(captured.len(), 2);
        assert!(captured.iter().any(|c| c.target == "/draft" && c.body.contains("测试通知")));
        assert!(captured.iter().any(|c| c.target == "/legacy"));
        backend.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn open_backend_without_webhook(dir: &std::path::Path) -> crate::Backend {
        std::fs::create_dir_all(dir).unwrap();
        let mut settings = crate::models::Settings::for_dir(dir);
        settings.auto_start_webhook = false;
        std::fs::write(dir.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        crate::Backend::open(dir).unwrap()
    }

    #[test]
    fn finishing_a_task_sends_notification_channels_in_background() {
        let dir = std::env::temp_dir().join(format!("blt-notify-task-{}", uuid::Uuid::new_v4()));
        let backend = open_backend_without_webhook(&dir);
        let receiver = Receiver::start();
        let mut settings = backend.snapshot().settings;
        settings.notify_task_finished = true;
        settings.notification_channels = vec![
            NotificationChannel::create(NotificationChannelKind::Webhook, "任务完成通知", &format!("{}/task-finish", receiver.base), "", ""),
            NotificationChannel::create(NotificationChannelKind::Wecom, "失败通知渠道", &format!("{}/fail/task", receiver.base), "", ""),
        ];
        backend.save_settings(settings).unwrap();
        let xml = dir.join("activity.xml");
        let mut body = String::from("<?xml version=\"1.0\"?><i>");
        for i in 1..=6 {
            body.push_str(&format!("<d p=\"{}.0,1,25,0,0,0,0,0\">弹幕</d>", i));
        }
        body.push_str("</i>");
        std::fs::write(&xml, body).unwrap();
        let png = dir.join("activity.png");
        let task = backend
            .add_task(crate::models::TaskSpec::HotProgress(crate::models::HotProgressSpec {
                input: xml.to_string_lossy().into(),
                output: png.to_string_lossy().into(),
                width: 320,
                height: 40,
                interval_seconds: 1.0,
                duration_seconds: 10.0,
                color: "#ffffff".into(),
                fill_color: "#333333".into(),
                overwrite: false,
            }))
            .unwrap();
        let started = std::time::Instant::now();
        loop {
            let status = backend.snapshot().tasks.into_iter().find(|t| t.id == task.id).map(|t| t.status);
            if status == Some(crate::models::TaskStatus::Succeeded) {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(8), "task did not finish: {status:?}");
            thread::sleep(Duration::from_millis(25));
        }
        let mut captured = Vec::new();
        for _ in 0..100 {
            captured = receiver.captured.lock().unwrap().clone();
            // Channels are attempted sequentially in the background thread:
            // wait for both the successful webhook and the deliberately
            // failing channel before asserting; stopping at the first request
            // made this test timing-sensitive.
            if captured.len() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert!(captured.len() >= 2, "task-finished notifications were not all attempted: {captured:?}");
        let request = captured.iter().find(|c| c.target == "/task-finish").expect("success webhook request");
        assert!(request.body.contains("任务完成"), "body: {}", request.body);
        assert!(captured.iter().any(|c| c.target == "/fail/task"), "the failing channel must still be attempted");
        // The background failure must surface as an inbox warning with the real
        // task title (not the generic "任务完成" headline) and no secrets.
        let mut warning = None;
        for _ in 0..100 {
            if let Some(item) = backend.snapshot().inbox.items.into_iter().find(|n| n.title == "外部通知未全部送达") {
                warning = Some(item);
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        let warning = warning.expect("failed external notification should add an inbox warning");
        assert!(warning.body.contains("高能进度 · activity.xml"), "warning body lacks real task title: {}", warning.body);
        assert!(warning.body.contains("失败通知渠道") && warning.body.contains("HTTP 500"), "warning body: {}", warning.body);
        // The warning entry itself has warning tone; the two task notification
        // entries ("任务完成") were already written by the backend.
        assert_eq!(warning.tone, "warning");
        let captured = receiver.finish();
        assert_eq!(captured.len(), 2);
        backend.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_result_filters_suppress_deselected_outcomes() {
        let dir = std::env::temp_dir().join(format!("blt-notify-filter-{}", uuid::Uuid::new_v4()));
        let backend = open_backend_without_webhook(&dir);
        let receiver = Receiver::start();
        let mut settings = backend.snapshot().settings;
        settings.notify_task_finished = true;
        settings.notify_task_success = false;
        settings.notification_channels = vec![NotificationChannel::create(
            NotificationChannelKind::Webhook,
            "只在失败时通知",
            &format!("{}/filtered", receiver.base),
            "",
            "",
        )];
        backend.save_settings(settings).unwrap();
        let xml = dir.join("filter.xml");
        let mut body = String::from("<?xml version=\"1.0\"?><i>");
        for i in 1..=6 {
            body.push_str(&format!("<d p=\"{}.0,1,25,0,0,0,0,0\">弹幕</d>", i));
        }
        body.push_str("</i>");
        std::fs::write(&xml, body).unwrap();
        let png = dir.join("filter.png");
        let task = backend
            .add_task(crate::models::TaskSpec::HotProgress(crate::models::HotProgressSpec {
                input: xml.to_string_lossy().into(), output: png.to_string_lossy().into(),
                width: 320, height: 40, interval_seconds: 1.0, duration_seconds: 10.0,
                color: "#ffffff".into(), fill_color: "#333333".into(), overwrite: false,
            }))
            .unwrap();
        let started = std::time::Instant::now();
        loop {
            let status = backend.snapshot().tasks.into_iter().find(|t| t.id == task.id).map(|t| t.status);
            if status == Some(crate::models::TaskStatus::Succeeded) { break; }
            assert!(started.elapsed() < Duration::from_secs(8), "task did not finish: {status:?}");
            thread::sleep(Duration::from_millis(25));
        }
        thread::sleep(Duration::from_millis(250));
        let snap = backend.snapshot();
        assert!(snap.inbox.items.is_empty(), "success was deselected, inbox must stay empty: {:?}", snap.inbox.items.iter().map(|n| &n.title).collect::<Vec<_>>());
        let captured = receiver.finish();
        assert!(captured.is_empty(), "success was deselected, no channel request should be sent");
        backend.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_kind_filter_suppresses_deselected_kind() {
        let dir = std::env::temp_dir().join(format!("blt-notify-kind-{}", uuid::Uuid::new_v4()));
        let backend = open_backend_without_webhook(&dir);
        let receiver = Receiver::start();
        let mut settings = backend.snapshot().settings;
        assert_eq!(settings.notify_task_kinds.len(), 12, "default filter enables every task kind");
        settings.notify_task_finished = true;
        settings.notify_task_kinds.retain(|k| *k != crate::models::TaskKind::HotProgress);
        assert!(!settings.notify_task_kinds.contains(&crate::models::TaskKind::HotProgress));
        settings.notification_channels = vec![NotificationChannel::create(
            NotificationChannelKind::Webhook,
            "不通知高能进度",
            &format!("{}/kind-filtered", receiver.base),
            "",
            "",
        )];
        backend.save_settings(settings).unwrap();
        let xml = dir.join("kind.xml");
        let mut body = String::from("<?xml version=\"1.0\"?><i>");
        for i in 1..=6 {
            body.push_str(&format!("<d p=\"{}.0,1,25,0,0,0,0,0\">弹幕</d>", i));
        }
        body.push_str("</i>");
        std::fs::write(&xml, body).unwrap();
        let png = dir.join("kind.png");
        let task = backend
            .add_task(crate::models::TaskSpec::HotProgress(crate::models::HotProgressSpec {
                input: xml.to_string_lossy().into(), output: png.to_string_lossy().into(),
                width: 320, height: 40, interval_seconds: 1.0, duration_seconds: 10.0,
                color: "#ffffff".into(), fill_color: "#333333".into(), overwrite: false,
            }))
            .unwrap();
        let started = std::time::Instant::now();
        loop {
            let status = backend.snapshot().tasks.into_iter().find(|t| t.id == task.id).map(|t| t.status);
            if status == Some(crate::models::TaskStatus::Succeeded) { break; }
            assert!(started.elapsed() < Duration::from_secs(8), "task did not finish: {status:?}");
            thread::sleep(Duration::from_millis(25));
        }
        thread::sleep(Duration::from_millis(250));
        let snap = backend.snapshot();
        assert!(snap.inbox.items.is_empty(), "deselected HotProgress kind must not write a task-finished notification: {:?}", snap.inbox.items.iter().map(|n| &n.title).collect::<Vec<_>>());
        let captured = receiver.finish();
        assert!(captured.is_empty(), "deselected task kind must not send HTTP notifications");
        backend.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dingtalk_signature_matches_independent_vector_and_is_appended_to_request() {
        // Expected value independently computed with Python's hmac + base64 + urllib.parse.quote.
        let url = dingtalk_signed_url("https://oapi.dingtalk.com/robot/send?access_token=abc", "SECtestsecret", 1_700_000_000_000);
        assert_eq!(url, "https://oapi.dingtalk.com/robot/send?access_token=abc&timestamp=1700000000000&sign=7LVwF0dAF3%2F%2BMRRulbpE4y72Ogzykc6bS2nG4I99T4s%3D");
        // Without a signing secret keyword/IP allow-list robots keep the original URL.
        assert_eq!(dingtalk_signed_url("https://example.test/ding?access_token=abc", "  ", 123), "https://example.test/ding?access_token=abc");
        let receiver = Receiver::start();
        let channel = NotificationChannel::create(
            NotificationChannelKind::Dingtalk, "加签钉钉",
            &format!("{}/ding?access_token=demo", receiver.base), "SECtestsecret", "",
        );
        send_channel(&channel, "标题", "正文").unwrap();
        let captured = receiver.finish();
        assert_eq!(captured.len(), 1);
        assert!(captured[0].target.contains("/ding?access_token=demo&timestamp="), "{}", captured[0].target);
        assert!(captured[0].target.contains("&sign="), "{}", captured[0].target);
        assert!(!captured[0].target.contains("SECtestsecret"), "secret must never be sent literally: {}", captured[0].target);
        assert!(captured[0].body.contains("\"msgtype\":\"text\"") && captured[0].body.contains("标题\\n正文"), "{}", captured[0].body);
    }

    #[test]
    fn email_channel_validation_requires_implicit_tls_sender_recipients_and_password() {
        let mut channel = NotificationChannel::create(
            NotificationChannelKind::Email, "邮件告警", "smtps://smtp.example.com:465", "app-password", "one@example.org, two@example.net",
        );
        channel.username = "sender@example.com".into();
        channel.validate().unwrap();
        let base = channel.clone();
        let mut starttls = base.clone();
        starttls.url = "smtp://smtp.example.com:587".into();
        starttls.validate().unwrap();
        let mut implicit_default = base.clone();
        implicit_default.url = "smtps://smtp.example.com".into();
        implicit_default.validate().unwrap();
        let mut starttls_default = base.clone();
        starttls_default.url = "smtp://smtp.example.com".into();
        starttls_default.validate().unwrap();
        for (label, mutate) in [
            ("http", Box::new(|c: &mut NotificationChannel| c.url = "https://smtp.example.com:465".into()) as Box<dyn Fn(&mut NotificationChannel)>),
            ("embedded creds", Box::new(|c: &mut NotificationChannel| c.url = "smtps://user:pw@smtp.example.com:465".into())),
            ("empty sender", Box::new(|c: &mut NotificationChannel| c.username.clear())),
            ("bad sender", Box::new(|c: &mut NotificationChannel| c.username = "not-an-address".into())),
            ("non-ascii sender", Box::new(|c: &mut NotificationChannel| c.username = "用户@example.com".into())),
            ("empty password", Box::new(|c: &mut NotificationChannel| c.token.clear())),
            ("empty recipient", Box::new(|c: &mut NotificationChannel| c.target.clear())),
            ("bad recipient", Box::new(|c: &mut NotificationChannel| c.target = "one@example.org, broken".into())),
            ("too many recipients", Box::new(|c: &mut NotificationChannel| c.target = (0..17).map(|i| format!("u{i}@example.org")).collect::<Vec<_>>().join(","))),
            ("header newline", Box::new(|c: &mut NotificationChannel| c.username = "sender@example.com\r\nBcc: x@y.z".into())),
        ] {
            let mut bad = base.clone();
            mutate(&mut bad);
            assert!(bad.validate().is_err(), "invalid email channel accepted: {label}");
        }
        let webhook = NotificationChannel::create(NotificationChannelKind::Webhook, "普通 WebHook", "smtps://smtp.example.com:465", "", "");
        assert!(webhook.validate().is_err(), "non-email kinds keep the strict http(s) URL check");
        let mut settings = crate::models::Settings::for_dir(&std::env::temp_dir().join("blt-email-redaction"));
        settings.notification_channels = vec![base];
        let safe = settings.redacted_for_export();
        let redacted = &safe.notification_channels[0];
        assert_eq!(redacted.username, "[REDACTED]");
        assert_eq!(redacted.token, "[REDACTED]");
        assert_eq!(redacted.target, "[REDACTED]");
        assert_eq!(redacted.url, "[REDACTED]");
    }

    #[test]
    fn ehlo_capability_parser_requires_an_advertised_starttls_token() {
        assert!(ehlo_advertises("250-localhost 250-STARTTLS 250 OK", "STARTTLS"));
        assert!(ehlo_advertises("250-localhost 250 STARTTLS", "STARTTLS"));
        assert!(ehlo_advertises("250-LOCALHOST 250-starttls 250 OK", "STARTTLS"));
        assert!(!ehlo_advertises("250-localhost 250-AUTH LOGIN PLAIN 250 OK", "STARTTLS"), "absence must block plaintext AUTH");
        assert!(!ehlo_advertises("250-XSTARTTLS 250 OK", "STARTTLS"));
        assert!(!ehlo_advertises("", "STARTTLS"));
    }

    #[test]
    fn smtp_conversation_uses_auth_login_multiline_greeting_and_base64_utf8_body() {
        let body = "任务成功\n输出：成片.mp4\n第三行".repeat(3);
        let expected_body = base64::engine::general_purpose::STANDARD.encode(body.as_bytes());
        let encoded_password = base64::engine::general_purpose::STANDARD.encode(b"app-secret");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let commands = Arc::new(Mutex::new(Vec::<String>::new()));
        let data_seen = Arc::new(Mutex::new(String::new()));
        let commands_thread = commands.clone();
        let data_thread = data_seen.clone();
        let server = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
            write!(tcp, "220-localhost ESMTP\r\n220 ready\r\n").unwrap();
            tcp.flush().unwrap();
            let mut reader = BufReader::new(tcp.try_clone().unwrap());
            let mut auth_stage = 0u8;
            let mut in_data = false;
            let mut buf = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 { break; }
                commands_thread.lock().unwrap().push(line.clone());
                if in_data {
                    if line == ".\r\n" {
                        in_data = false;
                        write!(tcp, "250 2.0.0 queued\r\n").unwrap();
                    } else {
                        buf.push_str(&line);
                    }
                    tcp.flush().unwrap();
                    continue;
                }
                let cmd = line.trim_end_matches(['\r', '\n']);
                let reply = if cmd.starts_with("EHLO ") {
                    "250-localhost\r\n250-AUTH LOGIN\r\n250 OK\r\n".to_string()
                } else if cmd == "AUTH LOGIN" {
                    auth_stage = 1;
                    "334 VXNlcm5hbWU6\r\n".to_string()
                } else if auth_stage == 1 {
                    auth_stage = 2;
                    "334 UGFzc3dvcmQ6\r\n".to_string()
                } else if auth_stage == 2 {
                    auth_stage = 3;
                    "235 authenticated\r\n".to_string()
                } else if cmd.starts_with("MAIL FROM:") {
                    "250 OK\r\n".to_string()
                } else if cmd.starts_with("RCPT TO:") {
                    if cmd.starts_with("RCPT TO:<two@example.net>") { "252 cannot verify but accepted\r\n".to_string() } else { "250 OK\r\n".to_string() }
                } else if cmd == "DATA" {
                    in_data = true;
                    "354 end with .\r\n".to_string()
                } else if cmd == "QUIT" {
                    let _ = write!(tcp, "221 bye\r\n");
                    let _ = tcp.flush();
                    break;
                } else {
                    format!("500 unexpected {cmd}\r\n")
                };
                write!(tcp, "{reply}").unwrap();
                tcp.flush().unwrap();
            }
            *data_thread.lock().unwrap() = buf;
        });
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        smtp_conversation(&mut stream, "sender@example.com", "app-secret", "one@example.org, two@example.net", "转码完成 · 深夜电台", &body).unwrap();
        server.join().unwrap();
        let log = commands.lock().unwrap().join("");
        assert!(log.contains("AUTH LOGIN"), "{log}");
        assert!(log.contains(&base64::engine::general_purpose::STANDARD.encode(b"sender@example.com")));
        assert!(log.contains(&encoded_password));
        assert!(log.contains("MAIL FROM:<sender@example.com>"));
        assert!(log.contains("RCPT TO:<one@example.org>") && log.contains("RCPT TO:<two@example.net>"));
        let message = data_seen.lock().unwrap().clone();
        assert!(message.contains("Subject: =?UTF-8?B?"), "{message}");
        assert!(message.contains("From: <sender@example.com>"));
        assert!(message.contains("To: <one@example.org>,\r\n <two@example.net>"), "{message}");
        assert!(message.contains("Subject: =?UTF-8?B?"), "{message}");
        assert!(message.lines().all(|line| line.len() <= 998), "RFC 5322 line limit");
        for word in message.split("\r\n\r\n").next().unwrap().split("\r\n ").filter(|part| part.contains("=?UTF-8?B?")) {
            for encoded_word in word.split("=?").filter(|w| w.contains("?B?")) {
                assert!(encoded_word.len() <= 64, "encoded-word too long: {encoded_word}");
            }
        }
        assert!(message.contains("Content-Transfer-Encoding: base64"));
        let encoded_body = message.split("\r\n\r\n").nth(1).expect("mail body").trim_end();
        assert!(encoded_body.lines().count() >= 2, "long base64 body should be wrapped: {encoded_body}");
        let decoded = base64::engine::general_purpose::STANDARD.decode(encoded_body.replace("\r\n", "")).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), body);
        assert!(encoded_body.replace("\r\n", "") == expected_body);
    }

    #[test]
    fn smtp_auth_failure_does_not_leak_the_password() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(tcp.try_clone().unwrap());
            write!(tcp, "220 ready\r\n").unwrap();
            tcp.flush().unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap(); // EHLO
            write!(tcp, "250 AUTH LOGIN\r\n").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap(); // AUTH LOGIN
            write!(tcp, "334 VXNlcm5hbWU6\r\n").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap(); // username base64
            write!(tcp, "334 UGFzc3dvcmQ6\r\n").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap(); // password base64 (never echoed)
            write!(tcp, "535 5.7.8 authentication credentials invalid\r\n").unwrap();
            tcp.flush().unwrap();
        });
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let err = smtp_conversation(&mut stream, "sender@example.com", "very-secret-app-password", "one@example.org", "标题", "正文").unwrap_err();
        assert!(err.contains("535") && err.contains("SMTP 登录"), "{err}");
        assert!(!err.contains("very-secret-app-password") && !err.contains(&base64::engine::general_purpose::STANDARD.encode(b"very-secret-app-password")), "{err}");
        server.join().unwrap();
    }

    // Self-signed localhost-only certificate/key generated by
    // scripts/gen-smtp-test-cert.ps1. Test-only fixture; never trusted by the
    // production root store.
    const TLS_TEST_CERT: &[u8] = include_bytes!("../tests/fixtures/localhost-cert.der");
    const TLS_TEST_KEY: &[u8] = include_bytes!("../tests/fixtures/localhost-key.der");

    #[allow(deprecated)]
    fn tls_test_server_config() -> Arc<rustls::ServerConfig> {
        let certs = vec![rustls::pki_types::CertificateDer::from(TLS_TEST_CERT.to_vec())];
        let key = rustls::pki_types::PrivateKeyDer::Pkcs1(rustls::pki_types::PrivatePkcs1KeyDer::from(TLS_TEST_KEY.to_vec()));
        Arc::new(rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(certs, key).expect("test TLS server config"))
    }

    fn test_root_store() -> rustls::RootCertStore {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(rustls::pki_types::CertificateDer::from(TLS_TEST_CERT.to_vec())).expect("add test root");
        roots
    }

    fn read_mock_line<S: Read>(stream: &mut S) -> Option<String> {
        let mut out = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            match stream.read(&mut byte) {
                Ok(0) | Err(_) => return None,
                Ok(_) => {
                    if byte[0] == b'\n' { break; }
                    out.push(byte[0]);
                }
            }
        }
        Some(String::from_utf8_lossy(&out).trim_end_matches('\r').to_string())
    }

    fn serve_smtp_mock<S: Read + Write>(stream: &mut S, send_greeting: bool) {
        if send_greeting {
            write!(stream, "220-localhost ESMTP\r\n220 ready\r\n").unwrap();
            stream.flush().unwrap();
        }
        let mut auth_stage = 0u8;
        let mut in_data = false;
        loop {
            let Some(line) = read_mock_line(stream) else { break; };
            if in_data {
                if line == "." {
                    in_data = false;
                    write!(stream, "250 queued\r\n").unwrap();
                    stream.flush().unwrap();
                }
                continue;
            }
            if line.is_empty() { break; }
            let reply = if line.starts_with("EHLO ") {
                "250-localhost\r\n250-AUTH LOGIN\r\n250 OK\r\n".to_string()
            } else if line == "AUTH LOGIN" {
                auth_stage = 1;
                "334 VXNlcm5hbWU6\r\n".to_string()
            } else if auth_stage == 1 {
                auth_stage = 2;
                "334 UGFzc3dvcmQ6\r\n".to_string()
            } else if auth_stage == 2 {
                auth_stage = 3;
                "235 authenticated\r\n".to_string()
            } else if line.starts_with("MAIL FROM:") || line.starts_with("RCPT TO:") {
                "250 OK\r\n".to_string()
            } else if line == "DATA" {
                in_data = true;
                "354 end with .\r\n".to_string()
            } else if line == "QUIT" {
                let _ = write!(stream, "221 bye\r\n");
                let _ = stream.flush();
                break;
            } else {
                format!("500 unexpected {line}\r\n")
            };
            write!(stream, "{reply}").unwrap();
            stream.flush().unwrap();
        }
    }

    #[test]
    fn send_email_over_local_tls_validates_certificate_and_delivers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(10))).ok();
            tcp.set_write_timeout(Some(Duration::from_secs(10))).ok();
            let connection = rustls::ServerConnection::new(tls_test_server_config()).unwrap();
            let mut tls = rustls::StreamOwned::new(connection, tcp);
            serve_smtp_mock(&mut tls, true);
        });
        let mut channel = NotificationChannel::create(NotificationChannelKind::Email, "TLS 本地测试", &format!("smtps://localhost:{}", addr.port()), "app-secret", "one@example.org");
        channel.username = "sender@example.com".into();
        channel.validate().unwrap();
        let send_result = send_email_with_roots(&channel, "TLS 标题", "TLS 正文", test_root_store());
        let server_result = server.join();
        assert!(server_result.is_ok(), "TLS mock server failed");
        send_result.unwrap();
        // Without trusting the self-signed test root, certificate validation must fail.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let connection = rustls::ServerConnection::new(tls_test_server_config()).unwrap();
            let mut tls = rustls::StreamOwned::new(connection, tcp);
            let _ = tls.conn.complete_io(&mut tls.sock);
        });
        let mut untrusted = channel.clone();
        untrusted.url = format!("smtps://localhost:{}", addr.port());
        assert!(send_email(&untrusted, "TLS 标题", "TLS 正文").is_err(), "production webpki roots must not trust the self-signed fixture");
        server.join().unwrap();
    }

    #[test]
    fn starttls_upgrades_before_auth_and_delivers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let config = tls_test_server_config();
        let server = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(10))).ok();
            tcp.set_write_timeout(Some(Duration::from_secs(10))).ok();
            write!(tcp, "220-localhost ESMTP\r\n220 ready\r\n").unwrap();
            tcp.flush().unwrap();
            let ehlo = read_mock_line(&mut tcp).expect("EHLO line");
            assert!(ehlo.starts_with("EHLO "), "{ehlo}");
            write!(tcp, "250-localhost\r\n250-STARTTLS\r\n250 AUTH LOGIN\r\n").unwrap();
            tcp.flush().unwrap();
            let starttls = read_mock_line(&mut tcp).expect("STARTTLS line");
            assert_eq!(starttls, "STARTTLS");
            // Record whether any credential-ish command appeared before STARTTLS:
            // read_mock_line consumed the immediate next line only here, so no AUTH.
            write!(tcp, "220 go ahead\r\n").unwrap();
            tcp.flush().unwrap();
            let connection = rustls::ServerConnection::new(config).unwrap();
            let mut tls = rustls::StreamOwned::new(connection, tcp);
            serve_smtp_mock(&mut tls, false);
        });
        let mut channel = NotificationChannel::create(NotificationChannelKind::Email, "STARTTLS 本地测试", &format!("smtp://localhost:{}", addr.port()), "app-secret", "one@example.org");
        channel.username = "sender@example.com".into();
        channel.validate().unwrap();
        send_email_with_roots(&channel, "STARTTLS 标题", "STARTTLS 正文", test_root_store()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn starttls_not_advertised_blocks_before_any_credentials_are_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_thread = seen.clone();
        let server = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(2))).ok();
            write!(tcp, "220-localhost ESMTP\r\n220 ready\r\n").unwrap();
            tcp.flush().unwrap();
            let first = read_mock_line(&mut tcp).expect("client EHLO");
            seen_thread.lock().unwrap().push(first);
            // Deliberately do NOT advertise STARTTLS.
            write!(tcp, "250-localhost\r\n250-AUTH LOGIN PLAIN\r\n250 8BITMIME\r\n").unwrap();
            tcp.flush().unwrap();
            while let Some(line) = read_mock_line(&mut tcp) {
                seen_thread.lock().unwrap().push(line);
            }
        });
        let mut channel = NotificationChannel::create(NotificationChannelKind::Email, "未广告 STARTTLS", &format!("smtp://localhost:{}", addr.port()), "very-secret-app-password", "one@example.org");
        channel.username = "sender@example.com".into();
        channel.validate().unwrap();
        let err = send_email_with_roots(&channel, "标题", "正文", test_root_store()).unwrap_err();
        assert!(err.contains("未在 EHLO 中声明 STARTTLS"), "unexpected error: {err}");
        server.join().unwrap();
        let lines = seen.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "client must stop after EHLO without advertising STARTTLS; saw {lines:?}");
        assert!(lines[0].starts_with("EHLO "), "{lines:?}");
        let joined = lines.join("\n");
        assert!(!joined.contains("STARTTLS") && !joined.contains("AUTH") && !joined.contains("MAIL FROM") && !joined.contains("DATA"), "credentials or mail commands leaked in plaintext: {joined}");
        assert!(!joined.contains("very-secret-app-password") && !joined.contains(&base64::engine::general_purpose::STANDARD.encode(b"very-secret-app-password")), "{joined}");
    }
}
