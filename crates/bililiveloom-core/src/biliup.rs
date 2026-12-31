//! biliup CLI integration: account status, upload arguments and download arguments.
//! The CLI is an external Rust engine; credentials stay in its own store and are
//! never copied into this application's configuration files.

use crate::models::{DownloadSpec, UploadSpec, UPLOAD_LINES, validate_upload_interaction};
use crate::upload_records::{parse_audit_state, AuditState, UploadPartInfo, VideoAudit};
use crate::process::capture;
use chrono::{Local, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// Parse a local wall-clock schedule (`YYYY-MM-DD HH:MM`, optionally seconds).
/// Empty input means "publish immediately" (0). Ambiguous/nonexistent DST
/// wall-clock times are rejected instead of guessing an instant.
pub fn parse_upload_dtime(text: &str) -> Result<i64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S"))
        .map_err(|_| "定时发布时间格式应为 YYYY-MM-DD HH:MM（24 小时制，本地时间）".to_string())?;
    let local = Local
        .from_local_datetime(&naive)
        .single()
        .ok_or_else(|| "该本地时间不存在或有歧义（夏令时切换），请换一个时间".to_string())?;
    Ok(local.timestamp())
}

pub fn format_upload_dtime(timestamp: i64) -> String {
    Local
        .timestamp_opt(timestamp, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| timestamp.to_string())
}

/// biliup `--extra-fields` payload that asks the platform not to stamp its
/// automatic watermark. Documented by biliup-rs PR #171 and the bundled
/// CLI config template; online effect still needs an authorised test upload.
pub const WATERMARK_OFF_FIELDS: &str = r#"{"watermark":{"state":0}}"#;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AuthStatus {
    pub logged_in: bool,
    pub nickname: String,
    pub uid: Option<u64>,
    pub status: String,
    pub expires_at_iso: String,
    pub account: String,
    pub credential_file: String,
    pub message: String,
}

impl AuthStatus {
    pub fn display(&self) -> String {
        if self.logged_in {
            let name = if self.nickname.trim().is_empty() { "已登录账号" } else { self.nickname.trim() };
            let uid = self.uid.map(|u| format!(" · UID {u}")).unwrap_or_default();
            format!("已登录：{name}{uid}")
        } else {
            "未登录 biliup".into()
        }
    }
}

pub fn parse_envelope(stdout: &str) -> Result<Value, String> {
    // Some commands print warnings before the JSON envelope. Take the last
    // balanced-enough line that starts with `{`.
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if let Some(success) = value.get("success").and_then(Value::as_bool) {
                    if success {
                        return Ok(value);
                    }
                    let error = value
                        .get("error")
                        .or_else(|| value.get("message"))
                        .map(|e| {
                            if let Some(s) = e.as_str() {
                                s.to_string()
                            } else if let Some(s) = e.get("message").and_then(Value::as_str) {
                                s.to_string()
                            } else {
                                e.to_string()
                            }
                        })
                        .unwrap_or_else(|| "biliup 返回失败".into());
                    return Err(error);
                }
            }
        }
    }
    // Pretty-printed / multi-line JSON envelope (tests or future CLI output).
    if let Ok(value) = serde_json::from_str::<Value>(stdout.trim()) {
        if let Some(success) = value.get("success").and_then(Value::as_bool) {
            if success {
                return Ok(value);
            }
            let error = value
                .get("error")
                .or_else(|| value.get("message"))
                .map(|e| {
                    if let Some(s) = e.as_str() {
                        s.to_string()
                    } else if let Some(s) = e.get("message").and_then(Value::as_str) {
                        s.to_string()
                    } else {
                        e.to_string()
                    }
                })
                .unwrap_or_else(|| "biliup 返回失败".into());
            return Err(error);
        }
    }
    Err("biliup 未返回可识别的 JSON 结果".into())
}

