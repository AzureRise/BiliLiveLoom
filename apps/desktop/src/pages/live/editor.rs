use super::*;
use OverrideField::*;
use bililiveloom_core::recording::{ConfigSource, EffectiveConfig, RoomOverrides};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

const SAVE_KEY: &str = "live.room.settings";
const TABS: [&str; 4] = ["录制", "B 站", "弹幕", "调度"];
type Change = (u32, RoomOverrides, RoomOverrides);

macro_rules! fields {
    ($($field:ident $key:ident $group:literal $label:literal),+ $(,)?) => {
        const FIELDS: &[OverrideField] = &[$($field),+];
        impl OverrideField {
            fn group(self) -> usize {match self {$(Self::$field => $group),+}}
            fn label(self) -> &'static str {match self {$(Self::$field => $label),+}}
            fn present(self, src:&RoomOverrides) -> bool {match self {$(Self::$field => src.$key.is_some()),+}}
            fn copy(self, src:&RoomOverrides, dst:&mut RoomOverrides) { match self {$(Self::$field => dst.$key = src.$key.clone()),+} }
            fn same(self, a:&RoomOverrides,b:&RoomOverrides)->bool {match self {$(Self::$field => a.$key == b.$key),+}}
        }
        fn effective_values(c:&EffectiveConfig) -> RoomOverrides {
            RoomOverrides { $($key: Some(fields!(@value c $key)),)+ }
        }
    };
    (@value $c:ident recording_account) => {
        if $c.recording_account.value.is_empty() {RecordingAccountSelection::Anonymous}
        else {RecordingAccountSelection::Account($c.recording_account.value.clone())}
    };
    (@value $c:ident $key:ident) => { $c.$key.value.clone() };
}

fields! {
    Engine engine 0 "录制引擎",
    OutputFormat output_format 0 "输出容器",
    OnlyAudio only_audio 0 "仅录制音频",
    SaveCover save_cover 0 "保存封面",
    SegmentMode segment_mode 0 "分段方式",
    SegmentMinutes segment_minutes 0 "分段时长（分钟）",
    SegmentSizeMb segment_size_mb 0 "分段大小（MiB）",
    RecordingAccount recording_account 1 "录制账户",
    Quality quality 1 "画质（qn）",
    StreamFormat stream_format 1 "流格式",
    StreamCodec stream_codec 1 "流编码",
    CustomHost custom_host 1 "自定义 Host",
    DanmakuChat danmaku_chat 2 "普通弹幕",
    DanmakuGift danmaku_gift 2 "礼物",
    DanmakuSuperchat danmaku_superchat 2 "醒目留言",
    DanmakuGuard danmaku_guard 2 "舰长",
    DanmakuRoomChange danmaku_room_change 2 "房间变化",
    DanmakuServerTimestamp danmaku_server_timestamp 2 "服务器时间戳",
    DanmakuRaw danmaku_raw 2 "保留原始消息",
    MonitorInterval monitor_interval_secs 3 "检查间隔（秒）",
    HandleTimeStart handle_time_start 3 "开始时间",
    HandleTimeEnd handle_time_end 3 "结束时间",
    TitleKeywords title_keywords 3 "屏蔽标题关键词",
    QualityRetry quality_retry 3 "取流重试次数",
    RecordRetryImmediately record_retry_immediately 3 "结束后立即重试",
}

impl OverrideField {
    fn linked(self) -> Self {
        match self {
            HandleTimeEnd => HandleTimeStart,
            OnlyAudio => OutputFormat,
            _ => self,
        }
    }
    fn when(self) -> &'static str {
        match self {
            MonitorInterval | HandleTimeStart | HandleTimeEnd | TitleKeywords => "下次检查",
            _ => "下场生效",
        }
    }
    fn source(self, draft: &RoomOverrides, base: &EffectiveConfig) -> &'static str {
        if self.present(draft) {
            "本房间"
        } else if self == RecordingAccount {
            "跟随全局"
        } else if self.group() == 1
            || self == MonitorInterval
                && base.monitor_interval_secs.source == ConfigSource::Platform
        {
            "跟随 B 站"
        } else {
            "跟随全局"
        }
    }
}

#[derive(Default)]
struct Draft {
    values: RoomOverrides,
    raw: BTreeMap<OverrideField, String>,
    invalid: BTreeSet<OverrideField>,
    deadline: BTreeMap<OverrideField, Instant>,
    custom_qn: bool,
}

impl Draft {
    fn reset(&mut self, field: OverrideField) {
        reset_override_field(&mut self.values, field);
        self.raw.remove(&field);
        self.invalid.remove(&field);
        self.deadline.remove(&field.linked());
        if field == Quality {
            self.custom_qn = false;
        }
    }

