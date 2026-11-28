//! Native-only video obamification: decodes a video with ffmpeg, rearranges the
//! pixels of every frame into obama and encodes the result again.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::app::SeedPos;
use crate::app::calculate::heuristic;
use crate::app::calculate::util::GenerationSettings;

/// Coordinate space of the morph simulation (matches the app's default render size,
/// so the cell physics move at the same speed as in the app).
const SIM_SPACE: u32 = 2048;
const MOSH_DAMPING: f32 = 0.85;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum VideoMode {
    /// Rearrange the pixels of every frame into obama.
    Frames,
    /// Pixels keep flying towards obama while the video plays, carrying stale colours.
    Mosh,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VideoSettings {
    pub mode: VideoMode,
    /// Number of cells per side.
    pub resolution: u32,
    /// Output video width and height in pixels.
    pub output_size: u32,
    pub proximity_importance: i64,
    /// Multiplier for the amount of work spent per frame on the pixel assignment.
    pub effort: f32,
    /// Frames mode: 0 = original video, 1 = fully obamified.
    pub blend: f32,
    /// Mosh mode: how hard pixels are pulled towards obama.
    pub pull: f32,
    /// Mosh mode: fraction of the way back to its original place a pixel is pulled each frame.
    pub recover: f32,
    /// Mosh mode: how much of the new frame's colour is mixed into each pixel per frame
    /// (1 = always fresh, lower = smeared datamosh trails).
    pub color_refresh: f32,
    /// Mosh mode: simulation speed (1 = same speed as the app's animation).
    pub speed: f32,
    /// Mosh mode: recompute where each pixel should go every this many seconds
    /// (0 = every frame). In between, pixels keep flying towards stale destinations.
    pub reassign_seconds: f32,
    /// Mosh mode: alternate between becoming obama and falling back to the video every
    /// this many seconds (0 = never fall back).
    pub cycle_seconds: f32,
    /// Only process the first N seconds.
    pub max_seconds: Option<f32>,
    pub keep_audio: bool,
    /// Custom target image (defaults to obama).
    pub target: Option<PathBuf>,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            mode: VideoMode::Frames,
            resolution: 128,
            output_size: 512,
            proximity_importance: 13,
            effort: 1.0,
            blend: 1.0,
            pull: 0.3,
            recover: 0.0,
            color_refresh: 0.35,
            speed: 1.0,
            reassign_seconds: 0.0,
            cycle_seconds: 0.0,
            max_seconds: None,
            keep_audio: true,
            target: None,
        }
    }
}

pub enum VideoOutcome {
    Done,
    Cancelled,
}

pub struct FrameProgress<'a> {
    pub index: u64,
    pub total: Option<u64>,
    pub size: u32,
    pub rgb: &'a [u8],
}

type Rgb = (u8, u8, u8);

struct ProbeInfo {
    fps: String,
    fps_f: f64,
    total_frames: Option<u64>,
}

fn parse_rate(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/').unwrap_or((s, "1"));
    let (n, d) = (n.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?);
    (n > 0.0 && d > 0.0).then(|| n / d)
}

fn ffmpeg_missing(tool: &str, e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("{tool} not found, install ffmpeg and make sure it is on your PATH")
    } else {
        format!("failed to run {tool}: {e}")
    }
}

fn probe(input: &Path) -> Result<ProbeInfo, String> {
    let out = ff_command("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .arg("stream=avg_frame_rate,r_frame_rate,nb_frames:format=duration")
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(input)
        .output()
        .map_err(|e| ffmpeg_missing("ffprobe", e))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(str::trim)
    };
    let (fps, fps_f) = ["avg_frame_rate", "r_frame_rate"]
        .iter()
        .filter_map(|k| get(k))
        .find_map(|r| parse_rate(r).map(|f| (r.to_string(), f)))
        .ok_or("no video stream found")?;
    let total_frames = get("nb_frames")
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .or_else(|| {
            get("duration")
                .and_then(|d| d.parse::<f64>().ok())
                .map(|d| (d * fps_f).round() as u64)
        });
    Ok(ProbeInfo {
        fps,
        fps_f,
        total_frames,
    })
}

