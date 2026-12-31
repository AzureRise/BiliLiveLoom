use super::*;
use bililiveloom_core::flows::SynchronizerBinding;
use crate::forms::{DOWNLOAD_QUALITIES, DOWNLOAD_QUALITY_LABELS};
use bililiveloom_core::biliup;

fn account(ui: &mut Ui<'_>, app: &DesktopApp, value: &mut String, download: bool) -> bool {
    let accounts = &app.snapshot.accounts.accounts;
    let mut selected = if download && *value == ANONYMOUS_ACCOUNT_ID {
        String::new()
    } else {
        value.clone()
    };
    let mut changed = false;
    ui.field(if download {
        "下载账户"
    } else {
        "投稿账户"
    })
    .children(|ui| {
        if widgets::account_select(
            ui,
            &mut selected,
            accounts,
            Some(if download {
                "匿名下载"
            } else {
                "请选择投稿账户"
            }),
        ) {
            *value = if download && selected.is_empty() {
                ANONYMOUS_ACCOUNT_ID.to_owned()
            } else {
                selected
            };
            changed = true;
        }
    });
    if !(download && *value == ANONYMOUS_ACCOUNT_ID) && !app.upload_account_ready(value) {
        widgets::inline_error(ui, "请选择可用的 B 站账户。");
    }
    changed
}

fn download_mode(s: &mut DownloadSpec, mode: usize) {
    s.audio_only = mode == 1;
    s.cover_only = mode == 2;
    s.subtitle_only = mode == 3;
    if !s.subtitle_only {
        s.subtitle_lang.clear();
    }
    if mode != 0 {
        s.all_pages = false;
    }
    if !matches!(mode, 0 | 3) {
        s.pages.clear();
    }
    if s.audio_only {
        s.quality = "audio".into();
    } else if mode != 0 || s.quality == "audio" || s.quality.is_empty() {
        s.quality = "best".into();
    }
}

pub(super) fn download(ui: &mut Ui<'_>, app: &DesktopApp, id: &str, s: &mut DownloadSpec) {
    text(ui, "视频链接", &mut s.url, "B 站视频或直播回放链接");
    if account(ui, app, &mut s.account_id, true) {
        s.account.clear();
    }
    let mut mode = if s.audio_only {
        1usize
    } else if s.cover_only {
        2
    } else if s.subtitle_only {
        3
    } else {
        0
    };
    ui.field("下载内容").children(|ui| {
        if ui
            .select(
                &mut mode,
                &[(0, "视频"), (1, "仅音频"), (2, "仅封面"), (3, "仅字幕")],
            )
            .w_fill()
            .changed()
        {
            download_mode(s, mode);
        }
    });
    if mode == 0 {
        let choices = DOWNLOAD_QUALITIES
            .iter()
            .zip(DOWNLOAD_QUALITY_LABELS)
            .take(5)
            .map(|(v, label)| (v.to_string(), label))
            .collect::<Vec<_>>();
        ui.field("清晰度").children(|ui| {
            ui.select(&mut s.quality, &choices).w_fill();
        });
    } else if mode == 3 {
        text(
            ui,
            "字幕语言",
            &mut s.subtitle_lang,
            "留空自动选择，例如 zh-CN、ai-zh 或 en",
        );
    }
    if matches!(mode, 0 | 3) {
        if text(ui, "分 P 范围", &mut s.pages, "例如 1-3,5，留空默认第一 P")
            && !s.pages.trim().is_empty()
        {
            s.all_pages = false;
        }
        if mode == 0 && s.pages.trim().is_empty() {
            ui.switch(&mut s.all_pages, "下载全部选集");
        }
    }
    path(
        ui,
        id,
        "下载目录",
        &mut s.output_dir,
        FileDialog::open_folder(),
    );
}