    fn control(
        &mut self,
        ui: &mut Ui<'_>,
        field: OverrideField,
        base: &RoomOverrides,
        accounts: &[Account],
    ) {
        let label = field.label();
        let target = &mut self.values;
        macro_rules! current {
            ($key:ident) => {
                target
                    .$key
                    .as_ref()
                    .or(base.$key.as_ref())
                    .expect("resolved room field")
                    .clone()
            };
        }
        macro_rules! switch {
            ($key:ident) => {{
                let mut value = current!($key);
                if ui.switch(&mut value, "").aria_label(label).changed() {
                    target.$key = Some(value);
                }
            }};
        }
        macro_rules! select {
            ($key:ident, $options:expr) => {{
                let mut value = current!($key);
                if ui
                    .select(&mut value, $options)
                    .aria_label(label)
                    .w_fill()
                    .changed()
                {
                    target.$key = Some(value);
                }
            }};
        }
        macro_rules! input {
            ($key:ident, $placeholder:literal) => {{
                let mut value = current!($key);
                let response = ui
                    .text_input(&mut value)
                    .aria_label(label)
                    .placeholder($placeholder)
                    .w_fill()
                    .response();
                if response.changed() {
                    target.$key = Some(value);
                    self.deadline
                        .insert(field.linked(), Instant::now() + Duration::from_millis(450));
                }
                if response.submitted() || response.lost_focus() {
                    self.deadline.remove(&field.linked());
                }
            }};
        }
        macro_rules! number {
            ($key:ident) => {{
                let initial = current!($key);
                let raw = self.raw.entry(field).or_insert_with(|| initial.to_string());
                let response = ui.text_input(raw).aria_label(label).w_fill().response();
                if response.changed() {
                    if let Ok(value) = raw.trim().parse() {
                        if value != initial {
                            target.$key = Some(value);
                        }
                        self.invalid.remove(&field);
                    } else {
                        self.invalid.insert(field);
                    }
                    self.deadline
                        .insert(field.linked(), Instant::now() + Duration::from_millis(450));
                }
                if response.submitted() || response.lost_focus() {
                    self.deadline.remove(&field.linked());
                }
            }};
        }
        match field {
            Engine => select!(engine, &RecorderEngine::ALL),
            OutputFormat => select!(output_format, &RecorderOutputFormat::ALL),
            OnlyAudio => switch!(only_audio),
            SaveCover => switch!(save_cover),
            SegmentMode => select!(segment_mode, &RecorderSegmentMode::ALL),
            SegmentMinutes => number!(segment_minutes),
            SegmentSizeMb => number!(segment_size_mb),
            Quality => {
                let options = [
                    (25000, "原画真彩"),
                    (10000, "原画"),
                    (30000, "杜比"),
                    (20000, "4K"),
                    (15000, "2K"),
                    (400, "蓝光"),
                    (250, "超清"),
                    (150, "高清"),
                    (80, "流畅"),
                    (0, "自定义 qn"),
                ];
                let mut qn = current!(quality);
                if self.custom_qn || !options.iter().any(|row| row.0 == qn) {
                    qn = 0;
                }
                if ui
                    .select(&mut qn, &options)
                    .aria_label(label)
                    .w_fill()
                    .changed()
                {
                    self.custom_qn = qn == 0;
                    if qn != 0 {
                        target.quality = Some(qn);
                        self.raw.remove(&field);
                        self.invalid.remove(&field);
                        self.deadline.remove(&field);
                    }
                }
                if qn == 0 {
                    number!(quality);
                }
            }
            StreamFormat => select!(stream_format, &RecorderStreamFormat::ALL),
            StreamCodec => select!(stream_codec, &RecorderStreamCodec::ALL),
            CustomHost => input!(custom_host, "留空使用平台返回的主机"),
            DanmakuChat => switch!(danmaku_chat),
            RecordingAccount => {
                let mut value = target.recording_account.clone();
                let inherited = match base.recording_account.as_ref() {
                    Some(RecordingAccountSelection::Account(id)) => accounts.iter()
                        .find(|a| a.id == *id).map(recording_account_label)
                        .unwrap_or_else(|| format!("{id}（账户不可用）")),
                    _ => "匿名".into(),
                };
                let mut options = vec![
                    (None, format!("跟随全局 · {inherited}")),
                    (Some(RecordingAccountSelection::Anonymous), "匿名".to_owned()),
                ];
                options.extend(accounts.iter().filter(|a| bililiveloom_core::eligible_for_recording(a))
                    .map(|a| (Some(RecordingAccountSelection::Account(a.id.clone())), recording_account_label(a))));
                if let Some(RecordingAccountSelection::Account(id)) = &value
                    && !options.iter().any(|row| row.0 == value)
                {
                    let label = accounts.iter().find(|a| a.id == *id).map(recording_account_label)
                        .unwrap_or_else(|| format!("{id}（账户不可用）"));
                    options.push((value.clone(), label));
                    widgets::hint(ui, "下场将尝试匿名取流，请重新登录或改选账户。");
                }
                if ui.select(&mut value, &options).aria_label(label).w_fill().changed() {
                    target.recording_account = value;
                }
            }
            DanmakuGift => switch!(danmaku_gift),
            DanmakuSuperchat => switch!(danmaku_superchat),
            DanmakuGuard => switch!(danmaku_guard),
            DanmakuRoomChange => switch!(danmaku_room_change),
            DanmakuServerTimestamp => switch!(danmaku_server_timestamp),
            DanmakuRaw => switch!(danmaku_raw),
            MonitorInterval => number!(monitor_interval_secs),
            HandleTimeStart => input!(handle_time_start, "HH:MM"),
            HandleTimeEnd => input!(handle_time_end, "HH:MM"),
            TitleKeywords => input!(title_keywords, "留空不屏蔽"),
            QualityRetry => number!(quality_retry),
            RecordRetryImmediately => switch!(record_retry_immediately),
        }
        if self.invalid.contains(&field) {
            widgets::inline_error(ui, "请填写有效的非负整数");
        }
    }
}