/// Spawns ffmpeg tools without flashing a console window on Windows.
fn ff_command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn spawn_decoder(
    input: &Path,
    resolution: u32,
    fps: &str,
    max_seconds: Option<f32>,
) -> Result<Child, String> {
    let mut cmd = ff_command("ffmpeg");
    cmd.args(["-v", "error", "-nostdin"]);
    if let Some(secs) = max_seconds {
        cmd.args(["-t", &secs.to_string()]);
    }
    cmd.arg("-i")
        .arg(input)
        .args(["-map", "0:v:0", "-vf"])
        .arg(format!(
            "fps={fps},crop='min(iw,ih)':'min(iw,ih)',scale={resolution}:{resolution}:flags=area"
        ))
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.spawn().map_err(|e| ffmpeg_missing("ffmpeg", e))
}

fn spawn_encoder(
    input: &Path,
    output: &Path,
    size: u32,
    fps: &str,
    keep_audio: bool,
) -> Result<Child, String> {
    let ext = output
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let keep_audio = keep_audio && ext != "gif";

    let mut cmd = ff_command("ffmpeg");
    cmd.args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24"])
        .args([
            "-s",
            &format!("{size}x{size}"),
            "-framerate",
            fps,
            "-i",
            "-",
        ]);
    if keep_audio {
        cmd.arg("-i")
            .arg(input)
            .args(["-map", "0:v", "-map", "1:a?", "-af", "apad", "-shortest"]);
    }
    match ext.as_str() {
        "gif" => {
            cmd.args([
                "-vf",
                "split[a][b];[a]palettegen=stats_mode=single[p];[b][p]paletteuse=new=1",
            ]);
        }
        "webm" => {
            cmd.args(["-c:v", "libvpx-vp9", "-crf", "30", "-b:v", "0"])
                .args(["-pix_fmt", "yuv420p", "-c:a", "libopus"]);
        }
        _ => {
            cmd.args(["-c:v", "libx264", "-preset", "medium", "-crf", "18"])
                .args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k"]);
            if ext == "mp4" || ext == "mov" {
                cmd.args(["-movflags", "+faststart"]);
            }
        }
    }
    cmd.arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd.spawn().map_err(|e| ffmpeg_missing("ffmpeg", e))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Temporary file next to `output` (same extension, so ffmpeg picks the same format).
fn partial_path(output: &Path) -> PathBuf {
    let name = output
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    (0..)
        .map(|n| output.with_file_name(format!(".obamify-partial-{pid}-{id}-{n}-{name}")))
        .find(|p| !p.exists())
        .unwrap()
}

fn collect_stderr(child: &mut Child) -> std::thread::JoinHandle<String> {
    let stderr = child.stderr.take();
    std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut s);
        }
        s
    })
}

/// Warm-started version of the genetic swap algorithm: every frame starts from the
/// previous frame's assignment, which keeps the result temporally coherent and fast.
struct Assigner {
    sidelen: usize,
    target: Vec<Rgb>,
    weights: Vec<i64>,
    proximity: i64,
    /// target index -> source index
    assign: Vec<usize>,
    h: Vec<i64>,
    seed: u64,
    first: bool,
}

#[derive(Clone, Copy)]
struct SharedMut {
    assign: *mut usize,
    h: *mut i64,
}
// Safety: `Assigner::generation` only lets tiles whose touched regions are disjoint run
// concurrently.
unsafe impl Send for SharedMut {}
unsafe impl Sync for SharedMut {}

#[inline(always)]
fn swap_cost(
    s: usize,
    target: &[Rgb],
    weights: &[i64],
    proximity: i64,
    pixels: &[Rgb],
    src: usize,
    tgt: usize,
) -> i64 {
    heuristic(
        ((src % s) as u16, (src / s) as u16),
        ((tgt % s) as u16, (tgt / s) as u16),
        pixels[src],
        target[tgt],
        weights[tgt],
        proximity,
    )
}

