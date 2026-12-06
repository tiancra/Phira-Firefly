//! Headless render worker.
//!
//! This module is the child-process entry. It is launched by the main game
//! binary with the argument `render`. It reads a JSON job description from
//! stdin, mixes audio, renders every frame off-screen, encodes an mp4 with
//! ffmpeg, and emits progress events as one-line JSON objects on stdout.

use anyhow::{anyhow, Context, Result};
use macroquad::prelude::*;
use prpr::{
    config::{Config, Mods},
    core::{NoteKind, ResourcePack, BOLD_FONT, PGR_FONT},
    ext::RectExt,
    fs,
    info::ChartInfo,
    replay::{ReplayData, ReplayHandoff},
    scene::{BasicPlayer, GameMode, GameScene, LoadingScene, Main},
    time::TimeManager,
    ui::{FontArc, TextPainter},
};
use sasa::AudioClip;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    cmp::max,
    io::{BufRead, BufReader, BufWriter, Write},
    ops::DerefMut,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

// Intro/outro timing, adapted to this codebase.
// LoadingScene::BEFORE_TIME(1.0) + transition(1.4) + GameScene::BEFORE_TIME(0.7)
// LoadingScene: BEFORE_TIME(1.0) + transition(1.4) + wait(0.4) + GameScene::BEFORE_TIME(0.7)
const O: f64 = 1.0 + 1.4 + 0.4 + GameScene::BEFORE_TIME;
// Wait + after + fade buffer.
const A: f64 = 0.5 + 0.7 + 0.3;

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub enum RenderCodec {
    H264,
    HEVC,
    AV1,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct RenderJob {
    /// Absolute path to the chart folder (the folder containing info.yml).
    pub chart_path: String,
    pub info: ChartInfo,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub ending_length: f64,
    pub codec: RenderCodec,
    pub hardware_accel: bool,
    pub xcsim: bool,
    /// Absolute path of the output mp4.
    pub output_path: String,
    /// When set, the chart is played back as this replay instead of the usual
    /// autoplay preview: the video then shows the recorded judgements and the
    /// resulting score.
    #[serde(default)]
    pub replay: Option<ReplayData>,
    // Client config passthrough
    pub player_name: String,
    pub player_rks: f32,
    pub avatar_bytes: Option<Vec<u8>>,
    /// Current resource pack (skin) directory, if any. Controls note skins,
    /// hit sounds, hit fx and the ending music used by the render.
    #[serde(default)]
    pub res_pack_path: Option<String>,
    pub dynamic_background: prpr::config::DynamicBackgroundMode,
    pub particle: bool,
    pub disable_effect: bool,
    pub double_hint: bool,
    pub fxaa: bool,
    pub note_scale: f32,
    pub speed: f32,
    pub ap_fc_indicator: bool,
    pub show_acc: bool,
    /// Number of independent render processes used by the export coordinator.
    #[serde(default = "default_render_threads")]
    pub parallel_threads: u32,
    /// Segment metadata used by parallel child workers.
    #[serde(default)]
    pub segment_index: u32,
    #[serde(default)]
    pub segment_count: u32,
    #[serde(default)]
    pub audio_output_path: Option<String>,
    /// Immutable source chart bytes, read once by the coordinator and sent to
    /// each segment process for constructing its private playback state.
    #[serde(default)]
    pub chart_data: Option<String>,
}

fn default_render_threads() -> u32 {
    1
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "camelCase")]
enum Progress {
    Mixing,
    Frames { total: u32 },
    Frame { index: u32, fps: f32 },
    Done { duration_secs: f64 },
    Error { message: String },
}

fn send(ev: Progress) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{}", serde_json::to_string(&ev).unwrap());
    let _ = stdout.flush();
}

#[cfg(target_os = "windows")]
fn cmd_hidden(program: impl AsRef<std::ffi::OsStr>) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.creation_flags(0x08000000);
    cmd
}

#[cfg(not(target_os = "windows"))]
fn cmd_hidden(program: impl AsRef<std::ffi::OsStr>) -> Command {
    Command::new(program)
}

fn find_ffmpeg() -> Result<PathBuf> {
    fn test(path: &Path) -> bool {
        cmd_hidden(path).arg("-version").output().map(|o| o.status.success()).unwrap_or(false)
    }
    if test(Path::new("ffmpeg")) {
        return Ok(PathBuf::from("ffmpeg"));
    }
    let exe_dir = std::env::current_exe()?.parent().unwrap().to_owned();
    let candidate = exe_dir.join(if cfg!(target_os = "windows") { "ffmpeg.exe" } else { "ffmpeg" });
    if test(&candidate) {
        Ok(candidate)
    } else {
        Err(anyhow!("FFmpeg not found. Place ffmpeg next to the game or install it."))
    }
}