#[derive(Default)]
pub struct RoomEditor {
    draft: Draft,
    group: usize,
    modified: bool,
    fields: BTreeMap<OverrideField, bool>, // absent: keep, false: assign, true: clear
    all: bool,
    preview: Option<Plan>,
    pending: Option<(Plan, Receiver<Result<usize, String>>)>,
    undo: Option<Vec<Change>>,
    error: Option<String>,
    closing: bool,
    expanded: BTreeSet<u32>,
}

#[derive(Clone)]
struct Plan {
    base: EffectiveConfig,
    rows: Vec<Change>,
    errors: BTreeMap<u32, String>,
    manual: bool,
    undo: bool,
}

fn validate(
    settings: &Settings,
    base: &EffectiveConfig,
    values: &RoomOverrides,
) -> Result<(), String> {
    let config =
        EffectiveConfig::resolve(settings, values).map_err(|errors| errors[0].message.clone())?;
    if config.monitor_interval_secs.value < base.monitor_interval_secs.value {
        return Err(format!(
            "检查间隔至少为 {} 秒",
            base.monitor_interval_secs.value
        ));
    }
    Ok(())
}

impl RoomEditor {
    fn has_batch_edits(&self) -> bool {
        self.all || !self.fields.is_empty() || self.preview.is_some()
    }

    pub(super) fn new(values: RoomOverrides) -> Self {
        Self {
            draft: Draft {
                values,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn proposal(&self, before: &RoomOverrides) -> RoomOverrides {
        if self.all {
            return RoomOverrides::default();
        }
        let mut after = before.clone();
        for (&field, &clear) in &self.fields {
            if clear {
                reset_override_field(&mut after, field);
            } else {
                field.copy(&self.draft.values, &mut after);
            }
        }
        after
    }

    fn next(
        &self,
        saved: &RoomOverrides,
        settings: &Settings,
        base: &EffectiveConfig,
        force: bool,
    ) -> (RoomOverrides, BTreeMap<OverrideField, String>) {
        let mut next = saved.clone();
        let mut errors = BTreeMap::new();
        let mut groups = BTreeSet::new();
        for &f in FIELDS {
            if !f.same(saved, &self.draft.values) || self.draft.invalid.contains(&f) {
                groups.insert(f.linked());
            }
        }
        for group in groups {
            if self.draft.invalid.contains(&group) {
                errors.insert(group, "请填写有效的非负整数".into());
                continue;
            }
            let mut candidate = next.clone();
            for &f in FIELDS.iter().filter(|f| f.linked() == group) {
                f.copy(&self.draft.values, &mut candidate);
            }
            if let Err(err) = validate(settings, base, &candidate) {
                errors.insert(group, err);
            } else if force
                || self
                    .draft
                    .deadline
                    .get(&group)
                    .is_none_or(|time| Instant::now() >= *time)
            {
                next = candidate;
            }
        }
        (next, errors)
    }
}

fn preview(app: &DesktopApp, editor: &RoomEditor, base: &EffectiveConfig, undo: bool) -> Plan {
    let mut plan = Plan {
        base: base.clone(),
        rows: vec![],
        errors: Default::default(),
        manual: true,
        undo,
    };
    let ids = if let Some(id) = app.live.room_config_id {
        vec![id]
    } else {
        app.live.batch_selection.iter().copied().collect()
    };
    for id in ids {
        let Some(before) = app.backend.room_overrides(id) else {
            plan.errors.insert(id, "房间已移除".into());
            continue;
        };
        let after = if undo {
            match editor.undo.iter().flatten().find(|row| row.0 == id) {
                Some((_, old, recent)) if recent == &before => old.clone(),
                _ => {
                    plan.errors.insert(id, "房间设置已变化，无法撤销".into());
                    continue;
                }
            }
        } else if app.live.room_config_id.is_some() {
            RoomOverrides::default()
        } else {
            editor.proposal(&before)
        };
        if let Err(e) = validate(&app.snapshot.settings, base, &after) {
            plan.errors.insert(id, e);
        } else {
            plan.rows.push((id, before, after));
        }
    }
    plan
}

fn submit(app: &mut DesktopApp, editor: &mut RoomEditor, plan: Plan) {
    if editor.pending.is_some() || app.async_rt.is_pending(SAVE_KEY) {
        return;
    }
    let (tx, rx) = mpsc::channel();
    let request = plan.clone();
    app.async_rt
        .spawn(app.backend.clone(), SAVE_KEY, true, None, move |backend| {
            let _ = tx.send(backend.apply_room_changes(&request.base, &request.rows));
            Ok(Payload::None)
        });
    editor.error = None;
    editor.pending = Some((plan, rx));
}

pub fn poll_room_edits(app: &mut DesktopApp) {
    if app.async_rt.is_pending(SAVE_KEY) {
        return;
    }
    let editor = &mut app.live.room_editor;
    let Some((plan, rx)) = editor.pending.take() else {
        return;
    };
    let result = match rx.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty | TryRecvError::Disconnected) => Err("写入未完成，请重试".into()),
    };
    if let Err(e) = result {
        editor.error = Some(e);
        if plan.manual {
            // Re-check all versions on the next confirmation, including retry.
            editor.preview = Some(plan);
        }
        return;
    }
    if app.live.room_config_id.is_some() {
        app.live.room_overrides = plan.rows[0].2.clone();
        if plan.manual {
            editor.draft = Draft {
                values: app.live.room_overrides.clone(),
                ..Default::default()
            };
        }
    }
    if plan.manual {
        editor.preview = None;
        editor.undo = (!plan.undo).then_some(plan.rows);
        editor.fields.clear();
        editor.all = false;
        editor.expanded.clear();
        if app.live.batch_config_open {
            editor.draft = Default::default();
        }
    }
}

fn autosave(
    app: &mut DesktopApp,
    editor: &mut RoomEditor,
    base: &EffectiveConfig,
    force: bool,
) -> bool {
    let Some(id) = app.live.room_config_id else {
        return editor.pending.is_none() && editor.error.is_none();
    };
    if editor.pending.is_some() || editor.error.is_some() {
        return false;
    }
    let before = &app.live.room_overrides;
    let (next, errors) = editor.next(before, &app.snapshot.settings, base, force);
    if next != *before {
        let plan = Plan {
            base: base.clone(),
            rows: vec![(id, before.clone(), next)],
            errors: Default::default(),
            manual: false,
            undo: false,
        };
        submit(app, editor, plan);
        false
    } else {
        errors.is_empty() && before == &editor.draft.values
    }
}

pub fn flush_room_edits(app: &mut DesktopApp, exiting: bool) -> bool {
    poll_room_edits(app);
    if app.live.room_config_id.is_none() && !app.live.batch_config_open {
        return true;
    }
    let mut editor = std::mem::take(&mut app.live.room_editor);
    editor.closing |= exiting;
    if exiting && app.live.batch_config_open && editor.has_batch_edits() {
        app.live.room_editor = editor;
        return false;
    }
    let ok = match EffectiveConfig::resolve(&app.snapshot.settings, &Default::default()) {
        Ok(base) => autosave(app, &mut editor, &base, true),
        Err(_) => editor.pending.is_none() && editor.draft.values == app.live.room_overrides,
    };
    app.live.room_editor = editor;
    ok
}

fn visible(editor: &RoomEditor, field: OverrideField, base: &EffectiveConfig) -> bool {
    let v = &editor.draft.values;
    if editor.modified {
        return field.present(v) || editor.draft.invalid.contains(&field);
    }
    let mode = v.segment_mode.unwrap_or(base.segment_mode.value);
    match field {
        SegmentMinutes => mode.uses_time_limit(),
        SegmentSizeMb => mode.uses_size_limit(),
        _ => true,
    }
}

fn field_row(
    ui: &mut Ui<'_>,
    editor: &mut RoomEditor,
    field: OverrideField,
    base: &EffectiveConfig,
    values: &RoomOverrides,
    accounts: &[Account],
) {
    ui.key(field, |ui| {
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.text(field.label()).text_sm().font_medium().w(142);
            ui.column()
                .w_fill()
                .gap(4)
                .children(|ui| editor.draft.control(ui, field, values, accounts));
            ui.text(field.source(&editor.draft.values, base))
                .text_sm()
                .muted()
                .w(76);
            ui.column().w(68).children(|ui| {
                if field.present(&editor.draft.values)
                    && ui
                        .button("还原")
                        .ghost()
                        .small()
                        .aria_label(format!("还原{}", field.label()))
                        .clicked()
                {
                    editor.draft.reset(field);
                }
            });
        });
    });
}

