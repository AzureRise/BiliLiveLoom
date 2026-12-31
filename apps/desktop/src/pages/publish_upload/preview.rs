//! Freeze an upload plan after editing. Both actions consume that exact
//! plan, with a second identity check on the worker before dispatch.
use super::*;
use crate::app::Page;
use crate::async_rt::Payload;
use crate::forms::{TasksForm, UploadView};
use cpui::Style;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    bytes: u64,
    modified: Option<SystemTime>,
}

type Versions = HashMap<String, Option<Stamp>>;

fn inspect(paths: &[String]) -> Versions {
    paths
        .iter()
        .map(|p| {
            let stamp = std::fs::metadata(p)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| Stamp {
                    bytes: m.len(),
                    modified: m.modified().ok(),
                });
            (p.clone(), stamp)
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct Status {
    paths: Vec<String>,
    versions: Versions,
    worker: Option<Receiver<Versions>>,
    next_check: Option<Instant>,
    pub revision: u64,
    pub preflight_revision: Option<u64>,
    pub confirming: Option<u64>,
    pub submitted: Option<(u64, String)>,
    pub submitting: Option<u64>,
    pub spec: Option<UploadSpec>,
    uid: Option<u64>,
    pub(super) reveal_left: Option<usize>,
    pub(super) reveal_right: Option<usize>,
    reveal_files: bool,
    editor_scroll: f32,
    restore_editor: bool,
    compact_preview: bool,
}

impl Status {
    fn observe(&mut self, spec: &UploadSpec, uid: Option<u64>, versions_changed: bool) -> bool {
        if !versions_changed && self.spec.as_ref() == Some(spec) && self.uid == uid {
            return false;
        }
        self.revision = self.revision.wrapping_add(1);
        self.spec = Some(spec.clone());
        self.uid = uid;
        self.preflight_revision = None;
        true
    }

    pub fn already_sent(&self) -> bool {
        self.submitted
            .as_ref()
            .is_some_and(|(revision, _)| *revision == self.revision)
    }

    pub fn matches(&self, spec: &UploadSpec, uid: Option<u64>) -> bool {
        self.spec.as_ref() == Some(spec) && self.uid == uid
    }

    pub fn verifier(&self) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let paths = self.paths.clone();
        let versions = self.versions.clone();
        move || {
            if versions != inspect(&paths) {
                return Err("素材或封面已变化，请核对预览并重新预检。".to_owned());
            }
            Ok(())
        }
    }

    fn issue(&self, file: &str) -> Option<&'static str> {
        match self.versions.get(file) {
            None => Some("正在读取"),
            Some(None) => Some("文件缺失"),
            Some(Some(stamp)) if stamp.bytes == 0 => Some("空文件"),
            _ => None,
        }
    }

    fn bytes(&self, file: &str) -> Option<u64> {
        self.versions.get(file)?.as_ref().map(|meta| meta.bytes)
    }
}

fn update(app: &mut DesktopApp, ui: &mut Ui<'_>, plan: &UploadPlan) {
    let spec = &plan.spec;
    let uid = app.upload_account_uid(&spec.account_id);
    let status = &mut app.publish.upload_status;
    let mut paths = spec.files.clone();
    if !spec.cover.is_empty() {
        paths.push(spec.cover.clone());
    }
    paths.sort();
    paths.dedup();
    let mut changed = false;
    if paths != status.paths {
        status.paths = paths;
        status
            .versions
            .retain(|p, _| status.paths.binary_search(p).is_ok());
        status.next_check = None;
        status.worker = None;
    }
    if let Some(versions) = status.worker.as_ref().and_then(|rx| rx.try_recv().ok()) {
        changed = status.versions != versions;
        status.versions = versions;
        status.worker = None;
        status.next_check = Some(Instant::now() + Duration::from_secs(3));
    }
    if !status.paths.is_empty() {
        let wait = status
            .next_check
            .map(|next| next.saturating_duration_since(Instant::now()))
            .unwrap_or_default();
        if wait.is_zero() && !app.async_rt.is_pending("publish.files") {
            let (tx, rx) = mpsc::channel();
            let paths = status.paths.clone();
            status.worker = Some(rx);
            app.async_rt.spawn(
                app.backend.clone(),
                "publish.files",
                true,
                None,
                move |_| {
                    let _ = tx.send(inspect(&paths));
                    Ok(Payload::None)
                },
            );
        }
        ui.request_repaint_after(if wait.is_zero() {
            Duration::from_millis(200)
        } else {
            wait
        });
    }
    if status.observe(spec, uid, changed) {
        app.publish.preflight = None;
        app.publish.preflight_spec = None;
    }
}