pub fn format_cli_error(stderr: &str, stdout: &str, code: Option<i32>) -> String {
    if let Ok(envelope) = parse_envelope(stdout) {
        return match envelope.get("data") {
            Some(data) => format!("biliup 执行成功：{}", summarize_data(data)),
            None => "biliup 执行成功".into(),
        };
    }
    let detail = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .or_else(|| stdout.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("");
    if detail.trim().is_empty() {
        format!("biliup 退出码 {:?}", code)
    } else {
        detail.trim().chars().take(400).collect()
    }
}

pub fn auth_status_args(account: &str) -> Vec<String> {
    let mut args = vec!["auth".into(), "status".into(), "--offline".into(), "--json".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args
}

pub fn check_auth(biliup: &Path, account: &str) -> Result<AuthStatus, String> {
    let mut cmd = Command::new(biliup);
    cmd.args(auth_status_args(account));
    let (outcome, stdout, stderr) = capture(cmd)?;
    if !outcome.success {
        return Err(format_cli_error(&stderr, &stdout, outcome.code));
    }
    parse_auth_status(&stdout, &stderr, account)
}

pub(crate) fn parse_auth_status(stdout: &str, stderr: &str, account: &str) -> Result<AuthStatus, String> {
    let envelope = parse_envelope(stdout).map_err(|e| {
        let detail = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
        if detail.is_empty() { e } else { format!("{e}：{detail}") }
    })?;
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let logged_in = data.get("logged_in").and_then(Value::as_bool).unwrap_or(false);
    Ok(AuthStatus {
        logged_in,
        nickname: text("nickname"),
        uid: data.get("uid").and_then(Value::as_u64),
        status: text("status"),
        expires_at_iso: text("expires_at_iso"),
        account: account.trim().to_string(),
        credential_file: data
            .get("credential_file")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        message: if logged_in { "凭据可用".into() } else { "请在终端登录 B 站账号".into() },
    })
}

/// One named account as reported by `biliup auth list --json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ListedBiliupAccount {
    pub name: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub uid: Option<u64>,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub expires_at_iso: Option<String>,
    #[serde(default)]
    pub has_access_token: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BiliupAccountListing {
    pub items: Vec<ListedBiliupAccount>,
    pub legacy_default_cookie: bool,
}

/// Match biliup's own safe filename rule so a display alias can never escape
/// the provider's account directory or become an ambiguous CLI argument.
pub fn validate_account_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err("账户别名必须为 1–64 个字符。".into());
    }
    if name.starts_with('.') {
        return Err("账户别名不能以点开头。".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("账户别名只能使用 ASCII 字母、数字、连字符、下划线和点。".into());
    }
    Ok(name.to_string())
}

pub fn auth_list_args() -> Vec<String> {
    vec!["--json".into(), "auth".into(), "list".into()]
}

pub fn auth_logout_args(account: &str) -> Result<Vec<String>, String> {
    let account = validate_account_name(account)?;
    Ok(vec![
        "--json".into(),
        "--no-interactive".into(),
        "--yes".into(),
        "auth".into(),
        "logout".into(),
        "--name".into(),
        account,
    ])
}

pub fn parse_account_listing(stdout: &str) -> Result<BiliupAccountListing, String> {
    let envelope = parse_envelope(stdout)?;
    let data = envelope
        .get("data")
        .ok_or_else(|| "biliup auth list 缺少 data 字段".to_string())?;
    let items = data
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| "biliup auth list 缺少 items 数组".to_string())?;
    let mut accounts = Vec::with_capacity(items.len());
    for item in items {
        accounts.push(
            serde_json::from_value::<ListedBiliupAccount>(item.clone())
                .map_err(|e| format!("biliup 账户条目格式无效：{e}"))?,
        );
    }
    Ok(BiliupAccountListing {
        items: accounts,
        legacy_default_cookie: data
            .get("default_cookie_fallback_exists")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Read the redacted account metadata. This never asks biliup for cookie
/// values; raw secrets stay in the provider's credential files.
pub fn list_accounts(biliup: &Path) -> Result<BiliupAccountListing, String> {
    let mut cmd = Command::new(biliup);
    cmd.args(auth_list_args());
    let (outcome, stdout, stderr) = capture(cmd)?;
    if !outcome.success {
        return Err(format_cli_error(&stderr, &stdout, outcome.code));
    }
    parse_account_listing(&stdout).map_err(|e| {
        let detail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("");
        if detail.trim().is_empty() {
            e
        } else {
            format!("{e}：{detail}")
        }
    })
}

/// Remove one named account through biliup. This deletes the local credential
/// entry only; it does not try to revoke the remote Bilibili session.
pub fn logout_account(biliup: &Path, account: &str) -> Result<(), String> {
    let mut cmd = Command::new(biliup);
    cmd.args(auth_logout_args(account)?);
    let (outcome, stdout, stderr) = capture(cmd)?;
    if !outcome.success {
        return Err(format_cli_error(&stderr, &stdout, outcome.code));
    }
    parse_envelope(&stdout)?;
    Ok(())
}

pub fn upload_args(spec: &UploadSpec, dry_run: bool) -> Result<Vec<String>, String> {
    if spec.files.is_empty() {
        return Err("至少选择一个视频文件".into());
    }
    let mut args: Vec<String> = Vec::new();
    for flag in ["--json", "--no-interactive", "--yes"] {
        args.push(flag.into());
    }
    if dry_run {
        args.push("--dry-run".into());
    }
    if !spec.account.trim().is_empty() {
        args.push("--account".into());
        args.push(spec.account.trim().to_string());
    }
    if spec.append_only || !spec.append_to.trim().is_empty() {
        let target = spec.append_to.trim();
        if target.is_empty() {
            return Err("目标稿件 BV / av 号不能为空".into());
        }
        if target.starts_with('-') {
            return Err("目标稿件 BV/av 号格式无效".into());
        }
        args.push("video".into());
        args.push("append".into());
        args.push(target.to_string());
        args.extend(spec.files.iter().cloned());
        args.push("--submit".into());
        args.push(if spec.submit == "web" { "web".into() } else { "app".into() });
        push_upload_transport_args(&mut args, spec)?;
        return Ok(args);
    }
    args.push("upload".into());
    args.extend(spec.files.iter().cloned());
    push_upload_metadata(&mut args, spec)?;
    push_upload_transport_args(&mut args, spec)?;
    Ok(args)
}

fn push_upload_metadata(args: &mut Vec<String>, spec: &UploadSpec) -> Result<(), String> {
    args.push("--title".into());
    args.push(spec.title.trim().to_string());
    args.push("--desc".into());
    args.push(spec.desc.clone());
    args.push("--tag".into());
    args.push(spec.tags.trim().to_string());
    args.push("--tid".into());
    args.push(spec.tid.to_string());
    args.push("--copyright".into());
    args.push(spec.copyright.to_string());
    if spec.copyright == 2 {
        args.push("--source".into());
        args.push(spec.source.trim().to_string());
    }
    if !spec.cover.trim().is_empty() {
        args.push("--cover".into());
        args.push(spec.cover.trim().to_string());
    }
    args.push("--submit".into());
    args.push(if spec.submit == "web" { "web".into() } else { "app".into() });
    if !spec.dynamic.trim().is_empty() {
        args.push("--dynamic".into());
        args.push(spec.dynamic.trim().to_string());
    }
    if spec.no_reprint && spec.copyright == 1 {
        args.push("--no-reprint".into());
        args.push("1".into());
    }
    if spec.only_self {
        args.push("--is-only-self".into());
        // biliup 1.5.1 expects a numeric 0/1 here (not "true").
        args.push("1".into());
    }
    if spec.dtime > 0 {
        args.push("--dtime".into());
        args.push(spec.dtime.to_string());
    }
    push_upload_audio_and_interaction_args(args, spec)?;
    if spec.no_watermark {
        args.push("--extra-fields".into());
        args.push(WATERMARK_OFF_FIELDS.into());
    }
    Ok(())
}

pub(crate) fn video_stage_args(spec: &UploadSpec, action: &str) -> Vec<String> {
    let mut args = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !spec.account.trim().is_empty() {
        args.extend(["--account".into(), spec.account.clone()]);
    }
    args.extend(["video".into(), action.into()]);
    args
}

pub(crate) fn upload_parts_args(spec: &UploadSpec, manifest: &Path) -> Result<Vec<String>, String> {
    let mut args = video_stage_args(spec, "upload-file");
    push_upload_transport_args(&mut args, spec)?;
    args.extend(["--output".into(), manifest.to_string_lossy().into_owned()]);
    args.extend(spec.files.iter().cloned());
    Ok(args)
}

pub(crate) fn publish_uploaded_parts_args(
    spec: &UploadSpec, manifest: &str, dry_run: bool,
) -> Result<Vec<String>, String> {
    let mut args = video_stage_args(spec, "publish");
    if dry_run { args.push("--dry-run".into()); }
    args.extend(["--videos-json".into(), manifest.to_owned()]);
    push_upload_metadata(&mut args, spec)?;
    Ok(args)
}

pub(crate) fn apply_uploaded_part_titles(manifest: Value, titles: &[String]) -> Result<Value, String> {
    let items = manifest.as_array().or_else(|| manifest.get("videos").and_then(Value::as_array))
        .ok_or("上传结果缺少已上传视频清单")?;
    if items.len() != titles.len() {
        return Err("已上传视频数量与分 P 标题不一致".into());
    }
    let mut names = std::collections::HashSet::new();
    let mut parts = Vec::with_capacity(items.len());
    for (item, title) in items.iter().zip(titles) {
        let filename = item.get("filename").and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty()).ok_or("已上传分 P 缺少平台文件名")?;
        if !names.insert(filename) { return Err("已上传清单包含重复平台文件名".into()); }
        parts.push(serde_json::json!({"filename": filename, "title": title, "desc": ""}));
    }
    Ok(Value::Array(parts))
}

fn push_upload_audio_and_interaction_args(args: &mut Vec<String>, spec: &UploadSpec) -> Result<(), String> {
    validate_upload_interaction(&spec.submit, spec.up_selection_reply, spec.up_close_reply, spec.up_close_danmu)?;
    for (enabled, flag) in [(spec.dolby, "--dolby"), (spec.hires, "--hires")] {
        if enabled {
            args.extend([flag.into(), "1".into()]);
        }
    }
    for (enabled, flag) in [
        (spec.up_selection_reply, "--up-selection-reply"),
        (spec.up_close_reply, "--up-close-reply"),
        (spec.up_close_danmu, "--up-close-danmu"),
    ] {
        if enabled {
            args.push(flag.into());
        }
    }
    Ok(())
}

fn push_upload_transport_args(args: &mut Vec<String>, spec: &UploadSpec) -> Result<(), String> {
    let line = spec.line.trim();
    if !line.is_empty() {
        if !UPLOAD_LINES.contains(&line) {
            return Err(format!("不支持的 biliup 上传线路：{line}"));
        }
        args.push("--line".into());
        args.push(line.to_string());
    }
    if !(1..=16).contains(&spec.limit) {
        return Err("单文件并发上传数需在 1–16 之间".into());
    }
    if spec.limit != 3 {
        args.push("--limit".into());
        args.push(spec.limit.to_string());
    }
    Ok(())
}

/// Build the read-only `biliup video precheck` command for a normal new
/// submission. `online` adds login/tid validity/duplicate checks; local-only
/// mode is useful for tests and environments without credentials.
pub fn precheck_args(spec: &UploadSpec, online: bool) -> Result<Vec<String>, String> {
    if spec.append_only || !spec.append_to.trim().is_empty() {
        return Err("追加分 P 不使用新投稿视频预检".into());
    }
    if spec.files.is_empty() {
        return Err("至少选择一个视频文件".into());
    }
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !spec.account.trim().is_empty() {
        args.push("--account".into());
        args.push(spec.account.trim().to_string());
    }
    args.extend(["video".into(), "precheck".into()]);
    args.extend(spec.files.iter().cloned());
    for (flag, value) in [
        ("--title", spec.title.trim()),
        ("--desc", spec.desc.as_str()),
        ("--tag", spec.tags.trim()),
    ] {
        args.push(flag.into());
        args.push(value.to_string());
    }
    args.push("--tid".into());
    args.push(spec.tid.to_string());
    args.push("--copyright".into());
    args.push(spec.copyright.to_string());
    if spec.copyright == 2 && !spec.source.trim().is_empty() {
        args.push("--source".into());
        args.push(spec.source.trim().to_string());
    }
    if !spec.cover.trim().is_empty() {
        args.push("--cover".into());
        args.push(spec.cover.trim().to_string());
    }
    if !spec.dynamic.trim().is_empty() {
        args.push("--dynamic".into());
        args.push(spec.dynamic.trim().to_string());
    }
    if spec.dtime > 0 {
        args.push("--dtime".into());
        args.push(spec.dtime.to_string());
    }
    if spec.no_reprint && spec.copyright == 1 {
        args.push("--no-reprint".into());
        args.push("1".into());
    }
    if spec.only_self {
        args.push("--is-only-self".into());
        args.push("1".into());
    }
    push_upload_audio_and_interaction_args(&mut args, spec)?;
    if spec.no_watermark {
        args.push("--extra-fields".into());
        args.push(WATERMARK_OFF_FIELDS.into());
    }
    if online {
        args.push("--online".into());
    }
    Ok(args)
}

/// One entry of the structured `biliup video precheck` result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct PrecheckItem {
    pub name: String,
    pub status: String,
    pub message: String,
}

/// Structured result of `biliup video precheck --json`. The CLI exits 0 even
/// when `valid=false`, so the caller must inspect this report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct PrecheckReport {
    pub valid: Option<bool>,
    pub checks: Vec<PrecheckItem>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub duplicate: Option<String>,
}

impl PrecheckReport {
    pub fn passed(&self) -> bool {
        self.valid == Some(true) && self.errors.is_empty()
            && !self.checks.iter().any(|check| check.status == "error")
    }

    /// Error messages attached to one biliup check name (`title`, `tags`,
    /// `tid`, `dtime`, `cover`, `videos`, ...).
    pub fn field_errors(&self, field: &str) -> Vec<String> {
        self.checks
            .iter()
            .filter(|check| check.name == field && check.status == "error")
            .map(|check| check.message.trim().to_string())
            .filter(|message| !message.is_empty())
            .collect()
    }

