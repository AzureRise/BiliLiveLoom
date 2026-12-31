//! Persistent submission records: upload outcome, audit status, post-upload
//! steps (season section, comment, pin) and safe source-file recycling.
//!
//! The module is deliberately storage-free: the backend owns the JSON file and
//! all CLI calls, while pure helpers here make duplicate-retry and recycle
//! decisions deterministic and testable.

use crate::models::{UploadPost, UploadSpec};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const RECORDS_VERSION: u32 = 3;
pub const MAX_RECORDS: usize = 500;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum UploadRecordStatus {
    /// Task queued or running (result not known yet).
    #[default]
    Pending,
    /// The upload task ended without a clear answer (crash, cancel, ambiguous
    /// network failure). Must be checked against the platform before retry.
    Unknown,
    /// Platform accepted the submission / append; awaiting audit.
    Submitted,
    /// Audit passed (稿件已通过).
    Approved,
    /// Audit rejected (退回); reason is stored on the record.
    Rejected,
    /// Clearly failed before the platform accepted anything; retry is safe.
    Failed,
    /// The user checked the platform and confirmed nothing was submitted.
    NotSubmitted,
}

impl UploadRecordStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "上传中",
            Self::Unknown => "结果未知",
            Self::Submitted => "已提交 · 待审核",
            Self::Approved => "审核通过",
            Self::Rejected => "审核未通过",
            Self::Failed => "未提交 · 失败",
            Self::NotSubmitted => "已确认未提交",
        }
    }

    /// Whether a new upload attempt would risk a duplicate publication.
    pub fn blocks_retry(self) -> bool {
        matches!(self, Self::Pending | Self::Unknown | Self::Submitted | Self::Approved)
    }

    pub fn can_retry(self) -> bool {
        matches!(self, Self::Failed | Self::NotSubmitted | Self::Rejected)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct UploadFileFingerprint {
    pub path: String,
    pub size: u64,
    pub modified_ms: i64,
}

impl UploadFileFingerprint {
    pub fn from_path(path: &str) -> Option<Self> {
        let meta = std::fs::metadata(path.trim()).ok()?;
        if !meta.is_file() {
            return None;
        }
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        Some(Self {
            path: path.trim().to_string(),
            size: meta.len(),
            modified_ms,
        })
    }

    /// Identity check before recycling: same path, same size and same mtime.
    pub fn matches_current(&self) -> Result<(), String> {
        let Some(current) = Self::from_path(&self.path) else {
            return Err(format!("源文件已不存在：{}", self.path));
        };
        if current.size != self.size || current.modified_ms != self.modified_ms {
            return Err(format!("源文件提交后已被修改或替换：{}", self.path));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct UploadPartInfo {
    pub index: u32,
    pub title: String,
    pub cid: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PostStepStatus {
    #[default]
    Pending,
    Blocked,
    Running,
    Unknown,
    Succeeded,
    Failed,
    Skipped,
}

impl PostStepStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "待执行",
            Self::Blocked => "等待前置步骤",
            Self::Running => "执行中",
            Self::Unknown => "结果未知",
            Self::Succeeded => "已完成",
            Self::Failed => "失败",
            Self::Skipped => "已跳过",
        }
    }
}

/// One independent post-upload action. Failures retry only this step.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PostStep {
    /// `season` | `comment` | `pin`
    pub kind: String,
    pub status: PostStepStatus,
    pub attempts: u32,
    pub message: String,
    /// Step-specific result: `rpid` for `comment`.
    pub result: String,
    pub updated_at: Option<DateTime<Utc>>,
}

impl Default for PostStep {
    fn default() -> Self {
        Self {
            kind: String::new(),
            status: PostStepStatus::Pending,
            attempts: 0,
            message: String::new(),
            result: String::new(),
            updated_at: None,
        }
    }
}

pub const STEP_SEASON: &str = "season";
pub const STEP_COMMENT: &str = "comment";
pub const STEP_PIN: &str = "pin";

pub fn step_label(kind: &str) -> &'static str {
    match kind {
        STEP_SEASON => "加入合集小节",
        STEP_COMMENT => "发布评论",
        STEP_PIN => "置顶评论",
        _ => "后处理",
    }
}