pub(super) fn part_offset(app: &DesktopApp) -> Option<usize> {
    let form = &app.publish;
    if !form.upload_append_mode {
        return Some(0);
    }
    let uid = app.upload_account_uid(&form.upload_account);
    form.remote_video_verified(uid)
        .ok()
        .map(|_| form.upload_part_offset())
        .filter(|n| *n > 0)
}

fn line(ui: &mut Ui<'_>, text: impl AsRef<str>) {
    let text = text.as_ref();
    let row = ui.text(text).w_fill().truncate().response();
    if row.hovered() {
        ui.tooltip(&row, text);
    }
}

fn summary(app: &mut DesktopApp, ui: &mut Ui<'_>, plan: &UploadPlan) {
    let spec = &plan.spec;
    widgets::section_header(ui, "投稿预览", "");
    let account = app
        .snapshot
        .accounts
        .accounts
        .iter()
        .find(|a| a.id == spec.account_id);
    let label = account.map_or_else(
        || "未选择账户".to_owned(),
        |a| {
            a.uid.map_or_else(
                || a.display_name().to_owned(),
                |uid| format!("{} · UID {uid}", a.display_name()),
            )
        },
    );
    if spec.append_only {
        if let Ok(video) = app
            .publish
            .remote_video_verified(app.upload_account_uid(&spec.account_id))
        {
            line(ui, &video.title);
            line(
                ui,
                format!("{} · 已有 {} P", spec.append_to, video.part_count),
            );
        } else {
            line(ui, format!("{} · 待核对", spec.append_to));
        }
        line(ui, label);
    } else {
        ui.row().w_fill().items_center().gap(10).children(|ui| {
            let t = ui.theme();
            let (_, cover) = ui
                .container(
                    Style::column()
                        .w(88)
                        .h(52)
                        .items_center()
                        .justify_center()
                        .bg(crate::theme::inset_bg(&t))
                        .rounded(t.radius_sm)
                        .border(1, t.border),
                )
                .children_with_response(|ui| {
                    if spec.cover.is_empty() {
                        ui.text("未设置").muted().text_sm();
                    } else if let Some(bitmap) = app.upload_cover_design.current_image(&spec.cover)
                    {
                        let (w, h) = bitmap.size();
                        let scale = (86. / w as f32).min(50. / h as f32);
                        ui.image(bitmap)
                            .size(w as f32 * scale, h as f32 * scale)
                            .alt("当前投稿封面");
                    } else {
                        ui.text("查看封面").text_sm();
                    }
                });
            if cover.clicked() && !spec.cover.is_empty() {
                app.image_preview.open(spec.cover.clone(), false);
            }
            let title = if spec.title.is_empty() {
                "未填写标题"
            } else {
                &spec.title
            };
            let response = ui.text(title).w_fill().font_medium().response();
            if response.hovered() {
                ui.tooltip(&response, title);
            }
        });
        line(ui, label);
        let category = app
            .publish
            .upload_categories
            .as_ref()
            .filter(|(account, _)| account == &spec.account_id)
            .and_then(|(_, list)| list.as_ref().ok())
            .and_then(|list| list.iter().find(|c| c.id == spec.tid))
            .map(|c| c.path.clone())
            .unwrap_or_else(|| format!("分区 {}", spec.tid));
        let time = match spec.dtime {
            0 => "立即发布".into(),
            t if t > 0 => bililiveloom_core::biliup::format_upload_dtime(t),
            _ => "定时无效".into(),
        };
        line(ui, format!("{category} · {time}"));
    }
    let status = &app.publish.upload_status;
    let size = spec
        .files
        .iter()
        .map(|p| status.bytes(p))
        .sum::<Option<u64>>()
        .map(human_size)
        .unwrap_or_else(|| "大小待核对".into());
    widgets::hint(ui, format!("{} 个视频 · {size}", plan.parts.len()));
    let offset = part_offset(app);
    let selected = app.publish.upload_selected_part.as_deref();
    let mut clicked = None;
    let mut names = HashSet::new();
    let mut duplicates = HashSet::new();
    for part in &plan.parts {
        if !names.insert(&part.name) {
            duplicates.insert(&part.name);
        }
    }
    let reveal = app.publish.upload_status.reveal_right.take();
    let status = &app.publish.upload_status;
    widgets::file_preview_frame(ui, usize::from(!plan.parts.is_empty()), |ui| {
        if plan.parts.is_empty() {
            ui.text("尚未添加视频").muted();
            return;
        }
        let height = (ui.theme().font_size * 3. + 10.).max(54.);
        let list = ui
            .list(plan.parts.len())
            .row_height(height)
            .fill()
            .h(162.)
            .scrollbar_gutter()
            .show(|ui, i| {
                let part = &plan.parts[i];
                let mut style = widgets::file_preview_row(ui).h(height - 5.);
                if selected == Some(&part.file) {
                    let t = ui.theme();
                    style = style.bg(crate::theme::accent_soft(&t)).border(1, t.accent);
                }
                let (_, row) = ui.container(style).children_with_response(|ui| {
                    let number =
                        offset.map_or_else(|| "待核对".to_owned(), |n| format!("P{}", n + i + 1));
                    ui.text(number).font_medium().text_sm();
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text(&part.rendered_title).w_fill().truncate();
                        let issue = status
                            .issue(&part.file)
                            .or_else(|| (!part.title_missing.is_empty()).then_some("缺少变量"))
                            .or_else(|| duplicates.contains(&part.name).then_some("同名文件"));
                        let details = status.bytes(&part.file).map_or_else(
                            || part.name.clone(),
                            |bytes| format!("{} · {}", part.name, human_size(bytes)),
                        );
                        if let Some(issue) = issue.filter(|msg| *msg != "正在读取") {
                            let danger = ui.theme().danger;
                            ui.text(format!("{issue} · {details}"))
                                .text_sm()
                                .text_color(danger)
                                .w_fill()
                                .truncate();
                        } else {
                            ui.text(details).text_sm().muted().w_fill().truncate();
                        }
                    });
                });
                if row.hovered() {
                    let scene = part
                        .scene
                        .as_ref()
                        .map(|s| format!("\n{}", s.label()))
                        .unwrap_or_default();
                    ui.tooltip(
                        &row,
                        format!("{}\n{}{scene}", part.rendered_title, part.file),
                    );
                }
                if row.clicked() {
                    clicked = Some(i);
                }
            });
        if let Some(i) = reveal.filter(|&i| i < plan.parts.len()) {
            ui.scroll_to_row(&list, i);
        }
    });
    if let Some(i) = clicked {
        app.publish.upload_selected_part = Some(plan.parts[i].file.clone());
        app.publish.upload_status.reveal_left = Some(i);
        app.publish.upload_status.reveal_files = true;
        app.publish.upload_status.compact_preview = false;
    }
    if let Some(outcome) = app
        .publish
        .preflight
        .as_ref()
        .filter(|_| app.publish.preflight_spec.as_ref() == Some(spec))
    {
        if outcome.ok {
            ui.alert(&outcome.summary).title("预检通过").success();
        } else {
            ui.alert(&outcome.summary).title("预检未通过").warning();
        }
        if let Some(report) = &outcome.report {
            for warning in &report.warnings {
                widgets::hint(ui, warning);
            }
            if let Some(duplicate) = &report.duplicate {
                widgets::inline_error(ui, &format!("可能重复投稿：{duplicate}"));
            }
            for check in report
                .checks
                .iter()
                .filter(|c| c.status != "ok" && !c.message.is_empty())
            {
                widgets::hint(ui, format!("{} · {}", check.name, check.message));
            }
        }
    }
}