fn time_pair(
    ui: &mut Ui<'_>,
    editor: &mut RoomEditor,
    base: &EffectiveConfig,
    values: &RoomOverrides,
) {
    ui.row().w_fill().gap(16).children(|ui| {
        for field in [HandleTimeStart, HandleTimeEnd] {
            ui.key(field, |ui| {
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        ui.text(field.label()).text_sm().font_medium();
                        ui.spacer();
                        widgets::hint(ui, field.source(&editor.draft.values, base));
                        if field.present(&editor.draft.values)
                            && ui
                                .button("还原")
                                .small()
                                .ghost()
                                .aria_label(format!("还原{}", field.label()))
                                .clicked()
                        {
                            editor.draft.reset(field);
                        }
                    });
                    editor.draft.control(ui, field, values, &[]);
                });
            });
        }
    });
}

fn single(ui: &mut Ui<'_>, app: &DesktopApp, editor: &mut RoomEditor, base: &EffectiveConfig) {
    let settings = &app.snapshot.settings;
    let saved = &app.live.room_overrides;
    let values = effective_values(base);
    let (_, errors) = editor.next(saved, settings, base, true);
    let count = FIELDS
        .iter()
        .filter(|f| f.present(&editor.draft.values))
        .count();
    ui.row().w_fill().items_center().gap(12).children(|ui| {
        ui.text(format!("本房间已改 {count} 项")).text_sm();
        ui.checkbox(&mut editor.modified, "仅看已修改");
        ui.spacer();
        let dirty = editor.pending.is_some() || &editor.draft.values != saved || !errors.is_empty();
        if editor.undo.is_some() && ui.button("撤销").small().ghost().disabled(dirty).clicked() {
            editor.preview = Some(preview(app, editor, base, true));
        }
        if ui
            .button("还原全局设置")
            .outline()
            .small()
            .disabled(count == 0 || dirty)
            .clicked()
        {
            editor.preview = Some(preview(app, editor, base, false));
        }
    });
    ui.row().w_fill().gap(6).children(|ui| {
        for (i, tab) in TABS.iter().enumerate() {
            let n = FIELDS
                .iter()
                .filter(|f| f.group() == i && f.present(&editor.draft.values))
                .count();
            let invalid = errors.keys().any(|field| field.group() == i);
            let button = ui
                .button(format!("{tab} · {n}{}", if invalid { " !" } else { "" }))
                .small();
            if (if editor.group == i {
                button.primary()
            } else {
                button.ghost()
            })
            .clicked()
            {
                editor.group = i;
                editor.draft.deadline.clear();
            }
        }
    });
    ui.separator();
    ui.scroll().fill().children(|ui| {
        ui.column().w_fill().gap(12).children(|ui| {
            let mut any = false;
            let mut section = "";
            for &field in FIELDS {
                if field.group() != editor.group
                    || (!visible(editor, field, base) && !errors.contains_key(&field.linked()))
                {
                    continue;
                }
                any = true;
                let title = match field {
                    SegmentMode | SegmentMinutes | SegmentSizeMb => "分段",
                    DanmakuServerTimestamp | DanmakuRaw => "高级",
                    QualityRetry | RecordRetryImmediately => "重试",
                    _ => ["录制参数", "直播源", "弹幕采集", "监控与过滤"][editor.group],
                };
                if title != section {
                    if !section.is_empty() {
                        ui.separator();
                    }
                    section = title;
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text(title).font_semibold();
                        ui.spacer();
                        widgets::hint(ui, field.when());
                    });
                }
                let paired = !editor.modified
                    || (editor.draft.values.handle_time_start.is_some()
                        && editor.draft.values.handle_time_end.is_some());
                if paired && field == HandleTimeEnd {
                    continue;
                }
                if paired && field == HandleTimeStart {
                    time_pair(ui, editor, base, &values);
                    widgets::hint(ui, "使用 24 小时制，支持跨午夜。不限时段时两项都留空。");
                } else {
                    field_row(
                        ui,
                        editor,
                        field,
                        base,
                        &values,
                        &app.snapshot.accounts.accounts,
                    );
                }
                if field == OnlyAudio && !errors.contains_key(&OutputFormat) {
                    let d = &editor.draft.values;
                    if let Err(reason) = bililiveloom_core::engine::check_compatibility(
                        d.engine.unwrap_or(base.engine.value),
                        d.output_format.unwrap_or(base.output_format.value),
                        "flv",
                        d.only_audio.unwrap_or(base.only_audio.value),
                    ) {
                        widgets::hint(
                            ui,
                            format!("{}，开录时将尝试使用 FFmpeg。", reason.message()),
                        );
                    }
                }
                if field != OnlyAudio
                    && let Some(error) = errors.get(&field.linked())
                {
                    widgets::inline_error(ui, error);
                    if ui
                        .button("恢复原值")
                        .small()
                        .ghost()
                        .aria_label(format!("恢复{}原值", field.label()))
                        .clicked()
                    {
                        for &related in FIELDS.iter().filter(|f| f.linked() == field.linked()) {
                            editor.draft.reset(related);
                            related.copy(saved, &mut editor.draft.values);
                        }
                    }
                    if field.linked() == OutputFormat
                        && ui
                            .button("改为自动容器并开启仅音频")
                            .outline()
                            .small()
                            .clicked()
                    {
                        editor.draft.values.output_format = Some(RecorderOutputFormat::Auto);
                        editor.draft.values.only_audio = Some(true);
                    }
                    if matches!(field.linked(), HandleTimeStart | OutputFormat)
                        && ui.button("一起还原关联项").outline().small().clicked()
                    {
                        for &related in FIELDS.iter().filter(|f| f.linked() == field.linked()) {
                            editor.draft.reset(related);
                        }
                    }
                }
            }
            if !any {
                widgets::hint(
                    ui,
                    if count == 0 {
                        "已全部跟随全局设置"
                    } else {
                        "本组暂无修改"
                    },
                );
                if ui.button("查看全部").small().outline().clicked() {
                    editor.modified = false;
                }
            }
        });
    });
}