/// Pick the best encoder based on codec choice and hardware-accel toggle.
fn pick_encoder(codec: RenderCodec, hw: bool) -> &'static str {
    match codec {
        RenderCodec::H264 => {
            if hw {
                "h264_nvenc"
            } else {
                "libx264"
            }
        }
        RenderCodec::HEVC => {
            if hw {
                "hevc_nvenc"
            } else {
                "libx265"
            }
        }
        RenderCodec::AV1 => {
            if hw {
                "av1_nvenc"
            } else {
                "libaom-av1"
            }
        }
    }
}

/// Main entry of the render child process. Must run inside a headless macroquad
/// event loop.
pub async fn run() -> Result<()> {
    let result = run_inner().await;
    if let Err(e) = &result {
        send(Progress::Error { message: format!("{e:?}") });
    }
    result
}

/// Run isolated chart segments concurrently, then concatenate their video
/// streams and attach the single mixed soundtrack produced by segment zero.
async fn run_parallel(job: RenderJob) -> Result<()> {
    use base64::Engine as _;

    enum WorkerMessage {
        Event(usize, Progress),
        Exit(usize, Option<i32>, String),
    }
    let count = job.parallel_threads.clamp(2, 8) as usize;
    let exe = std::env::current_exe()?;
    let audio_path = format!("{}.parallel-audio.mp3", job.output_path);
    let chart_data = if let Some(data) = &job.chart_data {
        data.clone()
    } else {
        let mut chart_fs = fs::fs_from_file(Path::new(&job.chart_path))?;
        let bytes = GameScene::load_chart_bytes(chart_fs.as_mut(), &job.info).await?;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    };
    let (tx, rx) = mpsc::channel::<WorkerMessage>();
    let mut segment_paths = Vec::with_capacity(count);
    let mut stderr_logs = vec![String::new(); count];

    for index in 0..count {
        let segment_path = format!("{}.segment-{:02}.mp4", job.output_path, index);
        segment_paths.push(segment_path.clone());
        let mut child_job = job.clone();
        child_job.parallel_threads = 1;
        child_job.segment_index = index as u32;
        child_job.segment_count = count as u32;
        child_job.output_path = segment_path;
        child_job.audio_output_path = Some(audio_path.clone());
        child_job.chart_data = Some(chart_data.clone());

        let mut cmd = Command::new(&exe);
        cmd.arg("render")
            .arg(format!("--width={}", job.width))
            .arg(format!("--height={}", job.height))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        let mut child = cmd.spawn().context("Failed to start parallel render worker")?;
        {
            let mut input = child.stdin.take().context("worker stdin unavailable")?;
            serde_json::to_writer(&mut input, &child_job)?;
            input.write_all(b"\n")?;
        }
        let stdout = child.stdout.take().context("worker stdout unavailable")?;
        let stderr = child.stderr.take().context("worker stderr unavailable")?;
        let tx_out = tx.clone();
        let tx_err = tx.clone();
        std::thread::spawn(move || {
            let stderr_reader = std::thread::spawn(move || {
                let mut stderr = stderr;
                let mut bytes = Vec::new();
                let _ = std::io::Read::read_to_end(&mut stderr, &mut bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            });
            for line in BufReader::new(stdout).lines().flatten() {
                if let Ok(event) = serde_json::from_str::<Progress>(&line) {
                    let _ = tx_out.send(WorkerMessage::Event(index, event));
                }
            }
            let stderr_text = stderr_reader.join().unwrap_or_default();
            let status = child.wait().ok();
            let _ = tx_err.send(WorkerMessage::Exit(index, status.and_then(|s| s.code()), stderr_text));
        });
        // Child is moved into the worker monitor thread above.
    }
    drop(tx);

    let mut totals = vec![None; count];
    let mut done = vec![0u32; count];
    let mut rates = vec![0f32; count];
    let mut exits = 0;
    let mut failed = false;
    let mut first_error = None;
    let mut failure_details = Vec::new();
    let all_stderr: String;
    let mut sent_total = false;
    send(Progress::Mixing);
    while exits < count {
        match rx.recv() {
            Ok(WorkerMessage::Event(i, Progress::Frames { total })) => {
                totals[i] = Some(total);
                if !sent_total && totals.iter().all(Option::is_some) {
                    let total = totals.iter().flatten().copied().sum();
                    send(Progress::Frames { total });
                    sent_total = true;
                }
            }
            Ok(WorkerMessage::Event(i, Progress::Frame { index, fps })) => {
                done[i] = index;
                rates[i] = fps;
                if sent_total {
                    send(Progress::Frame {
                        index: done.iter().sum(),
                        fps: rates.iter().sum(),
                    });
                }
            }
            Ok(WorkerMessage::Event(_, Progress::Error { message })) => {
                failed = true;
                first_error.get_or_insert(message);
            }
            Ok(WorkerMessage::Event(_, _)) => {}
            Ok(WorkerMessage::Exit(i, code, stderr)) => {
                exits += 1;
                stderr_logs[i] = stderr;
                if code != Some(0) {
                    failed = true;
                    let log = &stderr_logs[i];
                    let tail = if log.len() > 8000 { &log[log.len() - 8000..] } else { log.as_str() };
                    failure_details.push(format!("worker {i} exited with code {code:?}\n{tail}"));
                }
            }
            Err(_) => break,
        }
    }
    all_stderr = stderr_logs
        .into_iter()
        .enumerate()
        .map(|(i, s)| format!("--- worker {i} ---\n{s}"))
        .collect();
    if !all_stderr.trim().is_empty() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let _ = std::fs::write(dir.join("phira-render-parallel-error.log"), &all_stderr);
            }
        }
    }
    if failed {
        for path in &segment_paths {
            let _ = std::fs::remove_file(path);
        }
        let detail = first_error
            .or_else(|| Some(failure_details.join("\n\n")))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "worker failed without emitting diagnostics".into());
        return Err(anyhow!("parallel render worker failed:\n{detail}\nSee phira-render-parallel-error.log for worker stderr"));
    }

    let ffmpeg = find_ffmpeg()?;
    let list_path = format!("{}.segments.txt", job.output_path);
    let intermediate = format!("{}.video-only.mp4", job.output_path);
    let quote_concat = |p: &str| format!("file '{}'", p.replace('\\', "/").replace('\'', "'\\''"));
    std::fs::write(&list_path, segment_paths.iter().map(|p| quote_concat(p)).collect::<Vec<_>>().join("\n"))?;
    let concat = cmd_hidden(&ffmpeg)
        .args(["-y", "-f", "concat", "-safe", "0", "-i", &list_path, "-c:v", "copy", &intermediate])
        .status()?;
    if !concat.success() {
        return Err(anyhow!("failed to concatenate parallel video segments"));
    }
    let mux = cmd_hidden(&ffmpeg)
        .args([
            "-y",
            "-i",
            &intermediate,
            "-i",
            &audio_path,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
            &job.output_path,
        ])
        .status()?;
    let _ = std::fs::remove_file(&list_path);
    let _ = std::fs::remove_file(&intermediate);
    let _ = std::fs::remove_file(&audio_path);
    for path in &segment_paths {
        let _ = std::fs::remove_file(path);
    }
    if !mux.success() {
        return Err(anyhow!("failed to mux audio into parallel render"));
    }
    send(Progress::Done { duration_secs: 0.0 });
    Ok(())
}