pub(crate) fn sample_preview(ui: &mut Ui<'_>, spec: &UploadSpec) {
    let plan = UploadPlan::from_spec(spec.clone());
    if spec.append_only {
        line(ui, format!("追加到 {} · 待核对", spec.append_to));
    } else {
        line(ui, &spec.title);
    }
    for part in plan.parts {
        let number = if spec.append_only {
            "待核对".into()
        } else {
            format!("P{}", part.index)
        };
        line(
            ui,
            format!("{number} · {} · {}", part.rendered_title, part.name),
        );
    }
}

fn issue(app: &DesktopApp, plan: &UploadPlan) -> Option<String> {
    let spec = &plan.spec;
    if plan.parts.is_empty() {
        return Some("请先添加视频".into());
    }
    let status = &app.publish.upload_status;
    for part in &plan.parts {
        if let Some(error) = status.issue(&part.file) {
            return Some(format!("{error} · {}", part.name));
        }
    }
    if !spec.cover.is_empty()
        && let Some(error) = status.issue(&spec.cover)
    {
        return Some(format!("封面 · {error}"));
    }
    if !app.upload_account_ready(&spec.account_id) {
        return Some("请选择可用的上传账户".into());
    }
    if !app.snapshot.tools.available("biliup") {
        return Some("请先在设置中配置 biliup".into());
    }
    if let Err(error) = app.publish.validate_upload_variables(plan) {
        return Some(error);
    }
    validate_spec(&TaskSpec::Upload(spec.clone())).err()
}