impl Assigner {
    fn new(target: Vec<Rgb>, weights: Vec<i64>, sidelen: usize, proximity: i64) -> Self {
        let n = sidelen * sidelen;
        Self {
            sidelen,
            target,
            weights,
            proximity,
            assign: (0..n).collect(),
            h: vec![0; n],
            seed: 12345,
            first: true,
        }
    }

    fn solve(&mut self, pixels: &[Rgb], effort: f32, cancel: &AtomicBool) {
        let s = self.sidelen;
        let n = s * s;
        for t in 0..n {
            self.h[t] = swap_cost(
                s,
                &self.target,
                &self.weights,
                self.proximity,
                pixels,
                self.assign[t],
                t,
            );
        }
        let first = std::mem::replace(&mut self.first, false);
        let (mut max_dist, decay, swaps_per_pixel) = if first {
            (s as f32, 0.95, 128.0)
        } else {
            ((s / 8).max(4) as f32, 0.8, 32.0)
        };
        let swaps = ((swaps_per_pixel * effort.max(0.01)) as usize * n).max(n);

        for generation in 0.. {
            let swaps_made = self.generation(pixels, max_dist as usize, swaps);
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let at_floor = max_dist < 4.0;
            if at_floor && (!first || swaps_made < 10 || generation > 2000) {
                return;
            }
            max_dist = (max_dist * decay).max(2.0);
        }
    }

    /// One generation of random swaps between pixels at most `md` apart. The grid is split
    /// into tiles of side > 2 * md processed in 4 checkerboard phases, so tiles running in
    /// parallel never touch the same pixels.
    fn generation(&mut self, pixels: &[Rgb], md: usize, swaps: usize) -> usize {
        let Self {
            sidelen: s,
            target,
            weights,
            proximity,
            assign,
            h,
            seed,
            ..
        } = self;
        let (s, proximity) = (*s, *proximity);
        let n = s * s;
        *seed = seed.wrapping_add(1);
        let seed = *seed;
        let shared = SharedMut {
            assign: assign.as_mut_ptr(),
            h: h.as_mut_ptr(),
        };
        let tile = (2 * md + 1).max(8);
        let tiles = s.div_ceil(tile);
        let md = md as i64;

        let mut swaps_made = 0;
        for phase in 0..4 {
            let jobs: Vec<(usize, usize)> = (phase / 2..tiles)
                .step_by(2)
                .flat_map(|ty| (phase % 2..tiles).step_by(2).map(move |tx| (tx, ty)))
                .collect();
            swaps_made += jobs
                .par_iter()
                .map(|&(tx, ty)| {
                    // capture the Sync wrapper as a whole, not its raw pointer fields
                    #[allow(clippy::redundant_locals)]
                    let shared = shared;
                    let (x0, y0) = (tx * tile, ty * tile);
                    let (w, hgt) = ((x0 + tile).min(s) - x0, (y0 + tile).min(s) - y0);
                    let count = swaps * w * hgt / n;
                    let mut rng = frand::Rand::with_seed(
                        seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                            ^ ((phase * tiles * tiles + ty * tiles + tx) as u64),
                    );
                    let mut made = 0;
                    for _ in 0..count {
                        let ax = x0 + rng.gen_range(0..w as u32) as usize;
                        let ay = y0 + rng.gen_range(0..hgt as u32) as usize;
                        let dx = rng.gen_range(0..(2 * md + 1) as u32) as i64 - md;
                        let dy = rng.gen_range(0..(2 * md + 1) as u32) as i64 - md;
                        let bx = (ax as i64 + dx).clamp(0, s as i64 - 1) as usize;
                        let by = (ay as i64 + dy).clamp(0, s as i64 - 1) as usize;
                        let (a, b) = (ay * s + ax, by * s + bx);
                        if a == b {
                            continue;
                        }
                        // Safety: a and b lie within this tile expanded by md, which no
                        // other tile of this phase touches.
                        unsafe {
                            let (sa, sb) = (*shared.assign.add(a), *shared.assign.add(b));
                            let a_on_b = swap_cost(s, target, weights, proximity, pixels, sa, b);
                            let b_on_a = swap_cost(s, target, weights, proximity, pixels, sb, a);
                            let (ha, hb) = (*shared.h.add(a), *shared.h.add(b));
                            if (ha - b_on_a) + (hb - a_on_b) > 0 {
                                *shared.assign.add(a) = sb;
                                *shared.assign.add(b) = sa;
                                *shared.h.add(a) = b_on_a;
                                *shared.h.add(b) = a_on_b;
                                made += 1;
                            }
                        }
                    }
                    made
                })
                .sum::<usize>();
        }
        swaps_made
    }
}