    /// Metadata fields that currently failed, in display order.
    pub fn failed_fields(&self) -> Vec<&'static str> {
        const FIELDS: [&str; 7] = ["title", "tags", "tid", "dtime", "cover", "source", "videos"];
        FIELDS
            .into_iter()
            .filter(|field| self.checks.iter().any(|check| check.name == *field && check.status == "error"))
            .collect()
    }

    pub fn summary(&self) -> String {
        if !self.passed() {
            let message = if self.errors.is_empty() {
                "请检查投稿信息".to_string()
            } else {
                self.errors.join("；")
            };
            return format!("biliup 视频预检未通过：{message}");
        }
        let passed = self.checks.iter().filter(|check| check.status == "ok").count();
        let mut message = format!("biliup 视频预检通过（{passed} 项检查）");
        if self.valid.is_none() {
            message.push_str("；CLI 未返回 valid 字段，请留意输出");
        }
        if !self.warnings.is_empty() {
            message.push_str(&format!("；提醒：{}", self.warnings.join("；")));
        }
        if let Some(dup) = &self.duplicate {
            message.push_str(&format!("；可能重复投稿：{}", dup.chars().take(240).collect::<String>()));
        }
        message
    }
}

/// Parse the JSON envelope of `biliup video precheck` into a structured report.
pub fn parse_precheck(stdout: &str) -> Result<PrecheckReport, String> {
    let envelope = parse_envelope(stdout)?;
    if envelope.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = envelope
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("biliup 预检返回失败");
        return Err(format!("biliup 预检失败：{}", msg.trim()));
    }
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    let strings = |key: &str| -> Vec<String> {
        data.get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let checks = data
        .get("checks")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("").trim();
                    if name.is_empty() {
                        return None;
                    }
                    Some(PrecheckItem {
                        name: name.to_string(),
                        status: item.get("status").and_then(Value::as_str).unwrap_or("").trim().to_string(),
                        message: item.get("message").and_then(Value::as_str).unwrap_or("").trim().to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let duplicate = data
        .get("duplicate")
        .filter(|value| !value.is_null())
        .map(|value| match value {
            Value::String(text) => text.trim().to_string(),
            other => other.to_string(),
        })
        .filter(|text| !text.is_empty());
    Ok(PrecheckReport {
        valid: data.get("valid").and_then(Value::as_bool),
        checks,
        errors: strings("errors"),
        warnings: strings("warnings"),
        duplicate,
    })
}

/// Result of a synchronous upload preflight: an overall summary plus, for new
/// submissions, the structured video-precheck report with per-field statuses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct PreflightOutcome {
    pub ok: bool,
    pub summary: String,
    pub report: Option<PrecheckReport>,
}

impl PreflightOutcome {
    pub fn field_errors(&self, field: &str) -> Vec<String> {
        self.report
            .as_ref()
            .map(|report| report.field_errors(field))
            .unwrap_or_default()
    }
}

/// Interpret the biliup JSON envelope returned by `video precheck`. Invalid
/// reports become an `Err` with the joined error list; callers that want
/// field-level detail use `parse_precheck` directly.
pub fn format_precheck(stdout: &str, stderr: &str, code: Option<i32>) -> Result<String, String> {
    let report = parse_precheck(stdout)
        .map_err(|e| format!("{e}。{}", format_cli_error(stderr, stdout, code)))?;
    let summary = report.summary();
    if report.passed() {
        Ok(summary)
    } else {
        Err(summary)
    }
}

pub fn download_args(spec: &DownloadSpec) -> Result<Vec<String>, String> {
    let url = spec.url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("下载链接需以 http:// 或 https:// 开头".into());
    }
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into()];
    if !spec.account.trim().is_empty() {
        args.push("--account".into());
        args.push(spec.account.trim().to_string());
    }
    args.extend([
        "download".into(),
        url.to_string(),
        "--output".into(),
        // biliup expands this template; `{title}` is its placeholder.
        Path::new(spec.output_dir.trim()).join("{title}").to_string_lossy().into_owned(),
        "--quality".into(),
        spec.quality.trim().to_string(),
    ]);
    if spec.all_pages {
        args.push("--all-pages".into());
    }
    if spec.audio_only {
        args.push("--audio-only".into());
    }
    if spec.cover_only {
        args.push("--cover-only".into());
    }
    if spec.subtitle_only {
        args.push("--subtitle-only".into());
        let lang = spec.subtitle_lang.trim();
        if !lang.is_empty() {
            args.push("--subtitle-lang".into());
            args.push(lang.to_string());
        }
    }
    let pages = spec.pages.trim();
    if !pages.is_empty() {
        args.push("--pages".into());
        args.push(pages.to_string());
    }
    Ok(args)
}

// ---------------------------------------------------------------------------
// Read-only remote manuscript queries (resume / append verification)
// ---------------------------------------------------------------------------

/// One part (分 P) of an existing remote video.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct RemoteVideoPart {
    pub index: u32,
    pub title: String,
    pub cid: u64,
}

/// Subset of a remote manuscript's metadata needed before appending parts:
/// identity, title, owner and current part list. Parsed tolerantly from the
/// `biliup video list` / `biliup video get` JSON envelopes; missing fields
/// stay empty/zero instead of failing, and ownership checks require a
/// non-zero owner mid.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct RemoteVideo {
    pub bvid: String,
    pub aid: u64,
    pub title: String,
    pub owner_mid: u64,
    pub owner_name: String,
    pub part_count: u32,
    pub parts: Vec<RemoteVideoPart>,
}

impl RemoteVideo {
    /// Display label for pickers: `BV… · title（N P）`.
    pub fn label(&self) -> String {
        let id = if self.bvid.is_empty() {
            if self.aid > 0 { format!("av{}", self.aid) } else { "（未知稿件）".into() }
        } else {
            self.bvid.clone()
        };
        let title = if self.title.trim().is_empty() { "（无标题）" } else { self.title.trim() };
        let parts = if self.part_count > 0 { format!(" · {} P", self.part_count) } else { String::new() };
        format!("{id} · {title}{parts}")
    }
}

/// Validate and normalise a BV id, av id or Bilibili video link used as the
/// append target. Rejects empty/whitespace/flag-like input before it can reach
/// the CLI argument list.
pub fn normalize_video_target(target: &str) -> Result<String, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("目标稿件 BV / av 号不能为空".into());
    }
    if target.len() > 200 || target.starts_with('-') || target.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("目标稿件 BV / av 号格式无效".into());
    }
    let lower = target.to_lowercase();
    let bv = lower.starts_with("bv") && target.len() > 2 && target[2..].chars().all(|c| c.is_ascii_alphanumeric());
    let av = lower.starts_with("av") && target.len() > 2 && target[2..].chars().all(|c| c.is_ascii_digit());
    let link = target.starts_with("https://www.bilibili.com/video/")
        || target.starts_with("https://m.bilibili.com/video/")
        || target.starts_with("https://b23.tv/");
    if bv || av || link {
        Ok(target.to_string())
    } else {
        Err("请输入 BV 号、av 号或 B 站视频链接".into())
    }
}

/// Arguments for the read-only "my submissions" listing.
pub fn list_videos_args(account: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args.extend(["video".into(), "list".into()]);
    args
}

/// Arguments for the read-only single-video detail query.
pub fn video_detail_args(account: &str, target: &str) -> Result<Vec<String>, String> {
    let target = normalize_video_target(target)?;
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args.extend(["video".into(), "get".into(), target]);
    Ok(args)
}

fn remote_payload(stdout: &str, stderr: &str) -> Result<Value, String> {
    // biliup prints one-line JSON; also accept a pretty-printed single object
    // (tests, future CLI formatting) before falling back to line scanning.
    let envelope = parse_envelope(stdout).or_else(|first| {
        let trimmed = stdout.trim();
        if trimmed.starts_with('{')
            && let Ok(value) = serde_json::from_str::<Value>(trimmed)
        {
            if value.get("success").and_then(Value::as_bool) == Some(true) {
                return Ok(value);
            }
            if let Some(message) = value
                .get("error")
                .and_then(|error| error.get("message").or(Some(error)))
                .and_then(Value::as_str)
            {
                return Err(message.to_string());
            }
        }
        Err(first)
    });
    let envelope = envelope.map_err(|err| {
        let detail = stderr.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("");
        if detail.is_empty() { err } else { format!("{err}：{detail}") }
    })?;
    if envelope.get("success").and_then(Value::as_bool) == Some(false) {
        let message = envelope
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("biliup 查询失败");
        return Err(format!("biliup 查询失败：{}", message.trim()));
    }
    Ok(envelope.get("data").cloned().unwrap_or(Value::Null))
}

fn json_u64(value: &Value, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| {
            value.get(*key).and_then(|field| {
                field
                    .as_u64()
                    .or_else(|| field.as_i64().filter(|n| *n > 0).map(|n| n as u64))
                    .or_else(|| field.as_str().and_then(|text| text.trim().parse::<u64>().ok()))
            })
        })
        .unwrap_or(0)
}