fn actions(app: &mut DesktopApp, ui: &mut Ui<'_>, plan: &UploadPlan) {
    let spec = &plan.spec;
    let preflight = app.async_rt.is_pending("publish.preflight");
    let busy = app.async_rt.is_pending("publish.upload");
    let verified = part_offset(app).is_some();
    let issue = issue(app, plan);
    let status = &app.publish.upload_status;
    let sent = status
        .submitted
        .as_ref()
        .filter(|(r, _)| *r == status.revision)
        .map(|(_, id)| id.clone());
    if let Some(task) = sent {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text("已入队").font_medium();
            if ui.button("查看任务").outline().small().clicked() {
                app.tasks = TasksForm::new();
                app.tasks.selected_id = Some(task.clone());
                app.navigate(Page::Tasks);
            }
            if ui.button("投稿记录").outline().small().clicked() {
                app.open_upload_record(task);
            }
        });
        return;
    }
    let blocked = busy || preflight || issue.is_some();
    if let Some(error) = issue.or_else(|| (!verified).then(|| "请先核对目标稿件".to_owned()))
    {
        ui.row().w_fill().gap(5).items_center().children(|ui| {
            let danger = ui.theme().danger;
            let text = ui
                .text(&error)
                .text_sm()
                .text_color(danger)
                .w_fill()
                .truncate()
                .response();
            if text.hovered() {
                ui.tooltip(&text, &error);
            }
            if ui.button("定位").small().ghost().clicked() {
                if !app.snapshot.tools.available("biliup")
                    && !plan.parts.is_empty()
                    && app.upload_account_ready(&spec.account_id)
                {
                    app.navigate(Page::Settings);
                } else {
                    app.publish.upload_status.reveal_files = true;
                    app.publish.upload_status.compact_preview = false;
                    if let Some(i) = plan.parts.iter().position(|p| {
                        app.publish.upload_status.issue(&p.file).is_some()
                            || !p.title_missing.is_empty()
                    }) {
                        app.publish.upload_selected_part = Some(plan.parts[i].file.clone());
                        app.publish.upload_status.reveal_left = Some(i);
                    }
                }
            }
        });
    }
    ui.row().w_fill().justify_end().gap(8).children(|ui| {
        if ui
            .button(if preflight {
                "预检中…"
            } else {
                "只读预检"
            })
            .outline()
            .disabled(blocked)
            .clicked()
        {
            app.preflight_upload(spec.clone());
        }
        let label = if busy {
            "正在入队…"
        } else if spec.append_only {
            "追加分 P"
        } else {
            "开始上传"
        };
        if ui
            .button(label)
            .primary()
            .disabled(blocked || !verified)
            .clicked()
        {
            if spec.append_only {
                app.publish.upload_status.confirming = Some(app.publish.upload_status.revision);
                app.confirm_append_upload = Some(spec.append_to.clone());
            } else {
                app.submit_upload();
            }
        }
    });
}