fn display_values(values: &RoomOverrides, accounts: &[Account]) -> BTreeMap<OverrideField, String> {
    summarize_overrides(values, accounts)
        .into_iter()
        .map(|(f, _, s)| (f, s))
        .collect()
}

fn batch(ui: &mut Ui<'_>, app: &DesktopApp, editor: &mut RoomEditor, base: &EffectiveConfig) {
    let values = effective_values(base);
    let accounts = &app.snapshot.accounts.accounts;
    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.checkbox(&mut editor.all, "全部还原");
        if !editor.all {
            let available = FIELDS
                .iter()
                .filter(|f| !editor.fields.contains_key(f))
                .copied()
                .collect::<Vec<_>>();
            let mut options = vec![(0usize, "添加设置项")];
            options.extend(
                available
                    .iter()
                    .enumerate()
                    .map(|(i, f)| (i + 1, f.label())),
            );
            let mut chosen = 0;
            if ui.select(&mut chosen, &options).w(200).changed() && chosen > 0 {
                let field = available[chosen - 1];
                editor.fields.insert(field, false);
                field.copy(&values, &mut editor.draft.values);
            }
        }
        ui.spacer();
        if editor.undo.is_some() && ui.button("撤销上次应用").small().outline().clicked() {
            editor.preview = Some(preview(app, editor, base, true));
        }
    });
    ui.scroll().fill().children(|ui| {
        ui.column().w_fill().gap(10).children(|ui| {
            if editor.all {
                widgets::hint(
                    ui,
                    "将清除所选房间的独立设置。自动录制、分组和当前场次不受影响。",
                );
                return;
            }
            if editor.fields.is_empty() {
                widgets::hint(ui, "选择要修改的项目。未添加的设置均保持原值。");
                return;
            }
            let rooms = app
                .snapshot
                .recording
                .rooms
                .iter()
                .filter(|r| app.live.batch_selection.contains(&r.room_id))
                .map(|r| {
                    let mut effective = values.clone();
                    for &f in FIELDS {
                        if f.present(&r.overrides) {
                            f.copy(&r.overrides, &mut effective);
                        }
                    }
                    let mut labels = display_values(&effective, accounts);
                    if !RecordingAccount.present(&r.overrides)
                        && let Some(label) = labels.get_mut(&RecordingAccount)
                    {
                        *label = format!("跟随全局 · {label}");
                    }
                    labels
                })
                .collect::<Vec<_>>();
            for &f in FIELDS {
                let Some(mut clear) = editor.fields.get(&f).copied() else {
                    continue;
                };
                ui.key(f, |ui| {
                    let current = rooms
                        .first()
                        .and_then(|v| v.get(&f))
                        .map(|v| v.as_str())
                        .unwrap_or("—");
                    let current = if rooms
                        .iter()
                        .any(|r| r.get(&f).map(|v| v.as_str()) != Some(current))
                    {
                        "多种值"
                    } else {
                        current
                    };
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(f.label()).text_sm().font_medium().w(136);
                        ui.select(&mut clear, &[(false, "设置为"), (true, "还原全局设置")])
                            .w(150);
                        editor.fields.insert(f, clear);
                        ui.column().w_fill().children(|ui| {
                            if clear {
                                widgets::hint(ui, f.source(&Default::default(), base));
                            } else {
                                editor.draft.control(ui, f, &values, accounts);
                            }
                        });
                        if ui
                            .button("移除")
                            .ghost()
                            .small()
                            .aria_label(format!("移除{}", f.label()))
                            .clicked()
                        {
                            editor.fields.remove(&f);
                            editor.draft.reset(f);
                        }
                    });
                    ui.text(format!("当前 · {current}"))
                        .text_sm()
                        .muted()
                        .truncate();
                });
            }
        });
    });
    ui.row().w_fill().justify_end().children(|ui| {
        let valid = editor.all
            || !editor.fields.is_empty()
                && editor
                    .fields
                    .iter()
                    .all(|(f, clear)| *clear || !editor.draft.invalid.contains(f));
        if ui
            .button("预览变化")
            .primary()
            .disabled(!valid || app.live.batch_selection.is_empty())
            .clicked()
        {
            editor.preview = Some(preview(app, editor, base, false));
        }
    });
}