fn json_text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn json_array<'a>(value: &'a Value, keys: &[&'a str]) -> Option<&'a Vec<Value>> {
    if let Some(array) = value.as_array() {
        return Some(array);
    }
    keys.iter().find_map(|key| value.get(*key).and_then(Value::as_array))
}

fn remote_parts(value: &Value) -> Vec<RemoteVideoPart> {
    let Some(array) = json_array(value, &["pages", "parts", "part_list", "videos"]) else {
        return Vec::new();
    };
    array
        .iter()
        .enumerate()
        .map(|(position, item)| {
            let index = json_u64(item, &["page", "index", "page_no", "no"]);
            RemoteVideoPart {
                index: if index > 0 { index as u32 } else { position as u32 + 1 },
                // Bilibili uses `part` for the part title; biliup may normalise it to `title`.
                title: json_text(item, &["title", "part", "name"]),
                cid: json_u64(item, &["cid", "cid_str"]),
            }
        })
        .collect()
}

fn remote_video_from(value: &Value) -> RemoteVideo {
    let owner = value.get("owner").filter(|owner| owner.is_object());
    let owner_mid = owner.map(|owner| json_u64(owner, &["mid", "uid", "id"])).unwrap_or(0);
    let owner_mid = if owner_mid > 0 { owner_mid } else { json_u64(value, &["mid", "uid", "owner_mid"]) };
    let owner_name = owner.map(|owner| json_text(owner, &["name", "uname"])).unwrap_or_default();
    let owner_name = if owner_name.trim().is_empty() { json_text(value, &["author", "uname", "owner_name"]) } else { owner_name };
    let mut parts = remote_parts(value);
    if parts.is_empty() && json_u64(value, &["videos", "part_count", "page_count"]) > 0 {
        // Only a part count is available (list view); keep it without inventing parts.
    }
    let declared = json_u64(value, &["videos", "part_count", "page_count"]);
    let part_count = if !parts.is_empty() { parts.len() as u32 } else { declared as u32 };
    if parts.is_empty() {
        parts = Vec::new();
    }
    RemoteVideo {
        bvid: json_text(value, &["bvid", "bv_id", "bv"]),
        aid: json_u64(value, &["aid", "avid", "id"]),
        title: json_text(value, &["title"]),
        owner_mid,
        owner_name,
        part_count,
        parts,
    }
}

/// Parse the JSON envelope of `biliup video list --json` into summaries.
pub fn parse_remote_video_list(stdout: &str) -> Result<Vec<RemoteVideo>, String> {
    let data = remote_payload(stdout, "")?;
    let Some(items) = json_array(&data, &["items", "list", "videos", "archives", "data", "results"]) else {
        return Ok(Vec::new());
    };
    Ok(items
        .iter()
        .map(remote_video_from)
        .filter(|video| !video.bvid.is_empty() || video.aid > 0)
        .collect())
}

/// Parse the JSON envelope of `biliup video get <target> --json`.
pub fn parse_remote_video(stdout: &str) -> Result<RemoteVideo, String> {
    let data = remote_payload(stdout, "")?;
    // Some builds wrap the detail under `video`, `archive` or `detail`.
    let target = ["video", "archive", "detail", "info"]
        .iter()
        .find_map(|key| data.get(*key).filter(|inner| inner.is_object()))
        .unwrap_or(&data);
    let video = remote_video_from(target);
    if video.bvid.is_empty() && video.aid == 0 && video.title.is_empty() {
        return Err("biliup 返回的稿件详情中没有可识别的稿件信息".into());
    }
    Ok(video)
}

/// Confirm the quota target belongs to the selected account. Both the account
/// UID and the returned owner UID are required; a missing value is never
/// treated as a match.
pub fn verify_remote_ownership(video: &RemoteVideo, account_uid: Option<u64>) -> Result<(), String> {
    let Some(uid) = account_uid.filter(|uid| *uid != 0) else {
        return Err("所选账户缺少 UID，无法核对目标稿件归属".into());
    };
    if video.owner_mid == 0 {
        return Err("稿件详情没有返回 UP 主 UID，无法核对归属".into());
    }
    if video.owner_mid != uid {
        return Err(format!(
            "目标稿件属于 UP 主 UID {}，与所选账户 UID {} 不一致，已拒绝追加",
            video.owner_mid, uid
        ));
    }
    Ok(())
}

/// Run `biliup video list` for one account (read-only).
pub fn list_remote_videos(biliup: &Path, account: &str) -> Result<Vec<RemoteVideo>, String> {
    let mut command = Command::new(biliup);
    command.args(list_videos_args(account));
    let (outcome, stdout, stderr) = capture(command)?;
    if !outcome.success {
        return Err(format_cli_error(&stderr, &stdout, outcome.code));
    }
    remote_payload(&stdout, &stderr).and_then(|_| parse_remote_video_list(&stdout))
}

/// Run `biliup video get <target>` for one account (read-only).
pub fn get_remote_video(biliup: &Path, account: &str, target: &str) -> Result<RemoteVideo, String> {
    let mut command = Command::new(biliup);
    command.args(video_detail_args(account, target)?);
    let (outcome, stdout, stderr) = capture(command)?;
    if !outcome.success {
        return Err(format_cli_error(&stderr, &stdout, outcome.code));
    }
    remote_payload(&stdout, &stderr).and_then(|_| parse_remote_video(&stdout))
}

/// Extract the public video link from an upload result payload. Tolerant to
/// `bvid`/`bv_id`/`aid` appearing at top level or inside one nested object.
/// Discovered video id (BV... or av...) from an upload/status payload.
pub fn upload_video_id(data: &Value) -> Option<String> {
    fn find(value: &Value, depth: u8) -> Option<String> {
        if depth == 0 {
            return None;
        }
        if let Some(bvid) = value.get("bvid").or_else(|| value.get("bv_id")).and_then(Value::as_str) {
            let bvid = bvid.trim();
            if !bvid.is_empty() {
                return Some(bvid.to_string());
            }
        }
        for key in ["aid", "avid"] {
            if let Some(aid) = value.get(key).and_then(Value::as_u64).filter(|id| *id > 0) {
                return Some(format!("av{aid}"));
            }
        }
        for key in ["data", "video", "archive", "result"] {
            if let Some(inner) = value.get(key) {
                if let Some(id) = find(inner, depth - 1) {
                    return Some(id);
                }
            }
        }
        None
    }
    find(data, 3)
}

pub fn upload_link(data: &Value) -> Option<String> {
    upload_video_id(data).map(|id| format!("https://www.bilibili.com/video/{id}"))
}

// ---------------------------------------------------------------------------
// Read-only category and tag suggestion queries
// ---------------------------------------------------------------------------

/// One Bilibili submission category (分区) returned by `biliup video categories`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RemoteCategory {
    pub id: u32,
    pub name: String,
    /// Parent names joined with ` / ` so nested categories stay unambiguous.
    pub path: String,
}

pub fn categories_args(account: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args.extend(["video".into(), "categories".into()]);
    args
}

pub fn recommend_tags_args(account: &str, title: &str, tid: u32) -> Vec<String> {
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args.extend([
        "video".into(),
        "recommend-tags".into(),
        "--title".into(),
        title.trim().to_string(),
        "--tid".into(),
        tid.to_string(),
    ]);
    args
}

fn collect_categories(value: &Value, prefix: &str, out: &mut Vec<RemoteCategory>, depth: u8) {
    if depth == 0 {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                collect_categories(item, prefix, out, depth);
            }
        }
        Value::Object(map) => {
            let id = map
                .get("tid")
                .or_else(|| map.get("id"))
                .or_else(|| map.get("tid_v2"))
                .and_then(|field| {
                    field
                        .as_u64()
                        .or_else(|| field.as_str().and_then(|text| text.trim().parse().ok()))
                })
                .filter(|id| *id > 0 && *id <= u32::MAX as u64)
                .map(|id| id as u32);
            let name = map
                .get("name")
                .or_else(|| map.get("tname"))
                .or_else(|| map.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string);
            let (next_prefix, matched) = if let (Some(id), Some(name)) = (id, name) {
                let path = if prefix.is_empty() { name.clone() } else { format!("{prefix} / {name}") };
                out.push(RemoteCategory { id, name, path: path.clone() });
                (format!("{path}"), true)
            } else {
                (prefix.to_string(), false)
            };
            let child_prefix = if matched { next_prefix } else { prefix.to_string() };
            for key in ["children", "sub", "list", "data", "categories", "result"] {
                if let Some(inner) = map.get(key) {
                    collect_categories(inner, &child_prefix, out, depth - 1);
                }
            }
            if !matched {
                // Arrays nested under arbitrary keys (e.g. grouped category lists).
                for value in map.values() {
                    if value.is_array() || value.is_object() {
                        collect_categories(value, &child_prefix, out, depth - 1);
                    }
                }
            }
        }
        _ => {}
    }
}

pub fn parse_categories(stdout: &str) -> Result<Vec<RemoteCategory>, String> {
    let envelope = parse_envelope(stdout)?;
    if envelope.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = envelope
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("biliup 分区查询失败");
        return Err(format!("biliup 分区查询失败：{}", msg.trim()));
    }
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    let mut out = Vec::new();
    collect_categories(&data, "", &mut out, 6);
    let mut seen = std::collections::HashSet::new();
    out.retain(|category| seen.insert(category.id));
    if out.is_empty() {
        return Err("biliup 返回的分区列表为空或格式不可识别".into());
    }
    Ok(out)
}