fn editor(app: &mut DesktopApp, ui: &mut Ui<'_>) -> UploadPlan {
    let (_, scroll) = ui
        .scroll()
        .fill()
        .scrollbar_gutter()
        .children_with_response(|ui| {
            ui.column().w_fill().gap(12).children(|ui| {
                widgets::card(ui, |ui| {
                    ui.select(
                        &mut app.publish.upload_append_mode,
                        &[(false, "新投稿"), (true, "追加分 P")],
                    )
                    .aria_label("投稿方式")
                    .w(165);
                    if !app.publish.upload_append_mode {
                        preset_picker(app, ui);
                        preset_actions(app, ui);
                    }
                    ui.separator();
                    files(app, ui);
                    fields(app, ui, None);
                });
            });
        });
    let status = &mut app.publish.upload_status;
    if std::mem::take(&mut status.reveal_files) {
        ui.set_scroll_offset(&scroll, 0.);
    } else if std::mem::take(&mut status.restore_editor) {
        ui.set_scroll_offset(&scroll, status.editor_scroll);
    } else {
        status.editor_scroll = ui.scroll_offset(&scroll);
    }
    let plan = app.publish.upload_plan();
    update(app, ui, &plan);
    plan
}

pub(crate) fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    ui.container(Style::column().w_fill().h_fill().px(20).py(10).gap(12))
        .children(|ui| {
            widgets::page_header(ui, "B 站投稿", "", |ui| {
                ui.segmented(&mut app.publish.upload_view).children(|g| {
                    g.item(UploadView::Edit, "投稿");
                    g.item(UploadView::Records, "投稿记录");
                });
            });
            if app.publish.upload_view == UploadView::Records {
                app.publish.upload_status.restore_editor = true;
                ui.key("upload.history", |ui| {
                    ui.scroll().fill().scrollbar_gutter().children(|ui| {
                        ui.column()
                            .w_fill()
                            .gap(12)
                            .children(|ui| super::super::records_tab(app, ui));
                    });
                });
                return;
            }
            normalize_account(app);
            let compact = ui.available_width() < 790. || ui.theme().font_size > 18.;
            ui.key("upload.edit", |ui| {
                if compact {
                    ui.switch(
                        &mut app.publish.upload_status.compact_preview,
                        "查看投稿预览",
                    );
                    let plan = if app.publish.upload_status.compact_preview {
                        let plan = app.publish.upload_plan();
                        update(app, ui, &plan);
                        ui.scroll()
                            .fill()
                            .children(|ui| widgets::card(ui, |ui| summary(app, ui, &plan)));
                        plan
                    } else {
                        editor(app, ui)
                    };
                    actions(app, ui, &plan);
                } else {
                    ui.row()
                        .w_fill()
                        .h_fill()
                        .gap(16)
                        .items_start()
                        .children(|ui| {
                            let plan = ui.column().w_fill().h_fill().children(|ui| editor(app, ui));
                            let t = ui.theme();
                            ui.container(
                                Style::column()
                                    .w(340)
                                    .h_fill()
                                    .p(16)
                                    .gap(10)
                                    .bg(t.surface)
                                    .border(1, t.border)
                                    .rounded(t.radius_lg),
                            )
                            .children(|ui| {
                                ui.scroll().fill().scrollbar_gutter().children(|ui| {
                                    ui.column()
                                        .w_fill()
                                        .gap(10)
                                        .children(|ui| summary(app, ui, &plan));
                                });
                                ui.separator();
                                actions(app, ui, &plan);
                            });
                        });
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forms::PublishForm;
    use bililiveloom_core::{Settings, biliup::RemoteVideo};

    #[test]
    fn variable_buttons_describe_distinct_supported_tokens() {
        let form = PublishForm::new(&Settings::default());
        let mut names = HashSet::new();
        let mut meanings = HashSet::new();
        for (token, meaning) in VARIABLES {
            assert!(names.insert(token), "{token}");
            assert!(!meaning.trim().is_empty() && meanings.insert(meaning), "{token}");
            // Without an input each known token resolves to a date or reports
            // its missing source. Unknown tokens would silently stay literal.
            let preview = form.preview_upload_text(token);
            assert!(preview.text != token || preview.missing == [token], "{token}");
        }
    }

    #[test]
    fn upload_plan_tracks_file_identity_while_order_and_names_change() {
        let mut form = PublishForm::new(&Settings::default());
        form.upload_files = vec!["开场.mp4".into(), "正片.mp4".into(), "尾声.mp4".into()];
        form.upload_title = "周末 · {{stem}}".into();
        form.upload_part_title = "{{index}} · {{stem}}".into();
        form.upload_part_titles
            .insert("尾声.mp4".into(), "独立标题".into());
        let third = form.upload_files.remove(2);
        form.upload_files.insert(0, third);
        let plan = form.upload_plan();
        assert_eq!(plan.spec.title, "周末 · 尾声");
        assert_eq!(plan.spec.part_titles, ["独立标题", "2 · 开场", "3 · 正片"]);
        for (i, part) in plan.parts.iter().enumerate() {
            assert_eq!(part.index, i + 1);
            assert_eq!(part.file, plan.spec.files[i]);
            assert_eq!(part.rendered_title, plan.spec.part_titles[i]);
        }
        form.upload_files.remove(1);
        assert_eq!(
            form.upload_plan().spec.part_titles,
            ["独立标题", "2 · 正片"]
        );
        form.upload_part_titles.clear();
        form.upload_part_title.clear();
        let plan = form.upload_plan();
        assert!(plan.spec.part_titles.is_empty());
        assert_eq!(plan.parts[1].rendered_title, "正片");
        form.upload_files = (1..=100).map(|i| format!("录播{i}.mp4")).collect();
        form.upload_part_title = "{{index}} {{user}}".into();
        let plan = form.upload_plan();
        assert_eq!(plan.parts[99].title_missing, ["{{user}}"]);
        assert_eq!(plan.parts[99].index, 100);
    }

    #[test]
    fn append_upload_numbering_uses_verified_count_and_ignores_new_post_draft() {
        let mut form = PublishForm::new(&Settings::default());
        form.upload_account = "local".into();
        form.upload_append_mode = true;
        form.upload_append_to = "av123".into();
        form.upload_files = vec!["九.mp4".into(), "十.mp4".into()];
        form.upload_part_title = "仅新稿 · {{stem}}".into();
        form.upload_cover = "ignored.png".into();
        assert_eq!(form.upload_plan().spec.append_expected_parts, None);
        form.remote_video = Some((
            "local".into(),
            "av123".into(),
            Ok(RemoteVideo {
                aid: 123,
                owner_mid: 44,
                part_count: 8,
                ..Default::default()
            }),
        ));
        assert!(form.remote_video_verified(Some(44)).is_ok());
        let plan = form.upload_plan();
        assert_eq!(plan.spec.append_expected_parts, Some(8));
        assert!(plan.spec.cover.is_empty() && plan.spec.part_titles.is_empty());
        assert_eq!(plan.parts[0].index, 9);
        assert_eq!(plan.parts[1].index, 10);
        assert_eq!(plan.parts[1].rendered_title, "十");
        form.upload_account = "other".into();
        assert_eq!(form.upload_plan().spec.append_expected_parts, None);
        assert!(form.remote_video_verified(Some(44)).is_err());
        form.upload_append_mode = false;
        assert_eq!(form.upload_plan().parts[1].rendered_title, "仅新稿 · 十");
    }

    #[test]
    fn upload_preflight_rejects_stale_revisions_and_changed_file_versions() {
        let mut form = PublishForm::new(&Settings::default());
        let path =
            std::env::temp_dir().join(format!("upload-{}.mp4", bililiveloom_core::flows::new_id()));
        std::fs::write(&path, b"example").unwrap();
        form.upload_files = vec![path.to_string_lossy().into_owned()];
        let spec = form.upload_spec();
        let mut status = Status::default();
        status.paths = spec.files.clone();
        status.versions = inspect(&status.paths);
        assert!(status.observe(&spec, Some(44), false));
        let first = status.revision;
        status.preflight_revision = Some(first);
        status.submitted = Some((first, "task".into()));
        assert!(status.already_sent());
        assert!(!status.observe(&spec, Some(44), false));
        let verify = status.verifier();
        std::fs::write(&path, b"replacement").unwrap();
        assert!(verify().is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(status.observe(&spec, Some(44), true));
        assert_eq!(status.preflight_revision, None);
        assert!(!status.already_sent());
        assert!(!status.matches(&spec, Some(45)));
        let mut changed = spec.clone();
        changed.title = "new".into();
        assert!(status.observe(&changed, Some(44), false));
        assert!(status.observe(&spec, Some(44), false));
        assert_ne!(status.revision, first);
    }
}