async fn run_inner() -> Result<()> {
    eprintln!("[render_worker] starting up");
    let mut stdin = std::io::stdin().lock();
    let mut line = String::new();
    stdin.read_line(&mut line)?;
    eprintln!("[render_worker] got job: {}", line.trim());
    let mut job: RenderJob = serde_json::from_str(line.trim())?;
    eprintln!("[render_worker] chart_path={} size={}x{} fps={}", job.chart_path, job.width, job.height, job.fps);

    if job.parallel_threads > 1 {
        return run_parallel(job).await;
    }

    let mut fs = fs::fs_from_file(Path::new(&job.chart_path))?;
    eprintln!("[render_worker] fs opened");

    let font = FontArc::try_from_vec(load_file("font.ttf").await?)?;
    eprintln!("[render_worker] font loaded");
    let mut painter = TextPainter::new(font.clone(), None);

    // Load game-specific fonts (phigros.ttf for score digits, bold.ttf for UI)
    match load_file("phigros.ttf").await {
        Ok(bytes) => match FontArc::try_from_vec(bytes) {
            Ok(pgr) => {
                PGR_FONT.with(|it| *it.borrow_mut() = Some(TextPainter::new(pgr, Some(font.clone()))));
                eprintln!("[render_worker] phigros font loaded");
            }
            Err(e) => eprintln!("[render_worker] failed to parse phigros.ttf: {e}"),
        },
        Err(e) => eprintln!("[render_worker] failed to load phigros.ttf: {e}"),
    }
    // Load bold.ttf: try data/bold.ttf first (user-customizable), then assets/bold.ttf
    let bold_bytes = match std::fs::read("data/bold.ttf") {
        Ok(b) if !b.is_empty() => Some(b),
        _ => load_file("bold.ttf").await.ok(),
    };
    match bold_bytes {
        Some(bytes) => match FontArc::try_from_vec(bytes) {
            Ok(bold) => {
                BOLD_FONT.with(|it| *it.borrow_mut() = Some(TextPainter::new(bold, Some(font.clone()))));
                eprintln!("[render_worker] bold font loaded");
            }
            Err(e) => eprintln!("[render_worker] failed to parse bold.ttf: {e}"),
        },
        None => eprintln!("[render_worker] failed to load bold.ttf"),
    }

    let ffmpeg = find_ffmpeg()?;
    eprintln!("[render_worker] ffmpeg found: {}", ffmpeg.display());

    eprintln!("[render_worker] creating config...");
    let replay = job.replay;
    let mut config = Config::default();
    config.mods = Mods::AUTOPLAY;
    config.res_pack_path = job.res_pack_path.clone();
    // Match normal Autoplay's default rendering path. Forcing MSAA here
    // creates an extra chart target and changes how note batches and hit FX
    // are composited in the export worker.
    config.player_name = job.player_name.clone();
    config.player_rks = job.player_rks;
    config.particle = job.particle;
    config.disable_effect = job.disable_effect;
    config.double_hint = job.double_hint;
    config.fxaa = job.fxaa;
    config.note_scale = job.note_scale;
    config.speed = job.speed;
    config.ap_fc_indicator = job.ap_fc_indicator;
    config.show_acc = job.show_acc;
    config.dynamic_background = job.dynamic_background;
    if replay.is_some() {
        // Replay playback mirrors the in-game replay path: no autoplay (the
        // judgements come from the records), offline, and no re-recording.
        // The audio mix below is always produced at 1x, so the timeline has to
        // run at 1x as well; replay records are stored in chart time, so this
        // does not change the judgements or the final score.
        config.mods = Mods::default();
        config.offline_mode = true;
        config.auto_record = false;
        config.speed = 1.0;
    }
    // Mute all audio output in the render child process;
    // we mix audio manually into ffmpeg.
    config.volume_music = 0.0;
    config.volume_sfx = 0.0;
    config.volume_bgm = 0.0;

    let mut info = job.info;
    if let Some(replay) = &replay {
        // Honour the chart identity and offset recorded with the replay so the
        // records line up with the music.
        if info.id.is_none() {
            info.id = replay.chart_id;
        }
        if let Some(chart_offset) = replay.chart_offset {
            info.offset = chart_offset;
        }
    }

    eprintln!("[render_worker] loading chart...");
    let chart_data = job
        .chart_data
        .take()
        .map(|data| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .context("Invalid coordinator chart payload")
        })
        .transpose()?;
    let (chart, ..) = GameScene::load_chart_with_data(fs.deref_mut(), &info, chart_data)
        .await
        .context("Failed to load chart")?;
    eprintln!("[render_worker] chart loaded");

    macro_rules! ld {
        ($path:literal) => {
            AudioClip::new(prpr::theme::load_asset_file($path).await?).with_context(|| format!("Failed to load {}", $path))?
        };
    }
    let should_mix_audio = job.segment_count <= 1 || job.segment_index == 0;
    // Exactly one segment owns decoded mix inputs and the 60+ MiB PCM buffer.
    // Other workers let GameScene load its muted playback audio as usual.
    let music = if should_mix_audio {
        Some(AudioClip::new(fs.load_file(&info.music).await?).context("Failed to load music")?)
    } else {
        None
    };
    // Prefer the current resource pack (skin) for hit sounds and the ending
    // music so the render matches what the player hears/uses in-game; fall
    // back to the bundled assets when no respack is selected or it fails.
    let res_pack = if should_mix_audio {
        match job.res_pack_path.as_deref() {
            Some(path) => ResourcePack::from_path(Some(path)).await.ok(),
            None => None,
        }
    } else {
        None
    };
    let ending = if should_mix_audio {
        Some(res_pack.as_ref().map(|r| r.ending.clone()).unwrap_or(ld!("ending.ogg")))
    } else {
        None
    };
    // sasa's AudioClip reports a truncated length in headless mode. Use ffprobe
    // to get the real duration of the music file.
    let track_length = {
        let music_path = Path::new(&job.chart_path).join(&info.music);
        let ffmpeg_path = find_ffmpeg().unwrap_or_else(|_| PathBuf::from("ffmpeg.exe"));
        let ffprobe = ffmpeg_path
            .parent()
            .map(|p| p.join(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" }))
            .unwrap_or_else(|| PathBuf::from("ffprobe"));
        let output = std::process::Command::new(&ffprobe)
            .args([
                "-v",
                "quiet",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(&music_path)
            .output();
        match output {
            Ok(out) if out.status.success() => {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                s.parse::<f64>().unwrap_or_else(|_| music.as_ref().map_or(0., |m| m.length() as f64))
            }
            _ => match &music {
                Some(music) => music.length() as f64,
                None => AudioClip::new(fs.load_file(&info.music).await?)?.length() as f64,
            },
        }
    };
    eprintln!("[render_worker] track_length computed: {track_length}");
    let sfx_click = if should_mix_audio {
        Some(res_pack.as_ref().map(|r| r.sfx_click.clone()).unwrap_or(ld!("click.ogg")))
    } else {
        None
    };
    let sfx_drag = if should_mix_audio {
        Some(res_pack.as_ref().map(|r| r.sfx_drag.clone()).unwrap_or(ld!("drag.ogg")))
    } else {
        None
    };
    let sfx_flick = if should_mix_audio {
        Some(res_pack.as_ref().map(|r| r.sfx_flick.clone()).unwrap_or(ld!("flick.ogg")))
    } else {
        None
    };

    // Mix at full volume even though config volumes are 0 (to mute live audio)
    let volume_music = 1.0f32;
    let volume_sfx = 1.0f32;

    let length = track_length - chart.offset.min(0.) as f64 + 1.;
    let video_length = O + length + A + job.ending_length;
    let offset = chart.offset.max(0.);

    let _render_start = Instant::now();

    // ---- Audio mixing ----
    if should_mix_audio {
        send(Progress::Mixing);
    }
    let mixing_path = if job.segment_count > 1 && job.segment_index == 0 {
        PathBuf::from(job.audio_output_path.as_deref().unwrap_or("phira-parallel-audio.mp3"))
    } else {
        std::env::temp_dir().join(format!("phira_mix_{}.mp3", std::process::id()))
    };
    let mixing_path_str = mixing_path.to_string_lossy().to_string();
    if should_mix_audio {
        let music = music.as_ref().expect("audio owner has decoded music");
        let ending = ending.as_ref().expect("audio owner has ending clip");
        let sfx_click = sfx_click.as_ref().expect("audio owner has click sound");
        let sfx_drag = sfx_drag.as_ref().expect("audio owner has drag sound");
        let sfx_flick = sfx_flick.as_ref().expect("audio owner has flick sound");
        let sample_rate: u32 = 44100;
        let mut output = vec![0.0f32; (video_length * sample_rate as f64).ceil() as usize * 2];
        {
            let pos = O - chart.offset.min(0.) as f64;
            let count = (track_length * sample_rate as f64) as usize;
            let start = (pos * sample_rate as f64).round() as usize * 2;
            let ratio = 1. / sample_rate as f64;
            for frame in 0..count {
                let position = frame as f64 * ratio;
                let s = music.sample(position).unwrap_or_default();
                let idx = start + frame * 2;
                output[idx] += s.0 * volume_music;
                output[idx + 1] += s.1 * volume_music;
            }
        }
        let mut place = |pos: f64, clip: &AudioClip, volume: f32| {
            let position = (pos * sample_rate as f64).round() as usize * 2;
            if position >= output.len() {
                return 0;
            }
            let clip_rate = clip.sample_rate() as f64;
            let rate_ratio = clip_rate / sample_rate as f64;
            let frames = clip.frames();
            let total = frames.len();
            let slice = &mut output[position..];
            let max_frames = slice.len() / 2;
            let mut written = 0;
            let mut src_idx = 0.0f64;
            while written < max_frames && (src_idx as usize) < total {
                let s = frames[src_idx as usize];
                slice[written * 2] += s.0 * volume;
                slice[written * 2 + 1] += s.1 * volume;
                src_idx += rate_ratio;
                written += 1;
            }
            written
        };
        for note in chart.lines.iter().flat_map(|it| it.notes.iter()).filter(|it| !it.fake) {
            place(
                O + note.time as f64 + offset as f64,
                match note.kind {
                    NoteKind::Click | NoteKind::Hold { .. } => &sfx_click,
                    NoteKind::Drag => &sfx_drag,
                    NoteKind::Flick => &sfx_flick,
                },
                volume_sfx,
            );
        }
        let mut pos = O + length + A;
        let ending_dur = ending.frame_count() as f64 / ending.sample_rate() as f64;
        while place(pos, &ending, volume_music) != 0 {
            pos += ending_dur;
        }
        let mut mix_proc = cmd_hidden(&ffmpeg)
            .args("-y -f f32le -ar 44100 -ac 2 -i - -c:a libmp3lame -q:a 4 -f mp3".split_whitespace())
            .arg(&mixing_path_str)
            .stdin(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("Failed to spawn ffmpeg (audio mix)")?;
        {
            let input = mix_proc.stdin.as_mut().unwrap();
            let mut writer = BufWriter::new(input);
            for sample in output.into_iter() {
                writer
                    .write_all(&sample.to_le_bytes())
                    .context("Failed to write audio to ffmpeg (audio encoder crashed)")?;
            }
        }
        let mix_status = mix_proc.wait()?;
        if !mix_status.success() {
            return Err(anyhow!("audio ffmpeg failed (exit {:?})", mix_status.code()));
        }
    }
    // The game scene loads its own playback resources. Release the mixer's
    // decoded audio/respack copies before creating large render targets.
    drop(music);
    drop(ending);
    drop(sfx_click);
    drop(sfx_drag);
    drop(sfx_flick);
    drop(res_pack);

    // ---- Frame rendering ----
    let (vw, vh) = (job.width, job.height);
    let my_time: Rc<RefCell<f64>> = Rc::new(RefCell::new(0.));
    let tm = TimeManager::manual(Box::new({
        let my_time = Rc::clone(&my_time);
        move || *my_time.borrow()
    }));

    let avatar = job
        .avatar_bytes
        .as_deref()
        .map(|bytes| prpr::ext::SafeTexture::from(Texture2D::from_file_with_format(bytes, None)));
    let player = BasicPlayer {
        avatar,
        id: 0,
        rks: job.player_rks,
        historic_best: 0,
    };
    // Readback must go through a texture/render target. Calling raw GL
    // glReadPixels works on OpenGL but its function pointer is absent in the
    // Vulkan backend, which aborts on the first frame.
    let output_target = render_target(vw, vh);
    // Override the track length in the GameScene's Resources (sasa AudioClip
    // reports a truncated MP3 duration in headless mode).
    prpr::core::TRACK_LENGTH_OVERRIDE.with(|o| *o.borrow_mut() = Some(track_length));
    let mut main = Main::new(
        Box::new(
            LoadingScene::new(
                GameMode::Normal,
                info,
                config,
                fs,
                Some(player),
                None,
                None,
                None,
                job.xcsim,
                None,
                replay.map(ReplayHandoff::Playback),
                None,
            )
            .await?,
        ),
        tm,
        {
            let output_target = output_target.clone();
            move || Some(output_target.clone())
        },
    )
    .await?;
    main.viewport = Some((0, 0, vw as i32, vh as i32));
    #[cfg(any(windows, all(target_os = "linux", not(target_env = "ohos"))))]
    {
        let gl = unsafe { get_internal_gl() };
        if let Some(vulkan) = gl.quad_context.vulkan_context() {
            vulkan.enable_offscreen_video();
            eprintln!("[render_worker] Vulkan offscreen pipeline enabled");
        } else {
            eprintln!("[render_worker] Vulkan offscreen pipeline skipped; using backend readback");
        }
    }

    let fps = job.fps;
    let total_frames = (video_length * fps as f64).ceil() as u32;
    // Set up ffmpeg video encoder.
    let encoder = pick_encoder(job.codec, job.hardware_accel);
    let parallel_segment = job.segment_count > 1;
    let (segment_start, segment_end) = if parallel_segment {
        let count = job.segment_count.max(1);
        let start = (total_frames as u64 * job.segment_index as u64 / count as u64) as u32;
        let end = (total_frames as u64 * (job.segment_index + 1) as u64 / count as u64) as u32;
        (start, end)
    } else {
        (0, total_frames)
    };
    // Render a short lead-in before each segment so short-lived hit particles,
    // shader transitions and animated backgrounds have time to settle. Earlier
    // timeline updates still run (for score/replay state), but skip GPU drawing.
    let render_from = if parallel_segment {
        segment_start.saturating_sub((fps as f32 * 1.5).ceil() as u32)
    } else {
        0
    };
    send(Progress::Frames {
        total: segment_end.saturating_sub(segment_start),
    });

    let mut enc_cmd = cmd_hidden(&ffmpeg);
    enc_cmd.args([
        "-y",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-s",
        &format!("{vw}x{vh}"),
        "-r",
        &fps.to_string(),
        "-i",
        "-",
    ]);
    if !parallel_segment {
        enc_cmd.args(["-i", &mixing_path_str]);
    }
    enc_cmd.args([
        "-c:v",
        encoder,
        "-pix_fmt",
        "yuv420p",
        "-crf",
        "18",
        "-vf",
        "vflip",
        "-r",
        &fps.to_string(),
        "-fps_mode",
        "cfr",
    ]);
    if !parallel_segment {
        enc_cmd.args(["-c:a", "copy", "-avoid_negative_ts", "make_zero", "-movflags", "+faststart"]);
    } else {
        enc_cmd.args(["-an", "-frames:v", &(segment_end - segment_start).to_string(), "-movflags", "+faststart"]);
    }
    enc_cmd.arg(&job.output_path).stdin(Stdio::piped()).stderr(Stdio::inherit());
    let mut enc = enc_cmd.spawn().context("Failed to spawn ffmpeg (video encode)")?;

    // Recycle two readback buffers per worker; this caps RGBA staging memory
    // while still allowing one frame to encode as the next is read back.
    let (tx, rx): (mpsc::SyncSender<Vec<u8>>, Receiver<Vec<u8>>) = mpsc::sync_channel(2);
    let (free_tx, free_rx): (mpsc::SyncSender<Vec<u8>>, Receiver<Vec<u8>>) = mpsc::sync_channel(2);
    let writer_free_tx = free_tx.clone();
    let stdin = enc.stdin.take().unwrap();
    let writer_thread = thread::Builder::new()
        .name("ffmpeg-writer".into())
        .spawn(move || -> std::io::Result<()> {
            let mut video_in = BufWriter::with_capacity(4 * 1024 * 1024, stdin);
            for frame in rx {
                video_in.write_all(&frame)?;
                writer_free_tx
                    .send(frame)
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "readback buffer pool closed"))?;
            }
            video_in.flush()?;
            Ok(())
        })?;

    // Reusable CPU buffers avoid a new multi-megabyte allocation per frame.
    let pixel_size = (vw * vh * 4) as usize;
    for _ in 0..2 {
        free_tx.send(vec![0u8; pixel_size]).map_err(|_| anyhow!("readback buffer pool closed"))?;
    }

    let mut window: Vec<f32> = Vec::new();
    let start = Instant::now();
    let mut async_readbacks = 0usize;
    let mut last_progress_emit = Instant::now();
    let mut update_time = Duration::ZERO;
    let mut draw_time = Duration::ZERO;
    let mut submit_time = Duration::ZERO;
    let mut readback_time = Duration::ZERO;
    let mut measured_frames = 0u32;
    let mut interval_update = Duration::ZERO;
    let mut interval_draw = Duration::ZERO;
    let mut interval_submit = Duration::ZERO;
    let mut interval_buffer_wait = Duration::ZERO;
    let mut interval_gpu_readback = Duration::ZERO;
    let mut interval_handoff = Duration::ZERO;
    let mut interval_frames = 0u32;
    let mut interval_start = Instant::now();
    let mut perf_log = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(format!("phira-render-perf-{}.log", job.segment_index))))
        .and_then(|path| std::fs::File::create(path).ok());

    eprintln!("[render_worker] total_frames={total_frames} video_length={video_length} track_length={track_length}");
    let render_start = Instant::now();
    for i in 0..segment_end {
        *my_time.borrow_mut() = i as f64 / fps as f64;
        let phase_start = Instant::now();
        main.update()?;
        if i >= segment_start {
            let elapsed = phase_start.elapsed();
            update_time += elapsed;
            interval_update += elapsed;
        }
        if i >= render_from {
            let phase_start = Instant::now();
            main.render(&mut painter)?;
            if i >= segment_start {
                let elapsed = phase_start.elapsed();
                draw_time += elapsed;
                interval_draw += elapsed;
            }
        }

        // Parallel workers advance the complete simulation timeline to their
        // assigned range, then only read back/encode frames in that range.
        if i < segment_start {
            continue;
        }

        // Flush the scene into its offscreen output texture, then read through
        // miniquad's backend API (works for both OpenGL and Vulkan).
        let phase_start = Instant::now();
        unsafe { get_internal_gl() }.flush();
        let elapsed = phase_start.elapsed();
        submit_time += elapsed;
        interval_submit += elapsed;
        let gl = unsafe { get_internal_gl() };
        let phase_start = Instant::now();
        let queued = gl.quad_context.texture_read_pixels_async_start(output_target.texture.raw_miniquad_id());
        if queued {
            async_readbacks += 1;
            if async_readbacks >= 3 {
                let phase_start = Instant::now();
                let mut frame = free_rx.recv().map_err(|_| anyhow!("readback buffer pool closed"))?;
                interval_buffer_wait += phase_start.elapsed();
                let phase_start = Instant::now();
                if !gl.quad_context.texture_read_pixels_async_finish(&mut frame) {
                    return Err(anyhow!("Vulkan async readback queue lost a frame"));
                }
                interval_gpu_readback += phase_start.elapsed();
                async_readbacks -= 1;
                let phase_start = Instant::now();
                tx.send(frame).map_err(|e| anyhow!("failed to send frame: {e}"))?;
                interval_handoff += phase_start.elapsed();
            }
        } else {
            let phase_start = Instant::now();
            let mut frame = free_rx.recv().map_err(|_| anyhow!("readback buffer pool closed"))?;
            interval_buffer_wait += phase_start.elapsed();
            let phase_start = Instant::now();
            gl.quad_context.texture_read_pixels(output_target.texture.raw_miniquad_id(), &mut frame);
            interval_gpu_readback += phase_start.elapsed();
            let phase_start = Instant::now();
            tx.send(frame).map_err(|e| anyhow!("failed to send frame: {e}"))?;
            interval_handoff += phase_start.elapsed();
        }
        let elapsed = phase_start.elapsed();
        readback_time += elapsed;
        measured_frames += 1;
        interval_frames += 1;
        if interval_start.elapsed() >= Duration::from_secs(1) {
            let frames = interval_frames.max(1) as f64;
            let line = format!(
                "[render_worker] live ms/frame: update={:.2} scene_draw={:.2} submit={:.2} buffer_wait={:.2} gpu_readback={:.2} encoder_handoff={:.2} frames={} async={}",
                interval_update.as_secs_f64() * 1000. / frames,
                interval_draw.as_secs_f64() * 1000. / frames,
                interval_submit.as_secs_f64() * 1000. / frames,
                interval_buffer_wait.as_secs_f64() * 1000. / frames,
                interval_gpu_readback.as_secs_f64() * 1000. / frames,
                interval_handoff.as_secs_f64() * 1000. / frames,
                interval_frames,
                queued,
            );
            eprintln!("{line}");
            if let Some(log) = perf_log.as_mut() {
                let _ = writeln!(log, "{line}");
                let _ = log.flush();
            }
            interval_update = Duration::ZERO;
            interval_draw = Duration::ZERO;
            interval_submit = Duration::ZERO;
            interval_buffer_wait = Duration::ZERO;
            interval_gpu_readback = Duration::ZERO;
            interval_handoff = Duration::ZERO;
            interval_frames = 0;
            interval_start = Instant::now();
        }

        // FPS sampling over a 0.5s window.
        let elapsed = render_start.elapsed().as_secs_f32();
        window.push(elapsed);
        while window.len() > 1 && window[0] < elapsed - 0.5 {
            window.remove(0);
        }
        let cur_fps = if window.len() >= 2 {
            (window.len() - 1) as f32 / (window[window.len() - 1] - window[0])
        } else {
            0.0
        };
        let local_index = i - segment_start + 1;
        let segment_frames = segment_end - segment_start;
        if last_progress_emit.elapsed() >= Duration::from_millis(200) || local_index == segment_frames {
            send(Progress::Frame {
                index: local_index,
                fps: cur_fps,
            });
            last_progress_emit = Instant::now();
        }
    }
    while async_readbacks > 0 {
        let mut frame = free_rx.recv().map_err(|_| anyhow!("readback buffer pool closed"))?;
        let gl = unsafe { get_internal_gl() };
        if !gl.quad_context.texture_read_pixels_async_finish(&mut frame) {
            return Err(anyhow!("Vulkan async readback queue lost a frame"));
        }
        async_readbacks -= 1;
        tx.send(frame).map_err(|e| anyhow!("failed to send frame: {e}"))?;
    }
    let segment_frames = segment_end - segment_start;
    eprintln!("[render_worker] render loop completed, frames sent={segment_frames} (timeline {segment_start}..{segment_end})");
    if measured_frames > 0 {
        let frames = measured_frames as f64;
        eprintln!(
            "[render_worker] avg ms/frame: update={:.2} scene_draw={:.2} submit={:.2} readback+handoff={:.2}",
            update_time.as_secs_f64() * 1000. / frames,
            draw_time.as_secs_f64() * 1000. / frames,
            submit_time.as_secs_f64() * 1000. / frames,
            readback_time.as_secs_f64() * 1000. / frames,
        );
    }
    drop(tx);
    writer_thread.join().unwrap()?;
    let status = enc.wait()?;
    if !parallel_segment || job.segment_index != 0 {
        let _ = std::fs::remove_file(&mixing_path_str);
    }
    if !status.success() {
        return Err(anyhow!("ffmpeg failed (exit {:?})", status.code()));
    }

    send(Progress::Done {
        duration_secs: start.elapsed().as_secs_f64(),
    });
    Ok(())
}