pub fn parse_recommend_tags(stdout: &str) -> Result<Vec<String>, String> {
    let envelope = parse_envelope(stdout)?;
    if envelope.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = envelope
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("biliup 标签推荐失败");
        return Err(format!("biliup 标签推荐失败：{}", msg.trim()));
    }
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    let container = match &data {
        Value::Object(map) => ["tags", "tag", "list", "result"]
            .iter()
            .find_map(|key| map.get(*key))
            .unwrap_or(&data),
        other => other,
    };
    let mut tags: Vec<String> = Vec::new();
    let mut push = |tag: &str| {
        let tag = tag.trim();
        if !tag.is_empty() && !tags.iter().any(|existing| existing == tag) {
            tags.push(tag.to_string());
        }
    };
    match container {
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(text) => push(text),
                    Value::Object(map) => {
                        if let Some(text) = map.get("tag").or_else(|| map.get("name")).or_else(|| map.get("title")).and_then(Value::as_str) {
                            push(text);
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::String(text) => {
            for tag in text.split([',', '，']) {
                push(tag);
            }
        }
        _ => {}
    }
    if tags.is_empty() {
        return Err("biliup 没有返回可用的推荐标签".into());
    }
    Ok(tags)
}

// ---------------------------------------------------------------------------
// Audit tracking and post-upload actions (video status / season / comment)
// ---------------------------------------------------------------------------

/// Validate a strict BV / av id used as a positional CLI argument.
pub fn validate_cli_video_id(vid: &str) -> Result<String, String> {
    let vid = vid.trim();
    let lower = vid.to_ascii_lowercase();
    let valid = if let Some(rest) = lower.strip_prefix("bv") {
        (6..=20).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_alphanumeric())
    } else if let Some(rest) = lower.strip_prefix("av") {
        (1..=18).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_digit())
    } else {
        false
    };
    if valid {
        Ok(vid.to_string())
    } else {
        Err("稿件号需为 BV 号或 av 号".into())
    }
}

pub fn video_status_args(account: &str, vid: &str) -> Result<Vec<String>, String> {
    let vid = validate_cli_video_id(vid)?;
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args.extend(["--read-only".into(), "--timeout".into(), "25s".into(), "video".into(), "status".into(), vid]);
    Ok(args)
}

fn audit_part_list(value: &Value) -> Vec<UploadPartInfo> {
    let array = ["pages", "parts", "videos"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_array));
    let Some(array) = array else { return Vec::new() };
    array
        .iter()
        .enumerate()
        .filter_map(|(position, item)| {
            let index = item
                .get("page")
                .or_else(|| item.get("index"))
                .and_then(|field| field.as_u64().or_else(|| field.as_str().and_then(|t| t.trim().parse().ok())))
                .unwrap_or(position as u64 + 1) as u32;
            let title = ["part", "title", "name"]
                .iter()
                .find_map(|key| item.get(*key).and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_string();
            let cid = ["cid", "cid_str"]
                .iter()
                .find_map(|key| item.get(*key))
                .and_then(|field| {
                    field
                        .as_u64()
                        .or_else(|| field.as_str().and_then(|text| text.trim().parse().ok()))
                })
                .unwrap_or(0);
            Some(UploadPartInfo { index, title, cid })
        })
        .collect()
}

/// Parse `biliup video status --json` into an audit outcome, tolerating flat
/// or nested payloads and numeric or textual state fields.
pub fn parse_video_audit(stdout: &str) -> Result<VideoAudit, String> {
    let envelope = parse_envelope(stdout)?;
    if envelope.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = envelope
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("biliup 审核状态查询失败");
        return Err(format!("biliup 审核状态查询失败：{}", msg.trim()));
    }
    let raw = envelope.get("data").cloned().unwrap_or(Value::Null);
    let inner = ["video", "archive", "info", "detail"]
        .iter()
        .find_map(|key| raw.get(*key).filter(|value| value.is_object()))
        .unwrap_or(&raw);
    let code = ["state", "state_code"].iter().find_map(|key| inner.get(*key))
        .map(|field| field.as_i64().or_else(|| field.as_str()?.trim().parse().ok())
            .ok_or_else(|| "无法识别稿件审核状态码".to_string())).transpose()?;
    // Descriptions and error messages can contain arbitrary user text.
    let labels = ["state_desc", "status", "audit_text", "audit_status_text", "audit_status", "audit"]
        .iter().filter_map(|key| inner.get(*key))
        .filter(|v| !v.is_null())
        .map(|v| v.as_str().map(str::trim).map(str::to_owned).unwrap_or_else(|| v.to_string()))
        .filter(|v| !v.is_empty()).collect::<Vec<_>>();
    let text = labels.join(" ");
    let reject_reason = ["reject_reason", "reject_reason_url", "reason"]
        .iter()
        .filter_map(|key| inner.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|text| !text.is_empty())
        .unwrap_or("")
        .to_string();
    let mut state = parse_audit_state(code, &text);
    if state == AuditState::Approved && !reject_reason.is_empty() {
        state = AuditState::Unknown;
    }
    let parts = {
        let direct = audit_part_list(inner);
        if !direct.is_empty() {
            direct
        } else {
            raw.get("video").map(audit_part_list).unwrap_or_default()
        }
    };
    let title = ["title"]
        .iter()
        .find_map(|key| inner.get(*key).and_then(Value::as_str))
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    if state == AuditState::Unknown && text.trim().is_empty() && code.is_none() {
        return Err("biliup 审核状态结果中没有可识别的状态字段".into());
    }
    Ok(VideoAudit { state, message: text.trim().to_string(), reject_reason, parts, title })
}

pub fn season_add_args(account: &str, section_id: &str, vid: &str) -> Result<Vec<String>, String> {
    let section = section_id.trim();
    if section.is_empty() || section.len() > 24 || !section.chars().all(|c| c.is_ascii_digit()) {
        return Err("合集小节 ID 只能是数字".into());
    }
    let vid = validate_cli_video_id(vid)?;
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args.extend([
        "season".into(),
        "add".into(),
        section.to_string(),
        "--vid".into(),
        vid,
    ]);
    Ok(args)
}

pub fn comment_add_args(account: &str, vid: &str, message: &str) -> Result<Vec<String>, String> {
    let vid = validate_cli_video_id(vid)?;
    let message = message.trim();
    if message.is_empty() {
        return Err("评论内容不能为空".into());
    }
    if message.chars().count() > 1000 {
        return Err("评论内容不能超过 1000 个字符".into());
    }
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args.extend(["comment".into(), "add".into(), vid, message.to_string()]);
    Ok(args)
}

pub fn comment_top_args(account: &str, vid: &str, rpid: &str) -> Result<Vec<String>, String> {
    let vid = validate_cli_video_id(vid)?;
    let rpid = rpid.trim();
    if rpid.is_empty() || !rpid.chars().all(|c| c.is_ascii_digit()) {
        return Err("评论 rpid 需为数字".into());
    }
    let mut args: Vec<String> = vec!["--json".into(), "--no-interactive".into(), "--yes".into()];
    if !account.trim().is_empty() {
        args.push("--account".into());
        args.push(account.trim().to_string());
    }
    args.extend(["comment".into(), "top".into(), vid, rpid.to_string()]);
    Ok(args)
}

/// Extract the new comment's rpid from `biliup comment add`.
pub fn parse_comment_rpid(stdout: &str) -> Result<String, String> {
    let envelope = parse_envelope(stdout)?;
    if envelope.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = envelope
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("biliup 评论提交失败");
        return Err(format!("biliup 评论提交失败：{}", msg.trim()));
    }
    fn find(value: &Value, depth: u8) -> Option<String> {
        if depth == 0 {
            return None;
        }
        for key in ["rpid_str", "rpid"] {
            if let Some(field) = value.get(key) {
                let text = if let Some(number) = field.as_u64() {
                    Some(number.to_string())
                } else if let Some(number) = field.as_i64().filter(|n| *n > 0) {
                    Some(number.to_string())
                } else {
                    field.as_str().map(|text| text.trim().to_string())
                };
                if let Some(text) = text.filter(|text| !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())) {
                    return Some(text);
                }
            }
        }
        for key in ["reply", "data", "result"] {
            if let Some(inner) = value.get(key) {
                if let Some(found) = find(inner, depth - 1) {
                    return Some(found);
                }
            }
        }
        None
    }
    find(envelope.get("data").unwrap_or(&Value::Null), 3)
        .ok_or_else(|| "biliup 评论结果中没有 rpid".to_string())
}