pub(super) fn sync(
    ui: &mut Ui<'_>, app: &mut DesktopApp, id: &str,
    binding: &mut Option<SynchronizerBinding>, action: &mut Action,
) {
    use crate::pages::publish::{synchronizer_editor, synchronizer_picker, sync_editor, sync_target_summary};
    let presets = &app.snapshot.presets.synchronizers;
    let mut choice = binding.as_ref().map(|v| v.id.clone()).unwrap_or_default();
    let mut picked = None;
    ui.field("同步器").children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if synchronizer_picker(ui, presets, &mut choice) {
                picked = presets.iter().find(|p| p.id == choice).cloned();
                if picked.is_none() {
                    *binding = None;
                    *action = Action::new(Some(TaskKind::Sync));
                }
            }
            if ui.button("新增同步器").icon(IconName::Plus).outline().clicked() {
                app.publish.flow_sync_editor = Some((id.to_owned(), crate::forms::SyncEditor {
                    recursive: true, ..Default::default()
                }));
            }
        });
    });
    if let Some(current) = presets.iter().find(|p| p.id == choice) {
        sync_target_summary(ui, &current.target);
        let overwrite = matches!(current.target,
            SynchronizerTarget::Local { conflict: SyncConflict::Overwrite, .. }
            | SynchronizerTarget::WebDav { skip_existing: false, .. });
        if matches!(current.target, SynchronizerTarget::WebDav { .. }) {
            widgets::hint(ui, "WebDAV 步骤仅可模拟。");
        } else if overwrite {
            widgets::inline_error(ui, "自动化不允许覆盖，请选择跳过或重命名的同步器。");
        }
        ui.flow().gap(8).children(|ui| {
            let edit = ui.button("编辑同步器").small().outline().clicked();
            let duplicate = overwrite && ui.button("复制并修改").small().outline().clicked();
            if edit || duplicate {
                app.publish.flow_sync_editor = Some((id.to_owned(), synchronizer_editor(current, duplicate)));
            }
            if let Some(bound) = binding && bound.resolve(presets, action).is_err()
                && ui.button("确认新目标").small().outline().clicked() {
                picked = Some(current.clone());
            }
        });
    }
    if picked.is_none() && let Some(b) = binding && let Err(error) = b.resolve(presets, action) {
        widgets::inline_error(ui, &error);
    }
    if let Some((owner, editor)) = app.publish.flow_sync_editor.take() && owner == id {
        let mut state = Some(editor);
        if let Some(saved) = sync_editor(app, ui, &mut state) { picked = Some(saved); }
        app.publish.flow_sync_editor = state.map(|editor| (owner, editor));
    }
    if let Some(preset) = picked {
        match SynchronizerBinding::apply(&preset, action) {
            Ok(new) => *binding = Some(new),
            Err(error) => widgets::inline_error(ui, &error),
        }
    }
}

fn upload_template(s: &UploadSpec) -> UploadTemplate {
    UploadTemplate {
        title: s.title.clone(),
        part_title: s.part_titles.first().cloned().unwrap_or_default(),
        desc: s.desc.clone(),
        tags: s.tags.clone(),
        tid: s.tid,
        copyright: s.copyright,
        source: s.source.clone(),
        submit: s.submit.clone(),
        dynamic: s.dynamic.clone(),
        no_reprint: s.no_reprint && s.copyright == 1,
        only_self: s.only_self,
        dolby: s.dolby,
        hires: s.hires,
        up_selection_reply: s.up_selection_reply,
        up_close_reply: s.up_close_reply,
        up_close_danmu: s.up_close_danmu,
        line: s.line.clone(),
        limit: s.limit,
        no_watermark: s.no_watermark,
        ..Default::default()
    }
}

fn apply_upload(s: &mut UploadSpec, t: &UploadTemplate) {
    s.title = t.title.clone();
    s.part_titles = (!t.part_title.trim().is_empty())
        .then(|| t.part_title.clone())
        .into_iter()
        .collect();
    s.desc = t.desc.clone();
    s.tags = t.tags.clone();
    s.tid = t.tid;
    s.copyright = t.copyright;
    s.source = t.source.clone();
    s.submit = t.submit.clone();
    s.dynamic = t.dynamic.clone();
    s.no_reprint = t.no_reprint && t.copyright == 1;
    s.only_self = t.only_self;
    s.dolby = t.dolby;
    s.hires = t.hires;
    s.up_selection_reply = t.up_selection_reply;
    s.up_close_reply = t.up_close_reply;
    s.up_close_danmu = t.up_close_danmu;
    s.line = t.line.clone();
    s.limit = t.limit;
    s.no_watermark = t.no_watermark;
}

