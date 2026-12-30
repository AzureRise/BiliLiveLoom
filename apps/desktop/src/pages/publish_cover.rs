use crate::app::DesktopApp;
use crate::async_rt::Payload;
use crate::forms::path_file_name;
use crate::widgets;
use cpui::{Bitmap, Ui};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Default, PartialEq)]
enum Ratio {
    #[default]
    Wide,
    Standard,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Fit {
    #[default]
    Crop,
    Pad,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum SourceKind {
    #[default]
    Image,
    Frame,
}

#[derive(Clone, PartialEq)]
enum Source {
    Image(String),
    Frame { video: String, second: u32 },
}

impl Source {
    fn command(&self, ffmpeg: &Path) -> Result<Command, String> {
        let path = match self {
            Self::Image(path) | Self::Frame { video: path, .. } => path,
        };
        let path = Path::new(path).canonicalize()
            .map_err(|error| format!("无法打开封面素材：{error}"))?;
        if !path.is_file() {
            return Err("请选择本地图片或视频文件。".into());
        }
        let mut command = Command::new(ffmpeg);
        command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-protocol_whitelist", "file"]);
        match self {
            Self::Image(_) => {
                command.args(["-f", "image2", "-pattern_type", "none"]);
            }
            Self::Frame { second, .. } => {
                command.arg("-ss").arg(second.to_string());
            }
        }
        command.arg("-i").arg(path);
        if matches!(self, Self::Frame { .. }) {
            command.args(["-map", "0:V:0"]);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        Ok(command)
    }
}

#[derive(Clone, PartialEq)]
struct Spec {
    source: Source,
    ratio: Ratio,
    fit: Fit,
}

impl Spec {
    fn dimensions(&self) -> (u32, u32) {
        match self.ratio {
            Ratio::Wide => (960, 540),
            Ratio::Standard => (960, 720),
        }
    }

    fn filter(&self) -> String {
        let (w, h) = self.dimensions();
        match self.fit {
            Fit::Crop => format!("scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},setsar=1"),
            Fit::Pad => format!("scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1"),
        }
    }

    fn render(&self, ffmpeg: &Path, data_dir: &Path) -> Result<String, String> {
        let mut command = self.source.command(ffmpeg)?;
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let folder = data_dir.join("upload-covers").join(format!(
            "{}-{}-{}",
            chrono::Utc::now().timestamp_millis(),
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(folder.parent().expect("cover directory parent"))
            .map_err(|e| e.to_string())?;
        std::fs::create_dir(&folder).map_err(|e| e.to_string())?;
        let output = folder.join("cover.png");
        command
            .arg("-n")
            .arg("-vf")
            .arg(self.filter())
            .args([
                "-frames:v",
                "1",
                "-c:v",
                "png",
                "-threads",
                "1",
                "-update",
                "1",
            ])
            .arg(&output);
        let result = command.output().map_err(|error| {
            let _ = std::fs::remove_dir(&folder);
            format!("无法启动 FFmpeg：{error}")
        })?;
        if !result.status.success() || !output.is_file() {
            let _ = std::fs::remove_file(&output);
            let _ = std::fs::remove_dir(&folder);
            let message = String::from_utf8_lossy(&result.stderr);
            if message.trim().is_empty() && matches!(self.source, Source::Frame { .. }) {
                return Err("未读取到视频帧，请选择视频时长内的截帧位置。".into());
            }
            return Err(format!("FFmpeg 无法生成封面：{}", message.trim()));
        }
        Ok(output.to_string_lossy().into_owned())
    }
}

fn thumbnail(source: &str, ffmpeg: Option<&Path>) -> Result<Bitmap, String> {
    let path = Path::new(source);
    if let Some(ffmpeg) = ffmpeg {
        let result = Source::Image(source.to_owned()).command(ffmpeg)?
            .args([
                "-vf", "scale=224:144:force_original_aspect_ratio=decrease",
                "-frames:v", "1", "-threads", "1", "-c:v", "png", "-f", "image2pipe", "pipe:1",
            ])
            .output()
            .map_err(|error| error.to_string())?;
        if !result.status.success() {
            return Err("无法读取封面预览。".into());
        }
        return Bitmap::from_png(&result.stdout).map_err(|error| error.to_string());
    }

    let metadata = path.metadata().map_err(|error| error.to_string())?;
    if metadata.len() > 16 * 1024 * 1024 {
        return Err("预览此封面需要本地 FFmpeg。".into());
    }
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    Bitmap::from_png(&bytes).map_err(|_| "预览非 PNG 封面需要本地 FFmpeg。".into())
}

#[derive(Default)]
pub(crate) struct Design {
    editor_open: bool,
    source_kind: SourceKind,
    video: String,
    second: u32,
    pending: Option<Spec>,
    preview: Option<(Spec, String, Bitmap)>,
    thumbnail: Option<(String, Result<Bitmap, String>)>,
}

impl Ratio {
    fn from_index(index: usize) -> Self {
        if index == 1 { Ratio::Standard } else { Ratio::Wide }
    }
}

impl Fit {
    fn from_index(index: usize) -> Self {
        if index == 1 { Fit::Pad } else { Fit::Crop }
    }
}

impl Design {
    pub(crate) fn complete(&mut self, path: String) -> Result<(), String> {
        if let Some(spec) = self.pending.take() {
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            let bitmap = Bitmap::from_png(&bytes).map_err(|e| e.to_string())?;
            self.preview = Some((spec, path, bitmap));
        }
        Ok(())
    }

    pub(crate) fn complete_thumbnail(&mut self, source: String, bitmap: Result<Bitmap, String>) {
        self.thumbnail = Some((source, bitmap));
    }
}

pub(super) fn show(app: &mut DesktopApp, ui: &mut Ui<'_>, cover_video: Option<&str>) {
    let cover = app.publish.effective_upload_cover().to_owned();
    let videos: Vec<_> = match cover_video {
        Some(video) => vec![(video.to_owned(), format!("当前视频 · {}", path_file_name(video)))],
        None => app.publish.upload_files.iter()
            .map(|video| video.trim()).filter(|video| !video.is_empty()).enumerate()
            .map(|(index, video)| (video.to_owned(), format!("P{} · {}", index + 1, path_file_name(video))))
            .collect(),
    };
    let palette = ui.theme();
    let (_, frame) = ui.container(cpui::Style::column().w(256).h(144)
        .items_center().justify_center().border_dashed()
        .border(1, palette.border_strong).rounded(palette.radius_sm))
        .children_with_response(|ui| {
            if cover.is_empty() {
                ui.text("选择图片").muted();
            } else {
                show_thumbnail(app, ui, &cover);
            }
        });
    let mut choose = frame.clicked();
    ui.flow().gap(8).items_center().children(|ui| {
        choose |= ui.button("选择图片").outline().clicked();
        if ui.button("设计封面").primary().disabled(cover.is_empty() && videos.is_empty()).clicked() {
            app.upload_cover_design.editor_open = !app.upload_cover_design.editor_open;
        }
        if !cover.is_empty() && ui.button("清除").ghost().clicked() {
            app.publish.upload_cover.clear();
            app.publish.upload_cover_cleared = true;
        }
        if (app.publish.upload_cover_cleared || !app.publish.upload_cover.is_empty())
            && ui.button("自动匹配").ghost().clicked()
        {
            app.publish.upload_cover.clear();
            app.publish.upload_cover_cleared = false;
        }
    });
    if choose {
        ui.show_file_dialog("publish.upload.cover", cpui::FileDialog::open_file()
            .filter("图片", &["png", "jpg", "jpeg", "webp"]));
    }
    if !app.upload_cover_design.editor_open || (cover.is_empty() && videos.is_empty()) {
        return;
    }

    let state = &mut app.upload_cover_design;
    let image_available = !cover.is_empty();
    let video_available = !videos.is_empty();
    if !image_available {
        state.source_kind = SourceKind::Frame;
    } else if !video_available {
        state.source_kind = SourceKind::Image;
    }
    if !videos.iter().any(|(path, _)| path == &state.video) {
        state.video = videos.first().map(|(path, _)| path.clone()).unwrap_or_default();
        state.second = 0;
    }
    if image_available && video_available {
        ui.select(
            &mut state.source_kind,
            &[(SourceKind::Image, "编辑当前封面"), (SourceKind::Frame, "视频截帧")],
        )
        .w(160.0);
    }
    if state.source_kind == SourceKind::Frame {
        ui.grid(180.0).w_fill().gap(8).children(|ui| {
            ui.field("截帧视频").children(|ui| {
                let choices: Vec<_> = videos.iter().map(|(path, label)| (path.clone(), label.as_str())).collect();
                if ui.select(&mut state.video, &choices).w_fill().changed() {
                    state.second = 0;
                }
            });
            ui.field("截帧位置（秒）").children(|ui| {
                ui.number_input(&mut state.second, 0..=604800).w_fill();
            });
        });
    }
    let working = app.async_rt.is_pending("publish.cover_design");
    let ready = app.snapshot.tools.available("ffmpeg");
    let mut ratio = app.publish.cover_ratio;
    let mut fit = app.publish.cover_fit;
    ui.flow().w_fill().gap(6).items_center().children(|ui| {
        if ui
            .select(&mut ratio, &[(0_usize, "16:9"), (1, "4:3")])
            .w(90.0)
            .changed()
        {
            app.publish.cover_ratio = ratio.min(1);
        }
        if ui
            .select(&mut fit, &[(0_usize, "居中裁切"), (1, "按比例留边")])
            .w(120.0)
            .changed()
        {
            app.publish.cover_fit = fit.min(1);
        }
        let state = &mut app.upload_cover_design;
        let spec = Spec {
            source: match state.source_kind {
                SourceKind::Image => Source::Image(cover),
                SourceKind::Frame => Source::Frame { video: state.video.clone(), second: state.second },
            },
            ratio: Ratio::from_index(ratio),
            fit: Fit::from_index(fit),
        };
        if ui
            .button(if working {
                "生成中…"
            } else {
                "生成封面预览"
            })
            .small()
            .outline()
            .disabled(working || !ready)
            .clicked()
        {
            let job = spec.clone();
            app.async_rt.spawn(
                app.backend.clone(),
                "publish.cover_design",
                false,
                None,
                move |backend| {
                    let tools = backend.resolved_tools();
                    job.render(tools.ffmpeg()?, backend.data_dir())
                        .map(Payload::Text)
                },
            );
            if app.async_rt.is_pending("publish.cover_design") {
                state.pending = Some(spec.clone());
                state.preview = None;
            }
        }
        if !ready {
            widgets::hint(ui, "生成封面预览需要本地 FFmpeg。");
        }
        if let Some((applied, path, bitmap)) = &state.preview {
            if *applied == spec {
                cover_image(ui, bitmap, "封面编辑预览");
                if ui.button("用作投稿封面").primary().small().clicked() {
                    app.publish.upload_cover = path.clone();
                    app.publish.upload_cover_cleared = false;
                    state.source_kind = SourceKind::Image;
                }
            }
        }
    });
}

fn show_thumbnail(app: &mut DesktopApp, ui: &mut Ui<'_>, cover: &str) {
    let state = &mut app.upload_cover_design;
    if cover.is_empty() {
        state.thumbnail = None;
        return;
    }
    if let Some((source, result)) = &state.thumbnail {
        if source == cover {
            match result {
                Ok(bitmap) => cover_image(ui, bitmap, "当前投稿封面"),
                Err(error) => widgets::hint(ui, error),
            }
            return;
        }
    }
    if !Path::new(cover).is_file() {
        return;
    }
    if !app.async_rt.is_pending("publish.cover_thumb") {
        let source = cover.to_owned();
        app.async_rt.spawn(app.backend.clone(), "publish.cover_thumb", true, None, move |backend| {
            let tools = backend.resolved_tools();
            let bitmap = thumbnail(&source, tools.ffmpeg().ok());
            Ok(Payload::UploadCoverThumb { source, bitmap })
        });
    }
    widgets::hint(ui, "正在读取封面预览…");
}

fn cover_image(ui: &mut Ui<'_>, bitmap: &Bitmap, alt: &str) {
    let (width, height) = bitmap.size();
    let scale = (254.0 / width as f32).min(142.0 / height as f32);
    ui.image(bitmap).size(width as f32 * scale, height as f32 * scale).alt(alt);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_filters_keep_the_requested_output_size() {
        let mut spec = Spec {
            source: Source::Image("same original.jpg".into()),
            ratio: Ratio::Wide,
            fit: Fit::Crop,
        };
        assert_eq!(
            spec.filter(),
            "scale=960:540:force_original_aspect_ratio=increase,crop=960:540,setsar=1"
        );
        spec.ratio = Ratio::Standard;
        spec.fit = Fit::Pad;
        assert_eq!(spec.filter(), "scale=960:720:force_original_aspect_ratio=decrease,pad=960:720:(ow-iw)/2:(oh-ih)/2,setsar=1");
    }

    #[test]
    fn cover_design_renders_local_png_without_touching_original() {
        let Some(ffmpeg) = std::env::var_os("BLLL_TEST_COVER_FFMPEG") else {
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "blll-cover-{}-{}", std::process::id(), chrono::Utc::now().timestamp_micros()
        ));
        std::fs::create_dir(&root).unwrap();
        let original = root.join("original image.png");
        let mut encoder = png::Encoder::new(std::fs::File::create(&original).unwrap(), 4, 8);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().unwrap().write_image_data(&[80; 96]).unwrap();
        let input_bytes = std::fs::read(&original).unwrap();
        for (ratio, fit, height) in [(Ratio::Wide, Fit::Crop, 540), (Ratio::Standard, Fit::Pad, 720)] {
            let spec = Spec {
                source: Source::Image(original.to_string_lossy().into_owned()),
                ratio,
                fit,
            };
            let output = spec.render(Path::new(&ffmpeg), &root).unwrap();
            let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&output).unwrap()));
            let reader = decoder.read_info().unwrap();
            assert_eq!((reader.info().width, reader.info().height), (960, height));
            assert_eq!(std::fs::read(&original).unwrap(), input_bytes);
        }
        let cover = thumbnail(&original.to_string_lossy(), Some(Path::new(&ffmpeg))).unwrap();
        assert!(cover.size().0 <= 224 && cover.size().1 <= 144);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cover_design_uses_the_selected_video_second() {
        let Some(ffmpeg) = std::env::var_os("BLLL_TEST_COVER_FFMPEG") else {
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "blll-cover-frame-{}-{}", std::process::id(), chrono::Utc::now().timestamp_micros()
        ));
        std::fs::create_dir(&root).unwrap();
        let video = root.join("red then blue.mkv");
        let generated = Command::new(&ffmpeg)
            .args([
                "-nostdin", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "color=c=red:s=32x24:r=1:d=1",
                "-f", "lavfi", "-i", "color=c=blue:s=32x24:r=1:d=1",
                "-filter_complex", "[0:v][1:v]concat=n=2:v=1:a=0",
                "-c:v", "ffv1",
            ])
            .arg(&video)
            .status().unwrap();
        assert!(generated.success());
        let video = video.to_string_lossy().into_owned();
        for (second, channel) in [(0, 0), (1, 2)] {
            let spec = Spec {
                source: Source::Frame { video: video.clone(), second },
                ratio: Ratio::Standard,
                fit: Fit::Crop,
            };
            let output = spec.render(Path::new(&ffmpeg), &root).unwrap();
            let frame = Bitmap::from_png(&std::fs::read(output).unwrap()).unwrap();
            assert_eq!(frame.size(), (960, 720));
            assert!(frame.rgba()[channel] > 200);
            assert!(frame.rgba()[2 - channel] < 30);
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