/// Build the independent post-upload steps implied by a submission plan.
pub fn initial_steps(plan: &UploadPost) -> Vec<PostStep> {
    let mut steps = Vec::new();
    if !plan.season_section.trim().is_empty() {
        steps.push(PostStep { kind: STEP_SEASON.into(), ..Default::default() });
    }
    if !plan.comment.trim().is_empty() {
        steps.push(PostStep { kind: STEP_COMMENT.into(), ..Default::default() });
    }
    if plan.pin_comment && !plan.comment.trim().is_empty() {
        steps.push(PostStep {
            kind: STEP_PIN.into(),
            status: PostStepStatus::Blocked,
            ..Default::default()
        });
    }
    steps
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecycleStatus {
    /// Recycling was not requested for this submission (default).
    #[default]
    Disabled,
    /// Requested; waiting for approval and safety checks.
    Pending,
    Running,
    Done,
    /// Approval reached but a safety check refused recycling.
    Skipped,
    Failed,
}

impl RecycleStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "不回收",
            Self::Pending => "待审核通过后回收",
            Self::Running => "正在回收",
            Self::Done => "已移至回收站",
            Self::Skipped => "已跳过回收",
            Self::Failed => "回收失败",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct RecycleReceipt {
    pub original_path: String,
    pub trashed_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct RecycleState {
    pub status: RecycleStatus,
    pub message: String,
    pub receipts: Vec<RecycleReceipt>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// Recording context of an upload created by an automation rule. Kept on the
/// record so later recordings can be matched for break merging (断播归并).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadOrigin {
    pub event_source: String,
    pub room_id: Option<u32>,
    pub rule_id: Option<String>,
    pub recorded_started_at: Option<DateTime<Utc>>,
    pub recorded_ended_at: Option<DateTime<Utc>>,
    /// True when this upload was automatically appended to the previous video
    /// because it started within the configured break-merge window.
    pub auto_merge: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct UploadRecord {
    pub id: String,
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_windows: Vec<crate::models::DailyWindow>,
    #[serde(default)]
    pub workflow_run_id: Option<String>,
    pub retry_claimed: bool,
    pub account_id: String,
    /// `new` or `append`
    pub kind: String,
    /// Append target or the discovered BV/av id.
    pub target: String,
    pub bvid: Option<String>,
    pub title: String,
    pub status: UploadRecordStatus,
    pub status_message: String,
    pub reject_reason: String,
    pub parts: Vec<UploadPartInfo>,
    pub files: Vec<UploadFileFingerprint>,
    pub plan: UploadPost,
    pub steps: Vec<PostStep>,
    pub recycle: RecycleState,
    /// Original specification so Failed/NotSubmitted records can be retried
    /// with the same settings (no credentials are stored in UploadSpec).
    pub spec: Option<UploadSpec>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub audit_failures: u8,
    pub last_check_error: Option<String>,
    /// Break-merge metadata for uploads created by automation rules. Manual
    /// uploads and older records leave these empty/default.
    #[serde(default)]
    pub event_source: String,
    pub room_id: Option<u32>,
    #[serde(default)]
    pub rule_id: Option<String>,
    #[serde(default)]
    pub recorded_started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub recorded_ended_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub auto_merge: bool,
}

impl UploadRecord {
    pub fn next_audit_at(&self) -> Option<DateTime<Utc>> {
        use UploadRecordStatus::{Approved, Submitted};
        if self.retry_claimed || self.is_append() || self.account_id.trim().is_empty() || self.link().is_none() {
            return None;
        }
        let pending_actions = self.status == Approved && (
            self.steps.iter().any(|step| step.status == PostStepStatus::Pending)
                || self.recycle.status == RecycleStatus::Pending
        );
        if self.status != Submitted && !pending_actions {
            return None;
        }
        let Some(last) = self.last_checked_at else {
            return Some(self.updated_at.max(self.created_at) + chrono::Duration::minutes(2));
        };
        let shift = u32::from(self.audit_failures.min(4));
        Some(last + chrono::Duration::minutes((5_i64 << shift).min(60)))
    }

    pub fn is_append(&self) -> bool {
        self.kind == "append"
    }

    pub fn step(&self, kind: &str) -> Option<&PostStep> {
        self.steps.iter().find(|step| step.kind == kind)
    }

    pub fn step_mut(&mut self, kind: &str) -> Option<&mut PostStep> {
        self.steps.iter_mut().find(|step| step.kind == kind)
    }

    /// Public link for the submitted video when a BV id is known.
    pub fn link(&self) -> Option<String> {
        self.bvid
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .map(|id| format!("https://www.bilibili.com/video/{}", id.trim()))
            .or_else(|| {
                let target = self.target.trim();
                let lower = target.to_ascii_lowercase();
                if lower.starts_with("bv") || lower.starts_with("av") {
                    Some(format!("https://www.bilibili.com/video/{target}"))
                } else {
                    None
                }
            })
    }

    /// Video that this record can accept append parts for: only records
    /// confirmed submitted/approved with a BV id qualify. Pending, unknown,
    /// failed and rejected records never become break-merge targets.
    pub fn break_merge_target(&self) -> Option<String> {
        if !matches!(
            self.status,
            UploadRecordStatus::Submitted | UploadRecordStatus::Approved
        ) {
            return None;
        }
        self.bvid
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    /// Apply automation-origin metadata when a rule-created upload record is
    /// first stored.
    pub fn apply_origin(&mut self, origin: &UploadOrigin) {
        self.room_id = origin.room_id;
        self.event_source = origin.event_source.clone();
        self.rule_id = origin.rule_id.clone();
        self.recorded_started_at = origin.recorded_started_at;
        self.recorded_ended_at = origin.recorded_ended_at;
        self.auto_merge = origin.auto_merge;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct UploadRecordStore {
    pub version: u32,
    pub records: Vec<UploadRecord>,
}

impl UploadRecordStore {
    pub fn normalize(&mut self) {
        if self.version < 2 {
            // v1 inferred approvals and pre-submit failures from free text.
            for record in &mut self.records {
                match record.status {
                    UploadRecordStatus::Approved => {
                        record.status = UploadRecordStatus::Submitted;
                        record.status_message = "旧版审核结果需重新查询".into();
                    }
                    UploadRecordStatus::Failed => {
                        record.status = UploadRecordStatus::Unknown;
                        record.status_message = "旧版失败记录需核对平台后再重试".into();
                    }
                    _ => {}
                }
            }
        }
        if self.version < 3 {
            for record in &mut self.records {
                for step in &mut record.steps {
                    if step.status == PostStepStatus::Failed {
                        step.status = PostStepStatus::Unknown;
                    }
                }
            }
        }
        self.version = self.version.max(RECORDS_VERSION);
        self.records.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        if self.records.len() > MAX_RECORDS {
            self.records.truncate(MAX_RECORDS);
        }
        for record in &mut self.records {
            if record.recycle.status == RecycleStatus::Disabled && record.plan.recycle_source {
                record.recycle.status = RecycleStatus::Pending;
            }
        }
    }
}

/// Create a Pending record for a queued upload task. The plan and source
/// fingerprints are frozen now so later settings/file changes cannot alter it.
pub fn new_record(
    id: String,
    task_id: String,
    spec: &UploadSpec,
    account_id: &str,
    now: DateTime<Utc>,
) -> UploadRecord {
    let append = spec.append_only || !spec.append_to.trim().is_empty();
    let plan = if append { UploadPost::default() } else { spec.post.clone() };
    let steps = initial_steps(&plan);
    let recycle = if plan.recycle_source || plan.recycle_after_submit {
        RecycleState { status: RecycleStatus::Pending, ..Default::default() }
    } else {
        RecycleState::default()
    };
    let target = if append { spec.append_to.trim().to_string() } else { String::new() };
    let bvid = target
        .to_ascii_lowercase()
        .strip_prefix("bv")
        .map(|_| target.clone());
    UploadRecord {
        id,
        task_id: Some(task_id),
        allowed_windows: Vec::new(),
        workflow_run_id: None,
        retry_claimed: false,
        account_id: account_id.trim().to_string(),
        kind: if append { "append".into() } else { "new".into() },
        target,
        bvid,
        title: spec.title.trim().to_string(),
        status: UploadRecordStatus::Pending,
        status_message: "上传任务已入队".into(),
        reject_reason: String::new(),
        parts: Vec::new(),
        files: spec
            .files
            .iter()
            .filter_map(|file| UploadFileFingerprint::from_path(file))
            .collect(),
        plan,
        steps,
        recycle,
        spec: Some(spec.clone()),
        created_at: now,
        updated_at: now,
        last_checked_at: None,
        audit_failures: 0,
        last_check_error: None,
        event_source: String::new(),
        room_id: None,
        rule_id: None,
        recorded_started_at: None,
        recorded_ended_at: None,
        auto_merge: false,
    }
}

/// Outcome captured by the upload worker for the finishing task.
#[derive(Debug, Clone, Default)]
pub struct UploadRunInfo {
    /// Discovered BV/av id (if the CLI result contained one).
    pub target: Option<String>,
    pub link: Option<String>,
}

/// Audit state returned by `biliup video status`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuditState {
    #[default]
    Unknown,
    Approved,
    Pending,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct VideoAudit {
    pub state: AuditState,
    pub message: String,
    pub reject_reason: String,
    pub parts: Vec<UploadPartInfo>,
    pub title: Option<String>,
}

/// Only an explicit, unambiguous archive status may authorize side effects.
pub fn parse_audit_state(code: Option<i64>, text: &str) -> AuditState {
    let text = text.trim().to_lowercase();
    if code == Some(-2) || ["退回", "未通过", "打回", "驳回", "reject"]
        .iter().any(|word| text.contains(word)) {
        return AuditState::Rejected;
    }
    if code.is_some_and(|n| n < 0) || ["审核中", "待审", "处理中", "pending", "pubing"]
        .iter().any(|word| text.contains(word)) {
        return AuditState::Pending;
    }
    match (code, text.as_str()) {
        (Some(0), "") => AuditState::Approved,
        (None | Some(0), "通过" | "审核通过" | "已通过" | "开放浏览" | "approved" | "passed") => AuditState::Approved,
        _ => AuditState::Unknown,
    }
}

/// Apply an audit result to a record. Returns true when something changed.
pub fn apply_audit(record: &mut UploadRecord, audit: &VideoAudit, now: DateTime<Utc>) -> bool {
    let mut changed = false;
    if record.parts != audit.parts {
        record.parts = audit.parts.clone();
        changed = true;
    }
    if let Some(title) = audit.title.as_deref().map(str::trim).filter(|title| !title.is_empty()) {
        if record.title != title {
            record.title = title.to_string();
            changed = true;
        }
    }
    let next = match audit.state {
        AuditState::Approved => Some(UploadRecordStatus::Approved),
        AuditState::Rejected => Some(UploadRecordStatus::Rejected),
        AuditState::Pending => Some(UploadRecordStatus::Submitted),
        AuditState::Unknown if record.status == UploadRecordStatus::Approved => Some(UploadRecordStatus::Submitted),
        AuditState::Unknown => None,
    };
    if let Some(next) = next {
        if record.status != next {
            record.status = next;
            changed = true;
        }
    }
    if record.reject_reason != audit.reject_reason {
        record.reject_reason = audit.reject_reason.clone();
        changed = true;
    }
    let message = match audit.state {
        AuditState::Approved => "审核通过".to_string(),
        AuditState::Rejected => if audit.reject_reason.trim().is_empty() {
            "审核未通过".to_string()
        } else {
            format!("审核未通过：{}", audit.reject_reason.trim())
        },
        AuditState::Pending => if audit.message.trim().is_empty() {
            "已提交 · 审核中".to_string()
        } else {
            audit.message.trim().to_string()
        },
        AuditState::Unknown => "平台未返回明确的审核状态".to_string(),
    };
    if record.status_message != message {
        record.status_message = message;
        changed = true;
    }
    record.last_checked_at = Some(now);
    record.last_check_error = None;
    record.updated_at = now;
    changed
}

/// Safety gate before moving submitted source files to the application trash.
/// `other_references` lists blocking references (other active upload records,
/// queued/running/follow-up tasks) found by the backend.
pub fn recycle_block_reason(
    record: &UploadRecord,
    explicit: bool,
    other_references: &[String],
) -> Result<(), String> {
    if !explicit && !record.plan.recycle_source && !record.plan.recycle_after_submit {
        return Err("未选择回收源文件".into());
    }
    if record.is_append() {
        return Err("追加分 P 的稿件属于旧视频，不回收源文件".into());
    }
    if record.status != UploadRecordStatus::Approved
        && (explicit || record.plan.recycle_source || !record.plan.recycle_after_submit || record.status != UploadRecordStatus::Submitted)
    {
        return Err("稿件尚未审核通过，不能回收源文件".into());
    }
    if record.bvid.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return Err("稿件缺少 BV 号，无法确认审核归属，保留源文件".into());
    }
    if record.parts.len() != record.files.len()
        || record.parts.iter().any(|part| part.cid == 0)
        || record.parts.iter().map(|part| part.cid).collect::<std::collections::HashSet<_>>().len() != record.parts.len() {
        return Err("未核实完整分 P 列表，保留源文件".into());
    }
    if record.files.is_empty() {
        return Err("未记录源文件身份，保留源文件".into());
    }
    if record.recycle.status == RecycleStatus::Done {
        return Err("源文件已移至应用回收站".into());
    }
    let all_moved = record.files.iter().all(|file| {
        record
            .recycle
            .receipts
            .iter()
            .any(|receipt| receipt.original_path == file.path)
    });
    if all_moved {
        return Err("源文件已移至应用回收站".into());
    }
    for file in &record.files {
        if record
            .recycle
            .receipts
            .iter()
            .any(|receipt| receipt.original_path == file.path)
        {
            continue;
        }
        file.matches_current()?;
    }
    if !other_references.is_empty() {
        let preview: Vec<&str> = other_references.iter().take(3).map(String::as_str).collect();
        return Err(format!(
            "源文件仍被其他投稿或任务引用：{}{}",
            preview.join("；"),
            if other_references.len() > 3 { " 等" } else { "" }
        ));
    }
    Ok(())
}

/// Whether a record still blocks another upload of the same file (used as an
/// "other reference" while scanning records for recycle decisions).
pub fn record_blocks_file(record: &UploadRecord, other: &UploadRecord) -> bool {
    if other.id == record.id {
        return false;
    }
    if !matches!(
        other.status,
        UploadRecordStatus::Pending
            | UploadRecordStatus::Unknown
            | UploadRecordStatus::Submitted
            | UploadRecordStatus::Approved
    ) {
        return false;
    }
    other.files.iter().any(|other_file| {
        record
            .files
            .iter()
            .any(|file| file.path.eq_ignore_ascii_case(&other_file.path))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::UploadPost;

    fn spec(files: &[&str], post: UploadPost) -> UploadSpec {
        UploadSpec {
            part_titles: Vec::new(),
            append_expected_parts: None,
            files: files.iter().map(|f| f.to_string()).collect(),
            title: "测试稿件".into(),
            desc: String::new(),
            tags: "录播".into(),
            tid: 171,
            copyright: 1,
            source: String::new(),
            cover: String::new(),
            account_id: "acct".into(),
            account: String::new(),
            submit: "app".into(),
            dynamic: String::new(),
            no_reprint: false,
            only_self: false,
            dolby: false,
            hires: false,
            no_watermark: false,
            up_selection_reply: false,
            up_close_reply: false,
            up_close_danmu: false,
            dtime: 0,
            append_to: String::new(),
            append_only: false,
            line: String::new(),
            limit: 3,
            post,
        }
    }

    #[test]
    fn audit_schedule_survives_reload_and_backs_off_unknown_results() {
        let now = Utc::now();
        let mut record = new_record("r".into(), "t".into(),
            &spec(&["part.mp4"], UploadPost::default()), "acct", now);
        record.bvid = Some("BV1GJ411x7h7".into());
        record.status = UploadRecordStatus::Submitted;
        assert_eq!(record.next_audit_at(), Some(now + chrono::Duration::minutes(2)));
        record.last_checked_at = Some(now);
        record.audit_failures = 2;
        assert_eq!(record.next_audit_at(), Some(now + chrono::Duration::minutes(20)));
        let restored: UploadRecord = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert_eq!(record.next_audit_at(), restored.next_audit_at());
        record.audit_failures = u8::MAX;
        assert_eq!(record.next_audit_at(), Some(now + chrono::Duration::hours(1)));
        for status in [UploadRecordStatus::Unknown, UploadRecordStatus::Approved, UploadRecordStatus::Rejected] {
            record.status = status;
            assert_eq!(record.next_audit_at(), None);
        }
        record.status = UploadRecordStatus::Submitted;
        record.kind = "append".into();
        assert_eq!(record.next_audit_at(), None);
    }

    #[test]
    fn v1_unverified_outcomes_require_rechecking_once() {
        let mut store = UploadRecordStore { version: 1, ..Default::default() };
        for status in [UploadRecordStatus::Approved, UploadRecordStatus::Failed] {
            store.records.push(UploadRecord { status, ..Default::default() });
        }
        store.normalize();
        assert_eq!(store.records[0].status, UploadRecordStatus::Submitted);
        assert_eq!(store.records[1].status, UploadRecordStatus::Unknown);
        store.records[0].status = UploadRecordStatus::Approved;
        store.normalize();
        assert_eq!(store.records[0].status, UploadRecordStatus::Approved);
    }

    #[test]
    fn status_retry_guard_blocks_uncertain_and_duplicate_submissions() {
        for status in [
            UploadRecordStatus::Pending,
            UploadRecordStatus::Unknown,
            UploadRecordStatus::Submitted,
            UploadRecordStatus::Approved,
        ] {
            assert!(status.blocks_retry(), "{status:?}");
            assert!(!status.can_retry(), "{status:?}");
        }
        for status in [
            UploadRecordStatus::Failed,
            UploadRecordStatus::NotSubmitted,
            UploadRecordStatus::Rejected,
        ] {
            assert!(status.can_retry(), "{status:?}");
            assert!(!status.blocks_retry(), "{status:?}");
        }
    }

    #[test]
    fn steps_are_built_independently_and_pin_waits_for_comment() {
        let plan = UploadPost {
            season_section: "123".into(),
            comment: "固定评论".into(),
            pin_comment: true,
            recycle_source: true,
            recycle_after_submit: false,
        };
        let steps = initial_steps(&plan);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].kind, STEP_SEASON);
        assert_eq!(steps[1].kind, STEP_COMMENT);
        assert_eq!(steps[2].kind, STEP_PIN);
        assert_eq!(steps[2].status, PostStepStatus::Blocked);
        let empty = initial_steps(&UploadPost::default());
        assert!(empty.is_empty());
        let with_pin = initial_steps(&UploadPost { comment: "x".into(), pin_comment: true, ..Default::default() });
        assert_eq!(with_pin.len(), 2, "comment plus pin");
        assert_eq!(with_pin[1].status, PostStepStatus::Blocked);
    }

    #[test]
    fn audit_mapping_handles_codes_text_and_reasons() {
        assert_eq!(parse_audit_state(Some(0), ""), AuditState::Approved);
        assert_eq!(parse_audit_state(Some(1), ""), AuditState::Unknown);
        assert_eq!(parse_audit_state(Some(-1), ""), AuditState::Pending);
        assert_eq!(parse_audit_state(Some(-2), ""), AuditState::Rejected);
        assert_eq!(parse_audit_state(None, "审核中"), AuditState::Pending);
        assert_eq!(parse_audit_state(None, "已退回：封面违规"), AuditState::Rejected);
        assert_eq!(parse_audit_state(None, "开放浏览"), AuditState::Approved);
        assert_eq!(parse_audit_state(Some(99), "未知"), AuditState::Unknown);
        let now = Utc::now();
        let mut record = new_record("r1".into(), "t1".into(), &spec(&["a.mp4"], UploadPost::default()), "acct", now);
        record.status = UploadRecordStatus::Submitted;
        let audit = VideoAudit {
            state: AuditState::Rejected,
            message: String::new(),
            reject_reason: "封面违规".into(),
            parts: vec![UploadPartInfo { index: 1, title: "P1".into(), cid: 5 }],
            title: Some("测试稿件".into()),
        };
        assert!(apply_audit(&mut record, &audit, now));
        assert_eq!(record.status, UploadRecordStatus::Rejected);
        assert_eq!(record.reject_reason, "封面违规");
        assert_eq!(record.parts.len(), 1);
        assert!(record.status_message.contains("封面违规"));
        // Re-applying the same result is idempotent.
        assert!(!apply_audit(&mut record, &audit, now));
        let approved = VideoAudit { state: AuditState::Approved, reject_reason: String::new(), ..audit };
        assert!(apply_audit(&mut record, &approved, now));
        assert_eq!(record.status, UploadRecordStatus::Approved);
        assert_eq!(record.status_message, "审核通过");
        assert!(record.reject_reason.is_empty());
        apply_audit(&mut record, &VideoAudit::default(), now);
        assert_eq!(record.status, UploadRecordStatus::Submitted);
        assert!(recycle_block_reason(&record, true, &[]).is_err());
    }

    #[test]
    fn recycle_requires_approval_new_upload_matching_files_and_no_other_refs() {
        let root = std::env::temp_dir().join(format!("blt-ur-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("source.mp4");
        std::fs::write(&file, b"video bytes").unwrap();
        let path = file.to_string_lossy().into_owned();
        let post = UploadPost { recycle_source: true, ..Default::default() };
        let mut record = new_record("r1".into(), "t1".into(), &spec(&[&path], post), "acct", Utc::now());
        record.status = UploadRecordStatus::Submitted;
        assert!(recycle_block_reason(&record, false, &[]).unwrap_err().contains("尚未审核"));
        let mut submitted = record.clone();
        submitted.plan.recycle_source = false;
        submitted.plan.recycle_after_submit = true;
        submitted.bvid = Some("BV1xx411c7mD".into());
        assert!(recycle_block_reason(&submitted, false, &[]).is_err());
        submitted.parts.push(UploadPartInfo { index: 1, cid: 42, ..Default::default() });
        assert!(recycle_block_reason(&submitted, false, &[]).is_ok());
        assert!(recycle_block_reason(&submitted, true, &[]).is_err());
        record.status = UploadRecordStatus::Approved;
        record.bvid = Some("BV1xx411c7mD".into());
        assert!(recycle_block_reason(&record, false, &[]).is_err());
        record.parts.push(UploadPartInfo { index: 1, cid: 42, ..Default::default() });
        assert!(recycle_block_reason(&record, false, &[]).is_ok());
        assert!(recycle_block_reason(&record, false, &["其他投稿引用".into()])
            .unwrap_err()
            .contains("其他投稿"));
        // Append uploads are never recycled.
        record.kind = "append".into();
        assert!(recycle_block_reason(&record, false, &[]).unwrap_err().contains("追加"));
        record.kind = "new".into();
        // File replaced after submission -> keep it.
        std::fs::write(&file, b"changed content").unwrap();
        assert!(recycle_block_reason(&record, false, &[]).unwrap_err().contains("修改或替换"));
        // Explicit plan off + explicit false -> refuse; explicit true -> still checks.
        let mut opt_in = new_record("r2".into(), "t2".into(), &spec(&[&path], UploadPost::default()), "acct", Utc::now());
        opt_in.status = UploadRecordStatus::Approved;
        opt_in.bvid = Some("BV1xx411c7mD".into());
        // refresh fingerprint for the new content
        opt_in.files[0] = UploadFileFingerprint::from_path(&path).unwrap();
        opt_in.parts.push(UploadPartInfo { index: 1, cid: 42, ..Default::default() });
        assert!(recycle_block_reason(&opt_in, false, &[]).unwrap_err().contains("未选择"));
        assert!(recycle_block_reason(&opt_in, true, &[]).is_ok());
        // Other active records referencing the same path block recycling.
        assert!(record_blocks_file(&record, &opt_in));
        opt_in.status = UploadRecordStatus::Failed;
        assert!(!record_blocks_file(&record, &opt_in));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn append_record_never_carries_post_plan_and_tracks_target() {
        let mut s = spec(&["part2.mp4"], UploadPost { recycle_source: true, comment: "x".into(), ..Default::default() });
        s.append_only = true;
        s.append_to = "BV1GJ411x7h7".into();
        let record = new_record("r".into(), "t".into(), &s, "acct", Utc::now());
        assert!(record.is_append());
        assert_eq!(record.kind, "append");
        assert_eq!(record.bvid.as_deref(), Some("BV1GJ411x7h7"));
        assert!(record.plan.comment.is_empty() && !record.plan.recycle_source);
        assert!(record.steps.is_empty());
        assert_eq!(record.recycle.status, RecycleStatus::Disabled);
        assert_eq!(record.link().as_deref(), Some("https://www.bilibili.com/video/BV1GJ411x7h7"));
    }

    #[test]
    fn break_merge_target_requires_submitted_bvid_and_origin_applies() {
        let now = Utc::now();
        let mut record = new_record("r1".into(), "t1".into(), &spec(&["a.mp4"], UploadPost::default()), "acct", now);
        record.bvid = Some("BV1GJ411x7h7".into());
        assert_eq!(record.break_merge_target(), None, "Pending record is not an append target");
        record.status = UploadRecordStatus::Failed;
        assert_eq!(record.break_merge_target(), None);
        record.status = UploadRecordStatus::Unknown;
        assert_eq!(record.break_merge_target(), None);
        record.status = UploadRecordStatus::Submitted;
        assert_eq!(record.break_merge_target().as_deref(), Some("BV1GJ411x7h7"));
        record.status = UploadRecordStatus::Approved;
        assert_eq!(record.break_merge_target().as_deref(), Some("BV1GJ411x7h7"));
        record.bvid = Some("  ".into());
        assert_eq!(record.break_merge_target(), None);
        let origin = UploadOrigin {
            event_source: "ddtv".into(),
            room_id: Some(5440),
            rule_id: Some("rule-1".into()),
            recorded_started_at: Some(now),
            recorded_ended_at: Some(now),
            auto_merge: true,
        };
        let mut merged = new_record("r2".into(), "t2".into(), &spec(&["b.mp4"], UploadPost::default()), "acct", now);
        merged.apply_origin(&origin);
        assert_eq!(merged.room_id, Some(5440));
        assert_eq!(merged.rule_id.as_deref(), Some("rule-1"));
        assert!(merged.auto_merge);
        assert_eq!(merged.recorded_started_at, Some(now));
    }
}