pub fn summarize_data(data: &Value) -> String {
    let pick = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(value) = data.get(*key) {
                if let Some(s) = value.as_str() {
                    if !s.trim().is_empty() {
                        return Some(s.to_string());
                    }
                } else if value.is_number() {
                    return Some(value.to_string());
                }
            }
        }
        None
    };
    if let Some(bvid) = pick(&["bvid", "bv_id"]) {
        return format!("稿件 {bvid}");
    }
    if let Some(path) = pick(&["path", "output", "file", "saved_to"]) {
        return format!("输出 {path}");
    }
    let text = serde_json::to_string(data).unwrap_or_default();
    text.chars().take(220).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upload() -> UploadSpec {
        UploadSpec {
            part_titles: Vec::new(),
            append_expected_parts: None,
            files: vec!["C:/rec/测试.mp4".into(), "C:/rec/part2.mp4".into()],
            title: "测试投稿".into(),
            desc: "简介".into(),
            tags: "录播,测试".into(),
            tid: 171,
            copyright: 1,
            source: String::new(),
            cover: "C:/cover.jpg".into(),
            account_id: String::new(),
            account: "main".into(),
            submit: "app".into(),
            dynamic: String::new(),
            no_reprint: false,
            only_self: false,
            dolby: false,
            hires: false,
            up_selection_reply: false,
            up_close_reply: false,
            up_close_danmu: false,
            dtime: 0,
            append_to: String::new(),
            append_only: false,
            line: String::new(),
            limit: 3,
            no_watermark: false,
            post: Default::default(),
        }
    }

    #[test]
    fn title_manifest_preserves_part_order_and_rejects_duplicate_upload_ids() {
        let mut spec = upload();
        spec.part_titles = vec!["开场".into(), "下半场".into()];
        let manifest = serde_json::json!([{"filename":"first"}, {"filename":"second"}]);
        let titled = apply_uploaded_part_titles(manifest, &spec.part_titles).unwrap();
        assert_eq!(titled[0]["filename"], "first");
        assert_eq!(titled[0]["title"], "开场");
        assert_eq!(titled[1]["title"], "下半场");
        let args = publish_uploaded_parts_args(&spec, &titled.to_string(), true).unwrap();
        assert!(args.iter().any(|arg| arg == "--dry-run"));
        assert!(args.iter().any(|arg| arg.contains("下半场")));
        if let Some(binary) = std::env::var_os("BLT_BILIUP") {
            spec.account.clear();
            spec.cover = "https://i0.hdslb.com/bfs/archive/fixture.jpg".into();
            let args = publish_uploaded_parts_args(&spec, &titled.to_string(), true).unwrap();
            let output = Command::new(binary).args(args).output().unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(output.status.success(), "{stdout}");
            let result = parse_envelope(&stdout).unwrap();
            assert_eq!(result["data"]["dry_run"], true);
            assert_eq!(result["data"]["preview"]["studio"]["videos"], titled);
        }
        let duplicate = serde_json::json!([{"filename":"same"}, {"filename":"same"}]);
        assert!(apply_uploaded_part_titles(duplicate, &spec.part_titles).is_err());
    }

    #[test]
    fn upload_args_quote_paths_as_separate_argv_and_include_metadata() {
        let args = upload_args(&upload(), false).unwrap().join(" ");
        assert!(args.starts_with("--json --no-interactive --yes --account main upload C:/rec/测试.mp4 C:/rec/part2.mp4 --title 测试投稿 --desc 简介 --tag 录播,测试 --tid 171 --copyright 1 --cover C:/cover.jpg --submit app"));
    }

    #[test]
    fn upload_audio_and_interaction_are_checked_in_preview_and_submission() {
        let mut spec = upload();
        spec.dolby = true;
        spec.hires = true;
        spec.up_close_danmu = true;
        spec.up_selection_reply = true;
        for args in [precheck_args(&spec, false).unwrap(), upload_args(&spec, true).unwrap(), upload_args(&spec, false).unwrap()] {
            let text = args.join(" ");
            assert!(text.contains("--dolby 1 --hires 1"));
            assert!(text.contains("--up-selection-reply") && text.contains("--up-close-danmu"));
        }
        spec.up_close_reply = true;
        assert!(upload_args(&spec, false).is_err());
        assert!(precheck_args(&spec, false).is_err());
        spec.up_selection_reply = false;
        assert!(upload_args(&spec, false).unwrap().iter().any(|s| s == "--up-close-reply"));
        spec.submit = "web".into();
        assert!(upload_args(&spec, false).is_err());
        spec.append_only = true;
        spec.append_to = "BV1GJ411x7h7".into();
        let append = upload_args(&spec, true).unwrap().join(" ");
        assert!(!append.contains("--up-") && !append.contains("--dolby") && !append.contains("--hires"));
    }

    #[test]
    fn upload_options_map_to_biliup_flags() {
        let mut spec = upload();
        spec.dynamic = "今晚八点直播".into();
        spec.no_reprint = true;
        spec.only_self = true;
        spec.dtime = 1_900_000_000;
        let args = upload_args(&spec, false).unwrap().join(" ");
        assert!(args.contains("--dynamic 今晚八点直播"), "{args}");
        assert!(args.contains("--no-reprint 1"), "{args}");
        assert!(args.contains("--is-only-self 1"), "{args}");
        assert!(args.contains("--dtime 1900000000"), "{args}");
        // no-reprint is only applicable to original uploads; never send it for reprints.
        spec.copyright = 2;
        spec.source = "https://example.com/source".into();
        let reprint = upload_args(&spec, false).unwrap().join(" ");
        assert!(!reprint.contains("--no-reprint"), "{reprint}");
        assert!(reprint.contains("--is-only-self 1") && reprint.contains("--dynamic 今晚八点直播"));
        assert!(!upload_args(&upload(), false).unwrap().join(" ").contains("--dtime"), "immediate upload must not send --dtime");
    }

    #[test]
    fn local_upload_schedule_round_trips_and_rejects_bad_input() {
        let ts = parse_upload_dtime("2030-01-02 03:04").unwrap();
        assert!(ts > 0);
        assert_eq!(format_upload_dtime(ts), "2030-01-02 03:04");
        assert_eq!(parse_upload_dtime("   ").unwrap(), 0);
        assert!(parse_upload_dtime("2030/01/02 03:04").is_err());
        assert!(parse_upload_dtime("2030-01-02").is_err());
        assert!(parse_upload_dtime("2030-13-40 99:99").is_err());
    }

    #[test]
    fn append_args_target_existing_video_and_ignore_new_submission_metadata() {
        let mut spec = upload();
        spec.append_to = " BV1GJ411x7h7 ".into();
        spec.title = "ignored title".into();
        spec.desc = "ignored desc".into();
        spec.tags = "ignored tag".into();
        spec.cover = "ignored-cover.jpg".into();
        spec.dynamic = "ignored dynamic".into();
        spec.no_reprint = true;
        spec.only_self = true;
        spec.dtime = 1_900_000_000;
        let args = upload_args(&spec, true).unwrap().join(" ");
        assert_eq!(
            args,
            "--json --no-interactive --yes --dry-run --account main video append BV1GJ411x7h7 C:/rec/测试.mp4 C:/rec/part2.mp4 --submit app"
        );
        for forbidden in ["upload", "--title", "--desc", "--tag", "--tid", "--copyright", "--cover", "--dynamic", "--dtime", "--no-reprint", "--is-only-self"] {
            assert!(!args.contains(forbidden), "append mode leaked new-submission flag {forbidden}: {args}");
        }
        spec.append_to = "--submit".into();
        assert!(upload_args(&spec, false).is_err());
        spec.append_only = true;
        spec.append_to = String::new();
        assert!(upload_args(&spec, false).unwrap_err().contains("不能为空"));
    }

    #[test]
    fn precheck_args_cover_metadata_and_only_add_online_when_requested() {
        let mut spec = upload();
        spec.dynamic = "今晚八点直播".into();
        spec.no_reprint = true;
        spec.only_self = true;
        spec.dtime = 1_900_000_000;
        let args = precheck_args(&spec, false).unwrap().join(" ");
        assert!(args.starts_with("--json --no-interactive --yes --account main video precheck C:/rec/测试.mp4 C:/rec/part2.mp4 --title 测试投稿 --desc 简介 --tag 录播,测试 --tid 171 --copyright 1 --cover C:/cover.jpg --dynamic 今晚八点直播 --dtime 1900000000 --no-reprint 1 --is-only-self 1"), "{args}");
        assert!(!args.contains("--online"), "{args}");
        assert!(!args.contains("--submit"), "video precheck does not accept --submit: {args}");
        assert!(precheck_args(&spec, true).unwrap().join(" ").ends_with("--is-only-self 1 --online"));
        spec.append_only = true;
        assert!(precheck_args(&spec, false).is_err());
    }

    #[test]
    fn format_precheck_handles_invalid_warnings_and_duplicate_hints() {
        let ok = r#"{"success":true,"data":{"valid":true,"errors":[],"warnings":["分区可能不匹配"],"duplicate":{"bvid":"BV1xx"},"checks":[{"name":"title","status":"ok"},{"name":"tags","status":"ok"}]}}"#;
        let message = format_precheck(ok, "", Some(0)).unwrap();
        assert!(message.contains("通过（2 项检查）") && message.contains("提醒：分区可能不匹配"), "{message}");
        assert!(message.contains("可能重复投稿") && message.contains("BV1xx"), "{message}");
        let invalid = r#"{"success":true,"data":{"valid":false,"errors":["视频标签数量超过 12 个上限（当前 13 个）"],"warnings":[],"checks":[]}}"#;
        let err = format_precheck(invalid, "", Some(0)).unwrap_err();
        assert!(err.contains("未通过") && err.contains("12 个上限"), "{err}");
        let failed = r#"{"success":false,"error":{"message":"login expired"}}"#;
        assert!(format_precheck(failed, "", Some(0)).unwrap_err().contains("login expired"));
        assert!(format_precheck("not json", "stderr-tail", Some(1)).unwrap_err().contains("stderr-tail"));
    }

    #[test]
    fn reprint_includes_source_and_cover_is_optional() {
        let mut spec = upload();
        spec.copyright = 2;
        spec.source = "https://example.com/v".into();
        spec.cover.clear();
        let args = upload_args(&spec, true).unwrap().join(" ");
        assert!(args.contains("--dry-run"));
        assert!(args.contains("--copyright 2 --source https://example.com/v --submit app"));
        assert!(!args.contains("--cover"));
        assert!(!args.contains("--source\""));
    }

    #[test]
    fn download_args_use_biliup_template_output_directory() {
        let spec = DownloadSpec {
            url: "https://www.bilibili.com/video/BV1xx".into(),
            output_dir: "C:/下载 dir".into(),
            account_id: String::new(),
            account: "main".into(),
            quality: "1080p".into(),
            all_pages: true,
            audio_only: false,
            cover_only: false,
            subtitle_only: false,
            subtitle_lang: String::new(),
            pages: String::new(),
        };
        let args = download_args(&spec).unwrap().join(" ");
        assert!(args.contains("--account main download https://www.bilibili.com/video/BV1xx --output C:/下载 dir\\{title} --quality 1080p --all-pages"), "{args}");
    }

    #[test]
    fn download_modes_map_to_biliup_flags() {
        let mut spec = DownloadSpec {
            url: "https://www.bilibili.com/video/BV1xx".into(),
            output_dir: "C:/下载".into(),
            account_id: String::new(),
            account: String::new(),
            quality: "best".into(),
            all_pages: false,
            audio_only: false,
            cover_only: false,
            subtitle_only: true,
            subtitle_lang: "zh-CN".into(),
            pages: "1-5,7".into(),
        };
        let args = download_args(&spec).unwrap().join(" ");
        assert!(args.contains("--subtitle-only --subtitle-lang zh-CN --pages 1-5,7"), "{args}");
        assert!(!args.contains("--all-pages"));
        spec.subtitle_only = false;
        spec.subtitle_lang.clear();
        spec.pages.clear();
        spec.cover_only = true;
        let args = download_args(&spec).unwrap().join(" ");
        assert!(args.contains("--cover-only"));
        assert!(!args.contains("--subtitle-only"));
    }

    #[test]
    fn envelope_parser_skips_leading_logs_and_reports_failures() {
        let ok = "WARN header\n{\"success\":true,\"data\":{\"bvid\":\"BV1abc\"}}\n";
        let value = parse_envelope(ok).unwrap();
        assert_eq!(value["data"]["bvid"], "BV1abc");
        let bad = "{\"success\":false,\"error\":{\"message\":\"not logged in\"}}\n";
        assert_eq!(parse_envelope(bad).unwrap_err(), "not logged in");
    }

    #[test]
    fn auth_args_include_account_only_when_set() {
        assert_eq!(auth_status_args(""), vec!["auth", "status", "--offline", "--json"]);
        assert!(auth_status_args("小号").ends_with(&["--account".into(), "小号".into()]));
    }

    #[test]
    fn account_name_validation_matches_biliup_rules() {
        assert_eq!(validate_account_name(" main-1_a.b ").unwrap(), "main-1_a.b");
        assert!(validate_account_name("").is_err());
        assert!(validate_account_name(".hidden").is_err());
        assert!(validate_account_name("小号").is_err());
        assert!(validate_account_name(&"a".repeat(65)).is_err());
        assert!(validate_account_name("a/b").is_err());
    }

    #[test]
    fn auth_listing_parses_redacted_metadata_and_legacy_flag() {
        let json = r#"{"success":true,"data":{"active":"main","default_cookie_fallback_exists":true,"items":[{"name":"main","active":true,"uid":123,"nickname":"测试账号","platform":"Bilibili","status":"valid","expires_at":1900000000,"expires_at_iso":"2030-01-01T00:00:00Z","credential_file":"/redacted/main.json","cookie_names":["SESSDATA"],"has_access_token":true}]}}"#;
        let listing = parse_account_listing(json).unwrap();
        assert!(listing.legacy_default_cookie);
        assert_eq!(listing.items.len(), 1);
        let account = &listing.items[0];
        assert_eq!(account.name, "main");
        assert_eq!(account.uid, Some(123));
        assert_eq!(account.nickname.as_deref(), Some("测试账号"));
        assert_eq!(account.status, "valid");
        assert!(account.active);
        assert!(account.has_access_token);
    }

    #[test]
    fn logout_args_are_always_non_interactive_and_explicit() {
        assert_eq!(
            auth_logout_args("main").unwrap(),
            vec![
                "--json",
                "--no-interactive",
                "--yes",
                "auth",
                "logout",
                "--name",
                "main"
            ]
        );
        assert!(auth_logout_args("").is_err());
    }

    #[test]
    fn upload_and_append_emit_validated_line_and_limit_flags() {
        let mut spec = upload();
        spec.line = "tx".into();
        spec.limit = 5;
        let args = upload_args(&spec, true).unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("--line tx"), "{joined}");
        assert!(joined.contains("--limit 5"), "{joined}");
        spec.append_only = true;
        spec.append_to = "BV1GJ411x7h7".into();
        let append = upload_args(&spec, false).unwrap().join(" ");
        assert!(append.contains("video append BV1GJ411x7h7") && append.contains("--line tx") && append.contains("--limit 5"), "{append}");
        // Default limit 3 and empty line add neither flag.
        let defaults = upload_args(&upload(), false).unwrap().join(" ");
        assert!(!defaults.contains("--line") && !defaults.contains("--limit"), "{defaults}");
        spec.line = "not-a-line".into();
        assert!(upload_args(&spec, true).unwrap_err().contains("不支持的 biliup 上传线路"));
        spec.line = String::new();
        spec.limit = 0;
        assert!(upload_args(&spec, true).unwrap_err().contains("1–16"));
        spec.limit = 17;
        assert!(upload_args(&spec, true).unwrap_err().contains("1–16"));
    }
    #[test]
    fn remote_target_normalization_accepts_bv_av_and_links_only() {
        assert_eq!(normalize_video_target(" BV1GJ411x7h7 ").unwrap(), "BV1GJ411x7h7");
        assert_eq!(normalize_video_target("av170001").unwrap(), "av170001");
        assert_eq!(
            normalize_video_target("https://www.bilibili.com/video/BV1GJ411x7h7").unwrap(),
            "https://www.bilibili.com/video/BV1GJ411x7h7"
        );
        for bad in ["", "   ", "-flag", "BV", "av", "bv12 34", "http://example.com/x", "BV1\n--account"] {
            assert!(normalize_video_target(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn remote_args_include_account_and_read_only_subcommand() {
        assert_eq!(
            list_videos_args("main"),
            vec!["--json", "--no-interactive", "--yes", "--account", "main", "video", "list"]
        );
        assert_eq!(
            video_detail_args("", "BV1GJ411x7h7").unwrap(),
            vec!["--json", "--no-interactive", "--yes", "video", "get", "BV1GJ411x7h7"]
        );
        assert!(video_detail_args("main", "not a target").is_err());
    }

    #[test]
    fn parses_remote_video_get_with_pages_and_owner() {
        let stdout = r#"{
            "success": true,
            "data": {
                "bvid": "BV1xx411c7mD",
                "aid": 170001,
                "title": "测试稿件",
                "owner": {"mid": 5440, "name": "测试主播"},
                "pages": [
                    {"page": 1, "part": "第一 P", "cid": 111},
                    {"page": 2, "title": "第二 P", "cid": 222}
                ]
            }
        }"#;
        let video = parse_remote_video(stdout).unwrap();
        assert_eq!(video.bvid, "BV1xx411c7mD");
        assert_eq!(video.aid, 170001);
        assert_eq!(video.title, "测试稿件");
        assert_eq!(video.owner_mid, 5440);
        assert_eq!(video.owner_name, "测试主播");
        assert_eq!(video.part_count, 2);
        assert_eq!(video.parts[0], RemoteVideoPart { index: 1, title: "第一 P".into(), cid: 111 });
        assert_eq!(video.parts[1].title, "第二 P");
        assert!(video.label().contains("BV1xx411c7mD"));
        assert!(video.label().contains("2 P"));
        assert!(verify_remote_ownership(&video, Some(5440)).is_ok());
        let mismatch = verify_remote_ownership(&video, Some(9999)).unwrap_err();
        assert!(mismatch.contains("5440") && mismatch.contains("9999"), "{mismatch}");
        assert!(verify_remote_ownership(&video, None).is_err(), "missing account UID never matches");
    }

    #[test]
    fn parses_remote_list_items_and_tolerates_missing_fields() {
        let stdout = r#"{
            "success": true,
            "data": {"items": [
                {"bvid": "BV1aa411c7mD", "aid": 1, "title": "A", "owner": {"mid": 7}, "videos": 3},
                {"bvid": "BV1bb411c7mD", "title": "B", "author": "作者B", "mid": 8, "pages": [{"page": 1, "part": "唯一"}]},
                {"title": "没有编号会被忽略"}
            ]}
        }"#;
        let list = parse_remote_video_list(stdout).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].part_count, 3);
        assert_eq!(list[0].owner_mid, 7);
        assert_eq!(list[1].owner_name, "作者B");
        assert_eq!(list[1].part_count, 1);
        assert_eq!(list[1].parts[0].title, "唯一");
    }

    #[test]
    fn remote_query_errors_surface_envelope_and_non_json_output() {
        let failed = r#"{"success": false, "error": {"message": "未登录"}}"#;
        assert!(parse_remote_video(failed).unwrap_err().contains("未登录"));
        assert!(parse_remote_video("not json").is_err());
        assert!(parse_remote_video(r#"{"success": true, "data": {}}"#).is_err());
    }

    #[test]
    fn no_watermark_uses_extra_fields_only_for_new_submissions() {
        let mut spec = upload();
        spec.no_watermark = true;
        for args in [upload_args(&spec, false).unwrap(), upload_args(&spec, true).unwrap(), precheck_args(&spec, false).unwrap()] {
            let text = args.join(" ");
            assert!(
                text.contains(&format!("--extra-fields {WATERMARK_OFF_FIELDS}")),
                "missing extra-fields in {text}"
            );
        }
        let mut plain = upload();
        plain.no_watermark = false;
        assert!(!upload_args(&plain, false).unwrap().iter().any(|arg| arg == "--extra-fields"));
        // Append mode never edits the existing video's metadata.
        spec.append_only = true;
        spec.append_to = "BV1GJ411x7h7".into();
        let append = upload_args(&spec, true).unwrap().join(" ");
        assert!(!append.contains("--extra-fields"), "{append}");
    }

    #[test]
    fn upload_link_reads_bvid_or_aid_from_nested_results() {
        let bv = serde_json::json!({"bvid": "BV1xx411c7mD", "aid": 1});
        assert_eq!(upload_link(&bv).unwrap(), "https://www.bilibili.com/video/BV1xx411c7mD");
        let nested = serde_json::json!({"result": {"data": {"aid": 170001}}});
        assert_eq!(upload_link(&nested).unwrap(), "https://www.bilibili.com/video/av170001");
        assert!(upload_link(&serde_json::json!({"ok": true})).is_none());
        assert!(upload_link(&serde_json::json!({"bvid": "  "})).is_none());
    }

    #[test]
    fn precheck_report_parses_checks_and_field_errors() {
        let stdout = r#"{
            "success": true,
            "data": {
                "checks": [
                    {"message": "稿件标题超过 80 字上限（当前 81 字）", "name": "title", "status": "error"},
                    {"message": "投稿分区 tid 必须大于 0", "name": "tid", "status": "error"},
                    {"message": "视频标签数量超过 12 个上限（当前 14 个）", "name": "tags", "status": "error"},
                    {"message": "自制稿件", "name": "copyright", "status": "ok"},
                    {"message": "定时发布时间必须晚于当前时间至少 4 小时", "name": "dtime", "status": "error"},
                    {"message": "封面不可读", "name": "cover", "status": "error"},
                    {"message": "1 个本地视频文件均存在且可读", "name": "videos", "status": "ok"}
                ],
                "duplicate": null,
                "errors": ["标题超长", "tid 无效"],
                "valid": false,
                "warnings": ["标签重复"]
            }
        }"#;
        let report = parse_precheck(stdout).unwrap();
        assert!(!report.passed());
        assert_eq!(report.field_errors("title"), vec!["稿件标题超过 80 字上限（当前 81 字）"]);
        assert_eq!(report.field_errors("tags").len(), 1);
        assert!(report.field_errors("videos").is_empty());
        assert_eq!(report.failed_fields(), vec!["title", "tags", "tid", "dtime", "cover"]);
        assert!(report.summary().contains("未通过") && report.summary().contains("标题超长"));
        let ok = r#"{"success":true,"data":{"checks":[{"name":"title","status":"ok","message":"ok"}],"valid":true,"errors":[],"warnings":["提醒"],"duplicate":{"bvid":"BV1x"}}}"#;
        let report = parse_precheck(ok).unwrap();
        assert!(report.passed());
        assert!(report.field_errors("title").is_empty());
        let summary = report.summary();
        assert!(summary.contains("通过") && summary.contains("提醒") && summary.contains("可能重复投稿"), "{summary}");
        assert!(parse_precheck("not json").is_err());
    }

    #[test]
    fn categories_and_recommend_tags_parse_tolerant_shapes() {
        let flat = r#"{"success":true,"data":[{"tid":171,"name":"电子竞技"},{"tid":172,"name":"手机游戏"}]}"#;
        let list = parse_categories(flat).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, 171);
        assert_eq!(list[0].path, "电子竞技");
        let nested = r#"{"success":true,"data":{"list":[{"id":1,"name":"动画","children":[{"tid":25,"name":"MAD·AMV"}]}]}}"#;
        let list = parse_categories(nested).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].id, 25);
        assert!(list[1].path.contains("动画") && list[1].path.contains("MAD·AMV"));
        assert!(parse_categories(r#"{"success":true,"data":[]}"#).is_err());
        assert!(parse_categories(r#"{"success":false,"error":{"message":"未登录"}}"#).unwrap_err().contains("未登录"));

        let tags = r#"{"success":true,"data":["录播","杂谈"]}"#;
        assert_eq!(parse_recommend_tags(tags).unwrap(), vec!["录播", "杂谈"]);
        let objects = r#"{"success":true,"data":{"tags":[{"tag":"录播"},{"name":"杂谈"},"录播"]}}"#;
        assert_eq!(parse_recommend_tags(objects).unwrap(), vec!["录播", "杂谈"]);
        assert!(parse_recommend_tags(r#"{"success":true,"data":[]}"#).is_err());
    }

    #[test]
    fn audit_free_text_and_conflicting_states_cannot_authorize_recycling() {
        for data in [
            r#"{"state":-1,"desc":"审核通过","message":"approved"}"#,
            r#"{"state":-2,"state_desc":"开放浏览"}"#,
            r#"{"state":0,"status":"pending"}"#,
            r#"{"state":0,"reject_reason":"不通过"}"#,
            r#"{"state":1,"status":"approved"}"#,
            r#"{"desc":"审核通过"}"#,
            r#"{"status":"not approved"}"#,
        ] {
            let raw = format!(r#"{{"success":true,"data":{data}}}"#);
            assert_ne!(parse_video_audit(&raw).ok().map(|a| a.state), Some(AuditState::Approved), "{data}");
        }
    }

    #[test]
    fn video_audit_parses_states_reasons_and_parts() {
        let approved = r#"{"success":true,"data":{"state":0,"state_desc":"开放浏览","title":"测试","pages":[{"page":1,"part":"P1","cid":11}]}}"#;
        let audit = parse_video_audit(approved).unwrap();
        assert_eq!(audit.state, AuditState::Approved);
        assert_eq!(audit.parts.len(), 1);
        assert_eq!(audit.parts[0].title, "P1");
        assert_eq!(audit.title.as_deref(), Some("测试"));
        let pending = r#"{"success":true,"data":{"audit_status":"审核中","state":-1}}"#;
        assert_eq!(parse_video_audit(pending).unwrap().state, AuditState::Pending);
        let rejected = r#"{"success":true,"data":{"video":{"state":-2,"reject_reason":"封面违规","state_desc":"退回"}}}"#;
        let audit = parse_video_audit(rejected).unwrap();
        assert_eq!(audit.state, AuditState::Rejected);
        assert_eq!(audit.reject_reason, "封面违规");
        let multiline = "{\n \"success\": true,\n \"data\": {\n  \"state\": 0,\n  \"state_desc\": \"开放浏览\"\n }\n}";
        assert_eq!(parse_video_audit(multiline).unwrap().state, AuditState::Approved);
        assert!(parse_video_audit(r#"{"success":false,"error":{"message":"未登录"}}"#).unwrap_err().contains("未登录"));
        assert!(parse_video_audit(r#"{"success":true,"data":{}}"#).is_err());
    }

    #[test]
    fn season_and_comment_args_validate_and_parse_rpid() {
        let args = season_add_args("main", "12345", "BV1GJ411x7h7").unwrap();
        assert_eq!(args.join(" "), "--json --no-interactive --yes --account main season add 12345 --vid BV1GJ411x7h7");
        assert!(season_add_args("main", "abc", "BV1GJ411x7h7").is_err());
        assert!(season_add_args("main", "1 --evil", "BV1GJ411x7h7").is_err());
        let args = comment_add_args("main", "BV1GJ411x7h7", "固定评论").unwrap();
        assert_eq!(args.join(" "), "--json --no-interactive --yes --account main comment add BV1GJ411x7h7 固定评论");
        assert!(comment_add_args("main", "BV1GJ411x7h7", "  ").is_err());
        assert!(comment_add_args("main", "not-a-vid", "x").is_err());
        let args = comment_top_args("main", "av170001", "9988").unwrap();
        assert_eq!(args.join(" "), "--json --no-interactive --yes --account main comment top av170001 9988");
        assert!(comment_top_args("main", "av170001", "x1").is_err());
        assert_eq!(parse_comment_rpid(r#"{"success":true,"data":{"rpid":123456}}"#).unwrap(), "123456");
        assert_eq!(parse_comment_rpid(r#"{"success":true,"data":{"reply":{"rpid_str":"777"}}}"#).unwrap(), "777");
        assert!(parse_comment_rpid(r#"{"success":true,"data":{}}"#).is_err());
        assert!(parse_comment_rpid(r#"{"success":false,"error":{"message":"风控"}}"#).unwrap_err().contains("风控"));
        let id = upload_video_id(&serde_json::json!({"data": {"video": {"bvid": "BV1xx411c7mD"}}}));
        assert_eq!(id.as_deref(), Some("BV1xx411c7mD"));
    }

}