/// CPU voronoi renderer: every output pixel takes the colour of the closest cell.
struct Renderer {
    out: u32,
    space: f32,
    bins: usize,
    bin_start: Vec<u32>,
    bin_items: Vec<u32>,
}

impl Renderer {
    fn new(out: u32, space: f32, cells: usize) -> Self {
        let bins = (cells as f32).sqrt().ceil().max(1.0) as usize;
        Self {
            out,
            space,
            bins,
            bin_start: vec![0; bins * bins + 1],
            bin_items: vec![0; cells],
        }
    }

    fn bin_of(&self, x: f32, y: f32) -> (usize, usize) {
        let scale = self.bins as f32 / self.space;
        let bx = ((x * scale) as i64).clamp(0, self.bins as i64 - 1) as usize;
        let by = ((y * scale) as i64).clamp(0, self.bins as i64 - 1) as usize;
        (bx, by)
    }

    fn render(&mut self, positions: &[SeedPos], colors: &[[u8; 3]], buf: &mut [u8]) {
        let bins = self.bins;
        let mut counts = vec![0u32; bins * bins + 1];
        let cell_bins: Vec<usize> = positions
            .iter()
            .map(|p| {
                let (bx, by) = self.bin_of(p.xy[0], p.xy[1]);
                by * bins + bx
            })
            .collect();
        for &b in &cell_bins {
            counts[b + 1] += 1;
        }
        for i in 1..counts.len() {
            counts[i] += counts[i - 1];
        }
        self.bin_start.copy_from_slice(&counts);
        let mut fill = counts;
        for (i, &b) in cell_bins.iter().enumerate() {
            self.bin_items[fill[b] as usize] = i as u32;
            fill[b] += 1;
        }

        let this = &*self;
        let out = this.out as usize;
        let px_scale = this.space / this.out as f32;
        let bin_size = this.space / bins as f32;
        buf.par_chunks_mut(out * 3)
            .enumerate()
            .for_each(|(y, row)| {
                let py = (y as f32 + 0.5) * px_scale;
                for x in 0..out {
                    let px = (x as f32 + 0.5) * px_scale;
                    let (bx, by) = this.bin_of(px, py);
                    let (bx, by) = (bx as i64, by as i64);
                    let mut best = (u32::MAX, f32::INFINITY);
                    let visit = |best: &mut (u32, f32), cx: i64, cy: i64| {
                        if cx < 0 || cy < 0 || cx >= bins as i64 || cy >= bins as i64 {
                            return;
                        }
                        let b = cy as usize * bins + cx as usize;
                        for &i in &this.bin_items
                            [this.bin_start[b] as usize..this.bin_start[b + 1] as usize]
                        {
                            let p = positions[i as usize].xy;
                            let d = (p[0] - px).powi(2) + (p[1] - py).powi(2);
                            if d < best.1 {
                                *best = (i, d);
                            }
                        }
                    };
                    for r in 0..=bins as i64 {
                        if r == 0 {
                            visit(&mut best, bx, by);
                        } else {
                            for d in -r..=r {
                                visit(&mut best, bx + d, by - r);
                                visit(&mut best, bx + d, by + r);
                            }
                            for d in (-r + 1)..r {
                                visit(&mut best, bx - r, by + d);
                                visit(&mut best, bx + r, by + d);
                            }
                        }
                        if best.0 != u32::MAX && best.1.sqrt() <= r as f32 * bin_size {
                            break;
                        }
                    }
                    let best = best.0;
                    if best != u32::MAX {
                        row[x * 3..x * 3 + 3].copy_from_slice(&colors[best as usize]);
                    }
                }
            });
    }
}

