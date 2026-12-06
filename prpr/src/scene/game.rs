#![allow(unused)]

prpr_l10n::tl_file!("game");

use super::{
    draw_background,
    ending::RecordUpdateState,
    loading::{BasicPlayer, SaveFn, UpdateFn, UploadFn},
    request_input, return_input, show_message, take_input, EndingScene, NextScene, Scene,
};
use crate::{
    bin::BinaryReader,
    config::{Config, Mods},
    core::{
        copy_fbo, BadNote, Chart, ChartExtra, DynamicBackground, Effect, Point, RealtimePlaylist, Resource, UIElement, Vector, BOLD_FONT, PGR_FONT,
    },
    ext::{draw_texture_ex, get_viewport, parse_time, screen_aspect, semi_white, RectExt, SafeTexture, ScaleType},
    fs::FileSystem,
    gamepad::GamepadFrame,
    info::{ChartFormat, ChartInfo},
    judge::{Judge, Judgement},
    parse::{parse, parse_extra, parse_pec, parse_phigros, parse_rpe, LyricLine, LyricRole, LyricWord},
    task::Task,
    time::TimeManager,
    ui::{RectButton, TextPainter, Ui, PREFER_ALT_UI},
};

#[cfg(target_os = "windows")]
use crate::smtc::{SmtcCommand, SmtcSession};
use anyhow::{bail, Context, Result};
use concat_string::concat_string;
use inputbox::InputBox;
use lyon::path::Path;
use macroquad::{prelude::*, window::InternalGlContext};
use sasa::{Music, MusicParams};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::{
    any::Any,
    cell::RefCell,
    collections::HashMap,
    fs::File,
    io::{Cursor, ErrorKind},
    ops::{Deref, DerefMut, Range},
    path::PathBuf,
    process::{Command, Stdio},
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};
use tracing::{debug, warn};

// 最近一次游戏结束的真实成绩（供联机面板上报，不依赖在线 record id）
#[derive(Clone, Copy, Default)]
pub struct MpResult {
    pub score: u32,
    pub accuracy: f32,
    pub full_combo: bool,
    pub max_combo: u32,
    pub perfect: u32,
    pub good: u32,
    pub bad: u32,
    pub miss: u32,
}

static MP_RESULT: std::sync::LazyLock<Mutex<Option<MpResult>>> = std::sync::LazyLock::new(|| Mutex::new(None));

pub fn mp_reset_result() {
    *MP_RESULT.lock().unwrap() = None;
}

pub fn mp_take_result() -> Option<MpResult> {
    MP_RESULT.lock().unwrap().take()
}

const PAUSE_CLICK_INTERVAL: f32 = 0.7;

#[cfg(target_os = "windows")]
mod windows_ime {
    use std::os::raw::c_void;
    use std::sync::Mutex;

    #[link(name = "user32")]
    extern "system" {
        fn GetForegroundWindow() -> *mut c_void;
    }

    #[link(name = "imm32")]
    extern "system" {
        fn ImmAssociateContext(hwnd: *mut c_void, himc: *mut c_void) -> *mut c_void;
        fn ImmGetContext(hwnd: *mut c_void) -> *mut c_void;
        fn ImmReleaseContext(hwnd: *mut c_void, himc: *mut c_void) -> i32;
    }

    struct Himc(*mut c_void);
    unsafe impl Send for Himc {}

    // 保存 disable 前的 IME 上下文，enable 时恢复
    static SAVED_HIMC: Mutex<Option<Himc>> = Mutex::new(None);

    pub fn disable() {
        unsafe {
            let hwnd = GetForegroundWindow();
            if !hwnd.is_null() {
                let old = ImmAssociateContext(hwnd, std::ptr::null_mut());
                *SAVED_HIMC.lock().unwrap() = Some(Himc(old));
            }
        }
    }

    pub fn enable() {
        unsafe {
            let hwnd = GetForegroundWindow();
            if !hwnd.is_null() {
                let saved = SAVED_HIMC.lock().unwrap().take();
                let himc = if let Some(Himc(h)) = saved { h } else { std::ptr::null_mut() };
                if !himc.is_null() {
                    ImmAssociateContext(hwnd, himc);
                } else {
                    // 没有保存的上下文，尝试获取默认上下文
                    let himc = ImmGetContext(hwnd);
                    if !himc.is_null() {
                        ImmAssociateContext(hwnd, himc);
                        ImmReleaseContext(hwnd, himc);
                    }
                }
            }
        }
    }
}

#[rustfmt::skip]
#[cfg(closed)]
mod inner;
#[cfg(closed)]
use inner::*;

const WAIT_TIME: f64 = 0.5;
const AFTER_TIME: f64 = 0.7;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimpleRecord {
    pub score: i32,
    pub accuracy: f32,
    pub full_combo: bool,
}

impl SimpleRecord {
    pub fn update(&mut self, other: &SimpleRecord) -> bool {
        let mut changed = false;
        if other.score > self.score {
            self.score = other.score;
            changed = true;
        }
        if other.accuracy > self.accuracy {
            self.accuracy = other.accuracy;
            changed = true;
        }
        if other.full_combo & !self.full_combo {
            self.full_combo = other.full_combo;
            changed = true;
        }
        changed
    }
}