fn schedule(ui: &mut Ui<'_>, spec: &mut UploadSpec) {
    let key = "publish.schedule";
    let mut raw = ui.local(key, || {
        if spec.dtime > 0 {
            biliup::format_upload_dtime(spec.dtime)
        } else {
            String::new()
        }
    });
    if text(
        ui,
        "定时发布（本地时间）",
        &mut raw,
        "YYYY-MM-DD HH:MM，留空立即发布",
    ) {
        spec.dtime = biliup::parse_upload_dtime(&raw).unwrap_or(-1);
        ui.local_mut(key, String::new, |value| *value = raw);
    }
    if spec.dtime < 0 {
        widgets::inline_error(ui, "请填写完整且有效的本地日期和时间。");
    } else if spec.dtime > 0 {
        widgets::hint(ui, "实际提交时，预约时间仍需至少提前 4 小时。");
    }
}

fn interaction(ui: &mut Ui<'_>, s: &mut UploadSpec) {
    ui.flow().w_fill().items_center().gap(12).children(|ui| {
        ui.switch(&mut s.only_self, "仅自己可见");
        ui.switch(&mut s.no_watermark, "关闭平台水印");
        ui.switch(&mut s.dolby, "杜比音效");
        ui.switch(&mut s.hires, "Hi-Res 音质");
    });
    let web = s.submit == "web";
    ui.flow().w_fill().items_center().gap(12).children(|ui| {
        let (allow_select, allow_reply, allow_danmu) = (
            !web || s.up_selection_reply,
            !web || s.up_close_reply,
            !web || s.up_close_danmu,
        );
        if ui
            .switch(&mut s.up_selection_reply, "精选评论")
            .disabled(!allow_select)
            .changed()
            && s.up_selection_reply
        {
            s.up_close_reply = false;
        }
        if ui
            .switch(&mut s.up_close_reply, "关闭评论")
            .disabled(!allow_reply)
            .changed()
            && s.up_close_reply
        {
            s.up_selection_reply = false;
        }
        ui.switch(&mut s.up_close_danmu, "关闭弹幕")
            .disabled(!allow_danmu);
    });
    if web {
        widgets::hint(ui, "精选评论、关闭评论和关闭弹幕仅支持客户端接口。");
    }
}

fn append(ui: &mut Ui<'_>, s: &mut UploadSpec) {
    if text(ui, "目标稿件 BV / av 号", &mut s.append_to, "填写要追加的目标稿件") {
        s.append_expected_parts = None;
    }
    if let Some(parts) = s.append_expected_parts {
        widgets::hint(ui,format!("上次核对 · {parts} P，追加时使用文件名作为分 P 标题。"));
    } else {
        widgets::hint(ui, "模拟不会联网核对稿件。自动追加前须核对归属和已有分 P 数量。");
    }
}

// Unlike manual submission, a flow can only resolve the inputs, room and step.
fn upload_variables(ui: &mut Ui<'_>) {
    widgets::template_variables(ui, [
        ("{room}", "触发流程的直播间号"),
        ("{stem}", "输入视频的文件名，不含扩展名"),
        ("{step}", "当前流程步骤的唯一标识"),
        ("{index}", "分 P 序号，从 1 开始。稿件信息取 1。"),
        ("{{filename}}", "输入视频的文件名，含扩展名"),
        ("{{stem}}", "输入视频的文件名，不含扩展名"),
        ("{{roomId}}", "触发流程的直播间号"),
        ("{{index}}", "分 P 序号，从 1 开始。稿件信息取 1。"),
    ]);
}