fn review(
    ui: &mut Ui<'_>,
    app: &mut DesktopApp,
    editor: &mut RoomEditor,
    base: &EffectiveConfig,
    plan: Plan,
) {
    let changed = plan.rows.iter().filter(|(_, a, b)| a != b).count();
    let unchanged = plan.rows.len() - changed;
    let conflicts = plan.errors.len();
    let total = plan.rows.len() + conflicts;
    let batch = app.live.batch_config_open;
    let mut remove = None;
    let accounts = &app.snapshot.accounts.accounts;
    ui.text(if plan.undo {
        "确认撤销"
    } else if batch {
        "预览变化"
    } else {
        "还原全局设置"
    })
    .font_semibold();
    widgets::hint(
        ui,
        format!("已选 {total} 间 · 变更 {changed} · 无变化 {unchanged} · 冲突 {conflicts}"),
    );
    ui.scroll().fill().children(|ui| {
        ui.column().w_fill().gap(8).children(|ui| {
            for (id, err) in &plan.errors {
                widgets::inline_error(ui, &format!("{id} · {err}"));
                if batch && ui.button(format!("移出 {id}")).small().outline().clicked() {
                    remove = Some(*id);
                }
            }
            for (id, before, after) in &plan.rows {
                if before == after {
                    widgets::hint(ui, format!("{id} · 无变化"));
                    continue;
                }
                if batch {
                    let open = editor.expanded.contains(id);
                    if ui
                        .button(format!("{id} · {}", if open { "收起" } else { "查看变化" }))
                        .small()
                        .outline()
                        .clicked()
                    {
                        if open {
                            editor.expanded.remove(id);
                        } else {
                            editor.expanded.insert(*id);
                        }
                    }
                    if !open {
                        continue;
                    }
                }
                let display = |v: &RoomOverrides| {
                    let mut resolved = effective_values(&plan.base);
                    for &f in FIELDS {
                        if f.present(v) {
                            f.copy(v, &mut resolved);
                        }
                    }
                    display_values(&resolved, accounts)
                };
                let a = display(before);
                let b = display(after);
                for &f in FIELDS {
                    if f.same(before, after) {
                        continue;
                    }
                    let impact = if a[&f] == b[&f] && f.present(before) != f.present(after) {
                        "数值相同，来源改变"
                    } else {
                        f.when()
                    };
                    ui.text(format!("{} · {impact}", f.label()))
                        .text_sm()
                        .font_medium();
                    widgets::hint(
                        ui,
                        format!(
                            "{} · {}   →   {} · {}",
                            a[&f],
                            f.source(before, &plan.base),
                            b[&f],
                            f.source(after, &plan.base)
                        ),
                    );
                }
            }
        });
    });
    if let Some(id) = remove {
        app.live.batch_selection.remove(&id);
        editor.preview = Some(preview(app, editor, base, plan.undo));
        return;
    }
    ui.row().w_fill().gap(8).justify_end().children(|ui| {
        if ui.button("返回编辑").outline().clicked() {
            editor.preview = None;
            editor.error = None;
        }
        if ui
            .button("确认应用")
            .primary()
            .disabled(changed == 0 || conflicts != 0)
            .clicked()
        {
            let current = preview(app, editor, base, plan.undo);
            if current.base != plan.base || current.rows != plan.rows || !current.errors.is_empty()
            {
                editor.preview = Some(current);
                editor.error = Some("房间或上级设置已变化，已更新预览，请重新核对".into());
            } else {
                submit(app, editor, plan);
            }
        }
    });
}

