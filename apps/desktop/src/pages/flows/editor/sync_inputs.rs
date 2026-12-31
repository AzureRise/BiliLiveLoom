use super::*;

fn source(ui: &mut Ui<'_>, step: &mut Step, input: Input, label: &str) {
    let mut selected = step.inputs.contains(&input);
    if ui.checkbox(&mut selected, label).changed() {
        if selected {
            step.inputs.push(input);
        } else {
            step.inputs.retain(|s| *s != input);
        }
    }
}

pub(super) fn show(ui: &mut Ui<'_>, id: &str, step: &mut Step, previous: &[Step]) {
    widgets::section_header(ui, "同步内容", "");
    ui.row().w_fill().items_center().gap(16).children(|ui| {
        source(ui, step, Input::Video, "录制视频");
        source(ui, step, Input::Xml, "关联 XML");
        source(ui, step, Input::Cover, "直播封面");
    });
    if step.inputs.contains(&Input::Cover) {
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.text("缺少封面").text_sm();
            ui.select(
                &mut step.cover_required,
                &[(false, "跳过封面"), (true, "此步骤失败")],
            )
            .aria_label("缺少直播封面时")
            .w(165);
        });
    }
    for (i, producer) in previous.iter().enumerate() {
        if step.accepts(0, producer.media()) {
            let label = format!("{:02} · {} · {}", i + 1, producer.name, producer.media());
            ui.key(&producer.id, |ui| {
                source(ui, step, Input::Output(producer.id.clone()), &label)
            });
        }
    }
    let mut remove = None;
    for (i, input) in step.inputs.iter_mut().enumerate() {
        let missing = matches!(input, Input::Output(key) if !previous.iter().any(|s| &s.id==key && s.media()!="回执"));
        if !missing && !matches!(input, Input::File(_)) {
            continue;
        }
        ui.key(("sync.file", i), |ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                if let Input::File(path) = input {
                    fixed_path(ui, path, &format!("{id}.{i}"), true, false);
                } else {
                    widgets::inline_error(ui, "上游产物已失效");
                    ui.spacer();
                }
                if ui
                    .button("移除")
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .icon_only()
                    .tooltip("移除输入")
                    .aria_label("移除输入")
                    .clicked()
                {
                    remove = Some(i);
                }
            });
        });
    }
    if let Some(i) = remove {
        step.inputs.remove(i);
    }
    if ui
        .button("添加固定文件或目录")
        .small()
        .icon(IconName::Plus)
        .outline()
        .clicked()
    {
        step.inputs.push(Input::File(String::new()));
    }
    if step.inputs.is_empty() {
        widgets::inline_error(ui, "至少选择一项同步内容");
    }
}