fn fmt_time(t: f32) -> String {
    let f = t < 0.;
    let t = t.abs();
    let secs = t % 60.;
    let mut t = (t / 60.) as u64;
    let mins = t % 60;
    t /= 60;
    let hrs = t % 100;
    format!("{}{hrs:02}:{mins:02}:{secs:05.2}", if f { "-" } else { "" })
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
extern "C" {
    fn on_game_start();
}

#[derive(PartialEq, Eq)]
pub enum GameMode {
    Normal,
    TweakOffset,
    Exercise,
    NoRetry,
    View,
    Tutorial,
    OffsetTrial,
}

#[derive(Clone)]
enum State {
    Starting,
    BeforeMusic,
    Playing,
    Ending,
}

struct LyricDisplay {
    line: LyricLine,
    /// 当前纵向位置（向 `target_y` 平滑过渡，形成歌词上滚效果）
    y: f32,
    target_y: f32,
    appear_start: f64,
    disappear_start: f64,
    /// 是否已经测量过行宽/半高
    measured: bool,
    /// 是否已经完成首次定位（之后才启用平滑过渡）
    placed: bool,
    width: f32,
    half_h: f32,
}

pub struct GameScene {
    should_exit: bool,
    next_scene: Option<NextScene>,

    pub mode: GameMode,
    pub res: Resource,
    pub chart: Chart,
    pub judge: Judge,
    pub xcsim: bool,
    pub gl: InternalGlContext<'static>,
    player: Option<BasicPlayer>,
    chart_bytes: Vec<u8>,
    chart_format: ChartFormat,
    info_offset: f32,
    replay_record_local_path: Option<String>,
    effects: Vec<Effect>,

    first_in: bool,
    exercise_range: Range<f64>,
    exercise_press: Option<(i8, u64)>,
    exercise_btns: (RectButton, RectButton),

    pub music: Music,

    state: State,
    pub last_update_time: f64,
    pause_rewind: Option<f64>,
    pause_first_time: f32,

    pub bad_notes: Vec<BadNote>,

    upload_fn: Option<UploadFn>,
    update_fn: Option<UpdateFn>,
    save_fn: Option<SaveFn>,
    record_save_fn: Option<crate::replay::RecordSaveFn>,

    best_record: Option<SimpleRecord>,

    pub touch_points: Vec<(f32, f32)>,
    fps_frame_count: u32,
    fps_total_time: f64,
    fps_last_frame_time: f64,

    dead: bool,
    game_paused: bool,

    // skip bar
    skip_bar_active: bool,
    skip_bar_retracting: bool,
    skip_bar_from_corners: bool,
    skip_bar_progress: f32,
    skip_alt_s_hold_time: f32,
    skip_countdown: f32,
    skip_white_bar_progress: f32,
    skip_done: bool,
    skip_transition_progress: f32,
    skip_wait_timer: f32,
    skip_fade_out_progress: f32,
    skip_alt_must_release: bool,
    skip_gp_combo_must_release: bool,
    skip_instant: bool,
    corner_skip_touch_ids: [Option<u64>; 4],
    track_skipped: bool,
    // health bar
    health: f32,
    last_judge_counts: [u32; 4],

    // lyrics
    lyrics: Vec<LyricLine>,
    active_lyrics: Vec<LyricDisplay>,
    lyric_index: usize,
    text_height: f32,

    #[cfg(target_os = "windows")]
    smtc: Option<SmtcSession>,
    #[cfg(target_os = "windows")]
    smtc_last_timeline: f64,
}

macro_rules! reset {
    ($self:ident, $res:expr, $tm:ident) => {{
        $self.bad_notes.clear();
        $self.judge.reset();
        $self.chart.reset();
        $res.judge_line_color = $res.res_pack.info.color_perfect();
        $self.music.pause()?;
        $self.music.seek_to(0.)?;
        for m in $res.media_musics.iter_mut().flatten() {
            let _ = m.pause();
            let _ = m.seek_to(0.);
        }
        $tm.speed = $res.config.speed as _;
        $tm.reset();
        $self.last_update_time = $tm.now();
        $self.state = State::Starting;
        $self.fps_frame_count = 0;
        $self.fps_total_time = 0.0;
        $self.fps_last_frame_time = $tm.real_time();
        $self.dead = false;
        $self.active_lyrics.clear();
        $self.lyric_index = 0;
        $self.health = 100.0;
        $self.last_judge_counts = [0; 4];
    }};
}

impl GameScene {
    pub const BEFORE_TIME: f64 = 0.7;
    pub const FADEOUT_TIME: f64 = WAIT_TIME + AFTER_TIME + 0.3;

    pub async fn load_chart_bytes(fs: &mut dyn FileSystem, info: &ChartInfo) -> Result<Vec<u8>> {
        if let Ok(bytes) = fs.load_file(&info.chart).await {
            return Ok(bytes);
        }
        if let Some(name) = info.chart.strip_suffix(".pec") {
            if let Ok(bytes) = fs.load_file(&concat_string!(name, ".json")).await {
                return Ok(bytes);
            }
        }
        bail!("Cannot find chart file")
    }

    pub fn infer_chart_format(info: &ChartInfo, bytes: &[u8]) -> ChartFormat {
        info.format.clone().unwrap_or_else(|| {
            if let Ok(text) = String::from_utf8(bytes.to_vec()) {
                if text.starts_with('{') {
                    if text.contains("\"META\"") {
                        ChartFormat::Rpe
                    } else {
                        ChartFormat::Pgr
                    }
                } else {
                    ChartFormat::Pec
                }
            } else {
                ChartFormat::Pbc
            }
        })
    }

    pub async fn load_chart(fs: &mut dyn FileSystem, info: &ChartInfo) -> Result<(Chart, Vec<u8>, ChartFormat)> {
        Self::load_chart_with_data(fs, info, None).await
    }

    /// Parse a chart using bytes supplied by a render coordinator. Parallel
    /// render workers receive the same immutable chart payload, so they don't
    /// reopen the chart file independently; each still builds its own mutable
    /// playback state and graphics resources.
    pub async fn load_chart_with_data(
        fs: &mut dyn FileSystem,
        info: &ChartInfo,
        chart_data: Option<Vec<u8>>,
    ) -> Result<(Chart, Vec<u8>, ChartFormat)> {
        let extra = fs.load_file("extra.json").await.ok().map(String::from_utf8).transpose()?;
        let mut extra = if let Some(extra) = extra {
            parse_extra(&extra, fs).await.context("Failed to parse extra")?
        } else {
            ChartExtra::default()
        };

        for name in &["lyrics.ttml", "lyric.ttml", "lyrics.lrc", "lyric.lrc", "ttml", "lrc"] {
            if let Ok(bytes) = fs.load_file(name).await {
                let text = String::from_utf8_lossy(&bytes).to_string();
                match parse(&text) {
                    Ok(lyrics) => {
                        extra.lyrics = lyrics;
                        break;
                    }
                    Err(e) => {
                        tracing::warn!("failed to parse lyrics file {}: {}", name, e);
                    }
                }
            }
        }

        let bytes = match chart_data {
            Some(bytes) => bytes,
            None => Self::load_chart_bytes(fs, info).await.context("Failed to load chart")?,
        };
        let format = Self::infer_chart_format(info, &bytes);
        let mut chart = match format {
            ChartFormat::Rpe => parse_rpe(&String::from_utf8_lossy(&bytes), fs, extra, info.use_rpe_170_speed.unwrap_or_default()).await,
            ChartFormat::Pgr => parse_phigros(&String::from_utf8_lossy(&bytes), extra),
            ChartFormat::Pec => parse_pec(&String::from_utf8_lossy(&bytes), extra),
            ChartFormat::Pbc => {
                let mut r = BinaryReader::new(Cursor::new(&bytes));
                r.read()
            }
        }?;
        chart.load_textures(fs).await?;
        chart.settings.hold_partial_cover = info.hold_partial_cover;
        // 定点音频（media）：把音频文件注册进 hitsounds，由后续统一 create_sfx 进 extra_sfxs
        let media_events = chart.extra.media.clone();
        for (_, path) in media_events {
            if chart.hitsounds.contains_key(&path) {
                continue;
            }
            match fs.load_file(&path).await {
                Ok(data) => match sasa::AudioClip::new(data) {
                    Ok(clip) => {
                        chart.hitsounds.insert(path.clone(), clip);
                        tracing::debug!("media: loaded {path}");
                    }
                    Err(e) => tracing::warn!("media: failed to decode {path}: {e}"),
                },
                Err(e) => tracing::warn!("media: failed to load file {path}: {e}"),
            }
        }
        Ok((chart, bytes, format))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        mode: GameMode,
        info: ChartInfo,
        mut config: Config,
        mut fs: Box<dyn FileSystem>,
        player: Option<BasicPlayer>,
        background: SafeTexture,
        illustration: SafeTexture,
        mut dynamic_bg: Option<DynamicBackground>,
        realtime_bg: Option<RealtimePlaylist>,
        upload_fn: Option<UploadFn>,
        update_fn: Option<UpdateFn>,
        save_fn: Option<SaveFn>,
        xcsim: bool,
        record_save_fn: Option<crate::replay::RecordSaveFn>,
        replay_handoff: Option<crate::replay::ReplayHandoff>,
    ) -> Result<Self> {
        let pending_playback = crate::replay::take_pending_playback();
        let pending_record = crate::replay::take_pending_record();
        let replay_handoff = replay_handoff
            .or_else(|| pending_playback.map(crate::replay::ReplayHandoff::Playback))
            .or_else(|| pending_record.map(|chart_local_path| crate::replay::ReplayHandoff::Record { chart_local_path }));

        match mode {
            GameMode::TweakOffset => {
                config.mods.insert(Mods::AUTOPLAY);
            }
            GameMode::Exercise | GameMode::OffsetTrial => {
                config.mods.remove(Mods::AUTOPLAY);
            }
            _ => {}
        }

        let (mut chart, chart_bytes, chart_format) = Self::load_chart(fs.deref_mut(), &info).await?;
        if config.mods.contains(Mods::NO_SHADER) {
            chart.extra.effects.clear();
            chart.extra.global_effects.clear();
        }
        let effects = std::mem::take(&mut chart.extra.global_effects);
        if config.fxaa {
            chart
                .extra
                .effects
                .push(Effect::new(0.0..f64::INFINITY, include_str!("fxaa.glsl"), Vec::new(), false).unwrap());
        }

        if config.has_mod(Mods::NIGHTCORE) {
            config.speed *= 1.5;
        }

        if config.has_mod(Mods::RAINBOW) {
            chart
                .extra
                .effects
                .push(Effect::new(0.0..f64::INFINITY, include_str!("rainbow.glsl"), Vec::new(), false).unwrap());
        }

        let info_offset = info.offset;

        // SMTC 所需的元数据：在把 config/info move 进 Resource 之前先存下来
        #[cfg(target_os = "windows")]
        let smtc_enabled = config.smtc_integration;
        #[cfg(target_os = "windows")]
        let smtc_title = info.name.clone();
        #[cfg(target_os = "windows")]
        let smtc_artist = info.composer.clone();

        // SMTC 封面字节：在把 fs move 进 Resource 之前，先把曲绘读出来
        #[cfg(target_os = "windows")]
        let smtc_cover: Vec<u8> = if smtc_enabled {
            fs.load_file(&info.illustration).await.unwrap_or_default()
        } else {
            Vec::new()
        };

        // 副屏显示：同样需要在 fs 被移入 Resource 之前取出曲绘原始字节
        if config.secondary_display {
            let cover = fs.load_file(&info.illustration).await.unwrap_or_default();
            if !cover.is_empty() {
                crate::secondary::publish_cover(cover);
            }
        }

        let mut res = Resource::new(
            config,
            info,
            fs,
            player.as_ref().and_then(|it| it.avatar.clone()),
            background,
            illustration,
            dynamic_bg,
            realtime_bg,
            chart.extra.effects.is_empty() && effects.is_empty(),
        )
        .await
        .context("Failed to load resources")?;

        // Allocate chart/MSAA and shader ping-pong targets during scene load,
        // so the first active shader frame does not stall to create surfaces.
        res.update_size(get_viewport());

        // media 音频改走音乐通道（Music）：按 media 事件索引存储；其余 hitsound 仍走音效
        {
            let media_paths: Vec<String> = chart.extra.media.iter().map(|(_, p)| p.clone()).collect();
            let mut media_musics: Vec<Option<Music>> = Vec::with_capacity(media_paths.len());
            for path in &media_paths {
                match chart.hitsounds.get(path).cloned() {
                    Some(clip) => match res.audio.create_music(
                        clip,
                        MusicParams {
                            amplifier: res.config.volume_music as _,
                            ..Default::default()
                        },
                    ) {
                        Ok(music) => {
                            media_musics.push(Some(music));
                            tracing::debug!("media: music ready {path}");
                        }
                        Err(e) => {
                            media_musics.push(None);
                            tracing::warn!("media: create_music failed for {path}: {e}");
                        }
                    },
                    None => {
                        media_musics.push(None);
                        tracing::warn!("media: clip not loaded for {path}");
                    }
                }
            }
            chart.hitsounds.drain().for_each(|(name, clip)| {
                if !media_paths.contains(&name) {
                    if let Ok(clip) = res.create_sfx(clip) {
                        res.extra_sfxs.insert(name, clip);
                    }
                }
            });
            res.media_musics = media_musics;
        }

        let exercise_range = (chart.offset + info_offset + res.config.offset) as f64..res.track_length;

        let judge = Judge::new_xcsim(&chart, xcsim);

        let music = Self::new_music(&mut res)?;
        let lyrics = std::mem::take(&mut chart.extra.lyrics);
        let normal_mode = matches!(mode, GameMode::Normal);

        let mut this = Self {
            should_exit: false,
            next_scene: None,

            mode,
            res,
            chart,
            judge,
            xcsim,
            gl: unsafe { get_internal_gl() },
            player,
            chart_bytes,
            chart_format,
            effects,
            info_offset,
            replay_record_local_path: None,

            first_in: false,
            exercise_range,
            exercise_press: None,
            exercise_btns: (RectButton::new(), RectButton::new()),

            music,

            state: State::Starting,
            last_update_time: 0.,
            pause_rewind: None,
            pause_first_time: f32::NEG_INFINITY,

            bad_notes: Vec::new(),

            upload_fn,
            update_fn,
            save_fn,
            record_save_fn,

            best_record: None,

            touch_points: Vec::new(),

            fps_frame_count: 0,
            fps_total_time: 0.0,
            fps_last_frame_time: 0.0,

            dead: false,
            game_paused: false,

            skip_bar_active: false,
            skip_bar_retracting: false,
            skip_bar_from_corners: false,
            skip_bar_progress: 0.0,
            skip_alt_s_hold_time: 0.0,
            skip_countdown: 3.0,
            skip_white_bar_progress: 0.0,
            skip_done: false,
            skip_transition_progress: 0.0,
            skip_wait_timer: 0.0,
            skip_fade_out_progress: 0.0,
            skip_alt_must_release: false,
            skip_gp_combo_must_release: false,
            skip_instant: false,
            corner_skip_touch_ids: [None; 4],
            track_skipped: false,
            health: 100.0,
            last_judge_counts: [0; 4],

            lyrics,
            active_lyrics: Vec::new(),
            lyric_index: 0,
            text_height: 0.0,

            #[cfg(target_os = "windows")]
            smtc: if smtc_enabled {
                match SmtcSession::new(&smtc_title, &smtc_artist, &smtc_cover, false) {
                    Ok(s) => {
                        tracing::info!("SMTC session started: {}", smtc_title);
                        Some(s)
                    }
                    Err(e) => {
                        tracing::warn!("failed to start SMTC session: {e:?}");
                        None
                    }
                }
            } else {
                None
            },
            #[cfg(target_os = "windows")]
            smtc_last_timeline: -1000.0,
        };

        // Pick up any pending replay/record configuration queued by
        // the caller before returning.
        if let Some(replay_handoff) = replay_handoff {
            match replay_handoff {
                crate::replay::ReplayHandoff::Playback(replay) => {
                    this.judge.set_replay_data(replay);
                }
                crate::replay::ReplayHandoff::Record { chart_local_path } => {
                    // Record only when it actually makes sense to: a normal
                    // play with no autoplay and 1x speed.
                    if normal_mode && !this.res.config.autoplay() && (this.res.config.speed - 1.0).abs() < 1e-3 {
                        this.replay_record_local_path = Some(chart_local_path);
                        this.start_replay_recording();
                    }
                }
            }
        }
        Ok(this)
    }

    fn new_music(res: &mut Resource) -> Result<Music> {
        res.audio.create_music(
            res.music.clone(),
            MusicParams {
                amplifier: res.config.volume_music as _,
                playback_rate: res.config.speed as _,
                ..Default::default()
            },
        )
    }

    /// 鏆傚仠鎵€鏈夊凡鍒涘缓鐨?media 闊充箰锛堣窡闅忔父鎴忔殏鍋滐級
    fn pause_media_musics(&mut self) {
        for m in self.res.media_musics.iter_mut().flatten() {
            let _ = m.pause();
        }
    }

    /// 鎭㈠宸茶Е鍙戣繃鐨?media 闊充箰锛涙湭瑙﹀彂鐨勪繚鎸佸垵濮嬫殏鍋滐紝鐢?judge 鍒扮偣鍐?play
    fn resume_media_musics(&mut self) {
        for (i, m) in self.res.media_musics.iter_mut().enumerate() {
            if i < self.judge.media_played {
                if let Some(m) = m {
                    let _ = m.play();
                }
            }
        }
    }

    fn touch_scale(&self) -> f32 {
        (screen_width() / screen_height()) / self.res.aspect_ratio
    }

    fn finish_and_show_result(&mut self) -> Result<()> {
        let mut record_data = None;
        #[cfg(closed)]
        if !self.track_skipped {
            if let Some(upload_fn) = &self.upload_fn {
                if !self.res.config.offline_mode
                    && !self.res.config.mods.intersects(Mods::UNRATED)
                    && !self.res.config.use_keyboard
                    && self.res.config.speed >= 1.0 - 1e-3
                {
                    if let Some(player) = &self.player {
                        if let Some(chart) = &self.res.info.id {
                            record_data = Some(encode_record(self, player.id, *chart));
                        }
                    }
                }
            }
        }
        let result = self.judge.result();
        let record = if self.track_skipped || self.res.config.mods.intersects(Mods::UNRATED) || self.res.config.speed < 1.0 - 1e-3 {
            None
        } else {
            // 记录真实成绩，供联机面板在游戏结束后上报
            *MP_RESULT.lock().unwrap() = Some(MpResult {
                score: result.score,
                accuracy: result.accuracy as f32,
                full_combo: result.max_combo == result.num_of_notes,
                max_combo: result.max_combo,
                perfect: result.counts[0],
                good: result.counts[1],
                bad: result.counts[2],
                miss: result.counts[3],
            });
            Some(SimpleRecord {
                score: result.score as _,
                accuracy: result.accuracy as _,
                full_combo: result.max_combo == result.num_of_notes,
            })
        };
        self.next_scene = match self.mode {
            GameMode::Normal | GameMode::NoRetry | GameMode::View => {
                let historic_best = self.player.as_ref().map_or(0, |it| it.historic_best);
                if let Some(new_rec) = &record {
                    if let Some(f) = &self.save_fn {
                        f(new_rec.clone())?;
                    }
                    if let Some(best) = &mut self.best_record {
                        best.update(new_rec);
                    } else {
                        self.best_record = record.clone();
                    }
                    if let Some(best) = &self.best_record {
                        if let Some(player) = &mut self.player {
                            player.historic_best = player.historic_best.max(best.score as _);
                        }
                    }
                }
                Some(NextScene::Overlay(Box::new(EndingScene::new(
                    self.res.background.clone(),
                    self.res.illustration.clone(),
                    self.res.player.clone(),
                    self.res.icons.clone(),
                    self.res.icon_retry.clone(),
                    self.res.icon_proceed.clone(),
                    self.res.mod_icons.clone(),
                    self.res.info.clone(),
                    self.judge.result(),
                    &self.res.config,
                    self.res.res_pack.ending.clone(),
                    self.upload_fn.as_ref().map(Arc::clone),
                    self.player.as_ref().map(|it| it.rks),
                    historic_best,
                    record_data,
                    self.best_record.clone(),
                    if self.res.config.show_avg_fps { self.get_avg_fps() } else { None },
                )?)))
            }
            GameMode::TweakOffset => Some(NextScene::PopWithResult(Box::new(None::<f32>))),
            GameMode::Exercise => None,
            GameMode::OffsetTrial => Some(NextScene::Pop),
            GameMode::Tutorial => Some(NextScene::Pop),
        };
        Ok(())
    }

    fn ui(&mut self, ui: &mut Ui, tm: &mut TimeManager) -> Result<()> {
        let time = tm.now();
        let p = match self.state {
            State::Starting => {
                if time <= Self::BEFORE_TIME {
                    1. - (1. - time / Self::BEFORE_TIME).powi(3)
                } else {
                    1.
                }
            }
            State::BeforeMusic => 1.,
            State::Playing => 1.,
            State::Ending => {
                let t = time - self.res.track_length - WAIT_TIME;
                1. - (t / (AFTER_TIME + 0.3)).min(1.).powi(2)
            }
        } as f32;
        let res = &mut self.res;
        let eps = 2e-2 / res.aspect_ratio;
        let top = -1. / res.aspect_ratio;
        let pause_w = 0.015;
        let pause_h = pause_w * 3.2;
        let camera_vp_h = res.camera.viewport.map(|v| v.3 as f32).unwrap_or(screen_height());
        let ui_shift_y = if self.skip_bar_active || self.skip_bar_retracting {
            let eased = (self.skip_bar_progress * std::f32::consts::PI / 2.0).sin();
            20.0 / camera_vp_h * 2.0 * res.aspect_ratio * eased
        } else {
            0.0
        };
        let pause_center = Point::new(pause_w * 4.0 - 1., top + eps * 3.5 - (1. - p) * 0.4 + pause_h / 2. + ui_shift_y);
        if res.config.interactive
            && !tm.paused()
            && self.pause_rewind.is_none()
            && Judge::get_touches().iter().any(|touch| {
                touch.phase == TouchPhase::Started && {
                    let p = touch.position;
                    let p = Point::new(p.x, p.y);
                    (pause_center - p).norm() < 0.05
                }
            })
        {
            let t = tm.now() as f32;
            if t - self.pause_first_time > PAUSE_CLICK_INTERVAL && res.config.double_click_to_pause {
                self.pause_first_time = t;
            } else {
                self.pause_first_time = f32::NEG_INFINITY;
                if !self.music.paused() {
                    self.music.pause()?;
                }
                tm.pause();
                #[cfg(target_env = "ohos")]
                miniquad::native::set_interceptor_state(false);
            }
        }
        let skip_eased = if self.skip_done {
            (self.skip_transition_progress * std::f32::consts::PI / 2.0).sin()
        } else {
            0.0
        };
        ui.alpha(res.alpha * (1.0 - skip_eased), |ui| {
            ui.text("MAGIC BUGFIX TEXT").color(Color::new(0., 0., 0., 0.)).draw();
            if tm.now() as f32 - self.pause_first_time <= PAUSE_CLICK_INTERVAL {
                ui.fill_circle(pause_center.x, pause_center.y, 0.05, Color::new(1., 1., 1., 0.5));
            }

            let margin = 0.03;

            // Health bar mod (top-left, aligned with pause button height)
            // test-eol
            if res.config.mods.contains(Mods::HEALTH_BAR) {
                let hb_h = pause_h;
                let hb_y = pause_center.y - pause_h / 2.;
                let hb_bar_x = -0.78;
                let hb_bar_w = 0.32;
                let hp_ratio = (self.health / 100.0).clamp(0.0, 1.0);
                // HP number on the left of the bar
                ui.text(format!("{}", self.health.round() as i32))
                    .pos(hb_bar_x - 0.02, hb_y + hb_h / 2.)
                    .anchor(1., 0.5)
                    .size(0.4)
                    .color(Color::new(1., 1., 1., 0.9))
                    .draw_using(&BOLD_FONT);
                // Bar background + foreground
                ui.fill_rect(Rect::new(hb_bar_x, hb_y, hb_bar_w, hb_h), Color::new(0., 0., 0., 0.5));
                ui.fill_rect(Rect::new(hb_bar_x, hb_y, hb_bar_w * hp_ratio, hb_h), Color::new(1., 1., 1., 0.9));
            }

            let legacy_aui = !res.info.use_attach_ui_fix.unwrap_or_default();
            let unit_h = if legacy_aui { ui.text("0").measure_using(&PGR_FONT).h } else { 0. };

            // score
            let h = 0.07;
            let score_top = top + eps * 2.2 - (1. - p) * 0.4 + ui_shift_y;
            let score_right = 1. - margin;
            // XC-SIM 分数固定显示 8 位，官方/本地谱面显示 7 位。
            let score = if self.xcsim {
                format!("{:08}", self.judge.score())
            } else {
                format!("{:07}", self.judge.score())
            };
            let scale_point = legacy_aui.then(|| {
                let ct = ui.text(&score).size(0.8).measure_using(&PGR_FONT).center();
                (score_right - ct.x, score_top + ct.y)
            });
            self.chart
                .with_element(ui, res, UIElement::Score, scale_point, (score_right, score_top), |ui, c| {
                    ui.text(&score)
                        .pos(score_right, score_top)
                        .anchor(1., 0.)
                        .size(0.8)
                        .color(c)
                        .draw_using(&PGR_FONT);
                    if res.config.show_acc {
                        ui.text(format!("{:05.2}%", self.judge.real_time_accuracy() * 100.))
                            .pos(1. - margin, score_top + h)
                            .anchor(1., 0.)
                            .size(0.4)
                            .color(Color { a: c.a * 0.7, ..c })
                            .draw_using(&PGR_FONT);
                    }
                });

            self.chart.with_element(
                ui,
                res,
                UIElement::Pause,
                legacy_aui.then(|| (pause_center.x, pause_center.y)),
                (pause_center.x - pause_w * 1.5, pause_center.y - pause_h / 2.),
                |ui, c| {
                    let mut r = Rect::new(pause_center.x - pause_w * 1.5, pause_center.y - pause_h / 2., pause_w, pause_h);
                    ui.fill_rect(r, c);
                    r.x += pause_w * 2.;
                    ui.fill_rect(r, c);
                },
            );
            if self.judge.combo() >= 3 {
                // 手动开 Autoplay，或当前处于谱面 extra.json 声明的自动游玩窗口内
                let autoplay = res.config.autoplay() || self.judge.in_autoplay_window(&self.chart, res.time);
                if legacy_aui {
                    let combo_top = top + eps * 2. - (1. - p) * 0.4 + ui_shift_y;
                    let btm = self
                        .chart
                        .with_element(ui, res, UIElement::ComboNumber, None, (0., combo_top + unit_h / 2.), |ui, c| {
                            ui.text(self.judge.combo().to_string())
                                .pos(0., combo_top)
                                .anchor(0.5, 0.)
                                .color(c)
                                .draw_using(&PGR_FONT)
                                .bottom()
                        });
                    let combo_top = btm + 0.01;
                    self.chart
                        .with_element(ui, res, UIElement::Combo, None, (0., combo_top + unit_h * 0.2), |ui, c| {
                            ui.text(if autoplay { "AUTOPLAY" } else { "COMBO" })
                                .pos(0., combo_top)
                                .anchor(0.5, 0.)
                                .size(0.4)
                                .color(c)
                                .draw_using(&PGR_FONT);
                        });
                } else {
                    let combo = self.judge.combo().to_string();
                    let ct = ui.text(&combo).size(1.0).measure().center();
                    let combo_y = top + eps * 2. - (1. - p) * 0.4 + ct.y + ui_shift_y;
                    let btm = self.chart.with_element(ui, res, UIElement::ComboNumber, None, (0., combo_y), |ui, c| {
                        ui.text(&combo)
                            .pos(0., combo_y)
                            .anchor(0.5, 0.5)
                            .size(1.0)
                            .color(c)
                            .draw_using(&PGR_FONT)
                            .bottom()
                    });
                    let ct = ui.text("COMBO").size(0.4).measure().center();
                    let combo_top = btm + 0.01 + ct.y;
                    self.chart.with_element(ui, res, UIElement::Combo, None, (0., combo_top), |ui, c| {
                        ui.text(if autoplay { "AUTOPLAY" } else { "COMBO" })
                            .pos(0., combo_top)
                            .anchor(0.5, 0.5)
                            .size(0.4)
                            .color(c)
                            .draw_using(&PGR_FONT);
                    });
                }
            }
            // Early/Late 指示（显示在屏幕顶部下方 150px）。
            // 原版/本地：Perfect 不显示，Good/Bad 显示；XC-SIM：Perfect+(≤50ms) 不显示，Perfect/Good/Bad 显示。
            // 每个指示独立瞬间显示，然后在 1 秒内渐隐（密集 Note 也不会互相重置）。
            self.judge.early_late_list.retain(|&(_, _, tj)| res.time - tj <= 1.0);
            let base_y = top + (300.0 / res.aspect_ratio) / screen_height() + ui_shift_y;
            let mut shown = 0;
            for &(j, diff, tj) in &self.judge.early_late_list {
                let age = res.time - tj;
                if age > 1.0 {
                    continue;
                }
                let early = match j {
                    Judgement::Good | Judgement::Bad => Some(diff < 0.),
                    Judgement::Perfect => {
                        if self.xcsim && diff.abs() > 0.05 {
                            Some(diff < 0.)
                        } else {
                            None
                        }
                    }
                    Judgement::Miss => None,
                };
                let Some(early) = early else { continue };
                let alpha = (1. - age).clamp(0., 1.) as f32;
                let (text, color) = if early {
                    ("Early", Color::new(1., 0.2, 0.2, alpha))
                } else {
                    ("Late", Color::new(0.2, 0.4, 1., alpha))
                };
                let y = base_y + shown as f32 * 0.06;
                self.chart.with_element(ui, res, UIElement::Combo, None, (0., y), |ui, _c| {
                    ui.text(text).pos(0., y).anchor(0.5, 0.5).size(0.45).color(color).draw_using(&PGR_FONT);
                });
                shown += 1;
            }
            // magic to make score visible, refer to phira/src/rate.rs#L219
            ui.text("").draw_using(&PGR_FONT);
            let lf = -1. + margin;
            let bt = -top - eps * 2.8 + (1. - p) * 0.4;
            let scale_point = legacy_aui.then(|| {
                let ct = ui.text(&res.info.name).size(0.5).measure().center();
                (lf + ct.x, bt - ct.y)
            });
            self.chart.with_element(ui, res, UIElement::Name, scale_point, (lf, bt), |ui, c| {
                ui.text(&res.info.name)
                    .pos(lf, bt)
                    .anchor(0., 1.)
                    .size(0.5)
                    .color(c)
                    .max_width(0.8)
                    .draw();
            });

            let scale_point = legacy_aui.then(|| {
                let ct = ui.text(&res.info.level).size(0.5).measure().center();
                (-lf - ct.x, bt - ct.y)
            });
            self.chart.with_element(ui, res, UIElement::Level, scale_point, (-lf, bt), |ui, c| {
                ui.text(&res.info.level).pos(-lf, bt).anchor(1., 1.).size(0.5).color(c).draw();
            });

            let hw = 0.003;
            let height = eps * 1.0;
            let dest = (2. * res.time / res.track_length).clamp(0., 2.) as f32;
            self.chart
                .with_element(ui, res, UIElement::Bar, Some((-1., top + height / 2.)), (-1., top + height / 2.), |ui, color| {
                    ui.fill_rect(Rect::new(-1., top, dest, height), semi_white(0.6));
                    ui.fill_rect(Rect::new(-1. + dest - hw, top, hw * 2., height), WHITE);
                });
        });
        if self.skip_done {
            let full_h = 2.0 / res.aspect_ratio;
            let bar_h = full_h * skip_eased;
            let fade_out_eased = (self.skip_fade_out_progress * std::f32::consts::PI / 2.0).sin();
            ui.fill_rect(Rect::new(-1., top, 2., bar_h), Color::new(0., 0., 0., 0.9));
            if self.skip_transition_progress >= 1.0 {
                let text_eased = (self.skip_wait_timer / 0.3).min(1.0);
                let text_alpha = (text_eased * std::f32::consts::PI / 2.0).sin() * (1.0 - fade_out_eased);
                let gap = 50.0 / camera_vp_h * 2.0 * res.aspect_ratio;
                ui.text("跳过曲目")
                    .pos(0., -gap / 2.)
                    .anchor(0.5, 0.5)
                    .size(0.6)
                    .color(Color::new(1., 1., 1., text_alpha))
                    .draw();
                ui.text("TRACK SKIP")
                    .pos(0., gap / 2.)
                    .anchor(0.5, 0.5)
                    .size(0.6)
                    .color(Color::new(1., 1., 1., text_alpha))
                    .draw();
            }
        } else if self.skip_bar_active || self.skip_bar_retracting {
            let eased = (self.skip_bar_progress * std::f32::consts::PI / 2.0).sin();
            let bar_h = 20.0 / camera_vp_h * 2.0 * res.aspect_ratio * eased;
            let bar_top = top;
            ui.fill_rect(Rect::new(-1., bar_top, 2., bar_h), Color::new(0., 0., 0., 0.7));
            let white_w = self.skip_white_bar_progress * 2.0;
            let white_h = bar_h;
            let white_top = bar_top;
            ui.fill_rect(Rect::new(-1., white_top, white_w, white_h), Color::new(1., 1., 1., 0.5));
            let countdown_display = (self.skip_countdown.max(0.0)).ceil() as i32;
            let text = if countdown_display > 0 {
                format!("将在{}秒后跳过谱面，如需取消跳过请松开按键", countdown_display)
            } else {
                "即将跳过谱面，如需取消请松开按键".to_owned()
            };
            ui.text(&text)
                .pos(0., bar_top + bar_h / 2.)
                .anchor(0.5, 0.5)
                .size(0.4)
                .color(WHITE)
                .draw();
        }

        Ok(())
    }

    fn update_lyrics(&mut self, time: f64) {
        const FADE_IN_TIME: f64 = 0.5;
        const FADE_OUT_TIME: f64 = 0.3;

        while self.lyric_index < self.lyrics.len() && self.lyrics[self.lyric_index].start_time <= time + FADE_IN_TIME {
            let line = &self.lyrics[self.lyric_index];

            // 主歌词会一直保留到它的背景歌词唱完；后续歌词一律排到当前可见歌词的下方
            // （见 render_lyrics 的动态排版），上方歌词消失后再平滑上移。
            let mut disappear_start = line.end_time;
            if !line.role.is_background() {
                for i in self.lyric_index + 1..self.lyrics.len() {
                    let next_line = &self.lyrics[i];
                    if next_line.start_time <= line.end_time && next_line.role.side() == line.role.side() && next_line.role.is_background() {
                        disappear_start = disappear_start.max(next_line.end_time);
                    } else if next_line.start_time > line.end_time {
                        break;
                    }
                }
            }

            self.active_lyrics.push(LyricDisplay {
                line: line.clone(),
                y: 0.,
                target_y: 0.,
                appear_start: line.start_time,
                disappear_start,
                measured: false,
                placed: false,
                width: 0.,
                half_h: 0.,
            });
            self.lyric_index += 1;
        }

        self.active_lyrics.retain(|lyric| lyric.disappear_start + FADE_OUT_TIME > time);
    }

    fn render_lyrics(&mut self, ui: &mut Ui, time: f64) {
        const FADE_IN_TIME: f64 = 0.5;
        const FADE_OUT_TIME: f64 = 0.3;
        /// 左右两侧歌词之间的可用宽度（左侧起点 -0.9 到右侧终点 0.9，留出间隙）
        const LYRIC_SIDE_SPACE: f32 = 1.72;

        if self.active_lyrics.is_empty() {
            return;
        }

        if self.text_height == 0.0 {
            self.text_height = ui.text("测试").size(0.8).measure().h;
        }

        let res = &mut self.res;
        let top = -1. / res.aspect_ratio;
        let lyrics_center_y = top + (1. / res.aspect_ratio * 2.) * (1. / 3.);
        let th = self.text_height;

        // 动态排版：每帧按当前仍在显示的行重新分配纵向位置。
        // 上一句还在等背景歌词时，新歌词排在它下方；上一句消失后，下方歌词平滑上移到主位置。
        // 同一侧的行必然错开；主声部（左）与对唱声部（右）只要实测行宽放得下就保持并排。
        for i in 0..self.active_lyrics.len() {
            let role = self.active_lyrics[i].line.role;
            let size = if role.is_background() { 0.5 } else { 0.8 };
            if !self.active_lyrics[i].measured {
                let width: f32 = self.active_lyrics[i]
                    .line
                    .words
                    .iter()
                    .map(|w| ui.text(&w.text).size(size).measure().w)
                    .sum();
                let item = &mut self.active_lyrics[i];
                item.width = width;
                item.half_h = th * if role.is_background() { 0.31 } else { 0.5 };
                item.measured = true;
            }
            let (width, half_h) = (self.active_lyrics[i].width, self.active_lyrics[i].half_h);
            let target = {
                let prev = &self.active_lyrics[..i];
                if role.is_background() {
                    // 背景歌词紧跟所属声部的歌词下方
                    prev.iter()
                        .rev()
                        .find(|l| !l.line.role.is_background() && l.line.role.side() == role.side())
                        .map_or(0., |l| l.target_y + th * 1.8)
                } else {
                    let mut y = 0.0f32;
                    for l in prev {
                        let same_side = l.line.role.side() == role.side();
                        if !same_side && l.width + width <= LYRIC_SIDE_SPACE {
                            // 左右两侧且放得下：保持并排
                            continue;
                        }
                        y = y.max(l.target_y + l.half_h + th * 0.5 + half_h);
                    }
                    y
                }
            };
            let item = &mut self.active_lyrics[i];
            item.target_y = target;
            if !item.placed {
                item.y = target;
                item.placed = true;
            }
        }
        let k = 1. - (-get_frame_time().clamp(0., 0.1) * 12.).exp();
        for lyric in &mut self.active_lyrics {
            lyric.y += (lyric.target_y - lyric.y) * k;
        }

        for lyric in &self.active_lyrics {
            let appear_progress = ((time - lyric.appear_start) / FADE_IN_TIME).clamp(0.0, 1.0);
            let disappear_progress = ((time - lyric.disappear_start) / FADE_OUT_TIME).clamp(0.0, 1.0);

            let alpha = (1.0 - disappear_progress) * appear_progress;
            if alpha <= 0.0 {
                continue;
            }

            let role = &lyric.line.role;

            let (x_pos, anchor_x, size) = match role {
                LyricRole::Main => (-1.0 + 0.1, 0.0, 0.8),
                LyricRole::Duet => (1.0 - 0.1, 1.0, 0.8),
                LyricRole::Background => (-1.0 + 0.1, 0.0, 0.5),
                LyricRole::BackgroundDuet => (1.0 - 0.1, 1.0, 0.5),
            };

            let base_y = lyrics_center_y + lyric.y;

            let alpha_value = match role {
                LyricRole::Background | LyricRole::BackgroundDuet => alpha * 0.6,
                _ => alpha,
            };

            let total_width = lyric.width;

            let mut current_x = 0.0;
            for (i, word) in lyric.line.words.iter().enumerate() {
                let word_width = ui.text(&word.text).size(size).measure().w;

                if time < word.start_time {
                    current_x += word_width;
                    continue;
                }

                let word_appear_progress = ((time - word.start_time) / FADE_IN_TIME).clamp(0.0, 1.0);
                let word_ease_progress = (word_appear_progress * std::f64::consts::PI / 2.0).sin() as f32;
                let word_float_offset = word_ease_progress * self.text_height * 0.3;

                let word_alpha = alpha_value * word_appear_progress;
                let color = Color::new(1., 1., 1., word_alpha as f32);

                let draw_x = if anchor_x == 0.0 {
                    // 左对齐：pos 即单词左边缘，anchor=0
                    x_pos as f32 + current_x
                } else {
                    // 右对齐：pos 即单词右边缘，anchor=1；需加上当前词宽
                    x_pos as f32 - total_width + current_x + word_width
                };

                let draw_y = base_y - word_float_offset;

                ui.text(&word.text)
                    .pos(draw_x, draw_y)
                    .anchor(if anchor_x == 0.0 { 0.0 } else { 1.0 }, 0.5)
                    .size(size)
                    .color(color)
                    .draw();

                current_x += word_width;
            }
        }
    }

    fn overlay_ui(&mut self, ui: &mut Ui, tm: &mut TimeManager) -> Result<()> {
        let is_replay = self.judge.is_replaying();
        let c = semi_white(self.res.alpha);
        let res = &mut self.res;
        if tm.paused() && !self.skip_done {
            let h = 1. / res.aspect_ratio;
            draw_rectangle(-1., -h, 2., h * 2., Color::new(0., 0., 0., 0.6));
            let o = if self.mode == GameMode::Exercise || is_replay { -0.3 } else { 0. };
            let s = 0.06;
            let w = 0.05;
            let no_retry = self.mode == GameMode::NoRetry;
            let disabled_color = semi_white(res.alpha * 0.4);
            let xchs = PREFER_ALT_UI.load(Ordering::Relaxed);
            // XCHS 暂停卡片（居中圆角卡 + 三行按钮），与 xcsim game_scene.rs 一致
            let xchs_card = Rect::new(-0.34, o - 0.28, 0.68, 0.56);
            let xchs_row = |row: i32| {
                let btn_h = 0.105;
                let gap = 0.022;
                Rect::new(xchs_card.x + 0.05, xchs_card.y + 0.16 + row as f32 * (btn_h + gap), xchs_card.w - 0.10, btn_h)
            };
            if xchs {
                let a = res.alpha;
                let pink = Color::new(1.0, 0.58, 0.706, a);
                let cream = Color::new(0.984, 0.973, 0.886, a);
                ui.fill_path(&xchs_card.feather(0.016).rounded(0.07), Color::new(0.949, 0.412, 0.580, 0.40 * a));
                ui.fill_path(&xchs_card.rounded(0.06), Color::new(0.165, 0.110, 0.180, 0.98 * a));
                ui.text("PAUSED")
                    .pos(0., xchs_card.y + 0.072)
                    .anchor(0.5, 0.5)
                    .no_baseline()
                    .size(0.92)
                    .color(cream)
                    .draw();
                ui.fill_path(&Rect::new(-0.06, xchs_card.y + 0.118, 0.12, 0.006).rounded(0.003), pink);
                let pill = |ui: &mut Ui, br: Rect, tex: &SafeTexture, label: &str, primary: bool, enabled: bool| {
                    let ea = if enabled { 1.0 } else { 0.4 };
                    if primary && enabled {
                        ui.fill_path(&br.rounded(0.05), Color::new(0.949, 0.412, 0.580, a));
                    } else {
                        ui.fill_path(&br.rounded(0.05), Color::new(0.243, 0.165, 0.255, 0.96 * a * ea));
                    }
                    let isz = br.h * 0.56;
                    let ir = Rect::new(br.x + 0.045, br.center().y - isz * 0.5, isz, isz);
                    let icon_c = if primary && enabled {
                        cream
                    } else {
                        Color::new(pink.r, pink.g, pink.b, pink.a * ea)
                    };
                    ui.fill_rect(ir, (tex.clone().into_inner(), ir, ScaleType::Fit, icon_c));
                    ui.text(label)
                        .pos(ir.right() + 0.035, br.center().y)
                        .anchor(0., 0.5)
                        .no_baseline()
                        .size(0.56)
                        .color(Color::new(cream.r, cream.g, cream.b, cream.a * ea))
                        .draw();
                };
                pill(ui, xchs_row(0), &res.icon_resume, "Resume", true, !self.dead);
                pill(ui, xchs_row(1), &res.icon_retry, "Retry", false, !no_retry);
                pill(ui, xchs_row(2), &res.icon_back, "Exit", false, true);
            } else {
                draw_texture_ex(
                    res.icon_back.clone().into_inner(),
                    -s * 3. - w,
                    -s + o,
                    c,
                    DrawTextureParams {
                        dest_size: Some(vec2(s * 2., s * 2.)),
                        ..Default::default()
                    },
                );
                let r = Rect::new(0., o, 0., 0.).feather(s);
                ui.fill_rect(r, (res.icon_retry.clone().into_inner(), r.feather(0.02), ScaleType::Fit, if no_retry { disabled_color } else { c }));
                draw_texture_ex(
                    res.icon_resume.clone().into_inner(),
                    s + w,
                    -s + o,
                    if self.dead { disabled_color } else { c },
                    DrawTextureParams {
                        dest_size: Some(vec2(s * 2., s * 2.)),
                        ..Default::default()
                    },
                );
            }
            if res.config.interactive {
                let mut clicked = None;
                for touch in Judge::get_touches() {
                    if touch.phase != TouchPhase::Started {
                        continue;
                    }
                    let p = touch.position;
                    if xchs {
                        if xchs_row(0).contains(p) {
                            clicked = Some(1);
                        } else if xchs_row(1).contains(p) {
                            clicked = Some(0);
                        } else if xchs_row(2).contains(p) {
                            clicked = Some(-1);
                        }
                        continue;
                    }
                    let p = Point::new(p.x, p.y);
                    for i in -1..=1 {
                        let ct = Point::new((s * 2. + w) * i as f32, o);
                        let d = p - ct;
                        if d.x.abs() <= s && d.y.abs() <= s {
                            clicked = Some(i);
                            break;
                        }
                    }
                }
                if no_retry && clicked == Some(0) || self.dead && clicked == Some(1) {
                    clicked = None;
                }
                let mut pos = self.music.position();
                if self.mode == GameMode::Exercise || is_replay {
                    pos = tm.now();
                }
                if clicked.is_some_and(|it| it != -1) && (tm.speed - res.config.speed as f64).abs() > 0.01 {
                    debug!("recreating music");
                    self.music = res.audio.create_music(
                        res.music.clone(),
                        MusicParams {
                            amplifier: res.config.volume_music as _,
                            playback_rate: res.config.speed as _,
                            ..Default::default()
                        },
                    )?;
                }
                match clicked {
                    Some(-1) => {
                        self.should_exit = true;
                        #[cfg(target_env = "ohos")]
                        miniquad::native::set_interceptor_state(false);
                    }
                    Some(0) => {
                        self.judge.discard_replay_record();
                        reset!(self, res, tm);
                        Self::start_replay_recording_with(&mut self.judge, res, self.replay_record_local_path.clone());
                        if self.mode == GameMode::Exercise {
                            self.judge.advance_to(&mut self.chart, self.exercise_range.start);
                        }
                        #[cfg(target_env = "ohos")]
                        miniquad::native::set_interceptor_state(true);
                    }
                    Some(1) => {
                        if self.mode == GameMode::Exercise && (tm.now() > self.exercise_range.end || tm.now() < self.exercise_range.start) {
                            tm.seek_to(self.exercise_range.start);
                            self.music.seek_to(self.exercise_range.start)?;
                            pos = self.exercise_range.start;
                        }
                        self.music.play()?;
                        res.time -= 3.;
                        let dst = pos - 3.;
                        if dst < 0. {
                            self.music.pause()?;
                            self.state = State::BeforeMusic;
                        } else {
                            self.music.seek_to(dst)?;
                        }
                        let now = tm.now();
                        tm.speed = res.config.speed as _;
                        tm.resume();
                        tm.seek_to(now - 3.);
                        self.pause_rewind = Some(tm.now() - 0.2);
                        #[cfg(target_env = "ohos")]
                        miniquad::native::set_interceptor_state(true);
                    }
                    _ => {}
                }
            }
            if self.mode == GameMode::Exercise {
                let asp = self.touch_scale();
                for touch in ui.ensure_touches() {
                    touch.position *= asp;
                }
                ui.scope(|ui| {
                    ui.dx(0.3);
                    ui.dy(-0.3);
                    ui.slider(tl!("speed"), 0.5..2.0, 0.05, &mut self.res.config.speed, Some(0.5));
                });
                ui.dy(0.06);
                let hw = 0.7;
                let h = 0.06;
                let eh = 0.12;
                let rad = 0.03;
                let sp = self.offset().min(0.) as f64;
                ui.fill_rect(Rect::new(-hw, -h, hw * 2., h * 2.), GRAY);
                let st = -hw + ((self.exercise_range.start - sp) / (self.res.track_length - sp)) as f32 * hw * 2.;
                let en = -hw + ((self.exercise_range.end - sp) / (self.res.track_length - sp)) as f32 * hw * 2.;
                let t = tm.now();
                let cur = -hw + ((t - sp) / (self.res.track_length - sp)) as f32 * hw * 2.;
                ui.fill_rect(Rect::new(st, -h, en - st, h * 2.), WHITE);
                ui.fill_rect(Rect::new(st, -eh, 0., eh + h).feather(0.005), BLUE);
                ui.fill_circle(st, -eh, rad, BLUE);
                if self.exercise_press.is_none() {
                    let r = ui.rect_to_global(Rect::new(st, -eh, 0., 0.).feather(rad));
                    self.exercise_press = Judge::get_touches()
                        .iter()
                        .find(|it| it.phase == TouchPhase::Started && r.contains(it.position))
                        .map(|it| (-1, it.id));
                }
                ui.fill_rect(Rect::new(en, -h, 0., eh + h).feather(0.005), RED);
                ui.fill_circle(en, eh, rad, RED);
                if self.exercise_press.is_none() {
                    let r = ui.rect_to_global(Rect::new(en, eh, 0., 0.).feather(rad));
                    self.exercise_press = Judge::get_touches()
                        .iter()
                        .find(|it| it.phase == TouchPhase::Started && r.contains(it.position))
                        .map(|it| (1, it.id));
                }
                ui.fill_rect(Rect::new(cur, -h, 0., h * 2.).feather(0.005), GREEN);
                ui.fill_circle(cur, 0., rad, GREEN);
                if self.exercise_press.is_none() {
                    let r = ui.rect_to_global(Rect::new(cur, 0., 0., 0.).feather(rad));
                    self.exercise_press = Judge::get_touches()
                        .iter()
                        .find(|it| it.phase == TouchPhase::Started && r.contains(it.position))
                        .map(|it| (0, it.id));
                }
                ui.text(fmt_time(t as f32)).pos(0., -0.23).anchor(0.5, 0.).size(0.8).draw();
                if let Some((ctrl, id)) = &self.exercise_press {
                    if let Some(touch) = Judge::get_touches().iter().rfind(|it| it.id == *id) {
                        let x = touch.position.x;
                        let p = (x + hw) as f64 / (hw * 2.) as f64 * (self.res.track_length - sp) + sp;
                        let p = if self.res.track_length - sp <= 3. || *ctrl == 0 {
                            p.clamp(sp, self.res.track_length)
                        } else {
                            p.clamp(
                                if *ctrl == -1 { sp } else { self.exercise_range.start + 3. },
                                if *ctrl == -1 {
                                    self.exercise_range.end - 3.
                                } else {
                                    self.res.track_length
                                },
                            )
                        };
                        if *ctrl == 0 {
                            tm.seek_to(p);
                            self.music.seek_to(p)?;
                            self.bad_notes.clear();
                            self.judge.reset();
                            self.chart.reset();
                            self.res.judge_line_color = self.res.res_pack.info.color_perfect();
                        } else {
                            *(if *ctrl == -1 {
                                &mut self.exercise_range.start
                            } else {
                                &mut self.exercise_range.end
                            }) = p;
                        }
                        if matches!(touch.phase, TouchPhase::Cancelled | TouchPhase::Ended) {
                            self.exercise_press = None;
                        }
                    }
                }
                ui.dy(0.2);
                let r = ui.text(tl!("to")).size(0.8).anchor(0.5, 0.).draw();
                let mut tx = ui
                    .text(fmt_time(self.exercise_range.start as f32))
                    .pos(r.x - 0.02, 0.)
                    .anchor(1., 0.)
                    .size(0.8)
                    .color(BLACK);
                let re = tx.measure();
                self.exercise_btns.0.set(tx.ui, re);
                tx.ui
                    .fill_rect(re.feather(0.01), Color::new(1., 1., 1., if self.exercise_btns.0.touching() { 0.5 } else { 1. }));
                tx.draw();

                let mut tx = ui
                    .text(fmt_time(self.exercise_range.end as f32))
                    .pos(r.right() + 0.02, 0.)
                    .size(0.8)
                    .color(BLACK);
                let re = tx.measure();
                self.exercise_btns.1.set(tx.ui, re);
                tx.ui
                    .fill_rect(re.feather(0.01), Color::new(1., 1., 1., if self.exercise_btns.1.touching() { 0.5 } else { 1. }));
                tx.draw();
                for touch in ui.ensure_touches() {
                    touch.position /= asp;
                }
            } else if is_replay {
                let asp = self.touch_scale();
                for touch in ui.ensure_touches() {
                    touch.position *= asp;
                }
                ui.dy(0.06);
                let hw = 0.7;
                let h = 0.06;
                let rad = 0.03;
                let track_length = self.res.track_length.max(1e-3);
                let t = self.res.time.clamp(0., track_length);
                let cur = -hw + (t / track_length) as f32 * hw * 2.;
                ui.fill_rect(Rect::new(-hw, -h, hw * 2., h * 2.), GRAY);
                ui.fill_rect(Rect::new(-hw, -h, cur + hw, h * 2.), WHITE);
                ui.fill_rect(Rect::new(cur, -h, 0., h * 2.).feather(0.005), GREEN);
                ui.fill_circle(cur, 0., rad, GREEN);
                if self.exercise_press.is_none() {
                    let r = ui.rect_to_global(Rect::new(-hw, -h, hw * 2., h * 2.).feather(rad));
                    self.exercise_press = Judge::get_touches()
                        .iter()
                        .find(|it| it.phase == TouchPhase::Started && r.contains(it.position))
                        .map(|it| (0, it.id));
                }
                ui.text(format!("{} / {}", fmt_time(t as f32), fmt_time(track_length as f32)))
                    .pos(0., -0.23)
                    .anchor(0.5, 0.)
                    .size(0.8)
                    .draw();
                if let Some((_, id)) = self.exercise_press {
                    let mut release_press = false;
                    if let Some(touch) = Judge::get_touches().into_iter().rfind(|it| it.id == id) {
                        let x = touch.position.x;
                        let p = ((x + hw) as f64 / (hw * 2.) as f64 * track_length).clamp(0., track_length);
                        let timeline_pos = p + self.offset() as f64;
                        tm.seek_to(timeline_pos);
                        self.music.seek_to(timeline_pos.max(0.))?;
                        self.res.time = p;
                        self.bad_notes.clear();
                        self.chart.reset();
                        self.judge.seek_replay_to(&mut self.chart, p);
                        self.res.judge_line_color = self.res.res_pack.info.color_perfect();
                        if matches!(touch.phase, TouchPhase::Cancelled | TouchPhase::Ended) {
                            release_press = true;
                        }
                    } else {
                        release_press = true;
                    }
                    if release_press {
                        self.exercise_press = None;
                    }
                }
                for touch in ui.ensure_touches() {
                    touch.position /= asp;
                }
            }
        }
        if let Some(time) = self.pause_rewind {
            let dt = tm.now() - time;
            let t = 3 - dt.floor() as i32;
            if t <= 0 {
                self.pause_rewind = None;
            } else {
                let a = (1. - dt as f32 / 3.) * 1.;
                let h = 1. / self.res.aspect_ratio;
                draw_rectangle(-1., -h, 2., h * 2., Color::new(0., 0., 0., a));
                ui.text(t.to_string()).anchor(0.5, 0.5).size(1.).color(c).draw();
            }
        }
        if self.res.config.touch_debug {
            for touch in Judge::get_touches() {
                ui.fill_circle(touch.position.x, touch.position.y, 0.04, Color { a: 0.4, ..RED });
            }
        }
        for pos in &self.touch_points {
            ui.fill_circle(pos.0, pos.1, 0.04, Color { a: 0.4, ..BLUE });
        }
        Ok(())
    }

    fn interactive(res: &Resource, state: &State) -> bool {
        res.config.interactive && matches!(state, State::Playing)
    }

    fn offset(&self) -> f32 {
        self.chart.offset + self.res.config.offset + self.info_offset
    }

    fn start_replay_recording_with(judge: &mut Judge, res: &Resource, chart_local_path: Option<String>) {
        let Some(chart_local_path) = chart_local_path else {
            return;
        };
        if judge.is_replaying() {
            return;
        }
        judge.start_recording(res.info.id, res.info.name.clone(), chart_local_path, res.info.level.clone(), res.info.offset, res.config.speed);
    }

    fn start_replay_recording(&mut self) {
        Self::start_replay_recording_with(&mut self.judge, &self.res, self.replay_record_local_path.clone());
    }

    fn save_replay_recording_with(judge: &mut Judge, record_save_fn: &Option<crate::replay::RecordSaveFn>) {
        if judge.is_replaying() {
            return;
        }
        let Some(mut rec) = judge.take_replay_record() else {
            return;
        };
        if rec.records.is_empty() {
            return;
        }

        let result = judge.result();
        rec.finalize(result.score as _, result.accuracy as _, result.max_combo as _, result.max_combo == result.num_of_notes);
        if let Some(f) = record_save_fn {
            if let Err(e) = f(rec) {
                tracing::warn!("failed to save replay: {e:?}");
            }
        }
    }

    fn save_replay_recording(&mut self) {
        Self::save_replay_recording_with(&mut self.judge, &self.record_save_fn);
    }

    fn tweak_offset(&mut self, ui: &mut Ui, ita: bool) {
        ui.scope(|ui| {
            let width = 0.55;
            let height = 0.4;
            ui.dx(1. - width - 0.02);
            ui.dy(ui.top - height - 0.02);
            ui.fill_rect(Rect::new(0., 0., width, height), GRAY);
            ui.dy(0.02);
            ui.text(tl!("adjust-offset")).pos(width / 2., 0.).anchor(0.5, 0.).size(0.7).draw();
            ui.dy(0.16);
            let r = ui
                .text(format!("{}ms", (self.info_offset * 1000.).round() as i32))
                .pos(width / 2., 0.)
                .anchor(0.5, 0.)
                .size(0.6)
                .no_baseline()
                .draw();
            let d = 0.14;
            if ui.button("lg_sub", Rect::new(d, r.center().y, 0., 0.).feather(0.026), "-") && ita {
                self.info_offset -= 0.05;
            }
            if ui.button("lg_add", Rect::new(width - d, r.center().y, 0., 0.).feather(0.026), "+") && ita {
                self.info_offset += 0.05;
            }
            let d = 0.08;
            if ui.button("sm_sub", Rect::new(d, r.center().y, 0., 0.).feather(0.022), "-") && ita {
                self.info_offset -= 0.005;
            }
            if ui.button("sm_add", Rect::new(width - d, r.center().y, 0., 0.).feather(0.022), "+") && ita {
                self.info_offset += 0.005;
            }
            let d = 0.03;
            if ui.button("ti_sub", Rect::new(d, r.center().y, 0., 0.).feather(0.017), "-") && ita {
                self.info_offset -= 0.001;
            }
            if ui.button("ti_add", Rect::new(width - d, r.center().y, 0., 0.).feather(0.017), "+") && ita {
                self.info_offset += 0.001;
            }
            ui.dy(0.14);
            let pad = 0.02;
            let spacing = 0.01;
            let mut r = Rect::new(pad, 0., (width - pad * 2. - spacing * 2.) / 3., 0.06);
            if ui.button("cancel", r, tl!("offset-cancel")) {
                self.next_scene = Some(NextScene::PopWithResult(Box::new(None::<f32>)));
            }
            r.x += r.w + spacing;
            if ui.button("reset", r, tl!("offset-reset")) {
                self.info_offset = 0.;
            }
            r.x += r.w + spacing;
            if ui.button("save", r, tl!("offset-save")) {
                self.next_scene = Some(NextScene::PopWithResult(Box::new(Some(self.info_offset))));
            }
        });
    }
    pub fn get_avg_fps(&self) -> Option<f32> {
        if self.fps_frame_count > 0 && self.fps_total_time > 0.0 {
            Some(self.fps_frame_count as f32 / self.fps_total_time as f32)
        } else {
            None
        }
    }
}

#[inline]
fn transform_touch_pos(pos: Vec2) -> Vec2 {
    let vp = get_viewport();
    vec2(
        (pos.x - vp.0 as f32) / vp.2 as f32 * 2. - 1.,
        ((pos.y - (screen_height() - (vp.1 + vp.3) as f32)) / vp.3 as f32 * 2. - 1.) / (vp.2 as f32 / vp.3 as f32),
    )
}

impl Drop for GameScene {
    fn drop(&mut self) {
        // 副屏显示：结算界面返回时会直接弹出两层，这里兜底隐藏游玩信息
        crate::secondary::publish_gameplay(None);
    }
}

impl Scene for GameScene {
    fn enter(&mut self, tm: &mut TimeManager, target: Option<RenderTarget>) -> Result<()> {
        #[cfg(target_arch = "wasm32")]
        on_game_start();
        #[cfg(target_env = "ohos")]
        miniquad::native::set_interceptor_state(true);
        #[cfg(target_os = "windows")]
        windows_ime::disable();
        self.music = Self::new_music(&mut self.res)?;
        self.res.camera.render_target = target;
        tm.speed = self.res.config.speed as _;
        tm.adjust_time = self.res.config.adjust_time;
        reset!(self, self.res, tm);
        set_camera(&self.res.camera);
        self.first_in = true;
        self.skip_bar_active = false;
        self.skip_bar_retracting = false;
        self.skip_bar_from_corners = false;
        self.skip_bar_progress = 0.0;
        self.skip_alt_s_hold_time = 0.0;
        self.skip_countdown = 3.0;
        self.skip_white_bar_progress = 0.0;
        self.skip_done = false;
        self.skip_transition_progress = 0.0;
        self.skip_wait_timer = 0.0;
        self.skip_fade_out_progress = 0.0;
        self.skip_alt_must_release = is_key_down(KeyCode::LeftAlt);
        self.skip_gp_combo_must_release = false;
        self.skip_instant = false;
        self.corner_skip_touch_ids = [None; 4];
        self.track_skipped = false;
        if self.replay_record_local_path.is_some() && !self.judge.is_recording_replay() {
            self.start_replay_recording();
        }
        Ok(())
    }

    fn pause(&mut self, tm: &mut TimeManager) -> Result<()> {
        if !tm.paused() {
            self.pause_rewind = None;
            self.music.pause()?;
            self.pause_media_musics();
            tm.pause();
            self.game_paused = true;
            #[cfg(target_os = "windows")]
            if let Some(s) = &self.smtc {
                let _ = s.set_paused(true);
                let _ = s.update_timeline(0.0, self.res.track_length, self.music.position());
            }
        }
        #[cfg(target_env = "ohos")]
        miniquad::native::set_interceptor_state(false);
        #[cfg(target_os = "windows")]
        windows_ime::enable();
        Ok(())
    }

    fn resume(&mut self, tm: &mut TimeManager) -> Result<()> {
        if !matches!(self.state, State::Playing) {
            tm.resume();
        }
        self.game_paused = false;
        self.resume_media_musics();
        #[cfg(target_os = "windows")]
        if let Some(s) = &self.smtc {
            let _ = s.set_paused(false);
            let _ = s.update_timeline(0.0, self.res.track_length, self.music.position());
        }
        #[cfg(target_os = "windows")]
        windows_ime::disable();
        Ok(())
    }

    fn update(&mut self, tm: &mut TimeManager) -> Result<()> {
        // 处理来自 SMTC 的按钮命令（Windows 独占）：先收集，释放借用后再执行
        #[cfg(target_os = "windows")]
        {
            let mut cmds: Vec<SmtcCommand> = Vec::new();
            if let Some(s) = &self.smtc {
                while let Some(c) = s.try_recv() {
                    cmds.push(c);
                }
            }
            for cmd in cmds {
                match cmd {
                    SmtcCommand::Play => {
                        if tm.paused() {
                            self.music.play()?;
                            tm.resume();
                            self.resume_media_musics();
                            self.game_paused = false;
                            if let Some(s) = &self.smtc {
                                let _ = s.set_paused(false);
                            }
                        }
                    }
                    SmtcCommand::Pause => {
                        if !tm.paused() {
                            self.pause(tm)?;
                        }
                    }
                    SmtcCommand::Next => {
                        if !self.skip_done && !self.track_skipped {
                            self.skip_done = true;
                            self.track_skipped = true;
                            crate::ui::track_skip_sfx();
                            self.skip_bar_active = false;
                            self.skip_bar_retracting = false;
                            self.skip_bar_from_corners = false;
                            self.skip_transition_progress = 0.0;
                            self.skip_wait_timer = 0.0;
                            self.skip_fade_out_progress = 0.0;
                            self.skip_instant = true;
                        }
                    }
                    SmtcCommand::Previous => {
                        self.should_exit = true;
                    }
                }
            }
        }
        self.res.audio.recover_if_needed()?;
        if matches!(self.state, State::Playing) {
            tm.update(self.music.position());
        }
        #[cfg(target_os = "windows")]
        if let Some(s) = &self.smtc {
            let now = tm.real_time();
            if now - self.smtc_last_timeline > 0.25 {
                self.smtc_last_timeline = now;
                let end = self.res.track_length;
                let pos = self.music.position();
                let _ = s.update_timeline(0.0, end, pos);
            }
        }
        if self.mode == GameMode::Exercise && tm.now() > self.exercise_range.end && !tm.paused() {
            let state = self.state.clone();
            reset!(self, self.res, tm);
            self.state = state;
            tm.seek_to(self.exercise_range.start);
            tm.pause();
            self.music.pause()?;
            self.pause_media_musics();
            #[cfg(target_env = "ohos")]
            miniquad::native::set_interceptor_state(false);
        }
        let offset = self.offset();
        let time = tm.now();
        let time = match self.state {
            State::Starting => {
                if time >= Self::BEFORE_TIME {
                    self.res.alpha = 1.;
                    self.state = State::BeforeMusic;
                    tm.reset();
                    tm.seek_to(if self.mode == GameMode::Exercise {
                        self.exercise_range.start
                    } else {
                        offset.min(0.) as f64
                    });
                    self.last_update_time = tm.real_time();
                    if self.first_in && self.mode == GameMode::Exercise {
                        tm.pause();
                        self.first_in = false;
                    }
                    tm.now()
                } else {
                    #[cfg(target_os = "windows")]
                    {
                        // wtf bro. why must particles exist on Windows?
                        let emitter_config = self.res.emitter.emitter.config.clone();
                        let emitter_square_config = self.res.emitter.emitter_square.config.clone();
                        self.res.emitter.emitter.config.size = 0.0;
                        self.res.emitter.emitter_square.config.size = 0.0;
                        self.res.emitter.emitter.emit(vec2(0.0, 0.0), 1);
                        self.res.emitter.emitter_square.emit(vec2(0.0, 0.0), 1);
                        self.res.emitter.emitter.config = emitter_config;
                        self.res.emitter.emitter_square.config = emitter_square_config;
                    }
                    self.res.alpha = (1. - (1. - time / Self::BEFORE_TIME).powi(3)) as f32;
                    if self.mode == GameMode::Exercise {
                        self.exercise_range.start
                    } else {
                        offset as f64
                    }
                }
            }
            State::BeforeMusic => {
                if time >= 0.0 {
                    self.music.seek_to(time)?;
                    if !tm.paused() {
                        self.music.play()?;
                    }
                    self.state = State::Playing;
                }
                time
            }
            State::Playing => {
                if (!self.skip_done || self.update_fn.is_some()) && time > self.res.track_length + WAIT_TIME {
                    self.state = State::Ending;
                    #[cfg(target_env = "ohos")]
                    miniquad::native::set_interceptor_state(false);
                }
                time
            }
            State::Ending => {
                let t = time - self.res.track_length - WAIT_TIME;
                if t >= AFTER_TIME + 0.3 {
                    let is_replay = self.judge.is_replaying();

                    // Persist any recorded replay before the scene tears down.
                    self.save_replay_recording();

                    let mut record_data = None;
                    // TODO strengthen the protection
                    #[cfg(closed)]
                    if !self.track_skipped {
                        if let Some(upload_fn) = &self.upload_fn {
                            if !self.res.config.offline_mode
                                && !self.res.config.mods.intersects(Mods::UNRATED)
                                && !self.res.config.use_keyboard
                                && self.res.config.speed >= 1.0 - 1e-3
                            {
                                if let Some(player) = &self.player {
                                    if let Some(chart) = &self.res.info.id {
                                        record_data = Some(encode_record(self, player.id, *chart));
                                    }
                                }
                            }
                        }
                    }
                    let result = self.judge.result();
                    let record = if self.track_skipped || self.res.config.mods.intersects(Mods::UNRATED) || self.res.config.speed < 1.0 - 1e-3 {
                        None
                    } else {
                        // 记录真实成绩，供联机面板在游戏结束后上报
                        *MP_RESULT.lock().unwrap() = Some(MpResult {
                            score: result.score,
                            accuracy: result.accuracy as f32,
                            full_combo: result.max_combo == result.num_of_notes,
                            max_combo: result.max_combo,
                            perfect: result.counts[0],
                            good: result.counts[1],
                            bad: result.counts[2],
                            miss: result.counts[3],
                        });
                        Some(SimpleRecord {
                            score: result.score as _,
                            accuracy: result.accuracy as _,
                            full_combo: result.max_combo == result.num_of_notes,
                        })
                    };
                    self.next_scene = match self.mode {
                        GameMode::Normal | GameMode::NoRetry | GameMode::View => {
                            let historic_best = self.player.as_ref().map_or(0, |it| it.historic_best);
                            // Don't update local best / upload during replay playback.
                            if !is_replay {
                                if let Some(new_rec) = &record {
                                    if let Some(f) = &self.save_fn {
                                        f(new_rec.clone())?;
                                    }
                                    if let Some(best) = &mut self.best_record {
                                        best.update(new_rec);
                                    } else {
                                        self.best_record = record.clone();
                                    }
                                    if let Some(best) = &self.best_record {
                                        if let Some(player) = &mut self.player {
                                            player.historic_best = player.historic_best.max(best.score as _);
                                        }
                                    }
                                }
                            }
                            Some(NextScene::Overlay(Box::new(EndingScene::new(
                                self.res.background.clone(),
                                self.res.illustration.clone(),
                                self.res.player.clone(),
                                self.res.icons.clone(),
                                self.res.icon_retry.clone(),
                                self.res.icon_proceed.clone(),
                                self.res.mod_icons.clone(),
                                self.res.info.clone(),
                                self.judge.result(),
                                &self.res.config,
                                self.res.res_pack.ending.clone(),
                                if is_replay { None } else { self.upload_fn.as_ref().map(Arc::clone) },
                                self.player.as_ref().map(|it| it.rks),
                                historic_best,
                                if is_replay { None } else { record_data },
                                if is_replay { None } else { self.best_record.clone() },
                                if self.res.config.show_avg_fps { self.get_avg_fps() } else { None },
                            )?)))
                        }
                        GameMode::TweakOffset => Some(NextScene::PopWithResult(Box::new(None::<f32>))),
                        GameMode::Exercise => None,
                        GameMode::OffsetTrial => Some(NextScene::Pop),
                        GameMode::Tutorial => Some(NextScene::Pop),
                    };
                }
                if self.skip_done && self.update_fn.is_some() {
                    let dt = get_frame_time();
                    self.skip_fade_out_progress = (self.skip_fade_out_progress + dt / 0.5).min(1.0);
                    if self.skip_fade_out_progress >= 1.0 {
                        self.skip_done = false;
                        self.skip_transition_progress = 0.0;
                        self.skip_fade_out_progress = 0.0;
                        self.skip_wait_timer = 0.0;
                        self.skip_instant = false;
                        self.corner_skip_touch_ids = [None; 4];
                    }
                }
                self.res.alpha = (1. - (t / AFTER_TIME).min(1.).powi(2)) as f32;
                self.res.track_length
            }
        };
        let time = (time - offset as f64).max(0.);
        self.res.time = time;
        if !self.skip_done && !tm.paused() && self.pause_rewind.is_none() && self.mode != GameMode::View {
            self.gl.quad_gl.viewport(self.res.camera.viewport);
            self.judge.update(&mut self.res, &mut self.chart, &mut self.bad_notes);
            self.gl.quad_gl.viewport(None);
        }
        if let Some(update) = &mut self.update_fn {
            update(self.res.time, &mut self.res, &mut self.judge);
        }
        let counts = self.judge.counts();
        self.res.judge_line_color = if counts[2] + counts[3] == 0 && self.res.config.ap_fc_indicator {
            if counts[1] == 0 {
                self.res.res_pack.info.color_perfect()
            } else {
                self.res.res_pack.info.color_good()
            }
        } else {
            WHITE
        };
        if !self.dead
            && !self.skip_done
            && matches!(self.state, State::Playing)
            && (self.res.config.mods.contains(Mods::INSTANT_DEATH_AP) && counts[1] + counts[2] + counts[3] > 0
                || self.res.config.mods.contains(Mods::INSTANT_DEATH_FC) && counts[2] + counts[3] > 0)
        {
            self.skip_done = true;
            self.track_skipped = true;
            crate::ui::track_skip_sfx();
            self.skip_transition_progress = 0.0;
            self.skip_wait_timer = 0.0;
            self.skip_fade_out_progress = 0.0;
            self.skip_bar_active = false;
            self.skip_bar_retracting = false;
            self.skip_instant = true;
            #[cfg(target_env = "ohos")]
            miniquad::native::set_interceptor_state(false);
        }
        self.res.judge_line_color.a *= self.res.alpha;
        let aspect_ratio = self.res.aspect_ratio;
        self.chart.update(&mut self.res);

        // Health bar mod: deduct HP on Good/Bad/Miss, trigger skip when HP <= 0
        if self.res.config.mods.contains(Mods::HEALTH_BAR) && !self.skip_done && matches!(self.state, State::Playing) {
            let counts = self.judge.counts();
            let good_delta = counts[1].saturating_sub(self.last_judge_counts[1]);
            let bad_delta = counts[2].saturating_sub(self.last_judge_counts[2]);
            let miss_delta = counts[3].saturating_sub(self.last_judge_counts[3]);
            if good_delta > 0 || bad_delta > 0 || miss_delta > 0 {
                self.health -= (good_delta as f32) * 1.0 + (bad_delta as f32) * 2.0 + (miss_delta as f32) * 5.0;
                self.last_judge_counts = counts;
                if self.health <= 0.0 {
                    self.health = 0.0;
                    self.skip_done = true;
                    self.track_skipped = true;
                    self.skip_transition_progress = 0.0;
                    self.skip_wait_timer = 0.0;
                    self.skip_fade_out_progress = 0.0;
                    self.skip_bar_active = false;
                    self.skip_bar_retracting = false;
                    self.skip_instant = true;
                    #[cfg(target_env = "ohos")]
                    miniquad::native::set_interceptor_state(false);
                }
            } else {
                self.last_judge_counts = counts;
            }
        }

        self.update_lyrics(time);

        let gamepad_frame = if self.res.config.use_keyboard {
            crate::gamepad::last_frame()
        } else {
            GamepadFrame::default()
        };

        if !self.skip_done {
            if self.res.config.interactive && (is_key_pressed(KeyCode::Space) || gamepad_frame.menu_pressed) {
                if tm.paused() {
                    if matches!(self.state, State::Playing) {
                        self.music.play()?;
                        tm.resume();
                        self.resume_media_musics();
                    }
                } else if matches!(self.state, State::Playing | State::BeforeMusic) {
                    if !self.music.paused() {
                        self.music.pause()?;
                    }
                    self.pause_media_musics();
                    tm.pause();
                }
            }
            if Self::interactive(&self.res, &self.state) {
                if is_key_pressed(KeyCode::Left) && self.res.config.use_keyboard {
                    self.res.time -= 1.;
                    let dst = (self.music.position() - 1.).max(0.);
                    self.music.seek_to(dst)?;
                    tm.seek_to(dst);
                }
                if is_key_pressed(KeyCode::Right) && self.res.config.use_keyboard {
                    self.res.time += 5.;
                    let dst = (self.music.position() + 5.).min(self.res.track_length);
                    self.music.seek_to(dst)?;
                    tm.seek_to(dst);
                }
                if is_key_pressed(KeyCode::Q) {
                    self.should_exit = true;
                }
            }
        }
        for e in &mut self.effects {
            e.update(&self.res);
        }
        if let Some((id, text)) = take_input() {
            let offset = self.offset().min(0.);
            match id.as_str() {
                "exercise_start" => {
                    if let Some(t) = parse_time(&text) {
                        if !(offset as f64..self.res.track_length.min(self.exercise_range.end - 3.).max(offset as f64)).contains(&t) {
                            show_message(tl!("ex-time-out-of-range")).error();
                        } else {
                            self.exercise_range.start = t;
                            show_message(tl!("ex-time-set")).ok();
                        }
                    } else {
                        show_message(tl!("ex-invalid-format")).error();
                    }
                }
                "exercise_end" => {
                    if let Some(t) = parse_time(&text) {
                        if !((self.exercise_range.start + 3.).max(offset as f64).min(self.res.track_length)..self.res.track_length).contains(&t) {
                            show_message(tl!("ex-time-out-of-range")).error();
                        } else {
                            self.exercise_range.end = t;
                            show_message(tl!("ex-time-set")).ok();
                        }
                    } else {
                        show_message(tl!("ex-invalid-format")).error();
                    }
                }
                _ => return_input(id, text),
            }
        }
        // Alt+S skip bar
        if self.skip_alt_must_release && !is_key_down(KeyCode::LeftAlt) {
            self.skip_alt_must_release = false;
        }
        let alt_s_down = !self.skip_alt_must_release && is_key_down(KeyCode::LeftAlt) && is_key_down(KeyCode::S);

        // Gamepad LB+RB+LT+RT combo
        let gp_nav = crate::gamepad::nav_input_static();
        if self.skip_gp_combo_must_release && !gp_nav.skip_combo {
            self.skip_gp_combo_must_release = false;
        }
        let gp_skip_down = !self.skip_gp_combo_must_release && gp_nav.skip_combo;

        if !self.skip_done {
            // detect four corners pressed
            let corner_margin = 0.2;
            let half_h = 1.0 / aspect_ratio;
            let mut corners_pressed = [false; 4];
            for touch in touches() {
                if touch.phase != TouchPhase::Ended {
                    let pos = transform_touch_pos(touch.position);
                    let x = pos.x;
                    let y = pos.y;
                    if x < -1.0 + corner_margin && y < -half_h + corner_margin {
                        corners_pressed[0] = true;
                    } else if x > 1.0 - corner_margin && y < -half_h + corner_margin {
                        corners_pressed[1] = true;
                    } else if x < -1.0 + corner_margin && y > half_h - corner_margin {
                        corners_pressed[2] = true;
                    } else if x > 1.0 - corner_margin && y > half_h - corner_margin {
                        corners_pressed[3] = true;
                    }
                }
            }
            let all_four_corners = corners_pressed.iter().all(|&b| b);
            let corner_fingers_alive = if self.skip_bar_from_corners {
                self.corner_skip_touch_ids
                    .iter()
                    .all(|id| id.map_or(false, |id| touches().iter().any(|t| t.id == id && t.phase != TouchPhase::Ended)))
            } else {
                false
            };
            let skip_activated =
                alt_s_down || gp_skip_down || (self.skip_bar_from_corners && corner_fingers_alive) || (all_four_corners && !self.skip_bar_active);

            if skip_activated {
                self.skip_bar_retracting = false;
                self.skip_bar_from_corners = !alt_s_down && !gp_skip_down;
                if !self.skip_bar_active {
                    self.skip_bar_active = true;
                    self.skip_bar_progress = 0.0;
                    self.skip_alt_s_hold_time = 0.0;
                    if all_four_corners {
                        let mut ids = [None; 4];
                        for touch in touches() {
                            if touch.phase != TouchPhase::Ended {
                                let pos = transform_touch_pos(touch.position);
                                let x = pos.x;
                                let y = pos.y;
                                if x < -1.0 + corner_margin && y < -half_h + corner_margin && ids[0].is_none() {
                                    ids[0] = Some(touch.id);
                                } else if x > 1.0 - corner_margin && y < -half_h + corner_margin && ids[1].is_none() {
                                    ids[1] = Some(touch.id);
                                } else if x < -1.0 + corner_margin && y > half_h - corner_margin && ids[2].is_none() {
                                    ids[2] = Some(touch.id);
                                } else if x > 1.0 - corner_margin && y > half_h - corner_margin && ids[3].is_none() {
                                    ids[3] = Some(touch.id);
                                }
                            }
                        }
                        self.corner_skip_touch_ids = ids;
                    }
                }
                let dt = get_frame_time();
                self.skip_alt_s_hold_time += dt;
                self.skip_bar_progress = (self.skip_bar_progress + dt / 0.3).min(1.0);
                self.skip_countdown = (3.0 - self.skip_alt_s_hold_time).max(0.0);
                self.skip_white_bar_progress = (self.skip_alt_s_hold_time / 3.0).min(1.0);
                if self.skip_countdown <= 0.0 {
                    self.skip_done = true;
                    self.track_skipped = true;
                    crate::ui::track_skip_sfx();
                    self.skip_bar_active = false;
                    self.skip_bar_retracting = false;
                    self.skip_bar_from_corners = false;
                    self.skip_transition_progress = 0.0;
                    self.skip_wait_timer = 0.0;
                    if gp_skip_down {
                        self.skip_gp_combo_must_release = true;
                    }
                }
            } else if self.skip_bar_active {
                if !self.skip_bar_retracting {
                    self.skip_bar_retracting = true;
                }
                let dt = get_frame_time();
                self.skip_bar_progress = (self.skip_bar_progress - dt / 0.3).max(0.0);
                if self.skip_bar_progress <= 0.0 {
                    self.skip_bar_active = false;
                    self.skip_bar_retracting = false;
                    self.skip_bar_from_corners = false;
                    self.corner_skip_touch_ids = [None; 4];
                    self.skip_alt_s_hold_time = 0.0;
                    self.skip_countdown = 3.0;
                    self.skip_white_bar_progress = 0.0;
                }
            }
        } else {
            let dt = get_frame_time();
            if self.skip_transition_progress < 1.0 {
                self.skip_transition_progress = (self.skip_transition_progress + dt / 0.5).min(1.0);
            } else if self.update_fn.is_some() {
                // 多人游戏：保持遮罩显示，等待音乐结束进入 State::Ending 后再渐隐
                if self.skip_wait_timer < 0.3 {
                    self.skip_wait_timer += dt;
                }
            } else if self.skip_fade_out_progress < 1.0 {
                self.skip_wait_timer += dt;
                let wait_time = 3.0;
                if self.skip_wait_timer >= wait_time {
                    self.skip_fade_out_progress = (self.skip_fade_out_progress + dt / 0.5).min(1.0);
                }
            } else {
                if !self.music.paused() {
                    self.music.pause()?;
                }
                self.finish_and_show_result()?;
                self.skip_done = false;
                self.skip_transition_progress = 0.0;
                self.skip_fade_out_progress = 0.0;
                self.skip_wait_timer = 0.0;
                self.skip_instant = false;
                self.corner_skip_touch_ids = [None; 4];
                return Ok(());
            }
        }
        // 副屏显示：发布实时游玩状态
        crate::secondary::publish_gameplay(Some(crate::secondary::GameplayState {
            name: self.res.info.name.clone(),
            score: self.judge.score(),
            counts: self.judge.counts(),
            accuracy: self.judge.real_time_accuracy() as f32,
            xcsim: self.xcsim,
            shiny_perfect: self.judge.shiny_perfect(),
        }));
        Ok(())
    }

    fn touch(&mut self, tm: &mut TimeManager, touch: &Touch) -> Result<bool> {
        if self.skip_done {
            return Ok(false);
        }
        if self.mode == GameMode::Exercise && tm.paused() {
            let touch = Touch {
                position: touch.position * self.touch_scale(),
                ..touch.clone()
            };
            if self.exercise_btns.0.touch(&touch) {
                request_input("exercise_start", InputBox::new().default_text(fmt_time(self.exercise_range.start as f32)));
                return Ok(true);
            }
            if self.exercise_btns.1.touch(&touch) {
                request_input("exercise_end", InputBox::new().default_text(fmt_time(self.exercise_range.end as f32)));
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn render(&mut self, tm: &mut TimeManager, ui: &mut Ui) -> Result<()> {
        if self.res.config.show_avg_fps {
            let current_time = tm.real_time();
            if matches!(self.state, State::Playing) && !tm.paused() {
                let frame_delta = current_time - self.fps_last_frame_time;
                self.fps_total_time += frame_delta;
                self.fps_frame_count += 1;
            }
            self.fps_last_frame_time = current_time;
        }

        // 拍点基准：优先用音频实际播放位置（music.position()），它能吸收音频设备启动/缓冲延迟；
        // 时间轴 tm.now() 从调用 play() 那一刻起算，音频真正出声往往要晚几十到几百毫秒，
        // 直接用时间轴会让动画相对听到的音乐「提前」。
        // 之后减去谱面文件与 info.yml 的延迟，得到谱面时间。
        let audio_pos = if matches!(self.state, State::Playing | State::Ending) {
            let pos = self.music.position();
            if pos > 0. && (pos - tm.now()).abs() < 3. {
                pos
            } else if tm.now() < 1. {
                // 音频尚未真正开始输出，先停在 0 等待
                0.
            } else {
                // 后端不上报 position 时退回时间轴，避免卡死
                tm.now()
            }
        } else {
            tm.now()
        };
        let sync = self.res.realtime_bg.as_ref().map_or(0., |it| it.sync_offset());
        // Starting 是进入场景的淡入阶段，此时时间轴会被重置，不计拍；
        // 之后若仍处于前置空白（时间 < 0），也保持静态不发拍。
        // 需要在借用 self.res 之前算好，避免同时可变/不可变借用 self。
        let fx_chart_time = if matches!(self.state, State::Starting) {
            -1.
        } else {
            audio_pos - self.offset() as f64 + sync
        };
        let fx_beat = if fx_chart_time >= 0. {
            self.chart.bpm_list.borrow_mut().beat(fx_chart_time)
        } else {
            -1.
        };

        let scene_target = self.res.camera.render_target.clone();
        let res = &mut self.res;
        let asp = ui.viewport.2 as f32 / ui.viewport.3 as f32;
        res.update_size(ui.viewport);
        // Preserve the scene's output target. Offline video rendering assigns
        // an offscreen target when the scene enters; dropping it here sends
        // gameplay to the window while the capture keeps showing LoadingScene.
        set_camera(&res.camera);

        if let Some(dbg) = &mut res.dynamic_bg {
            let vp = ui.viewport;
            dbg.update(tm.now() as f32, vp, Some(tm.now() as f32));
            // 同步 Resource 持有的背景纹理句柄，因为 DynamicBackground 的 Clone 会创建独立的输出纹理
            res.background = dbg.texture();
        }
        if let Some(rbg) = &mut res.realtime_bg {
            rbg.update(fx_chart_time as f32, ui.viewport, fx_beat);
            // 视口变化时渲染目标会重建，因此每帧同步纹理句柄
            res.background = rbg.texture();
        }

        // Keep ordinary gameplay on the direct path, independent of the MSAA
        // preference. MSAA is only useful here when a post-processing effect
        // needs a source texture; routing a plain chart through the offscreen
        // resolve path can leave stale frame contents on some mobile/desktop
        // backends, making hit particles appear to feed back into the screen.
        let direct_chart = res.no_effect || (self.effects.is_empty() && self.chart.extra.effects.is_empty());
        let chart_target = if direct_chart { res.chart_target.take() } else { None };
        let no_effect = if direct_chart {
            Some(std::mem::replace(&mut res.no_effect, true))
        } else {
            None
        };
        let msaa = res.config.sample_count > 1;
        let chart_onto = if direct_chart {
            None
        } else {
            res.chart_target
                .as_ref()
                .map(|target| if msaa { target.input() } else { target.output() })
        };
        let chart_camera = Camera2D {
            target: res.camera.target,
            offset: res.camera.offset,
            rotation: res.camera.rotation,
            zoom: res.camera.zoom,
            viewport: if direct_chart { res.camera.viewport } else { None },
            render_target: chart_onto.clone().or_else(|| scene_target.clone()),
        };
        set_camera(&chart_camera);
        clear_background(BLACK);
        draw_background(res.background.clone().into_inner(), ui.viewport);

        let h = 1. / res.aspect_ratio;

        draw_rectangle(-1., -h, 2., h * 2., Color::new(0., 0., 0., res.alpha * res.info.background_dim));

        self.chart.render(ui, res);
        if let Some(no_effect) = no_effect {
            res.no_effect = no_effect;
            res.chart_target = chart_target;
        } else if let Some(target) = &res.chart_target {
            set_camera(&Camera2D {
                target: res.camera.target,
                offset: res.camera.offset,
                rotation: res.camera.rotation,
                zoom: res.camera.zoom,
                viewport: None,
                render_target: Some(target.output()),
            });
        }

        self.bad_notes.retain(|dummy| dummy.render(res));
        let t = tm.real_time();
        let dt = (t - std::mem::replace(&mut self.last_update_time, t)) as f32;
        if res.config.particle {
            res.emitter.draw(dt);
        }

        if self.mode == GameMode::TweakOffset {
            push_camera_state();
            self.gl.quad_gl.viewport(None);
            set_camera(&Camera2D {
                zoom: vec2(1., -screen_aspect()),
                render_target: self
                    .res
                    .chart_target
                    .as_ref()
                    .map(|it| it.output())
                    .or(self.res.camera.render_target.clone()),
                ..Default::default()
            });
            self.tweak_offset(ui, Self::interactive(&self.res, &self.state));
            pop_camera_state();
        }

        if !direct_chart {
            if !self.res.no_effect && !self.effects.is_empty() {
                push_camera_state();
                set_camera(&Camera2D {
                    zoom: vec2(1., asp),
                    ..Default::default()
                });
                for effect in &self.effects {
                    effect.render(&mut self.res);
                }
                pop_camera_state();
            }
            if let Some(target) = &self.res.chart_target {
                self.gl.flush();
                set_camera(&Camera2D {
                    zoom: vec2(1., asp),
                    render_target: self.res.camera.render_target.clone(),
                    viewport: Some(ui.viewport),
                    ..Default::default()
                });
                draw_texture_ex(
                    target.output().texture,
                    -1.,
                    -ui.top,
                    WHITE,
                    DrawTextureParams {
                        dest_size: Some(vec2(2., ui.top * 2.)),
                        ..Default::default()
                    },
                );
            }
        }

        // Keep the HUD outside the chart render target and post-processing
        // chain. Otherwise hit effects can tint the UI, and the UI itself is
        // fed back into the next frame's render-target texture.
        let mut hud_camera = ui.camera();
        hud_camera.render_target = scene_target;
        set_camera(&hud_camera);
        self.ui(ui, tm)?;
        self.render_lyrics(ui, self.res.time);
        self.overlay_ui(ui, tm)?;

        if self.mode == GameMode::OffsetTrial && matches!(self.state, State::Ending) {
            push_camera_state();
            self.gl.quad_gl.viewport(None);
            set_camera(&Camera2D {
                zoom: vec2(1., asp),
                ..Default::default()
            });
            let time = tm.now();
            let t = (time - self.res.track_length - WAIT_TIME).max(0.);
            let p = (t / (AFTER_TIME + 0.3)).min(1.).powi(2) as f32;
            draw_rectangle(-1., -ui.top, 2., ui.top * 2., Color::new(0., 0., 0., p));
            pop_camera_state();
        }

        // 实时性能监测（左上角）
        if self.res.config.performance_monitor {
            let current_time = tm.real_time();
            crate::perf_monitor::PerfMonitor::update(current_time, 0.0);

            let snap = crate::perf_monitor::PerfMonitor::snapshot();
            let mut lines: Vec<String> = vec![format!("FPS {:.0}", snap.fps.max(0.0).min(9999.0))];

            #[cfg(not(target_os = "android"))]
            {
                lines.push(format!("CPU {:.0}%", snap.cpu_usage));
                lines.push(format!("MEM {:.0}%", snap.mem_usage));
                lines.push(format!("GPU {:.0}%", snap.gpu_usage));
                lines.push(format!("DISK {:.0}%", snap.disk_usage));
            }

            push_camera_state();
            set_default_camera();
            let font_size = 22.0f32;
            let line_h = 26.0f32;
            let pad_x = 10.0f32;
            let pad_y = 10.0f32;
            let bg_w = 130.0f32;
            let bg_h = pad_y * 2.0 + lines.len() as f32 * line_h;
            draw_rectangle(pad_x - 4.0, pad_y - 2.0, bg_w, bg_h, Color::new(0.0, 0.0, 0.0, 0.45));
            for (i, line) in lines.iter().enumerate() {
                draw_text(line, pad_x, pad_y + font_size + i as f32 * line_h, font_size, WHITE);
            }
            pop_camera_state();
        }
        Ok(())
    }

    fn next_scene(&mut self, tm: &mut TimeManager) -> NextScene {
        // Handle gamepad B-key back (only when nav is enabled, i.e., paused or not playing)
        if self.nav_enabled() && crate::gamepad::take_back_pressed() && !self.should_exit && self.next_scene.is_none() {
            self.should_exit = true;
        }
        if self.should_exit || self.next_scene.is_some() {
            // 离开游玩界面时隐藏副屏下半部分；结算界面属于游玩的一部分，保留最终成绩
            let keep_stats = matches!(self.next_scene.as_ref(), Some(NextScene::Overlay(_)));
            if self.should_exit || !keep_stats {
                crate::secondary::publish_gameplay(None);
            }
            #[cfg(target_os = "windows")]
            windows_ime::enable();
        }
        if self.should_exit {
            if tm.paused() {
                tm.resume();
            }
            tm.speed = 1.0;
            tm.adjust_time = false;
            match self.mode {
                // return result to update score and refresh
                GameMode::Normal => {
                    if let Some(rec) = &self.best_record {
                        NextScene::PopWithResult(Box::new(rec.clone()))
                    } else {
                        NextScene::Pop
                    }
                }
                // not sure if they need result. just keep it
                GameMode::Exercise | GameMode::NoRetry | GameMode::View | GameMode::OffsetTrial => NextScene::Pop,
                GameMode::TweakOffset => NextScene::PopWithResult(Box::new(None::<f32>)),
                GameMode::Tutorial => NextScene::Pop,
            }
        } else if let Some(next_scene) = self.next_scene.take() {
            tm.speed = 1.0;
            tm.adjust_time = false;
            next_scene
        } else {
            NextScene::None
        }
    }

    fn nav_enabled(&self) -> bool {
        !matches!(self.state, State::Playing) || self.game_paused
    }

    fn accepts_external_overlay(&self) -> bool {
        false
    }

    fn external_status(&self) -> Option<crate::scene::ExternalStatus> {
        let counts = self.judge.counts();
        Some(crate::scene::ExternalStatus::Playing {
            name: self.res.info.name.clone(),
            perfect: counts[0],
            good: counts[1],
            bad: counts[2],
            miss: counts[3],
        })
    }
}