pub(super) fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let id = app.live.room_config_id;
    if id.is_none() && !app.live.batch_config_open {
        return;
    }
    poll_room_edits(app);
    let mut editor = std::mem::take(&mut app.live.room_editor);
    let dialog = if id.is_some() {
        "room.config"
    } else {
        "room.batch"
    };
    let title = if let Some(id) = id {
        let name = app
            .snapshot
            .recorder
            .rooms
            .iter()
            .find(|r| r.room_id == id)
            .map(|r| r.name.chars().take(14).collect::<String>())
            .unwrap_or_default();
        format!("房间设置 · {id}  {name}")
    } else {
        format!("批量设置 · 已选 {} 间", app.live.batch_selection.len())
    };
    if ui.dialog_dismissed(dialog) {
        editor.closing = true;
    }
    if !ui.is_dialog_open(dialog) {
        ui.open_dialog(dialog);
    }
    let base = EffectiveConfig::resolve(&app.snapshot.settings, &Default::default());
    let mut discard = false;
    ui.sheet(dialog).title(title).size(690.0).children(|ui| {
        let busy = editor.pending.is_some();
            let dirty = if id.is_some() {
                editor.draft.values != app.live.room_overrides || !editor.draft.invalid.is_empty()
            } else {
                editor.has_batch_edits()
            };
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            let status = if busy {
                "保存中"
            } else if editor.error.is_some() || dirty {
                "未保存"
            } else if id.is_some() {
                "已保存"
            } else if editor.undo.is_some() {
                "已应用"
            } else {
                "确认后生效"
            };
            widgets::hint(ui, status);
            if editor.error.is_some()
                && editor.preview.is_none()
                && id.is_some()
                && ui.button("重试").small().outline().clicked()
            {
                editor.error = None;
                editor.draft.deadline.clear();
            }
            ui.spacer();
            if editor.closing && !busy && (dirty || editor.error.is_some()) {
                if ui.button("继续编辑").outline().small().clicked() {
                    editor.closing = false;
                }
                if ui.button("放弃未保存项").ghost().small().clicked() {
                    discard = true;
                }
            } else if ui.button("关闭").ghost().small().clicked() {
                editor.closing = true;
            }
        });
        if let Some(error) = &editor.error {
            widgets::inline_error(ui, error);
            if let Some(id) = id
                && editor.preview.is_none()
                && ui
                    .button("放弃本次修改并重新加载")
                    .small()
                    .outline()
                    .clicked()
                && let Some(saved) = app.backend.room_overrides(id)
            {
                app.live.room_overrides = saved.clone();
                editor = RoomEditor::new(saved);
            }
        }
        if let Some(error) = &app.live.room_config_error {
            widgets::inline_error(ui, error);
            return;
        }
        let base = match &base {
            Ok(v) => v,
            Err(e) => {
                widgets::inline_error(ui, &e[0].message);
                return;
            }
        };
        if editor.pending.as_ref().is_some_and(|(p, _)| p.manual) {
            widgets::hint(ui, "正在应用已确认的修改…");
            return;
        }
        if let Some(plan) = editor.preview.clone() {
            review(ui, app, &mut editor, base, plan);
        } else if id.is_some() {
            single(ui, app, &mut editor, base);
        } else {
            batch(ui, app, &mut editor, base);
        }
    });
    let closing = editor.closing;
    let clean = if discard {
        true
    } else if let Ok(base) = &base {
        autosave(app, &mut editor, base, closing)
    } else {
        editor.pending.is_none()
    };
    let confirm_batch = id.is_none() && editor.has_batch_edits();
    if (closing && clean && !confirm_batch) || discard {
        app.live.room_config_id = None;
        app.live.room_config_error = None;
        app.live.batch_config_open = false;
        ui.close_dialog(dialog);
    } else {
        if let Some(next) = editor
            .draft
            .deadline
            .values()
            .filter(|t| **t > Instant::now())
            .min()
        {
            ui.request_repaint_after(next.saturating_duration_since(Instant::now()));
        }
        app.live.room_editor = editor;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> (Settings, EffectiveConfig) {
        let mut settings = Settings::for_dir(Path::new("fixture"));
        settings.monitor_interval_secs = 15;
        settings.bili_monitor_interval_secs = 30;
        let base = EffectiveConfig::resolve(&settings, &Default::default()).unwrap();
        (settings, base)
    }

    #[test]
    fn all_room_fields_are_grouped_and_resettable_without_copying_inheritance() {
        let (mut settings, base) = settings();
        let values = effective_values(&base);
        assert_eq!(display_values(&values, &[]).len(), 25);
        assert_eq!(
            TABS.map(|tab| FIELDS.iter().filter(|f| TABS[f.group()] == tab).count()),
            [7, 5, 7, 6]
        );
        for &f in FIELDS {
            let mut draft = Draft::default();
            f.copy(&values, &mut draft.values);
            assert_eq!(f.source(&draft.values, &base), "本房间");
            draft.reset(f);
            assert_eq!(draft.values, RoomOverrides::default());
        }
        let saved = RoomOverrides {
            monitor_interval_secs: Some(60),
            ..Default::default()
        };
        let mut editor = RoomEditor::new(saved.clone());
        assert_eq!(editor.next(&saved, &settings, &base, true).0, saved);
        editor.draft.reset(MonitorInterval);
        let (next, errors) = editor.next(&saved, &settings, &base, true);
        assert!(errors.is_empty());
        assert_eq!(MonitorInterval.source(&next, &base), "跟随 B 站");
        assert_eq!(
            EffectiveConfig::resolve(&settings, &next)
                .unwrap()
                .monitor_interval_secs
                .value,
            30
        );
        settings.bili_monitor_interval_secs = 45;
        assert_eq!(
            EffectiveConfig::resolve(&settings, &next)
                .unwrap()
                .monitor_interval_secs
                .value,
            45
        );
    }

    #[test]
    fn incomplete_inputs_do_not_block_other_changes_or_replace_later_input() {
        let (settings, base) = settings();
        let saved = RoomOverrides::default();
        let mut editor = RoomEditor::new(saved.clone());
        editor.draft.values.handle_time_start = Some("22:00".into());
        editor.draft.values.monitor_interval_secs = Some(20);
        editor.draft.values.save_cover = Some(false);
        editor.draft.values.quality_retry = Some(0);
        editor
            .draft
            .deadline
            .insert(QualityRetry, Instant::now() + Duration::from_secs(60));
        let (first, errors) = editor.next(&saved, &settings, &base, false);
        assert_eq!(first.save_cover, Some(false));
        assert_eq!(first.quality_retry, None);
        assert!(errors.contains_key(&HandleTimeStart));
        assert!(errors.contains_key(&MonitorInterval));
        editor.draft.values.handle_time_end = Some("04:00".into());
        editor.draft.values.save_cover = Some(true);
        editor.draft.values.monitor_interval_secs = Some(32);
        let (second, errors) = editor.next(&first, &settings, &base, true);
        assert!(errors.is_empty());
        assert_eq!(second, editor.draft.values);
        assert_eq!(second.quality_retry, Some(0));
    }

    #[test]
    fn chat_does_not_gate_other_room_options_or_reset_them() {
        let (_, base) = settings();
        let mut editor = RoomEditor::default();
        editor.draft.values.danmaku_chat = Some(false);
        editor.draft.values.danmaku_gift = Some(true);
        for &field in FIELDS.iter().filter(|f| f.group() == 2) {
            assert!(visible(&editor, field, &base), "{}", field.label());
        }
        editor.draft.reset(DanmakuChat);
        assert_eq!(editor.draft.values.danmaku_chat, None);
        assert_eq!(editor.draft.values.danmaku_gift, Some(true));
        editor.modified = true;
        assert!(!visible(&editor, DanmakuChat, &base));
        assert!(visible(&editor, DanmakuGift, &base));
    }

    #[test]
    fn recording_account_stays_visible_without_danmaku_and_can_pin_the_inherited_value() {
        let (mut settings, _) = settings();
        settings.recorder_danmaku_chat = false;
        settings.recording_account_id = "global".into();
        let base = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        let before = RoomOverrides::default();
        let mut editor = RoomEditor::default();
        assert_eq!(RecordingAccount.group(), 1);
        assert!(visible(&editor, RecordingAccount, &base));
        assert_eq!(RecordingAccount.source(&before, &base), "跟随全局");
        editor.fields.insert(RecordingAccount, false);
        RecordingAccount.copy(&effective_values(&base), &mut editor.draft.values);
        let after = editor.proposal(&before);
        assert!(!RecordingAccount.same(&before, &after));
        assert_eq!(after.recording_account, Some(RecordingAccountSelection::Account("global".into())));
        editor.fields.insert(RecordingAccount, true);
        assert_eq!(editor.proposal(&after), before);
    }

    #[test]
    fn only_unapplied_batch_choices_require_a_close_decision() {
        let mut editor = RoomEditor::default();
        assert!(!editor.has_batch_edits());
        editor.fields.insert(SaveCover, true);
        assert!(editor.has_batch_edits());
        editor.fields.clear();
        assert!(!editor.has_batch_edits());
        editor.all = true;
        assert!(editor.has_batch_edits());
    }

    #[test]
    fn batch_keeps_sets_and_clears_distinctly_including_collapsed_fields() {
        let before = RoomOverrides {
            engine: Some(RecorderEngine::Mesio),
            save_cover: Some(true),
            danmaku_raw: Some(true),
            ..Default::default()
        };
        let mut editor = RoomEditor::default();
        editor.fields.insert(SaveCover, false);
        editor.fields.insert(DanmakuRaw, true);
        editor.fields.insert(RecordingAccount, false);
        editor.fields.insert(CustomHost, false);
        editor.draft.values.save_cover = Some(false);
        editor.draft.values.recording_account = Some(RecordingAccountSelection::Anonymous);
        editor.draft.values.custom_host = Some(String::new());
        let after = editor.proposal(&before);
        assert_eq!(after.engine, before.engine);
        assert_eq!(after.save_cover, Some(false));
        assert_eq!(after.danmaku_raw, None);
        assert_eq!(
            after.recording_account,
            Some(RecordingAccountSelection::Anonymous)
        );
        assert_eq!(after.custom_host, Some(String::new()));
        editor.all = true;
        assert_eq!(editor.proposal(&before), RoomOverrides::default());
    }
}
