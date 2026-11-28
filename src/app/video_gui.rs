//! Desktop window for obamifying videos (native only, uses ffmpeg via `video`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use egui::Color32;

use crate::app::video::{self, VideoMode, VideoOutcome, VideoSettings};

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "mkv", "webm", "avi", "m4v", "gif", "flv", "wmv", "mpg", "mpeg",
];

#[derive(Default)]
struct Shared {
    frame: Option<(u64, Option<u64>, u32, Vec<u8>)>,
    result: Option<Result<VideoOutcome, String>>,
}

struct Job {
    output: PathBuf,
    cancel: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    started: std::time::Instant,
    progress: (u64, Option<u64>),
    finished: Option<Result<VideoOutcome, String>>,
}

#[derive(Default)]
pub(crate) struct VideoGui {
    pub open: bool,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    settings: VideoSettings,
    job: Option<Job>,
    preview: Option<egui::TextureHandle>,
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

fn open_in_system(path: &Path) {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(path);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path);
        c
    };
    if let Err(e) = cmd.spawn() {
        log::warn!("failed to open {}: {e}", path.display());
    }
}

impl VideoGui {
    fn pick_input(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("choose video to obamify")
            .add_filter("video", VIDEO_EXTENSIONS)
            .add_filter("all files", &["*"])
            .pick_file()
        {
            self.output = Some(video::default_output_path(&path));
            self.input = Some(path);
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let (Some(input), Some(output)) = (self.input.clone(), self.output.clone()) else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(Shared::default()));
        let settings = self.settings.clone();
        std::thread::spawn({
            let cancel = cancel.clone();
            let shared = shared.clone();
            let output = output.clone();
            let ctx = ctx.clone();
            move || {
                let mut last_preview = std::time::Instant::now();
                let result = video::process_video(&input, &output, &settings, &cancel, |p| {
                    let mut s = shared.lock().unwrap();
                    let send_frame = s.frame.is_none()
                        || last_preview.elapsed() > std::time::Duration::from_millis(50);
                    if send_frame {
                        last_preview = std::time::Instant::now();
                        s.frame = Some((p.index, p.total, p.size, p.rgb.to_vec()));
                    } else if let Some(f) = &mut s.frame {
                        f.0 = p.index;
                    }
                    ctx.request_repaint();
                });
                shared.lock().unwrap().result = Some(result);
                ctx.request_repaint();
            }
        });
        self.preview = None;
        self.job = Some(Job {
            output,
            cancel,
            shared,
            started: std::time::Instant::now(),
            progress: (0, None),
            finished: None,
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(job) = &mut self.job else {
            return;
        };
        let mut shared = job.shared.lock().unwrap();
        if let Some((index, total, size, rgb)) = shared.frame.as_mut() {
            job.progress = (*index + 1, *total);
            if !rgb.is_empty() {
                let img = egui::ColorImage::from_rgb([*size as usize, *size as usize], rgb);
                rgb.clear();
                match &mut self.preview {
                    Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                    None => {
                        self.preview = Some(ctx.load_texture(
                            "video_preview",
                            img,
                            egui::TextureOptions::LINEAR,
                        ))
                    }
                }
            }
        }
        if let Some(result) = shared.result.take() {
            job.finished = Some(result);
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        self.poll(ctx);
        if !self.open {
            return;
        }
        let mut open = true;
        egui::Window::new("obamify video")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .max_width(420.0)
            .show(ctx, |ui| {
                if self.job.is_some() {
                    self.job_ui(ui);
                } else {
                    self.settings_ui(ui, ctx);
                }
            });
        if !open {
            if let Some(job) = &self.job {
                job.cancel.store(true, Ordering::Relaxed);
            }
            self.open = false;
            self.job = None;
        }
    }

    fn job_ui(&mut self, ui: &mut egui::Ui) {
        let Some(job) = &self.job else {
            return;
        };
        if let Some(tex) = &self.preview {
            ui.add(egui::Image::new(tex).max_size(egui::vec2(360.0, 360.0)));
        }
        let (done, total) = job.progress;
        let elapsed = job.started.elapsed().as_secs_f32();
        let fps = done as f32 / elapsed.max(0.001);
        let mut close = false;
        match &job.finished {
            None => {
                let text = match total {
                    Some(t) if t > 0 => {
                        let eta = t.saturating_sub(done) as f32 / fps.max(0.001);
                        format!("frame {done}/{t} ({fps:.1} fps, ~{eta:.0}s left)")
                    }
                    _ => format!("frame {done} ({fps:.1} fps)"),
                };
                let frac = total.map_or(0.0, |t| done as f32 / t.max(1) as f32);
                ui.add(egui::ProgressBar::new(frac.min(1.0)).text(text));
                if ui.button("cancel").clicked() {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            Some(Ok(VideoOutcome::Done)) => {
                ui.label(format!(
                    "saved {} ({done} frames in {elapsed:.1}s)",
                    file_name(&job.output)
                ));
                ui.horizontal(|ui| {
                    if ui.button("open video").clicked() {
                        open_in_system(&job.output);
                    }
                    if let Some(dir) = job.output.parent() {
                        if ui.button("show folder").clicked() {
                            open_in_system(dir);
                        }
                    }
                    if ui.button("back").clicked() {
                        close = true;
                    }
                });
            }
            Some(Ok(VideoOutcome::Cancelled)) => {
                ui.label("cancelled");
                close = ui.button("back").clicked();
            }
            Some(Err(e)) => {
                ui.colored_label(Color32::LIGHT_RED, format!("error: {e}"));
                close = ui.button("back").clicked();
            }
        }
        if close {
            self.job = None;
        }
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if ui.button("choose video").clicked() {
                self.pick_input();
            }
            match &self.input {
                Some(p) => ui.label(file_name(p)),
                None => ui.weak("no video selected"),
            };
        });
        ui.horizontal(|ui| {
            let enabled = self.input.is_some();
            if ui
                .add_enabled(enabled, egui::Button::new("save as"))
                .clicked()
            {
                let mut dialog = rfd::FileDialog::new()
                    .add_filter("mp4", &["mp4"])
                    .add_filter("webm", &["webm"])
                    .add_filter("mov", &["mov"])
                    .add_filter("gif", &["gif"]);
                if let Some(out) = &self.output {
                    if let Some(dir) = out.parent() {
                        dialog = dialog.set_directory(dir);
                    }
                    dialog = dialog.set_file_name(file_name(out));
                }
                if let Some(path) = dialog.save_file() {
                    self.output = Some(path);
                }
            }
            if let Some(p) = &self.output {
                ui.label(file_name(p));
            }
        });
        ui.separator();

        let s = &mut self.settings;
        ui.horizontal(|ui| {
            ui.label("mode:");
            ui.selectable_value(&mut s.mode, VideoMode::Frames, "every frame")
                .on_hover_text("obamify every frame of the video");
            ui.selectable_value(&mut s.mode, VideoMode::Mosh, "datamosh")
                .on_hover_text("pixels constantly fly towards obama, leaving trails");
        });
        egui::Grid::new("video_settings")
            .num_columns(2)
            .show(ui, |ui| {
                ui.label("resolution");
                ui.add(egui::Slider::new(&mut s.resolution, 32..=256))
                    .on_hover_text("cells per side, higher is sharper but slower");
                ui.end_row();
                ui.label("output size");
                ui.add(egui::Slider::new(&mut s.output_size, 128..=1080).suffix("px"));
                ui.end_row();
                ui.label("proximity");
                ui.add(egui::Slider::new(&mut s.proximity_importance, 0..=50))
                    .on_hover_text("how much pixels prefer to stay near where they started");
                ui.end_row();
                ui.label("effort");
                ui.add(egui::Slider::new(&mut s.effort, 0.1..=4.0))
                    .on_hover_text("work per frame, higher is more accurate but slower");
                ui.end_row();
                match s.mode {
                    VideoMode::Frames => {
                        ui.label("blend");
                        ui.add(egui::Slider::new(&mut s.blend, 0.0..=1.0))
                            .on_hover_text("how far each frame is transformed");
                        ui.end_row();
                    }
                    VideoMode::Mosh => {
                        ui.label("pull");
                        ui.add(egui::Slider::new(&mut s.pull, 0.01..=2.0).logarithmic(true))
                            .on_hover_text("how hard pixels are pulled towards obama");
                        ui.end_row();
                        ui.label("speed");
                        ui.add(egui::Slider::new(&mut s.speed, 0.1..=4.0));
                        ui.end_row();
                        ui.label("colour refresh");
                        ui.add(egui::Slider::new(&mut s.color_refresh, 0.01..=1.0))
                            .on_hover_text("lower keeps old colours around for longer trails");
                        ui.end_row();
                        ui.label("recover");
                        ui.add(egui::Slider::new(&mut s.recover, 0.0..=0.2))
                            .on_hover_text("pull back towards the original frame");
                        ui.end_row();
                        ui.label("reassign every");
                        ui.add(egui::Slider::new(&mut s.reassign_seconds, 0.0..=5.0).suffix("s"))
                            .on_hover_text("0 = recompute destinations every frame");
                        ui.end_row();
                        ui.label("cycle");
                        ui.add(egui::Slider::new(&mut s.cycle_seconds, 0.0..=10.0).suffix("s"))
                            .on_hover_text(
                                "alternate between becoming obama and going back (0 = off)",
                            );
                        ui.end_row();
                    }
                }
            });
        ui.horizontal(|ui| {
            ui.checkbox(&mut s.keep_audio, "keep audio");
            let mut limit = s.max_seconds.is_some();
            ui.checkbox(&mut limit, "limit length");
            if limit {
                let mut secs = s.max_seconds.unwrap_or(10.0);
                ui.add(
                    egui::DragValue::new(&mut secs)
                        .range(0.1..=3600.0)
                        .suffix("s"),
                );
                s.max_seconds = Some(secs);
            } else {
                s.max_seconds = None;
            }
        });
        ui.horizontal(|ui| {
            if ui.button("custom target").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("image", &["png", "jpg", "jpeg", "webp", "bmp", "gif"])
                    .pick_file()
                {
                    s.target = Some(path);
                }
            }
            match &s.target {
                Some(p) => {
                    ui.label(file_name(p));
                    if ui.small_button("x").clicked() {
                        s.target = None;
                    }
                }
                None => {
                    ui.weak("obama");
                }
            }
        });
        ui.weak("requires ffmpeg on your PATH");
        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.input.is_some(), egui::Button::new("obamify!"))
                .clicked()
            {
                self.start(ctx);
            }
            if ui.button("reset settings").clicked() {
                self.settings = VideoSettings::default();
            }
        });
    }
}