fn read_frame(stdout: &mut ChildStdout, buf: &mut [u8]) -> Result<bool, String> {
    let mut filled = 0;
    while filled < buf.len() {
        match stdout.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("failed to read decoded frame: {e}")),
        }
    }
    Ok(true)
}

fn home_pos(i: usize, sidelen: usize, pixel: f32) -> [f32; 2] {
    [
        ((i % sidelen) as f32 + 0.5) * pixel,
        ((i / sidelen) as f32 + 0.5) * pixel,
    ]
}

fn load_target(settings: &VideoSettings) -> Result<(Vec<Rgb>, Vec<i64>), String> {
    let mut gen_settings = GenerationSettings::default(uuid::Uuid::new_v4(), "video".into());
    gen_settings.sidelen = settings.resolution;
    gen_settings.proximity_importance = settings.proximity_importance;
    if let Some(path) = &settings.target {
        let img = image::open(path)
            .map_err(|e| format!("failed to load target image: {e}"))?
            .to_rgb8();
        gen_settings.set_raw_target(img);
    }
    let (target, weights) = gen_settings.get_target().map_err(|e| e.to_string())?;
    Ok((
        target.pixels().map(|p| (p[0], p[1], p[2])).collect(),
        weights,
    ))
}

pub fn process_video(
    input: &Path,
    output: &Path,
    settings: &VideoSettings,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&FrameProgress<'_>),
) -> Result<VideoOutcome, String> {
    let res = settings.resolution.clamp(8, 512);
    let out_size = (settings.output_size.clamp(16, 4096) / 2) * 2;
    let n = (res * res) as usize;
    let settings = &VideoSettings {
        resolution: res,
        output_size: out_size,
        ..settings.clone()
    };

    let info = probe(input)?;
    let total = match (info.total_frames, settings.max_seconds) {
        (Some(t), Some(s)) => Some(t.min((s as f64 * info.fps_f).ceil() as u64)),
        (None, Some(s)) => Some((s as f64 * info.fps_f).ceil() as u64),
        (t, None) => t,
    };
    let (target, weights) = load_target(settings)?;

    if same_file(input, output) {
        return Err("output file must be different from the input file".into());
    }
    let partial = partial_path(output);

    let mut decoder = spawn_decoder(input, res, &info.fps, settings.max_seconds)?;
    let decoder_err = collect_stderr(&mut decoder);
    let mut encoder = spawn_encoder(input, &partial, out_size, &info.fps, settings.keep_audio)?;
    let encoder_err = collect_stderr(&mut encoder);
    let mut dec_out = decoder.stdout.take().unwrap();
    let mut enc_in: Option<ChildStdin> = encoder.stdin.take();

    let result = run_frames(
        settings,
        info.fps_f,
        total,
        n,
        target,
        weights,
        &mut dec_out,
        enc_in.as_mut().unwrap(),
        cancel,
        &mut progress,
    );
    drop(enc_in);
    drop(dec_out);

    if !matches!(result, Ok(VideoOutcome::Done)) {
        let _ = decoder.kill();
        let _ = encoder.kill();
    }
    let dec_status = decoder.wait();
    let enc_status = encoder.wait();
    let dec_err = decoder_err.join().unwrap_or_default();
    let enc_err = encoder_err.join().unwrap_or_default();

    match result {
        Ok(VideoOutcome::Done) => {
            if !dec_status.map(|s| s.success()).unwrap_or(false) {
                return Err(format!("ffmpeg decoding failed: {}", dec_err.trim()));
            }
            if !enc_status.map(|s| s.success()).unwrap_or(false) {
                let _ = std::fs::remove_file(&partial);
                return Err(format!("ffmpeg encoding failed: {}", enc_err.trim()));
            }
            std::fs::rename(&partial, output).map_err(|e| {
                let _ = std::fs::remove_file(&partial);
                format!("failed to save {}: {e}", output.display())
            })?;
            Ok(VideoOutcome::Done)
        }
        Ok(VideoOutcome::Cancelled) => {
            let _ = std::fs::remove_file(&partial);
            Ok(VideoOutcome::Cancelled)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            let detail = [dec_err.trim(), enc_err.trim()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            Err(if detail.is_empty() {
                e
            } else {
                format!("{e}\n{detail}")
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_frames(
    settings: &VideoSettings,
    fps: f64,
    total: Option<u64>,
    n: usize,
    target: Vec<Rgb>,
    weights: Vec<i64>,
    dec_out: &mut ChildStdout,
    enc_in: &mut ChildStdin,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(&FrameProgress<'_>),
) -> Result<VideoOutcome, String> {
    let res = settings.resolution as usize;
    let out_size = settings.output_size;
    let pixel = SIM_SPACE as f32 / res as f32;

    let mut assigner = Assigner::new(target, weights, res, settings.proximity_importance);
    let mut renderer = Renderer::new(out_size, SIM_SPACE as f32, n);
    let mut raw = vec![0u8; n * 3];
    let mut pixels: Vec<Rgb> = vec![(0, 0, 0); n];
    let mut out_buf = vec![0u8; (out_size * out_size * 3) as usize];
    let mut positions = vec![SeedPos { xy: [0.0, 0.0] }; n];
    let mut colors = vec![[0u8; 3]; n];
    let mut mosh_colors = vec![[0f32; 3]; n];
    let mut mosh_init = false;
    let mut dests = vec![[0f32; 2]; n];
    let mut velocities = vec![[0f32; 2]; n];
    let reassign_frames = (settings.reassign_seconds as f64 * fps).round() as u64;
    let cycle_frames = (settings.cycle_seconds as f64 * fps / 2.0).round() as u64;

    let mut index = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(VideoOutcome::Cancelled);
        }
        if !read_frame(dec_out, &mut raw)? {
            break;
        }
        for (p, c) in pixels.iter_mut().zip(raw.chunks_exact(3)) {
            *p = (c[0], c[1], c[2]);
        }

        let reassign = match settings.mode {
            VideoMode::Frames => true,
            VideoMode::Mosh => index == 0 || reassign_frames == 0 || index % reassign_frames == 0,
        };
        if reassign {
            assigner.solve(&pixels, settings.effort, cancel);
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(VideoOutcome::Cancelled);
        }

        match settings.mode {
            VideoMode::Frames => {
                let t = settings.blend.clamp(0.0, 1.0);
                for (tgt, &src) in assigner.assign.iter().enumerate() {
                    let from = home_pos(src, res, pixel);
                    let to = home_pos(tgt, res, pixel);
                    positions[src].xy = [
                        from[0] + (to[0] - from[0]) * t,
                        from[1] + (to[1] - from[1]) * t,
                    ];
                }
                for (c, p) in colors.iter_mut().zip(&pixels) {
                    *c = [p.0, p.1, p.2];
                }
            }
            VideoMode::Mosh => {
                let falling_back = cycle_frames > 0 && (index / cycle_frames) % 2 == 1;
                let phase_start = cycle_frames > 0 && index > 0 && index % cycle_frames == 0;
                let assignments: Vec<usize> = if falling_back {
                    (0..n).collect()
                } else {
                    assigner.assign.clone()
                };
                if !mosh_init {
                    mosh_init = true;
                    for (i, p) in positions.iter_mut().enumerate() {
                        p.xy = home_pos(i, res, pixel);
                    }
                    for (c, p) in mosh_colors.iter_mut().zip(&pixels) {
                        *c = [p.0 as f32, p.1 as f32, p.2 as f32];
                    }
                }
                if reassign || phase_start {
                    for (dst, &src) in assignments.iter().enumerate() {
                        dests[src] = home_pos(dst, res, pixel);
                    }
                }

                let refresh = settings.color_refresh.clamp(0.0, 1.0);
                for ((c, p), out) in mosh_colors.iter_mut().zip(&pixels).zip(&mut colors) {
                    let fresh = [p.0 as f32, p.1 as f32, p.2 as f32];
                    for k in 0..3 {
                        c[k] += (fresh[k] - c[k]) * refresh;
                        out[k] = c[k].round() as u8;
                    }
                }

                let steps = ((settings.speed * 60.0) as f64 / fps).round().max(1.0) as u32;
                let k = settings.pull.max(0.0) * 0.1;
                let recover = settings.recover.clamp(0.0, 1.0) / steps as f32;
                for _ in 0..steps {
                    positions
                        .par_iter_mut()
                        .zip(velocities.par_iter_mut())
                        .zip(dests.par_iter())
                        .enumerate()
                        .for_each(|(i, ((p, v), d))| {
                            for a in 0..2 {
                                v[a] = v[a] * MOSH_DAMPING + (d[a] - p.xy[a]) * k;
                                p.xy[a] += v[a];
                            }
                            if recover > 0.0 {
                                let home = home_pos(i, res, pixel);
                                for (x, h) in p.xy.iter_mut().zip(home) {
                                    *x += (h - *x) * recover;
                                }
                            }
                        });
                }
            }
        }

        renderer.render(&positions, &colors, &mut out_buf);
        enc_in
            .write_all(&out_buf)
            .map_err(|e| format!("failed to write frame to ffmpeg: {e}"))?;

        progress(&FrameProgress {
            index,
            total,
            size: out_size,
            rgb: &out_buf,
        });
        index += 1;
    }

    if index == 0 {
        return Err("no frames could be decoded from the video".into());
    }
    Ok(VideoOutcome::Done)
}

const CLI_USAGE: &str = "\
usage: obamify video <input> [options]

options:
  -o, --output <file>       output file (default: <input>_obamified.mp4)
  -m, --mode <frames|mosh>  frames: obamify every frame
                            mosh: pixels constantly fly towards obama (datamosh)
  -r, --resolution <n>      cells per side (default 128)
  -s, --size <px>           output width/height (default 512)
  -p, --proximity <n>       proximity importance (default 13)
  -e, --effort <x>          work per frame multiplier (default 1.0)
  -t, --target <image>      custom target image instead of obama
      --blend <0..1>        frames: how far along the transformation (default 1.0)
      --pull <x>            mosh: pull towards obama (default 0.3)
      --recover <0..1>      mosh: pull back towards the video per frame (default 0)
      --refresh <0..1>      mosh: new colour mixed in per frame (default 0.35)
      --speed <x>           mosh: simulation speed (default 1.0)
      --reassign <secs>     mosh: recompute destinations every <secs> (default 0 = every frame)
      --cycle <secs>        mosh: alternate obama / video every <secs> (default 0 = off)
      --seconds <secs>      only process the first <secs> seconds
      --no-audio            drop the audio track
";

fn parse_cli(args: &[String]) -> Result<(PathBuf, PathBuf, VideoSettings), String> {
    let mut settings = VideoSettings::default();
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        fn num<T: std::str::FromStr>(name: &str, v: String) -> Result<T, String> {
            v.parse()
                .map_err(|_| format!("invalid value for {name}: {v}"))
        }
        match arg.as_str() {
            "-h" | "--help" => return Err(String::new()),
            "-o" | "--output" => output = Some(value(arg)?.into()),
            "-m" | "--mode" => {
                settings.mode = match value(arg)?.as_str() {
                    "frames" => VideoMode::Frames,
                    "mosh" | "datamosh" => VideoMode::Mosh,
                    m => return Err(format!("unknown mode: {m}")),
                }
            }
            "-r" | "--resolution" => settings.resolution = num(arg, value(arg)?)?,
            "-s" | "--size" => settings.output_size = num(arg, value(arg)?)?,
            "-p" | "--proximity" => settings.proximity_importance = num(arg, value(arg)?)?,
            "-e" | "--effort" => settings.effort = num(arg, value(arg)?)?,
            "-t" | "--target" => settings.target = Some(value(arg)?.into()),
            "--blend" => settings.blend = num(arg, value(arg)?)?,
            "--pull" => settings.pull = num(arg, value(arg)?)?,
            "--recover" => settings.recover = num(arg, value(arg)?)?,
            "--refresh" => settings.color_refresh = num(arg, value(arg)?)?,
            "--speed" => settings.speed = num(arg, value(arg)?)?,
            "--reassign" => settings.reassign_seconds = num(arg, value(arg)?)?,
            "--cycle" => settings.cycle_seconds = num(arg, value(arg)?)?,
            "--seconds" => settings.max_seconds = Some(num(arg, value(arg)?)?),
            "--no-audio" => settings.keep_audio = false,
            a if a.starts_with('-') => return Err(format!("unknown option: {a}")),
            a => {
                if input.replace(a.into()).is_some() {
                    return Err("only one input file can be given".into());
                }
            }
        }
    }
    let input = input.ok_or("missing input file")?;
    let output = output.unwrap_or_else(|| default_output_path(&input));
    Ok((input, output, settings))
}

pub fn default_output_path(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".into());
    input.with_file_name(format!("{stem}_obamified.mp4"))
}

/// Entry point for `obamify video ...`. Returns the process exit code.
pub fn cli_main(args: &[String]) -> i32 {
    let (input, output, settings) = match parse_cli(args) {
        Ok(v) => v,
        Err(e) => {
            if e.is_empty() {
                print!("{CLI_USAGE}");
                return 0;
            }
            eprintln!("error: {e}\n\n{CLI_USAGE}");
            return 2;
        }
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let start = std::time::Instant::now();
    let result = process_video(&input, &output, &settings, &cancel, |p| {
        let done = p.index + 1;
        let elapsed = start.elapsed().as_secs_f64();
        let fps = done as f64 / elapsed.max(1e-6);
        match p.total {
            Some(total) => {
                let eta = total.saturating_sub(done) as f64 / fps.max(1e-6);
                eprint!("\rframe {done}/{total} ({fps:.1} fps, eta {eta:.0}s)   ");
            }
            None => eprint!("\rframe {done} ({fps:.1} fps)   "),
        }
    });
    eprintln!();
    match result {
        Ok(_) => {
            eprintln!(
                "saved {} in {:.1}s",
                output.display(),
                start.elapsed().as_secs_f64()
            );
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_cli() {
        let (input, output, s) = parse_cli(&args(&[
            "clip.mov",
            "-m",
            "mosh",
            "-r",
            "64",
            "--cycle",
            "2",
            "--no-audio",
        ]))
        .unwrap();
        assert_eq!(input, PathBuf::from("clip.mov"));
        assert_eq!(output, PathBuf::from("clip_obamified.mp4"));
        assert_eq!(s.mode, VideoMode::Mosh);
        assert_eq!(s.resolution, 64);
        assert_eq!(s.cycle_seconds, 2.0);
        assert!(!s.keep_audio);
    }

    #[test]
    fn rejects_bad_cli() {
        assert!(parse_cli(&args(&[])).is_err());
        assert!(parse_cli(&args(&["a.mp4", "-m", "nope"])).is_err());
        assert!(parse_cli(&args(&["a.mp4", "-r"])).is_err());
        assert!(parse_cli(&args(&["a.mp4", "b.mp4"])).is_err());
    }

    #[test]
    fn parses_frame_rates() {
        assert_eq!(parse_rate("30/1"), Some(30.0));
        assert!((parse_rate("30000/1001").unwrap() - 29.97).abs() < 0.01);
        assert_eq!(parse_rate("25"), Some(25.0));
        assert_eq!(parse_rate("0/0"), None);
    }
}