pub(super) fn upload(ui: &mut Ui<'_>, app: &DesktopApp, id: &str, s: &mut UploadSpec, presets: &mut StepPresets) {
    let mut append_mode = s.append_only || !s.append_to.trim().is_empty();
    if ui
        .select(&mut append_mode, &[(false, "新建稿件"), (true, "追加分 P")])
        .aria_label("投稿方式")
        .w_fill()
        .changed()
    {
        s.append_only = append_mode;
        s.append_expected_parts = None;
        if !append_mode {
            s.append_to.clear();
        }
    }
    if account(ui, app, &mut s.account_id, false) {
        s.account.clear();
        s.append_expected_parts = None;
    }
    if !append_mode {
        let lib = params::Library { store: &app.snapshot.presets, backend: &app.backend, manage: false };
        let mut value = upload_template(s);
        if lib.upload(ui, &mut presets.upload, &mut value) {
            apply_upload(s, &value);
        }
    }
    ui.field("提交接口").children(|ui| {
        ui.select(
            &mut s.submit,
            &[("app".to_string(), "客户端"), ("web".to_string(), "网页端")],
        )
        .w_fill();
    });
    if append_mode {
        append(ui, s);
    } else {
        text(ui, "标题", &mut s.title, "投稿标题");
        let mut part = s.part_titles.first().cloned().unwrap_or_default();
        if text(ui, "分 P 标题模板", &mut part, "留空使用文件名") {
            s.part_titles = (!part.trim().is_empty())
                .then_some(part)
                .into_iter()
                .collect();
        }
        upload_variables(ui);
        path(
            ui,
            id,
            "封面图片（可选）",
            &mut s.cover,
            FileDialog::open_file().filter("封面", &["jpg", "jpeg", "png", "webp"]),
        );
        text(ui, "标签", &mut s.tags, "最多 12 个，以逗号分隔");
        ui.grid(320.).w_fill().gap(8).children(|ui| {
            ui.field("分区 tid").children(|ui| {
                ui.number_input(&mut s.tid, 1..=99999).w_fill();
            });
            ui.field("投稿类型").children(|ui| {
                if ui
                    .select(&mut s.copyright, &[(1, "自制"), (2, "转载")])
                    .w_fill()
                    .changed()
                    && s.copyright == 2
                {
                    s.no_reprint = false;
                }
            });
        });
        if s.copyright == 2 {
            text(ui, "转载来源", &mut s.source, "原始链接或授权说明");
        } else {
            ui.switch(&mut s.no_reprint, "禁止转载");
        }
        ui.field("简介").children(|ui| {
            ui.textarea(&mut s.desc).multiline(3).w_fill();
        });
        ui.field("空间动态").children(|ui| {
            ui.textarea(&mut s.dynamic)
                .multiline(2)
                .max_length(2000)
                .w_fill();
        });
        schedule(ui, s);
        interaction(ui, s);
        widgets::section_header(ui, "审核通过后", "");
        text(ui, "加入合集小节 ID", &mut s.post.season_section, "可选");
        ui.field("发布评论（可选）").children(|ui| {
            ui.textarea(&mut s.post.comment)
                .multiline(2)
                .max_length(1000)
                .w_fill();
        });
        ui.switch(&mut s.post.pin_comment, "置顶评论");
        ui.switch(&mut s.post.recycle_source, "审核通过后申请回收源文件");
    }
    params::upload_transfer(ui, &mut s.line, &mut s.limit);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_modes_do_not_leak_incompatible_fields() {
        let Action::Task(task) = Action::new(Some(TaskKind::Download)) else {
            panic!()
        };
        let TaskSpec::Download(mut s) = *task else {
            panic!()
        };
        s.all_pages = true;
        s.quality = "1080p".into();
        download_mode(&mut s, 3);
        assert!(s.subtitle_only && !s.all_pages && !s.audio_only);
        s.pages = "1,3-4".into();
        s.subtitle_lang = "zh-CN".into();
        download_mode(&mut s, 1);
        assert!(s.audio_only && !s.cover_only && !s.subtitle_only);
        assert_eq!(s.quality, "audio");
        assert!(s.pages.is_empty() && s.subtitle_lang.is_empty());
        download_mode(&mut s, 0);
        assert_eq!(s.quality, "best");
        assert_eq!(s.account_id, ANONYMOUS_ACCOUNT_ID);
    }


    #[test]
    fn applying_a_publish_template_preserves_account_and_input_order() {
        let Action::Task(task) = Action::new(Some(TaskKind::Upload)) else {
            panic!()
        };
        let TaskSpec::Upload(mut s) = *task else {
            panic!()
        };
        s.account_id = "alpha".into();
        s.files = vec!["second.mp4".into(), "first.mp4".into()];
        let template = UploadTemplate {
            title: "房间 {room}".into(),
            part_title: "第 {index} 段".into(),
            desc: "{stem}".into(),
            tags: "标签".into(),
            tid: 171,
            copyright: 1,
            submit: "app".into(),
            hires: true,
            no_watermark: true,
            line: "tx".into(),
            limit: 12,
            ..Default::default()
        };
        apply_upload(&mut s, &template);
        assert_eq!(s.account_id, "alpha");
        assert_eq!(s.files, vec!["second.mp4", "first.mp4"]);
        assert_eq!(s.part_titles, vec!["第 {index} 段"]);
        assert_eq!(s.title, "房间 {room}");
        assert_eq!(s.limit, 12);
        assert!(s.no_watermark && s.hires);
        assert_eq!(s.line, "tx");
    }
}
