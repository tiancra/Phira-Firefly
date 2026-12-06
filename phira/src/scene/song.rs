prpr_l10n::tl_file!("song");

#[cfg(feature = "video")]
use super::UnlockScene;
use super::{
    confirm_delete, confirm_dialog, fs_from_path, gen_custom_dir, import_chart_to, render_ldb, LdbDisplayItem, ProfileScene, ASSET_CHART_INFO,
};
use crate::{
    charts_view::NEED_UPDATE,
    client::{
        basic_client_builder, recv_raw, Chart, ChartRef, ChartRefChartInfo, Client, Collection, CollectionUpdate, Permissions, Ptr, Record, User,
        UserManager, CLIENT_TOKEN,
    },
    data::{BriefChartInfo, LocalChart},
    dir, get_data, get_data_mut,
    icons::Icons,
    page::{
        local_illustration, request_export, resolve_export, take_export, thumbnail_path, ChartItem, ChartType, Fader, Illustration, SFader,
        FAV_UPDATED,
    },
    popup::Popup,
    rate::RateDialog,
    save_data,
    tags::TagsDialog,
};
use ::rand::{thread_rng, Rng};
use anyhow::{bail, Context, Error, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, Utc};
use core::f32;
use futures_util::StreamExt;
use inputbox::{InputBox, InputMode};
use macroquad::prelude::*;
use once_cell::sync::Lazy;
use phira_mp_common::{ClientCommand, CompactPos, JudgeEvent, TouchFrame};
use prpr::{
    config::Mods,
    core::{Tweenable, BOLD_FONT},
    ext::{
        open_url, poll_future, rect_shadow, semi_black, semi_white, unzip_into, JoinToString, LocalTask, RectExt, SafeTexture, ScaleType,
        BLACK_TEXTURE,
    },
    fs::{self},
    info::ChartInfo,
    judge::{icon_index, icon_index_xcsim, Judge},
    scene::{
        request_file, request_input, return_file, return_input, show_error, show_message, take_file, take_input, BasicPlayer, GameMode, LoadingScene,
        LocalSceneTask, NextScene, RecordUpdateState, SaveFn, Scene, SimpleRecord, UpdateFn, UploadFn,
    },
    task::Task,
    time::TimeManager,
    ui::{button_hit, render_chart_info, ChartInfoEdit, DRectButton, Dialog, LoadingParams, LongTouchState, RectButton, Scroll, Ui, UI_AUDIO},
};
use regex::Regex;
use reqwest::Method;
use sanitize_filename::sanitize;
use sasa::{AudioClip, Frame, Music, MusicParams};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    any::Any,
    borrow::Cow,
    collections::{hash_map, BTreeMap, HashMap, VecDeque},
    fs::File,
    io::{BufWriter, Cursor, Seek, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
        mpsc, Arc, Mutex, Weak,
    },
    thread_local,
};
use tap::Tap;
use tokio::net::TcpStream;
use tracing::{error, warn};
use uuid::Uuid;
use walkdir::WalkDir;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

// Things that need to be reloaded for chart info updates
type LocalTuple = (String, ChartInfo, AudioClip, Illustration);

static CONFIRM_CKSUM: AtomicBool = AtomicBool::new(false);
static UPLOAD_NOT_SAVED: AtomicBool = AtomicBool::new(false);
static CONFIRM_OVERWRITE: AtomicBool = AtomicBool::new(false);
static CONFIRM_UPLOAD: AtomicBool = AtomicBool::new(false);
static CONFIRM_AUTOCOMPLETE: AtomicBool = AtomicBool::new(false);
static SKIP_AUTOCOMPLETE: AtomicBool = AtomicBool::new(false);
pub static RECORD_ID: AtomicI32 = AtomicI32::new(-1);

/// Matches any `@name#id (role)` or `@name#id` or `@name (role)` or `@name`.
/// Parentheses may be ASCII `()` or fullwidth `（）`; whitespace before `(` is optional.
/// Groups: 1=name, 2=id (optional), 3=role (optional)
static MENTION_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"@([^\s#@(（]+)(?:#(\d+))?(?:\s*[（(]([^)）]+)[)）])?").unwrap());

/// Parse all `@name#id` resolved collaborator mentions and return `(id, role)` pairs.
fn parse_collaborators(intro: &str) -> BTreeMap<i32, Option<String>> {
    use std::collections::btree_map::Entry;

    let mut result = BTreeMap::new();
    for (id, role) in MENTION_RE.captures_iter(intro).filter_map(|cap| {
        let id: i32 = cap.get(2)?.as_str().parse().ok()?;
        let role = cap.get(3).map(|m| m.as_str().to_owned());
        Some((id, role))
    }) {
        match result.entry(id) {
            Entry::Vacant(e) => {
                e.insert(role);
            }
            Entry::Occupied(mut e) => {
                if e.get().is_none() && role.is_some() {
                    e.insert(role);
                }
            }
        }
    }
    result
}

/// Find all unresolved `@name` or `@name (role)` mentions (those missing `#id`).
/// Returns `(start, end, name)` byte-offset pairs into `intro`.
/// Processing right-to-left preserves earlier offsets during replacement.
fn find_unresolved_mentions(intro: &str) -> Vec<(usize, usize, String)> {
    MENTION_RE
        .captures_iter(intro)
        .filter_map(|cap| {
            if cap.get(2).is_some() {
                // Already has #id — resolved
                return None;
            }
            let m = cap.get(0)?;
            let name = cap.get(1)?.as_str().to_owned();
            Some((m.start(), m.end(), name))
        })
        .collect()
}

fn fade_in_time() -> Option<f32> {
    if get_data().prefer_reduced_motion {
        None
    } else {
        Some(0.3)
    }
}

/// 按纹理原始宽高比在矩形内等比缩小（contain），避免 `ScaleType::Fit` 将非方形图拉伸变形。
fn contain_rect(tex: &Texture2D, r: Rect) -> Rect {
    let (tw, th) = (tex.width() as f32, tex.height() as f32);
    if tw <= 0. || th <= 0. {
        return r;
    }
    let ratio = tw / th;
    let (w, h) = if r.w / r.h > ratio { (r.h * ratio, r.h) } else { (r.w, r.w / ratio) };
    Rect::new(r.x + (r.w - w) / 2., r.y + (r.h - h) / 2., w, h)
}

fn edit_transit() -> Option<f32> {
    if get_data().prefer_reduced_motion {
        None
    } else {
        Some(0.32)
    }
}

fn create_music(clip: AudioClip) -> Result<Music> {
    let mut music = UI_AUDIO.with(|it| {
        it.borrow_mut().create_music(
            clip,
            MusicParams {
                amplifier: 0.7,
                loop_mix_time: 0.,
                ..Default::default()
            },
        )
    })?;
    music.play()?;
    Ok(music)
}

fn with_effects((mut frames, sample_rate): (Vec<Frame>, u32), range: Option<(f32, f32)>) -> Result<AudioClip> {
    if let Some((begin, end)) = range {
        frames.drain(((end * sample_rate as f32) as usize).min(frames.len())..);
        frames.drain(..((begin * sample_rate as f32) as usize));
    }
    let len = (0.8 * sample_rate as f64) as usize;
    let len = len.min(frames.len() / 2);
    for (i, frame) in frames[..len].iter_mut().enumerate() {
        let s = i as f32 / len as f32;
        frame.0 *= s;
        frame.1 *= s;
    }
    let st = frames.len() - len;
    for (i, frame) in frames[st..].iter_mut().rev().enumerate() {
        let s = i as f32 / len as f32;
        frame.0 *= s;
        frame.1 *= s;
    }
    Ok(AudioClip::from_raw(frames, sample_rate))
}

async fn load_local_tuple(local_path: &str, def_illu: SafeTexture, info: ChartInfo) -> Result<LocalTuple> {
    let dir = prpr::dir::Dir::new(format!("{}/{local_path}", dir::charts()?))?;
    let bytes = dir.read(&info.music)?;
    let (frames, sample_rate) = AudioClip::decode(bytes)?;
    let length = frames.len() as f32 / sample_rate as f32;
    if info.preview_end.unwrap_or(info.preview_start + 1.) > length {
        tl!(bail "edit-preview-invalid");
    }
    let preview = with_effects((frames, sample_rate), Some((info.preview_start, info.preview_end.unwrap_or(info.preview_start + 15.))))?;
    let illu = local_illustration(local_path.to_owned(), def_illu, true);
    illu.notify.notify_one();

    Ok((local_path.to_owned(), info, preview, illu))
}

pub struct Downloading {
    info: BriefChartInfo,
    local_path: Option<String>,
    loading_last: f32,
    cancel_download_btn: DRectButton,
    status: Arc<Mutex<Cow<'static, str>>>,
    prog: Arc<Mutex<Option<f32>>>,
    atomicity: Arc<Mutex<()>>,
    task: Task<Result<(LocalChart, LocalTuple)>>,
}

impl Downloading {
    pub fn touch(&mut self, touch: &Touch, t: f32) -> bool {
        self.cancel_download_btn.touch(touch, t)
    }

    pub fn render(&mut self, ui: &mut Ui, t: f32) {
        ui.fill_rect(ui.screen_rect(), semi_black(0.6));
        ui.loading(0., -0.06, t, WHITE, (*self.prog.lock().unwrap(), &mut self.loading_last));
        ui.text(self.status.lock().unwrap().clone())
            .pos(0., 0.02)
            .anchor(0.5, 0.)
            .size(0.6)
            .draw();
        let size = 0.7;
        let r = ui.text(tl!("dl-cancel")).pos(0., 0.12).anchor(0.5, 0.).size(size).measure().feather(0.02);
        self.cancel_download_btn.render_text(ui, r, t, tl!("dl-cancel"), 0.6, true);
    }

    pub fn check(&mut self) -> Result<Option<Option<LocalTuple>>> {
        if let Some(res) = self.task.take() {
            match res {
                Err(err) => {
                    let path = format!("{}/{}", dir::downloaded_charts()?, self.info.id.unwrap());
                    let path = Path::new(&path);
                    if path.exists() {
                        std::fs::remove_dir_all(path)?;
                    }
                    show_error(err.context(tl!("dl-failed")));
                    Ok(Some(None))
                }
                Ok((chart, tuple)) => {
                    self.info = chart.info.clone();
                    if let Some(local_path) = &self.local_path {
                        // update
                        SongScene::global_update_chart_info(local_path, self.info.clone())?;
                    } else {
                        NEED_UPDATE.store(true, Ordering::Relaxed);
                        self.local_path = Some(chart.local_path.clone());
                        get_data_mut().charts.push(chart);
                    }
                    save_data()?;
                    show_message(tl!("dl-success")).ok();
                    Ok(Some(Some(tuple)))
                }
            }
        } else {
            Ok(None)
        }
    }
}

enum SideContent {
    Edit,
    Leaderboard,
    Info,
    Mods,
}

impl SideContent {
    fn width(&self) -> f32 {
        match self {
            Self::Edit => 0.9,
            Self::Leaderboard => 0.94,
            Self::Info => 0.75,
            Self::Mods => 0.8,
        }
    }
}

#[derive(Deserialize)]
struct StableR {
    status: i8,
}

#[derive(Deserialize)]
struct LdbItem {
    #[serde(flatten)]
    pub inner: Record,
    pub rank: u32,
    #[serde(skip, default)]
    pub btn: RectButton,
}

pub struct SongScene {
    illu: Illustration,

    first_in: bool,

    back_btn: RectButton,
    play_btn: DRectButton,

    icons: Arc<Icons>,

    next_scene: Option<NextScene>,

    preview: Option<Music>,
    preview_task: Option<Task<Result<AudioClip>>>,

    load_task: Option<Task<Result<Option<Arc<Chart>>>>>,
    entity: Option<Chart>,
    info: BriefChartInfo,
    local_path: Option<String>,
    xcsim: bool,
    /// 是否由网页点歌（局域网播放列表）打开；游玩结束后会自动接续队列
    from_web: bool,

    downloading: Option<Downloading>,
    loading_last: f32,

    rank_icons: [SafeTexture; 8],
    record: Option<SimpleRecord>,

    fetch_best_task: Option<Task<Result<SimpleRecord>>>,

    menu: Popup,
    menu_btn: RectButton,
    need_show_menu: bool,
    should_delete: Arc<AtomicBool>,
    menu_options: Vec<&'static str>,

    info_edit: Option<ChartInfoEdit>,
    edit_btn: RectButton,
    edit_scroll: Scroll,

    mods: Mods,
    mod_btn: RectButton,
    mod_scroll: Scroll,
    mod_btns: Vec<(DRectButton, bool)>,

    side_content: SideContent,
    side_enter_time: f32,

    save_task: Option<Task<Result<LocalTuple>>>,
    upload_task: Option<Task<Result<BriefChartInfo>>>,

    ldb: Option<(Option<u32>, Vec<LdbItem>)>,
    ldb_task: Option<Task<Result<Vec<LdbItem>>>>,
    ldb_btn: RectButton,
    ldb_scroll: Scroll,
    ldb_fader: Fader,
    ldb_type_btn: DRectButton,
    ldb_std: bool,

    info_btn: RectButton,
    info_scroll: Scroll,

    fav_btn: RectButton,
    fav_long_touch: LongTouchState,
    fav_menu: Popup,
    fav_menu_options: Vec<Uuid>,
    need_show_fav_menu: bool,

    review_task: Option<Task<Result<String>>>,
    chart_should_delete: Arc<AtomicBool>,
    should_review_approve: Arc<AtomicBool>,

    edit_tags_task: Option<Task<Result<()>>>,
    tags: TagsDialog,

    rate_dialog: RateDialog,
    rate_task: Option<Task<Result<()>>>,

    should_update: Arc<AtomicBool>,

    my_rating_task: Option<Task<Result<i16>>>,
    my_rate_score: Option<i16>,

    stabilize_task: Option<Task<Result<()>>>,
    should_stabilize: Arc<AtomicBool>,
    should_stabilize_approve: Arc<AtomicBool>,
    should_stabilize_approve_ranked: Arc<AtomicBool>,

    scene_task: LocalTask<Result<NextScene>>,

    uploader_btn: RectButton,

    // XC-SIM 上传者信息（从 XC-SIM 服务器获取，与 Phira 的 UserManager 无关）。
    xcsim_uploader_name: Option<String>,
    xcsim_uploader_avatar: Option<SafeTexture>,
    xcsim_uploader_task: Option<Task<Result<Option<(String, Option<image::DynamicImage>)>>>>,

    sf: SFader,
    fade_start: f32,

    background: Arc<Mutex<Option<SafeTexture>>>,
    tr_start: f32,

    open_web_btn: DRectButton,

    // Imported chart for overwriting
    overwrite_from: Option<String>,
    overwrite_task: Option<Task<Result<LocalTuple>>>,

    update_cksum_passed: Option<bool>,
    update_cksum_task: Option<Task<Result<bool>>>,
    chart_type: ChartType,

    is_fav: Option<bool>,
    toggle_fav_task: Option<Task<Result<(Collection, bool)>>>,

    confirm_cancel_edit: Arc<AtomicBool>,

    collaborators: BTreeMap<i32, Option<String>>,
    autocomplete_task: Option<Task<Result<String>>>,

    export_task: Option<mpsc::Receiver<Result<()>>>,

    /// 局域网联机管理器
    #[cfg(feature = "testing")]
    lan_manager: Option<Arc<Mutex<crate::lan::LanManager>>>,
    /// 局域网联机面板
    #[cfg(feature = "testing")]
    lan_panel: Option<crate::lan::LanPanel>,
    /// 是否由局域网联机发起的游玩（结束返回时重新打开联机面板）
    #[cfg(feature = "testing")]
    lan_game: bool,
    /// 是否已由联机触发过一次开始（防止重复触发）
    #[cfg(feature = "testing")]
    lan_launched: bool,
    /// 成员端：从房主下载谱面的任务
    #[cfg(feature = "testing")]
    lan_download_task: Option<Task<Result<LocalTuple>>>,
    /// 成员端：已下载完成的谱面（等待所有人同步后开始）
    #[cfg(feature = "testing")]
    lan_loaded_tuple: Option<LocalTuple>,
    /// 房主端：是否在等待所有成员同步就绪
    #[cfg(feature = "testing")]
    lan_host_waiting: bool,
    /// 房主端：房主自己是否已就绪（谱面准备完成）
    #[cfg(feature = "testing")]
    lan_host_ready: bool,
    /// 成员端：是否已点“准备”
    #[cfg(feature = "testing")]
    lan_ready: bool,
    /// 成员端：准备按钮
    #[cfg(feature = "testing")]
    lan_ready_btn: DRectButton,
}

impl SongScene {
    pub fn new(mut chart: ChartItem, local_path: Option<String>, icons: Arc<Icons>, rank_icons: [SafeTexture; 8], mods: Mods) -> Self {
        // 从 local_path 自动识别 XC-SIM 谱面（存储在 `xcsim/` 目录下），
        // 这样即使在本地分区打开 XC-SIM 谱面也会按 XC-SIM 规则游玩。
        let xcsim = local_path.as_deref().map_or(false, |p| p.starts_with("xcsim/"));
        Self::new_xcsim(chart, local_path, icons, rank_icons, mods, xcsim)
    }

    /// 标记该预览由网页点歌打开：游玩结束会自动接续播放列表。
    pub fn set_from_web(&mut self) {
        self.from_web = true;
    }

    fn render_agent_overlay(&mut self, ui: &mut Ui) -> Result<()> {
        let current_page = format!("谱面预览：{}", self.info.name);
        let page_text = ui.take_captured_text();
        ui.set_text_capture(false, 1.);
        let agent_save = {
            let data = crate::get_data_mut();
            let mut private_context = if crate::agent::with_shared_agent(|agent, _| agent.open) {
                crate::agent::private_context(data)
            } else {
                serde_json::Value::Null
            };
            if crate::agent::with_shared_agent(|agent, _| agent.open) {
                private_context["page_content"] = crate::agent::page_snapshot(&current_page, page_text, prpr::ui::get_focus_targets(), ui.top, 1.);
            }
            ui.discard_touch(crate::agent::SIMULATED_TOUCH_ID);
            crate::agent::with_shared_agent(|agent, _| {
                agent.render(ui, &mut data.agent, &mut data.config, &current_page, &private_context, &mut data.charts)
            });
            crate::agent::with_shared_agent(|agent, _| agent.take_needs_save())
        };
        if agent_save {
            crate::save_data()?;
        }
        Ok(())
    }

    /// 游玩结束后按播放列表接续下一首（替换当前预览场景）。
    fn advance_to_queued_chart(&mut self) {
        if self.next_scene.is_some() {
            return;
        }
        let Some(song) = crate::web_select::advance_queue() else {
            return;
        };
        match crate::web_select::build_scene(&song) {
            Ok(scene) => {
                self.next_scene = Some(NextScene::Replace(scene));
            }
            Err(err) => warn!(?err, "failed to open next queued chart"),
        }
    }

    /// Same as [`SongScene::new`], but fetch the chart from the XC-SIM server.
    pub fn new_xcsim(
        mut chart: ChartItem,
        local_path: Option<String>,
        icons: Arc<Icons>,
        rank_icons: [SafeTexture; 8],
        mods: Mods,
        xcsim: bool,
    ) -> Self {
        if let Some(path) = &local_path {
            // XC-SIM 谱面在 `xcsim/` 目录下，官方谱面在 `download/` 目录下。
            if let Some(id) = path
                .strip_prefix("xcsim/")
                .or_else(|| path.strip_prefix("download/xcsim/"))
                .or_else(|| path.strip_prefix("download/"))
            {
                // 仅当后缀为数字 id 时才设置在线 id。
                // 联机下载的谱面路径为 download/{uuid}（UUID 非数字），不应解析为在线 id。
                if let Ok(id) = id.parse::<i32>() {
                    chart.info.id = Some(id);
                }
            }
        }
        let illu = if let Some(path) = &chart.local_path {
            let illu = local_illustration(path.clone(), chart.illu.texture.1.clone(), true);
            illu.notify.notify_one();
            illu
        } else if let Some(id) = chart.info.id {
            Illustration {
                texture: chart.illu.texture.clone(),
                notify: Arc::default(),
                task: Some(Task::new({
                    let xcsim = xcsim;
                    async move {
                        let chart = if xcsim {
                            crate::client::xcsim::get_chart(id).await?.ok_or_else(|| Error::msg("chart not found"))?
                        } else {
                            Ptr::<Chart>::new(id).load().await?
                        };
                        let image = chart.illustration.load_image().await?;
                        Ok((image, None))
                    }
                })),
                loaded: Arc::default(),
                load_time: f32::NAN,
            }
        } else {
            chart.illu
        };
        let record = get_data()
            .charts
            .iter()
            .find(|it| Some(&it.local_path) == local_path.as_ref())
            .and_then(|it| it.record.clone())
            .or_else(|| local_path.as_ref().and_then(|path| get_data().local_records.get(path).cloned().flatten()));
        let fetch_best_task = if get_data().me.is_some() && !xcsim {
            chart.info.id.map(|id| Task::new(Client::best_record(id)))
        } else {
            None
        };
        let id = chart.info.id;
        let offline_mode = get_data().config.offline_mode;
        let icon_star = icons.star.clone();
        // XC-SIM 上传者信息从 XC-SIM 服务器获取（GET /user/{id}），同时拉取头像。
        let xcsim_uploader_task = if xcsim {
            chart.info.uploader.as_ref().map(|u| {
                let uid = u.id;
                Task::new(async move {
                    let user = crate::client::xcsim::get_user(uid).await?;
                    let user = match user {
                        Some(user) => user,
                        None => return Ok(None),
                    };
                    let name = user.name;
                    let avatar = match &user.avatar {
                        Some(avatar) => image::load_from_memory(&avatar.fetch().await?).ok(),
                        None => None,
                    };
                    Ok(Some((name, avatar)))
                })
            })
        } else {
            None
        };
        Self {
            illu,

            first_in: true,

            back_btn: RectButton::new(),
            play_btn: DRectButton::new(),

            icons,

            next_scene: None,

            preview: None,
            preview_task: Some(Task::new({
                let local_path = local_path.clone();
                let xcsim = xcsim;
                async move {
                    if let Some(path) = local_path {
                        let mut fs = fs_from_path(&path)?;
                        let info = fs::load_info(fs.as_mut()).await?;
                        with_effects(
                            AudioClip::decode(fs.load_file(&info.music).await?)?,
                            Some((info.preview_start, info.preview_end.unwrap_or(info.preview_start + 15.))),
                        )
                    } else {
                        let chart = if xcsim {
                            crate::client::xcsim::get_chart(id.unwrap())
                                .await?
                                .ok_or_else(|| Error::msg("chart not found"))?
                        } else {
                            Ptr::<Chart>::new(id.unwrap()).fetch().await?
                        };
                        with_effects(AudioClip::decode(chart.preview.fetch().await?.to_vec())?, None)
                    }
                }
            })),

            load_task: if offline_mode {
                None
            } else if xcsim {
                id.map(|it| Task::new(async move { crate::client::xcsim::get_chart(it).await }))
            } else {
                id.map(|it| Task::new(async move { Ptr::new(it).fetch_opt().await }))
            },
            entity: None,
            info: chart.info,
            local_path,
            xcsim,
            from_web: false,

            downloading: None,
            loading_last: 0.,

            rank_icons,
            record,

            fetch_best_task,

            menu: Popup::new(),
            menu_btn: RectButton::new(),
            need_show_menu: false,
            should_delete: Arc::new(AtomicBool::default()),
            menu_options: Vec::new(),

            info_edit: None,
            edit_btn: RectButton::new(),
            edit_scroll: Scroll::new(),

            mods,
            mod_btn: RectButton::new(),
            mod_scroll: Scroll::new(),
            mod_btns: Vec::new(),

            side_content: SideContent::Edit,
            side_enter_time: f32::INFINITY,

            save_task: None,
            upload_task: None,

            ldb: None,
            ldb_task: None,
            ldb_btn: RectButton::new(),
            ldb_scroll: Scroll::new(),
            ldb_fader: Fader::new().with_distance(0.12),
            ldb_type_btn: DRectButton::new(),
            ldb_std: false,

            info_btn: RectButton::new(),
            info_scroll: Scroll::new(),

            fav_btn: RectButton::new(),
            fav_long_touch: LongTouchState::default(),
            fav_menu: Popup::new().tap_mut(|it| it.set_auto_dismiss(false)),
            fav_menu_options: Vec::new(),
            need_show_fav_menu: false,

            review_task: None,
            chart_should_delete: Arc::default(),
            should_review_approve: Arc::default(),

            edit_tags_task: None,
            tags: TagsDialog::new(false),

            rate_dialog: RateDialog::new(icon_star, false),
            rate_task: None,

            should_update: Arc::default(),

            my_rating_task: if offline_mode || xcsim {
                // XC-SIM 谱面不能评分，不拉取评分状态。
                None
            } else {
                id.map(|id| {
                    Task::new(async move {
                        #[derive(Deserialize)]
                        struct Resp {
                            score: i16,
                        }
                        let resp: Resp = recv_raw(Client::get(format!("/chart/{id}/rate"))).await?.json().await?;
                        Ok(resp.score)
                    })
                })
            },
            my_rate_score: None,

            stabilize_task: None,
            should_stabilize: Arc::default(),
            should_stabilize_approve: Arc::default(),
            should_stabilize_approve_ranked: Arc::default(),

            scene_task: None,

            uploader_btn: RectButton::new(),

            xcsim_uploader_name: None,
            xcsim_uploader_avatar: None,
            xcsim_uploader_task,

            sf: SFader::new(),
            fade_start: 0.,

            tr_start: f32::NAN,
            background: Arc::default(),

            open_web_btn: DRectButton::new(),

            overwrite_from: None,
            overwrite_task: None,

            update_cksum_passed: None,
            update_cksum_task: None,
            chart_type: chart.chart_type,

            is_fav: None,
            toggle_fav_task: None,

            confirm_cancel_edit: Arc::default(),

            collaborators: BTreeMap::new(),
            autocomplete_task: None,

            export_task: None,

            #[cfg(feature = "testing")]
            lan_manager: Some(Arc::new(Mutex::new(crate::lan::LanManager::new()))),
            #[cfg(feature = "testing")]
            lan_panel: None,
            #[cfg(feature = "testing")]
            lan_game: false,
            #[cfg(feature = "testing")]
            lan_launched: false,
            #[cfg(feature = "testing")]
            lan_download_task: None,
            #[cfg(feature = "testing")]
            lan_loaded_tuple: None,
            #[cfg(feature = "testing")]
            lan_host_waiting: false,
            #[cfg(feature = "testing")]
            lan_host_ready: false,
            #[cfg(feature = "testing")]
            lan_ready: false,
            #[cfg(feature = "testing")]
            lan_ready_btn: DRectButton::new(),
        }
    }

    fn start_download(&mut self) -> Result<()> {
        let chart = self.info.clone();
        let Some(entity) = self.entity.clone() else {
            show_message(tl!("still-loading")).error();
            return Ok(());
        };
        self.loading_last = 0.;
        self.downloading = Some(Self::global_start_download(chart, entity, self.local_path.clone(), self.xcsim)?);
        Ok(())
    }

    pub fn global_start_download(chart: BriefChartInfo, entity: Chart, local_path: Option<String>, xcsim: bool) -> Result<Downloading> {
        let progress = Arc::new(Mutex::new(None));
        let prog_wk = Arc::downgrade(&progress);
        let status = Arc::new(Mutex::new(tl!("dl-status-fetch")));
        let status_shared = Arc::clone(&status);
        let atomicity = Arc::new(Mutex::new(()));
        let download_token = if xcsim {
            if let Some(token) = crate::client::xcsim::XC_SIM_CLIENT_TOKEN.load().as_ref() {
                Some(token.clone())
            } else {
                None
            }
        } else if let Some(token) = CLIENT_TOKEN.load().as_ref() {
            Some(token.clone())
        } else {
            None
        };
        Ok(Downloading {
            info: chart.clone(),
            local_path,
            loading_last: 0.,
            cancel_download_btn: DRectButton::new(),
            prog: progress,
            status: status_shared,
            atomicity: atomicity.clone(),
            task: Task::new({
                let path = format!("{}/{}", dir::downloaded_charts()?, Uuid::new_v4());
                async move {
                    let path = std::path::Path::new(&path);
                    tokio::fs::create_dir(path).await?;
                    let dir = prpr::dir::Dir::new(path)?;

                    let chart = chart;
                    let download_token = download_token;
                    async fn download(mut file: impl Write, url: &str, token: Option<String>, prog_wk: &Weak<Mutex<Option<f32>>>) -> Result<()> {
                        let Some(prog) = prog_wk.upgrade() else { return Ok(()) };
                        *prog.lock().unwrap() = None;
                        let req = basic_client_builder().build().unwrap().get(url);
                        let req = if let Some(token) = token {
                            req.header("Authorization", format!("Bearer {token}"))
                        } else {
                            req
                        };
                        let res = req.send().await.with_context(|| tl!("request-failed"))?.error_for_status()?;
                        let size = res.content_length();
                        let mut stream = res.bytes_stream();
                        let mut count = 0;
                        while let Some(chunk) = stream.next().await {
                            let chunk = chunk?;
                            file.write_all(&chunk)?;
                            count += chunk.len() as u64;
                            if let Some(size) = size {
                                *prog.lock().unwrap() = Some(count.min(size) as f32 / size as f32);
                            }
                            if prog_wk.strong_count() == 1 {
                                // cancelled
                                break;
                            }
                        }
                        Ok(())
                    }

                    *status.lock().unwrap() = tl!("dl-status-chart");
                    let mut bytes = Vec::new();
                    download(Cursor::new(&mut bytes), &entity.file.url, download_token.clone(), &prog_wk).await?;
                    *status.lock().unwrap() = tl!("dl-status-extract");
                    if prog_wk.strong_count() != 0 {
                        unzip_into(Cursor::new(bytes), &dir, false)?;
                    }
                    *status.lock().unwrap() = tl!("dl-status-saving");
                    if let Some(prog) = prog_wk.upgrade() {
                        *prog.lock().unwrap() = None;
                    }
                    let mut info: ChartInfo = serde_yaml::from_reader(dir.open("info.yml")?)?;
                    info.id = Some(entity.id);
                    info.created = Some(entity.created);
                    info.updated = Some(entity.updated);
                    info.chart_updated = Some(entity.chart_updated);
                    info.uploader = Some(entity.uploader.id);
                    serde_yaml::to_writer(dir.create("info.yml")?, &info)?;

                    if prog_wk.strong_count() == 0 {
                        // cancelled
                        drop(dir);
                        tokio::fs::remove_dir_all(&path).await?;
                    }

                    // XC-SIM 谱面存到独立目录 data/charts/xcsim，与官方同 ID 谱面区分开。
                    let local_path = if xcsim {
                        format!("xcsim/{}", chart.id.unwrap())
                    } else {
                        format!("download/{}", chart.id.unwrap())
                    };
                    let to_path = format!("{}/{local_path}", dir::charts()?);
                    let to_path = Path::new(&to_path);
                    {
                        let _guard = atomicity.lock().unwrap();
                        // 确保父目录存在，否则重命名会报 os error 3（找不到路径）。
                        if let Some(parent) = to_path.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        if to_path.exists() {
                            if to_path.is_file() {
                                std::fs::remove_file(to_path)?;
                            } else {
                                std::fs::remove_dir_all(to_path)?;
                            }
                        }
                        std::fs::rename(path, to_path)?;
                    }

                    let tuple = load_local_tuple(&local_path, BLACK_TEXTURE.clone(), info).await?;

                    Ok((
                        LocalChart {
                            info: entity.to_info(),
                            local_path,
                            record: None,
                            mods: Mods::default(),
                            played_unlock: false,
                        },
                        tuple,
                    ))
                }
            }),
        })
    }

    fn load_ldb(&mut self) {
        // XC-SIM 谱面不参与排行榜。
        if get_data().config.offline_mode || self.xcsim {
            return;
        }
        let Some(id) = self.info.id else { return };
        self.ldb = None;
        let std = self.ldb_std;
        self.ldb_task = Some(Task::new(async move {
            Ok(recv_raw(Client::get(format!("/record/list15/{id}")).query(&[("std", std)]))
                .await?
                .json()
                .await?)
        }));
    }

    fn update_record(&mut self, new_rec: SimpleRecord) -> Result<()> {
        let rec = get_data_mut()
            .charts
            .iter_mut()
            .find(|it| Some(&it.local_path) == self.local_path.as_ref())
            .map(|it| &mut it.record)
            .or_else(|| {
                self.local_path
                    .clone()
                    .map(|path| get_data_mut().local_records.entry(path).or_insert(None))
            });
        let Some(rec) = rec else {
            if let Some(rec) = &mut self.record {
                rec.update(&new_rec);
            } else {
                self.record = Some(new_rec);
            }
            return Ok(());
        };
        if let Some(rec) = rec {
            if rec.update(&new_rec) {
                save_data()?;
            }
        } else {
            *rec = Some(new_rec);
            save_data()?;
        }
        self.record = rec.clone();
        Ok(())
    }

    fn update_menu(&mut self) {
        self.menu_options.clear();
        if self.local_path.as_ref().is_some_and(|it| !it.starts_with(':')) {
            self.menu_options.push("delete");
        }
        // XC-SIM 谱面不能评分。
        if self.info.id.is_some() && !self.xcsim {
            self.menu_options.push("rate");
        }
        if let Some(local_path) = &self.local_path {
            self.menu_options.push("exercise");
            self.menu_options.push("offset");
            if get_data()
                .charts
                .iter()
                .find(|it| it.local_path == *local_path)
                .is_some_and(|it| it.played_unlock)
            {
                self.menu_options.push("unlock");
            }
        }
        let perms = get_data().me.as_ref().map(|it| it.perms()).unwrap_or_default();
        let is_uploader = get_data()
            .me
            .as_ref()
            .is_some_and(|it| Some(it.id) == self.info.uploader.as_ref().map(|it| it.id));
        if self.info.id.is_some() && (perms.contains(Permissions::REVIEW) || perms.contains(Permissions::REVIEW_PECJAM)) {
            if self.entity.as_ref().is_some_and(|it| !it.reviewed && !it.stable_request) {
                self.menu_options.push("review-approve");
                self.menu_options.push("review-deny");
            }
            self.menu_options.push("review-edit-tags");
        }
        if self.info.id.is_some() && is_uploader && self.entity.as_ref().is_some_and(|it| !it.stable && !it.stable_request) {
            self.menu_options.push("stabilize");
        }
        if self.info.id.is_some() && self.entity.as_ref().is_some_and(|it| it.stable_request) && perms.contains(Permissions::STABILIZE_CHART) {
            self.menu_options.push("stabilize-approve");
            self.menu_options.push("stabilize-approve-ranked");
            self.menu_options.push("stabilize-comment");
            self.menu_options.push("stabilize-deny");
        }
        if self.info.id.is_some()
            && self.entity.as_ref().is_some_and(|it| {
                if it.stable {
                    perms.contains(Permissions::DELETE_STABLE)
                } else {
                    is_uploader || perms.contains(Permissions::DELETE_UNSTABLE)
                }
            })
        {
            self.menu_options.push("review-del");
        }
        if self.local_path.as_ref().is_some_and(|it| !it.starts_with(':')) {
            self.menu_options.push("export");
            #[cfg(not(any(target_os = "android", target_os = "ios", target_arch = "wasm32", target_env = "ohos")))]
            self.menu_options.push("render");
            #[cfg(feature = "testing")]
            // 局域网联机（仅已下载的本地谱面）
            self.menu_options.push("lan-multiplayer");
        }
        self.menu.set_options(self.menu_options.iter().map(|it| tl!(*it).into_owned()).collect());
    }

    fn launch(&mut self, mode: GameMode, force_unlock: bool) -> Result<()> {
        let local_path = self.local_path.as_ref().unwrap();
        let is_unlock = force_unlock
            || (mode == GameMode::Normal
                && get_data()
                    .charts
                    .iter()
                    .find(|it| it.local_path == *local_path)
                    .is_some_and(|it| it.info.has_unlock && !it.played_unlock));

        self.scene_task = Self::global_launch(
            self.info.id,
            local_path,
            self.mods,
            mode,
            None,
            Some(self.background.clone()),
            self.record.clone(),
            is_unlock,
            self.xcsim,
        )?;

        Ok(())
    }

    #[must_use = "futures do nothing unless you `.await` or poll them"]
    #[allow(clippy::too_many_arguments)]
    pub fn global_launch(
        id: Option<i32>,
        local_path: &str,
        mods: Mods,
        mode: GameMode,
        client: Option<Arc<phira_mp_client::Client>>,
        background_output: Option<Arc<Mutex<Option<SafeTexture>>>>,
        record: Option<SimpleRecord>,
        is_unlock: bool,
        xcsim: bool,
    ) -> Result<LocalSceneTask> {
        let mut fs = fs_from_path(local_path)?;
        let can_rated = id.is_some() || local_path.starts_with(':');
        let replay_local_path = local_path.to_owned();
        #[cfg(feature = "video")]
        let local_path = local_path.to_owned();
        #[cfg(closed)]
        let rated = {
            let config = &get_data().config;
            !config.offline_mode && can_rated && !mods.intersects(Mods::UNRATED) && !config.use_keyboard && config.speed >= 1.0 - 1e-3
        };
        #[cfg(not(closed))]
        let rated = false;
        if !rated && can_rated && mode == GameMode::Normal {
            show_message(tl!("warn-unrated")).warn();
        }
        let update_fn = client.and_then(|mut client| {
            let live = client.blocking_state().unwrap().live;
            let token = get_data().tokens.as_ref().map(|it| it.0.clone()).unwrap();
            let addr = get_data().config.mp_address.clone();
            let mut reconnect_task: Option<Task<Result<phira_mp_client::Client>>> = None;
            let update_fn: Option<UpdateFn> = if live {
                Some(Box::new({
                    let mut touch_ids: HashMap<u64, i8> = HashMap::new();
                    let mut touch_last_update: HashMap<i8, f32> = HashMap::new();
                    let mut touches: VecDeque<TouchFrame> = VecDeque::new();
                    let mut judges: VecDeque<JudgeEvent> = VecDeque::new();
                    let mut last_send_touch_time: f32 = 0.;
                    move |t, res, judge| {
                        if client.ping_fail_count() >= 1 && reconnect_task.is_none() {
                            warn!("lost connection, auto re-connect");
                            let token = token.clone();
                            let addr = addr.clone();
                            reconnect_task = Some(Task::new(async move {
                                let client = phira_mp_client::Client::new(TcpStream::connect(addr).await?).await?;
                                client.authenticate(token).await?;
                                Ok(client)
                            }));
                        }
                        if let Some(task) = &mut reconnect_task {
                            if let Some(res) = task.take() {
                                match res {
                                    Err(err) => {
                                        warn!(?err, "failed to reconnect");
                                    }
                                    Ok(new) => {
                                        warn!("reconnected!");
                                        client = new.into();
                                    }
                                }
                                reconnect_task = None;
                            }
                        }
                        let points: Vec<_> = Judge::get_touches()
                            .into_iter()
                            .filter_map(|it| {
                                if matches!(it.phase, TouchPhase::Stationary) {
                                    return None;
                                }
                                let len = touch_ids.len();
                                let mut id = match touch_ids.entry(it.id) {
                                    hash_map::Entry::Occupied(val) => *val.get(),
                                    hash_map::Entry::Vacant(place) => *place.insert(len.try_into().ok()?),
                                };
                                if matches!(it.phase, TouchPhase::Moved) && touch_last_update.get(&id).is_some_and(|it| *it as f64 + 1. / 20. >= t) {
                                    return None;
                                }
                                touch_last_update.insert(id, t as f32);
                                if matches!(it.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                                    touch_ids.remove(&it.id);
                                    id = !id;
                                }
                                Some((id, CompactPos::new(it.position.x, it.position.y * res.aspect_ratio)))
                            })
                            .collect();
                        if !points.is_empty() {
                            touches.push_back(TouchFrame { time: t as f32, points });
                        }
                        if last_send_touch_time as f64 + 1. < t || touches.len() > 20 {
                            if touches.is_empty() {
                                touches.push_back(TouchFrame {
                                    time: t as f32,
                                    points: Vec::new(),
                                });
                            }
                            let frames = Arc::new(touches.drain(..).collect());
                            client.blocking_send(ClientCommand::Touches { frames }).unwrap();
                            last_send_touch_time = t as f32;
                        }
                        judges.extend(judge.judgements.borrow_mut().drain(..).map(|it| JudgeEvent {
                            time: it.0 as f32,
                            line_id: it.1 as i32,
                            note_id: it.2 as i32,
                            judgement: {
                                use phira_mp_common::Judgement::*;
                                use prpr::judge::Judgement as OJ;
                                match it.3 {
                                    Ok(OJ::Perfect) => Perfect,
                                    Ok(OJ::Good) => Good,
                                    Ok(OJ::Bad) => Bad,
                                    Ok(OJ::Miss) => Miss,
                                    Err(true) => HoldPerfect,
                                    Err(false) => HoldGood,
                                }
                            },
                        }));
                        if judges.len() > 10 || judges.front().is_some_and(|it| it.time + 0.6 < t as f32) {
                            let judges = Arc::new(judges.drain(..).collect());
                            client.blocking_send(ClientCommand::Judges { judges }).unwrap();
                        }
                    }
                }))
            } else {
                None
            };
            update_fn
        });

        let save_fn: Option<SaveFn> = Some(Box::new({
            let local_path = local_path.to_string();
            move |new_rec| -> Result<()> {
                let rec = get_data_mut()
                    .charts
                    .iter_mut()
                    .find(|it| it.local_path == local_path)
                    .map(|it| &mut it.record)
                    .or_else(|| Some(get_data_mut().local_records.entry(local_path.clone()).or_insert(None)))
                    .unwrap();
                if let Some(rec) = rec {
                    if rec.update(&new_rec) {
                        save_data()?;
                    }
                } else {
                    *rec = Some(new_rec);
                    save_data()?;
                }
                Ok(())
            }
        }));

        // Persist auto-recorded replays to data/replays/<ts>_<chart>.json.
        let record_save_fn: Option<prpr::replay::RecordSaveFn> = Some(Arc::new(|data| {
            let dir = std::path::PathBuf::from(crate::dir::replays()?);
            prpr::replay::save_replay_to_dir(&dir, &data)?;
            Ok(())
        }));

        Ok(Some(Box::pin(async move {
            let mut info = fs::load_info(fs.as_mut()).await?;
            info.id = id;
            let mut config = get_data().config.clone();
            config.player_name = get_data()
                .me
                .as_ref()
                .map(|it| it.name.clone())
                .unwrap_or_else(|| tl!("guest").into_owned());
            config.res_pack_path = {
                let id = get_data().respack_id;
                if id == 0 {
                    None
                } else {
                    Some(format!("{}/{}", dir::respacks()?, get_data().respacks[id - 1]))
                }
            };
            let chart_updated = info.chart_updated;
            config.mods = mods;
            let preload = LoadingScene::load(fs.as_mut(), &info.illustration).await?;
            if let Some(output) = background_output {
                *output.lock().unwrap() = Some(preload.1.clone());
            }
            let player = get_data().me.as_ref().map(|it| BasicPlayer {
                avatar: UserManager::get_avatar(it.id).flatten(),
                id: it.id,
                rks: it.rks,
                historic_best: record.map_or(0, |it| it.score as u32),
            });
            let upload_fn: Option<UploadFn> = Some(Arc::new(move |data: Vec<u8>| {
                // 完全绕开原版的 /play/upload 成绩上传（诊断用：判断是否与安卓连接冲突）
                let _ = data;
                Task::new(async move {
                    Ok(RecordUpdateState {
                        best: false,
                        improvement: 0,
                        gain_exp: 0.,
                        new_rks: None,
                    })
                })
            }));
            let replay_handoff = if get_data().config.auto_record && mode == GameMode::Normal {
                Some(prpr::replay::ReplayHandoff::Record {
                    chart_local_path: replay_local_path,
                })
            } else {
                None
            };
            if is_unlock {
                #[cfg(not(feature = "video"))]
                {
                    warn!("this build does not support unlock video.");
                    LoadingScene::new(
                        mode,
                        info,
                        config,
                        fs,
                        player,
                        upload_fn,
                        update_fn,
                        save_fn,
                        xcsim,
                        record_save_fn,
                        replay_handoff,
                        Some(preload),
                    )
                    .await
                    .map(|it| NextScene::Overlay(Box::new(it)))
                }
                #[cfg(feature = "video")]
                {
                    let chart = get_data_mut().charts.iter_mut().find(|it| it.local_path == local_path).unwrap();
                    if !chart.played_unlock {
                        chart.played_unlock = true;
                        save_data()?;
                    }

                    UnlockScene::new(mode, info, config, fs, player, upload_fn, update_fn, save_fn, record_save_fn, replay_handoff, Some(preload))
                        .await
                        .map(|it| NextScene::Overlay(Box::new(it)))
                }
            } else {
                LoadingScene::new(mode, info, config, fs, player, upload_fn, update_fn, save_fn, xcsim, record_save_fn, replay_handoff, Some(preload))
                    .await
                    .map(|it| NextScene::Overlay(Box::new(it)))
            }
        })))
    }

    fn is_owner(&self) -> bool {
        self.info.id.is_none()
            || (self.info.created.is_some() && self.info.uploader.as_ref().map(|it| it.id) == get_data().me.as_ref().map(|it| it.id))
    }

    fn hide_side(&mut self, rt: f32) {
        self.side_enter_time = -rt;
    }

    fn side_chart_info(&mut self, ui: &mut Ui, rt: f32) -> Result<()> {
        let h = 0.11;
        let pad = 0.03;
        let width = self.side_content.width() - pad;

        let is_owner = self.is_owner();
        let online = self.info.id.is_some();
        let vpad = 0.02;
        let hpad = 0.01;
        let dx = width / if is_owner { 3. } else { 2. };
        let mut r = Rect::new(hpad, ui.top * 2. - h + vpad, dx - hpad * 2., h - vpad * 2.);
        if ui.button("cancel", r, tl!("edit-cancel")) {
            if self.info_edit.as_ref().is_some_and(|it| it.updated) {
                confirm_dialog(tl!("warn"), tl!("cancel-not-saved"), self.confirm_cancel_edit.clone());
            } else {
                self.hide_side(rt);
            }
        }
        if is_owner {
            r.x += dx;
            if ui.button(
                "upload",
                r,
                if self.info.id.is_none() {
                    tl!("edit-upload")
                } else {
                    tl!("edit-update")
                },
            ) {
                if self.info_edit.as_ref().unwrap().updated && !UPLOAD_NOT_SAVED.load(Ordering::SeqCst) {
                    Dialog::simple(tl!("upload-not-saved"))
                        .buttons(vec![ttl!("cancel").into_owned(), ttl!("confirm").into_owned()])
                        .listener(|_dialog, pos| {
                            if pos == 1 {
                                UPLOAD_NOT_SAVED.store(true, Ordering::SeqCst);
                            }
                            false
                        })
                        .show();
                } else {
                    let path = self.local_path.as_ref().unwrap();
                    if get_data().me.is_none() {
                        show_message(tl!("upload-login-first"));
                    } else if path.starts_with(':') {
                        show_message(tl!("upload-builtin"));
                    } else {
                        self.update_cksum_passed = None;
                        Dialog::plain(tl!("upload-rules"), tl!("upload-rules-content"))
                            .buttons(vec![ttl!("cancel").into_owned(), ttl!("confirm").into_owned()])
                            .listener(|_dialog, pos| {
                                if pos == 1 {
                                    CONFIRM_UPLOAD.store(true, Ordering::SeqCst);
                                }
                                pos == -2
                            })
                            .show();
                    }
                }
            }
        }
        r.x += dx;
        if ui.button("save", r, tl!("edit-save")) {
            self.try_save_with_autocomplete();
        }

        // Scroll::update already took the matrix this frame (for wheel), so contains() would
        // see None and filter out ALL Started touches, making every control in the edit
        // panel unclickable. Restore the current-frame matrix (same as render below).
        self.edit_scroll.set_matrix(Some(ui.transform.try_inverse().unwrap()));
        ui.ensure_touches()
            .retain(|it| !matches!(it.phase, TouchPhase::Started) || self.edit_scroll.contains(it));

        self.edit_scroll.size((width, ui.top * 2. - h));
        self.edit_scroll.render(ui, |ui| {
            let (w, mut h) = render_chart_info(ui, self.info_edit.as_mut().unwrap(), width);
            h += 0.06;
            ui.dy(h);
            let mut r = Rect::new(0.04, 0., 0.23, 0.07);
            if ui.button("edit_tags", r, tl!("edit-tags")) {
                self.tags.set(self.info_edit.as_ref().unwrap().info.tags.clone());
                self.tags.enter(rt);
            }
            if is_owner && online {
                r.x += r.w + 0.01;
                if ui.button("overwrite", r, tl!("edit-overwrite")) {
                    request_file("overwrite");
                }
            }
            (w, h + 0.1)
        });
        Ok(())
    }

    fn side_ldb(&mut self, ui: &mut Ui, rt: f32) {
        let pad = 0.03;
        let width = self.side_content.width() - pad;
        ui.dy(0.03);
        let xchs = prpr::ui::PREFER_ALT_UI.load(Ordering::Relaxed);
        let ldb_type_label = if self.ldb_std { tl!("ldb-std") } else { tl!("ldb-score") };
        if xchs {
            // XCHS：评分/分数切换为粉色胶囊
            let rr = Rect::new(width - 0.24, 0.01, 0.23, 0.08);
            self.ldb_type_btn.render_shadow(ui, rr, rt, |ui, path| {
                ui.fill_path(&path, Color::new(0.37, 0.185, 0.265, 0.99));
                ui.stroke_path(&rr.feather(0.004).rounded(0.02), 0.0035, Color::new(1.0, 0.776, 0.847, 0.45));
                ui.text(ldb_type_label.as_ref())
                    .pos(rr.center().x, rr.center().y)
                    .anchor(0.5, 0.5)
                    .no_baseline()
                    .size(0.5)
                    .max_width(rr.w - 0.02)
                    .color(Color::new(0.984, 0.973, 0.886, 1.))
                    .draw();
            });
        } else {
            self.ldb_type_btn
                .render_text(ui, Rect::new(width - 0.24, 0.01, 0.23, 0.08), rt, ldb_type_label, 0.6, true);
        }
        render_ldb(
            ui,
            &tl!("ldb"),
            self.side_content.width(),
            rt,
            &mut self.ldb_scroll,
            &mut self.ldb_fader,
            &self.icons.user,
            self.ldb.as_mut().map(|it| {
                it.1.iter_mut().map(|it| LdbDisplayItem {
                    player_id: it.inner.player.id,
                    rank: it.rank,
                    score: if self.ldb_std {
                        format!("{:07}", it.inner.std_score.unwrap_or(0.) as i64)
                    } else {
                        format!("{:07}", it.inner.score)
                    },
                    alt: Some(if self.ldb_std {
                        format!("{}ms", (it.inner.std.unwrap_or(0.) * 1000.) as i32)
                    } else {
                        format!("{:.2}%", it.inner.accuracy * 100.)
                    }),
                    btn: &mut it.btn,
                })
            }),
        );
    }

    fn side_info(&mut self, ui: &mut Ui, rt: f32) {
        let pad = 0.03;
        let xchs = prpr::ui::PREFER_ALT_UI.load(Ordering::Relaxed);
        let cream = Color::new(0.984, 0.973, 0.886, 1.);
        let muted = Color::new(1.0, 0.776, 0.847, 0.62);
        let border = Color::new(1.0, 0.776, 0.847, 0.45);
        ui.dx(pad);
        ui.dy(0.03);
        let width = self.side_content.width() - pad;
        self.info_scroll.size((width - pad, ui.top * 2. - 0.06));
        self.info_scroll.render(ui, |ui| {
            let mut h = 0.;
            macro_rules! dy {
                ($e:expr) => {{
                    let dy = $e;
                    h += dy;
                    ui.dy(dy);
                }};
            }
            let mw = width - pad * 3.;
            // XC-SIM 谱面不提供「在网站中打开」（其链接指向 phira.moe，对 XC-SIM 无效）。
            if self.info.id.is_some() && !self.xcsim {
                let r = Rect::new(0.03, 0., mw, 0.12).nonuniform_feather(-0.03, -0.01);
                self.open_web_btn.render_text(ui, r, rt, ttl!("open-in-web"), 0.6, true);
                dy!(r.h + 0.04);
            }
            if let Some(uploader) = &self.info.uploader {
                let c = 0.06;
                let s = 0.05;
                // XC-SIM 上传者头像从 XC-SIM 服务器获取（避免同 ID 撞到 Phira 用户头像）。
                let r = ui.avatar(
                    c,
                    c,
                    s,
                    rt,
                    if self.xcsim {
                        match &self.xcsim_uploader_avatar {
                            Some(tex) => Ok(Some(tex.clone())),
                            None => Err(self.icons.user.clone()),
                        }
                    } else {
                        UserManager::opt_avatar(uploader.id, &self.icons.user)
                    },
                );
                // XC-SIM 上传者是 XC-SIM 账号，点击头像不做任何跳转。
                if !self.xcsim {
                    self.uploader_btn.set(ui, Rect::new(c - s, c - s, s * 2., s * 2.));
                }
                // XC-SIM 上传者名称从 XC-SIM 服务器获取。
                let name_color: Option<(String, Color)> = if self.xcsim {
                    self.xcsim_uploader_name.as_ref().map(|name| (name.clone(), semi_white(1.)))
                } else {
                    UserManager::name_and_color(uploader.id)
                };
                if let Some((name, color)) = name_color {
                    ui.text(name)
                        .pos(r.right() + 0.02, r.center().y)
                        .anchor(0., 0.5)
                        .no_baseline()
                        .max_width(width - 0.15)
                        .size(0.6)
                        .color(color)
                        .draw();
                }
                dy!(0.14);
            }
            if !self.collaborators.is_empty() {
                dy!(ui.text(tl!("info-collaborators")).size(0.4).color(semi_white(0.7)).draw().h + 0.02);
                for (collab_id, role) in &self.collaborators {
                    let c = 0.06;
                    let s = 0.05;
                    let r = ui.avatar(c, c, s, rt, UserManager::opt_avatar(*collab_id, &self.icons.user));
                    if let Some((name, color)) = UserManager::name_and_color(*collab_id) {
                        let name_r = ui
                            .text(name)
                            .pos(r.right() + 0.02, r.center().y - if role.is_some() { 0.01 } else { 0. })
                            .anchor(0., 0.5)
                            .no_baseline()
                            .max_width(width - 0.15)
                            .size(0.5)
                            .color(color)
                            .draw();
                        if let Some(role_text) = role {
                            ui.text(role_text.as_str())
                                .pos(r.right() + 0.02, name_r.bottom() + 0.005)
                                .size(0.35)
                                .color(semi_white(0.6))
                                .draw();
                        }
                    }
                    dy!(0.14);
                }
            }

            let mut item = |title: Cow<'_, str>, content: Cow<'_, str>| {
                dy!(ui.text(title).size(0.4).color(if xchs { muted } else { semi_white(0.7) }).draw().h + 0.02);
                dy!(ui
                    .text(content)
                    .pos(pad, 0.)
                    .size(0.6)
                    .multiline()
                    .max_width(mw)
                    .color(if xchs { cream } else { WHITE })
                    .draw()
                    .h
                    + 0.03);
            };
            item(tl!("info-name"), self.info.name.as_str().into());
            item(tl!("info-composer"), self.info.composer.as_str().into());
            item(tl!("info-charter"), self.info.charter.as_str().into());
            item(tl!("info-difficulty"), format!("{} ({:.1})", self.info.level, self.info.difficulty).into());
            item(tl!("info-desc"), self.info.intro.as_str().into());
            if let Some(entity) = &self.entity {
                // XC-SIM 谱面不显示评分信息。
                if !self.xcsim {
                    item(tl!("info-rating"), entity.rating.map_or(Cow::Borrowed("NaN"), |r| format!("{:.2} / 5.00", r * 5.).into()));
                }
                // XC-SIM 谱面的种类固定显示为「XC-SIM」。
                let type_text = if self.xcsim {
                    "XC-SIM".to_owned()
                } else {
                    format!(
                        "{}{}",
                        if entity.reviewed { tl!("reviewed") } else { tl!("unreviewed") },
                        match (entity.stable, entity.ranked) {
                            (true, true) => ttl!("chart-ranked"),
                            (true, false) => ttl!("chart-special"),
                            (false, _) => ttl!("chart-unstable"),
                        }
                    )
                };
                item(tl!("info-type"), type_text.into());
                if !xchs {
                    item(tl!("info-tags"), entity.tags.iter().map(|it| format!("#{it}")).join(" ").into());
                }
            }
            if let Some(id) = self.info.id {
                item("ID".into(), id.to_string().into());
            }
            if xchs {
                // XCHS：标签胶囊（官方皮肤仍使用文本行）
                if let Some(entity) = &self.entity {
                    if !entity.tags.is_empty() {
                        dy!(ui.text(tl!("info-tags")).size(0.4).color(muted).draw().h + 0.02);
                        let mut cx = pad;
                        let mut row_h = 0.;
                        for tag in &entity.tags {
                            let label = format!("#{tag}");
                            let tw = ui.text(label.as_str()).size(0.4).measure().w + 0.036;
                            if cx > pad && cx + tw > mw + pad {
                                dy!(row_h + 0.012);
                                cx = pad;
                            }
                            let chip = Rect::new(cx, 0., tw, 0.055);
                            ui.fill_path(&chip.rounded(0.0275), Color::new(0.949, 0.412, 0.580, 0.20));
                            ui.stroke_path(&chip.rounded(0.0275), 0.003, border);
                            ui.text(label.as_str())
                                .pos(chip.center().x, chip.center().y)
                                .anchor(0.5, 0.5)
                                .no_baseline()
                                .size(0.4)
                                .color(cream)
                                .draw();
                            cx += tw + 0.02;
                            row_h = 0.055;
                        }
                        dy!(row_h + 0.03);
                    }
                }
            }
            (width, h)
        });
    }

    fn side_mods(&mut self, ui: &mut Ui, rt: f32) {
        let pad = 0.03;
        let accent = Color::new(1.0, 0.58, 0.706, 1.);
        let cream = Color::new(0.984, 0.973, 0.886, 1.);
        let muted = Color::new(1.0, 0.776, 0.847, 0.62);
        let xchs = prpr::ui::PREFER_ALT_UI.load(Ordering::Relaxed);
        ui.dx(pad);
        ui.dy(0.03);
        let width = self.side_content.width() - pad;
        self.mod_scroll.size((width - pad, ui.top * 2. - 0.06));
        self.mod_scroll.render(ui, |ui| {
            const ITEM_HEIGHT: f32 = 0.15;
            let mut h = 0.;
            macro_rules! dy {
                ($e:expr) => {{
                    let dy = $e;
                    h += dy;
                    ui.dy(dy);
                }};
            }
            let mods_title = if xchs {
                format!("\u{2665} {}", tl!("mods"))
            } else {
                tl!("mods").into_owned()
            };
            dy!(ui
                .text(mods_title)
                .size(0.9)
                .color(if xchs { cream } else { WHITE })
                .draw_using(&BOLD_FONT)
                .h
                + 0.02);
            let rh = ITEM_HEIGHT * 3. / 5.;
            let rr = Rect::new(width - 0.24, (ITEM_HEIGHT - rh) / 2., 0.2, rh);
            let mut index = 0;
            let mut item = |title: Cow<'_, str>, subtitle: Option<Cow<'_, str>>, flag: Mods| {
                const TITLE_SIZE: f32 = 0.6;
                const SUBTITLE_SIZE: f32 = 0.35;
                const LEFT: f32 = 0.03;
                const PAD: f32 = 0.01;
                const SUB_MAX_WIDTH: f32 = 0.46;
                if let Some(subtitle) = subtitle {
                    let r1 = ui.text(Cow::clone(&title)).size(TITLE_SIZE).measure();
                    let r2 = ui
                        .text(Cow::clone(&subtitle))
                        .size(SUBTITLE_SIZE)
                        .max_width(SUB_MAX_WIDTH)
                        .no_baseline()
                        .measure();
                    let h = r1.h + PAD + r2.h;
                    ui.text(subtitle)
                        .pos(LEFT, (ITEM_HEIGHT + h) / 2. - r2.h)
                        .size(SUBTITLE_SIZE)
                        .max_width(SUB_MAX_WIDTH)
                        .multiline()
                        .color(if xchs { muted } else { semi_white(0.6) })
                        .draw();
                    ui.text(title)
                        .pos(LEFT, (ITEM_HEIGHT - h) / 2.)
                        .no_baseline()
                        .size(TITLE_SIZE)
                        .color(if xchs { cream } else { WHITE })
                        .draw();
                } else {
                    ui.text(title)
                        .pos(LEFT, ITEM_HEIGHT / 2.)
                        .anchor(0., 0.5)
                        .no_baseline()
                        .size(TITLE_SIZE)
                        .color(if xchs { cream } else { WHITE })
                        .draw();
                }
                if self.mod_btns.len() <= index {
                    self.mod_btns.push(Default::default());
                }
                let (btn, clicked) = &mut self.mod_btns[index];
                if *clicked {
                    *clicked = false;
                    self.mods.toggle_mod(flag);
                }
                let on = self.mods.contains(flag);
                let oh = rr.h;
                btn.build(ui, rt, rr, |ui, path| {
                    let ct = rr.center();
                    ui.fill_path(
                        &path,
                        if on {
                            if xchs {
                                accent
                            } else {
                                WHITE
                            }
                        } else {
                            ui.background()
                        },
                    );
                    ui.text(if on { ttl!("switch-on") } else { ttl!("switch-off") })
                        .pos(ct.x, ct.y)
                        .anchor(0.5, 0.5)
                        .no_baseline()
                        .size(0.5 * (1. - (1. - rr.h / oh).powf(1.3)))
                        .max_width(rr.w)
                        .color(if on {
                            if xchs {
                                Color::new(0.16, 0.09, 0.13, 1.)
                            } else {
                                Color::new(0.3, 0.3, 0.3, 1.)
                            }
                        } else {
                            WHITE
                        })
                        .draw();
                });
                dy!(ITEM_HEIGHT);
                index += 1;
            };
            item(tl!("mods-autoplay"), Some(tl!("mods-autoplay-sub")), Mods::AUTOPLAY);
            item(tl!("mods-flip-x"), Some(tl!("mods-flip-x-sub")), Mods::FLIP_X);
            item(tl!("mods-fade-in"), Some(tl!("mods-fade-in-sub")), Mods::FADE_IN);
            item(tl!("mods-fade-out"), Some(tl!("mods-fade-out-sub")), Mods::FADE_OUT);
            item(tl!("mods-nightcore"), Some(tl!("mods-nightcore-sub")), Mods::NIGHTCORE);
            item(tl!("mods-rainbow"), Some(tl!("mods-rainbow-sub")), Mods::RAINBOW);
            item(tl!("mods-instant-death-ap"), Some(tl!("mods-instant-death-ap-sub")), Mods::INSTANT_DEATH_AP);
            item(tl!("mods-instant-death-fc"), Some(tl!("mods-instant-death-fc-sub")), Mods::INSTANT_DEATH_FC);
            item(tl!("mods-health-bar"), Some(tl!("mods-health-bar-sub")), Mods::HEALTH_BAR);
            item(tl!("mods-no-shader"), Some(tl!("mods-no-shader-sub")), Mods::NO_SHADER);
            (width, h + 0.2)
        });
    }

    /// XCHS UI 布局：上栏（返回/品牌/收藏/信息/菜单）+ 左栏（插图卡 + 歌曲信息）
    /// + 右栏（成绩、操作按钮、简介）。与官方布局完全独立，官方布局仍保留用于切换皮肤。
    fn render_a1(&mut self, tm: &mut TimeManager, ui: &mut Ui) -> Result<()> {
        set_camera(&ui.camera());
        let t = tm.now() as f32;
        let rt = tm.real_time() as f32;
        let top = ui.top;

        let pink = Color::new(1.0, 0.58, 0.706, 1.);
        let pink_deep = Color::new(0.949, 0.412, 0.580, 1.);
        let cream = Color::new(0.984, 0.973, 0.886, 1.);
        let muted = Color::new(1.0, 0.776, 0.847, 0.62);
        let panel_c = Color::new(0.10, 0.07, 0.12, 0.62);
        let border_c = Color::new(1.0, 0.776, 0.847, 0.45);

        ui.fill_rect(ui.screen_rect(), (self.illu.texture.1.clone().into_inner(), ui.screen_rect()));
        ui.fill_rect(ui.screen_rect(), semi_black(0.62));

        // ---------------- 上栏 ----------------
        let bar_h = 0.13_f32;
        let bar_y = -top;
        let bar_cy = bar_y + bar_h * 0.5;

        let back_r = Rect::new(-0.97, bar_y + 0.025, 0.22, bar_h - 0.05);
        self.back_btn.set(ui, back_r);
        ui.text("\u{2190}")
            .pos(back_r.x + 0.02, bar_cy)
            .anchor(0., 0.5)
            .no_baseline()
            .size(0.5)
            .color(cream)
            .draw();

        // 中间：品牌 \ 曲名
        let brand = "Phira-Firefly";
        let wm = ui
            .text(brand)
            .pos(-0.08, bar_cy)
            .anchor(1., 0.5)
            .no_baseline()
            .size(0.62)
            .color(pink)
            .draw();
        let sep = ui
            .text("\\")
            .pos(wm.right() + 0.02, bar_cy)
            .anchor(0., 0.5)
            .no_baseline()
            .size(0.62)
            .color(semi_white(0.5))
            .draw();
        ui.text(&self.info.name)
            .pos(sep.right() + 0.03, bar_cy)
            .anchor(0., 0.5)
            .no_baseline()
            .size(0.5)
            .max_width(0.6)
            .color(cream)
            .draw();

        // 右侧：收藏 / 信息 / 菜单
        let fav_r = Rect::new(0.60, bar_y + 0.02, 0.11, bar_h - 0.04);
        self.fav_btn.set(ui, fav_r);
        let is_fav = if let Some(fav) = self.is_fav {
            fav
        } else {
            let chart_ref = self.to_bare_chart_ref();
            let fav = get_data().collections().any(|col| col.charts.iter().any(|it| it == &chart_ref));
            self.is_fav = Some(fav);
            fav
        };
        let fav_icon = if is_fav { &self.icons.star } else { &self.icons.star_outline };
        // 图标保持正方形，否则 ScaleType::Fit 会把星形压扁
        let fs = fav_r.h.min(fav_r.w) * 0.78;
        let fr = Rect::new(fav_r.center().x - fs / 2., fav_r.center().y - fs / 2., fs, fs);
        ui.fill_rect(fr, (fav_icon.clone().into_inner(), fr, ScaleType::Fit));

        let info_r = Rect::new(0.73, bar_y + 0.02, 0.11, bar_h - 0.04);
        self.info_btn.set(ui, info_r);
        ui.stroke_circle(info_r.center().x, bar_cy, 0.032, 0.005, cream);
        ui.text("i")
            .pos(info_r.center().x, bar_cy)
            .anchor(0.5, 0.5)
            .no_baseline()
            .size(0.56)
            .color(cream)
            .draw();

        let menu_r = Rect::new(0.86, bar_y + 0.02, 0.11, bar_h - 0.04);
        self.menu_btn.set(ui, menu_r);
        ui.text("\u{22ef}")
            .pos(menu_r.center().x, bar_cy)
            .anchor(0.5, 0.5)
            .no_baseline()
            .size(0.74)
            .color(if self.menu_options.is_empty() { semi_white(0.4) } else { cream })
            .draw();
        if self.need_show_menu {
            self.need_show_menu = false;
            self.menu.set_bottom(true);
            self.menu.set_selected(usize::MAX);
            self.menu.show(ui, t, Rect::new(0.62, bar_y + bar_h + 0.02, 0.35, 0.5));
        }

        let alpha = fade_in_time().map_or(1., |tt| ((t - self.fade_start) / tt).clamp(-1., 0.) + 1.);
        let score = self.record.as_ref().map(|it| it.score).unwrap_or_default();
        let accuracy = self.record.as_ref().map(|it| it.accuracy).unwrap_or_default();
        let grade = self.record.as_ref().map_or(0, |it| {
            if self.xcsim {
                icon_index_xcsim(score as _)
            } else {
                icon_index(score as _, it.full_combo)
            }
        });
        let play_label = "Let's Start!";

        ui.alpha::<Result<()>>(alpha, |ui| {
            let content_y = bar_y + bar_h;

            // ---------------- 左栏：插图卡 + 歌曲信息 ----------------
            let card = Rect::new(-0.95, content_y + 0.02, 0.90, 0.40);
            let crad = 0.022_f32;
            ui.fill_path(&card.rounded(crad), (self.illu.texture.1.clone().into_inner(), card, ScaleType::CropCenter));
            for i in 0..10 {
                let f0 = i as f32 / 10.;
                let f1 = (i + 1) as f32 / 10.;
                ui.fill_rect(
                    Rect::new(card.x + crad, card.bottom() - 0.18 + 0.18 * f0, card.w - 2. * crad, 0.18 * (f1 - f0) + 0.002),
                    semi_black(0.78 * f1 * f1),
                );
            }
            ui.text(&self.info.name)
                .pos(card.x + 0.035, card.bottom() - 0.03)
                .anchor(0., 1.)
                .no_baseline()
                .size(0.86)
                .max_width(card.w - 0.07)
                .color(WHITE)
                .draw();

            let sip = Rect::new(card.x, card.bottom() + 0.03, card.w, top - card.bottom() - 0.09);
            ui.fill_path(&sip.rounded(0.016), panel_c);
            ui.stroke_path(&sip.rounded(0.016), 0.003, border_c);
            ui.text(format!("\u{2665} {}", self.info.level))
                .pos(sip.x + 0.03, sip.y + 0.05)
                .anchor(0., 0.5)
                .no_baseline()
                .size(0.5)
                .color(pink)
                .draw();
            ui.fill_path(&Rect::new(sip.x + 0.03, sip.y + 0.078, 0.11, 0.005).rounded(0.0025), pink_deep);

            let rows: [(Cow<str>, Cow<str>); 4] = [
                (tl!("info-name"), self.info.name.as_str().into()),
                (tl!("info-composer"), self.info.composer.as_str().into()),
                (tl!("info-charter"), self.info.charter.as_str().into()),
                (tl!("info-difficulty"), format!("{} ({:.1})", self.info.level, self.info.difficulty).into()),
            ];
            let lx = sip.x + 0.03;
            let vx = sip.x + 0.20;
            let mw = sip.w - 0.23;
            let mut iy = sip.y + 0.115;
            for (label, value) in &rows {
                ui.text(label.as_ref())
                    .pos(lx, iy + 0.018)
                    .anchor(0., 0.5)
                    .no_baseline()
                    .size(0.34)
                    .color(muted)
                    .draw();
                ui.text(value.as_ref())
                    .pos(vx, iy + 0.018)
                    .anchor(0., 0.5)
                    .no_baseline()
                    .size(0.38)
                    .max_width(mw)
                    .color(cream)
                    .draw();
                iy += 0.062;
            }
            ui.text(tl!("info-desc"))
                .pos(lx, iy + 0.018)
                .anchor(0., 0.5)
                .no_baseline()
                .size(0.34)
                .color(muted)
                .draw();
            let desc_r = Rect::new(vx, iy, mw, sip.bottom() - iy - 0.02);
            ui.scissor(desc_r, |ui| {
                ui.text(&self.info.intro)
                    .pos(vx, iy)
                    .size(0.36)
                    .multiline()
                    .max_width(mw)
                    .color(cream)
                    .draw();
            });

            // ---------------- 右栏：成绩 + 操作 ----------------
            let rcx = 0.02_f32;
            let p_r = Rect::new(rcx, content_y + 0.04, 0.13, 0.13);
            ui.fill_path(&p_r.rounded(0.03), pink);
            ui.text("P")
                .pos(p_r.center().x, p_r.center().y)
                .anchor(0.5, 0.5)
                .no_baseline()
                .size(1.1)
                .color(WHITE)
                .draw();
            let score_t = self
                .record
                .as_ref()
                .map_or_else(|| tl!("ldb-no-rank").into_owned(), |it| format!("{:07}", it.score));
            ui.text(score_t)
                .pos(p_r.right() + 0.04, p_r.center().y)
                .anchor(0., 0.5)
                .no_baseline()
                .size(1.5)
                .color(WHITE)
                .draw();

            let g_r = Rect::new(rcx, p_r.bottom() + 0.035, 0.11, 0.11);
            let g_draw = contain_rect(&self.rank_icons[grade], g_r);
            ui.fill_rect(g_draw, (self.rank_icons[grade].clone().into_inner(), g_draw, ScaleType::Fit));
            if self.record.is_some() {
                ui.text(format!("{:.2}%", accuracy * 100.))
                    .pos(g_r.right() + 0.04, g_r.center().y)
                    .anchor(0., 0.5)
                    .no_baseline()
                    .size(0.8)
                    .color(semi_white(0.85))
                    .draw();
            }

            let pb_y = g_r.bottom() + 0.05;
            let pb_h = 0.12_f32;
            let play_r = Rect::new(rcx, pb_y, 0.34, pb_h);
            self.play_btn.render_shadow(ui, play_r, t, |ui, path| {
                ui.fill_path(&path, pink_deep);
                ui.text("\u{25b6}")
                    .pos(play_r.x + 0.035, play_r.center().y)
                    .anchor(0., 0.5)
                    .no_baseline()
                    .size(0.6)
                    .color(WHITE)
                    .draw();
                ui.text(play_label)
                    .pos(play_r.x + 0.105, play_r.center().y)
                    .anchor(0., 0.5)
                    .no_baseline()
                    .size(0.56)
                    .max_width(play_r.w - 0.125)
                    .color(WHITE)
                    .draw();
            });
            let mod_r = Rect::new(play_r.right() + 0.03, pb_y, 0.18, pb_h);
            ui.fill_path(&mod_r.rounded(0.012), semi_white(0.18));
            ui.text(tl!("mods"))
                .pos(mod_r.center().x, mod_r.center().y)
                .anchor(0.5, 0.5)
                .no_baseline()
                .size(0.5)
                .max_width(mod_r.w - 0.02)
                .color(WHITE)
                .draw();
            self.mod_btn.set(ui, mod_r);
            let set_r = Rect::new(mod_r.right() + 0.03, pb_y, pb_h, pb_h);
            ui.fill_path(&set_r.rounded(0.012), semi_white(0.18));
            let isz = pb_h * 0.58;
            let sir = Rect::new(set_r.center().x - isz / 2., set_r.center().y - isz / 2., isz, isz);
            let set_c = if self.local_path.is_some() { WHITE } else { semi_white(0.4) };
            ui.fill_rect(sir, (self.icons.edit.clone().into_inner(), sir, ScaleType::Fit, set_c));
            self.edit_btn.set(ui, set_r);

            if self.info.id.is_some() && !self.xcsim {
                let ldb_r = Rect::new(set_r.right() + 0.03, pb_y, 0.22, pb_h);
                ui.fill_path(&ldb_r.rounded(0.014), pink_deep);
                ui.text("\u{2605}")
                    .pos(ldb_r.x + 0.035, ldb_r.center().y)
                    .anchor(0.5, 0.5)
                    .no_baseline()
                    .size(0.6)
                    .color(WHITE)
                    .draw();
                let rank_text = if let Some((rank, _)) = &self.ldb {
                    if let Some(rank) = rank {
                        format!("\u{2605} #{rank}")
                    } else {
                        format!("\u{2605} {}", tl!("ldb-no-rank"))
                    }
                } else {
                    format!("\u{2605} {}", tl!("ldb"))
                };
                ui.text(rank_text)
                    .pos(ldb_r.x + 0.066, ldb_r.center().y)
                    .anchor(0., 0.5)
                    .no_baseline()
                    .size(0.42)
                    .max_width(ldb_r.w - 0.085)
                    .color(WHITE)
                    .draw();
                self.ldb_btn.set(ui, ldb_r);
            } else {
                self.ldb_btn.set(ui, Rect::new(-99., -99., 0.001, 0.001));
            }

            let fp = Rect::new(rcx, pb_y + pb_h + 0.04, 0.93, top - (pb_y + pb_h + 0.04) - 0.03);
            ui.fill_path(&fp.rounded(0.016), panel_c);
            ui.stroke_path(&fp.rounded(0.016), 0.003, border_c);
            ui.text(format!("\u{2665} {}", tl!("info-desc")))
                .pos(fp.x + 0.03, fp.y + 0.05)
                .anchor(0., 0.5)
                .no_baseline()
                .size(0.4)
                .color(muted)
                .draw();
            let body_r = Rect::new(fp.x + 0.03, fp.y + 0.08, fp.w - 0.06, fp.h - 0.11);
            ui.scissor(body_r, |ui| {
                ui.text(&self.info.intro)
                    .pos(body_r.x, body_r.y)
                    .size(0.4)
                    .multiline()
                    .max_width(body_r.w)
                    .color(cream)
                    .draw();
            });

            if let Some(dl) = &mut self.downloading {
                dl.render(ui, t);
            }

            // ---------------- 侧栏（排行榜 / 信息 / Mods / 编辑） ----------------
            if self.side_enter_time.is_finite() {
                let p = edit_transit().map_or(1., |it| ((rt - self.side_enter_time.abs()) / it).min(1.));
                let p = 1. - (1. - p).powi(3);
                let p = if self.side_enter_time < 0. { 1. - p } else { p };
                ui.fill_rect(ui.screen_rect(), semi_black(p * 0.6));
                let w = self.side_content.width();
                let lf = f32::tween(&1.04, &(1. - w), p);
                ui.scope(|ui| {
                    ui.dx(lf);
                    ui.dy(-ui.top);
                    let r = Rect::new(-0.2, 0., 0.2 + w, ui.top * 2.);
                    ui.fill_rect(r, (Color::new(0.165, 0.110, 0.180, p), (r.x, r.y), Color::new(0.10, 0.06, 0.12, p), (r.right(), r.y)));
                    ui.fill_rect(Rect::new(-0.2, 0., 0.006, ui.top * 2.), Color::new(1.0, 0.58, 0.706, 0.45 * p));

                    match self.side_content {
                        SideContent::Edit => self.side_chart_info(ui, rt),
                        SideContent::Leaderboard => {
                            self.side_ldb(ui, rt);
                            Ok(())
                        }
                        SideContent::Info => {
                            self.side_info(ui, rt);
                            Ok(())
                        }
                        SideContent::Mods => {
                            self.side_mods(ui, rt);
                            Ok(())
                        }
                    }
                })?;
            }

            Ok(())
        })?;

        self.menu.render(ui, t, 1.);
        self.fav_menu.render(ui, t, 1.);

        if self.save_task.is_some() {
            ui.full_loading(tl!("edit-saving"), t);
        }
        if self.upload_task.is_some() {
            ui.full_loading(tl!("uploading"), t);
        }
        if self.review_task.is_some() {
            ui.full_loading(tl!("review-doing"), t);
        }
        if self.export_task.is_some() {
            ui.full_loading(tl!("exporting"), t);
        }
        if self.edit_tags_task.is_some()
            || self.rate_task.is_some()
            || self.overwrite_task.is_some()
            || self.update_cksum_task.is_some()
            || self.toggle_fav_task.is_some()
            || self.autocomplete_task.is_some()
        {
            ui.full_loading("", t);
        }
        #[cfg(feature = "testing")]
        if self.lan_download_task.is_some() {
            ui.full_loading("正在同步谱面...", t);
        } else if self.lan_host_waiting {
            ui.full_loading("正在等待玩家同步谱面...", t);
        } else if self.lan_loaded_tuple.is_some() && !self.lan_ready {
            let ct = ui.screen_rect().center();
            let r = Rect::new(ct.x, ct.y, 0., 0.).nonuniform_feather(0.14, 0.06);
            self.lan_ready_btn.render_text(ui, r, t, "准备", 0.6, true);
        } else if self.lan_loaded_tuple.is_some() {
            ui.full_loading("正在等待所有人同步完成...", t);
        }

        self.tags.render(ui, rt);
        self.rate_dialog.render(ui, rt);

        if !self.tr_start.is_nan() {
            let p = ((rt - self.tr_start - 0.2) / 0.4).clamp(0., 1.);
            if p >= 1. {
                self.tr_start = f32::NAN;
            }
            let p = 1. - (1. - p).powi(3);
            let mut r = ui.screen_rect();
            r.y += r.h * (1. - p);
            rect_shadow(r, 0.01, 0.5);
            ui.fill_rect(r, (self.background.lock().unwrap().as_ref().unwrap().clone().into_inner(), r));
            ui.fill_rect(r, semi_black(0.3));
        }

        self.sf.render(ui, t);

        #[cfg(feature = "testing")]
        if let Some(panel) = &mut self.lan_panel {
            if panel.visible() {
                panel.render(ui, rt);
            }
        }

        Ok(())
    }

    fn save_edit(&mut self) {
        let Some(edit) = &self.info_edit else { unreachable!() };
        let info = edit.info.clone();
        let path = self.local_path.clone().unwrap();
        let edit = edit.clone();
        let is_owner = self.is_owner();
        let def_illu = self.illu.texture.1.clone();
        self.save_task = Some(Task::new(async move {
            let dir = prpr::dir::Dir::new(format!("{}/{path}", dir::charts()?))?;
            let patches = edit.to_patches().await.with_context(|| tl!("edit-load-file-failed"))?;
            if !is_owner && patches.contains_key(&info.chart) {
                bail!(tl!("edit-downloaded"));
            }
            for (name, bytes) in patches.into_iter() {
                dir.create(name)?.write_all(&bytes)?;
            }
            let _ = std::fs::remove_file(thumbnail_path(&path)?);
            load_local_tuple(&path, def_illu, info).await
        }));
    }

    fn try_save_with_autocomplete(&mut self) {
        let intro = &self.info_edit.as_ref().unwrap().info.intro;
        let unresolved = find_unresolved_mentions(intro);
        if unresolved.is_empty() {
            self.save_edit();
        } else {
            let mentions_list = unresolved
                .iter()
                .map(|(start, end, _)| &intro[*start..*end])
                .collect::<Vec<_>>()
                .join(", ");
            let content = tl!("collab-autocomplete-content", "mentions" => mentions_list);
            Dialog::plain(tl!("collab-autocomplete-title"), content)
                .buttons(vec![ttl!("cancel").into_owned(), ttl!("confirm").into_owned()])
                .listener(|_dialog, pos| {
                    if pos == 1 {
                        CONFIRM_AUTOCOMPLETE.store(true, Ordering::SeqCst);
                    } else if pos == 0 {
                        SKIP_AUTOCOMPLETE.store(true, Ordering::SeqCst);
                    }
                    false
                })
                .show();
        }
    }

    fn start_autocomplete(&mut self) {
        let intro = self.info_edit.as_ref().unwrap().info.intro.clone();
        self.autocomplete_task = Some(Task::new(async move {
            let unresolved = find_unresolved_mentions(&intro);
            // Resolve each mention (bail on first failure), then apply right-to-left
            // so earlier byte offsets stay valid.
            let mut resolved: Vec<(usize, usize, String)> = Vec::new();
            for (start, end, name) in unresolved {
                let name_owned = name.clone();
                let (users, _) = Client::query::<User>().search(name_owned).send().await?;
                let matched = users.into_iter().find(|u| u.name == name);
                let Some(user) = matched else {
                    bail!(tl!("collab-autocomplete-failed", "name" => name));
                };
                // Replacement: insert `#id` right after `@name`, keep the rest of
                // the original match (bracket/role if any).
                let suffix = &intro[start + 1 + name.len()..end];
                let new_text = format!("@{}#{}{}", name, user.id, suffix);
                resolved.push((start, end, new_text));
            }
            // Apply right-to-left so replacement lengths don't shift pending offsets.
            let mut result = intro.into_bytes();
            for (start, end, new_text) in resolved.into_iter().rev() {
                result.splice(start..end, new_text.into_bytes());
            }
            Ok(String::from_utf8(result).unwrap())
        }));
    }

    fn update_chart_info(&self) -> Result<()> {
        Self::global_update_chart_info(self.local_path.as_ref().unwrap(), self.info.clone())
    }

    fn global_update_chart_info(local_path: &str, info: BriefChartInfo) -> Result<()> {
        let _ = std::fs::remove_file(thumbnail_path(local_path)?);
        get_data_mut().charts[get_data().find_chart_by_path(local_path).unwrap()].info = info;
        NEED_UPDATE.store(true, Ordering::Relaxed);
        save_data()?;
        Ok(())
    }

    fn load_tuple(&mut self, (local_path, info, preview, illu): LocalTuple) -> Result<()> {
        self.local_path = Some(local_path);
        if let Some(preview) = &mut self.preview {
            preview.pause()?;
        }
        self.preview = Some(create_music(preview)?);
        self.info = info.into();
        self.illu = illu;
        self.update_chart_info()?;

        Ok(())
    }

    fn to_bare_chart_ref(&self) -> ChartRef {
        ChartRef::new_bare(self.info.id, self.local_path.as_deref())
    }

    fn toggle_in(&mut self, uuid: Uuid) {
        let data = get_data();
        let col = data.collection_info(&uuid).as_ref().clone();
        let mut chart_ref = self.to_bare_chart_ref();
        if self.info.id.is_some() {
            let Some(entity) = self.entity.clone() else {
                show_message(tl!("still-loading")).error();
                return;
            };
            chart_ref.info = Some(Box::new(ChartRefChartInfo::from_chart(&entity)));
        }
        let add = col.charts.iter().all(|it| it != &chart_ref);
        match col.update(uuid, &[chart_ref], add) {
            CollectionUpdate::Unchanged => {}
            CollectionUpdate::Updated { sync_task, add } => {
                if let Some(task) = sync_task {
                    self.toggle_fav_task = Some(task);
                } else {
                    self.is_fav = None;
                    FAV_UPDATED.store(true, Ordering::SeqCst);
                    if add {
                        show_message(tl!("fav-added")).duration(1.5).ok();
                    }
                }
            }
        }
    }

    /// 构建收藏夹菜单的选项列表。
    /// 已或包含该谱面的条目会以“\u2713 前缀标记。
    fn get_fav_menu_options(&mut self) -> Vec<String> {
        let data = get_data();
        let mut options = Vec::new();
        self.fav_menu_options.clear();
        let chart_ref = self.to_bare_chart_ref();
        for uuid in data.collection_uuids() {
            let col = data.collection_info(uuid);
            if !col.is_owned() {
                continue;
            }
            self.fav_menu_options.push(*uuid);
            let contains = col.charts.iter().any(|it| it == &chart_ref);
            options.push(format!("{} {}", if contains { '\u{2713}' } else { ' ' }, col.name));
        }
        options
    }
}

impl Scene for SongScene {
    fn on_result(&mut self, tm: &mut TimeManager, res: Box<dyn Any>) -> Result<()> {
        let res = match res.downcast::<SimpleRecord>() {
            Err(res) => res,
            Ok(rec) => {
                self.fade_start = tm.now() as f32 + fade_in_time().unwrap_or_default();
                // XC-SIM 谱面不能评分，游玩结束不弹评分弹窗。
                if !self.xcsim && self.my_rate_score == Some(0) && thread_rng().gen_ratio(2, 5) {
                    self.rate_dialog.enter(tm.real_time() as _);
                }
                if let Some(record) = &mut self.record {
                    record.update(&rec);
                } else {
                    self.record = Some(*rec);
                }
                self.load_ldb();
                if self.from_web {
                    self.advance_to_queued_chart();
                }
                return Ok(());
            }
        };
        let res = match res.downcast::<anyhow::Error>() {
            Ok(error) => {
                show_error(error.context(tl!("load-chart-failed")));
                return Ok(());
            }
            Err(res) => res,
        };
        let _res = match res.downcast::<Option<f32>>() {
            Ok(offset) => {
                if let Some(offset) = *offset {
                    let dir = format!("{}/{}", dir::charts()?, self.local_path.as_ref().unwrap().replace(':', "_"));
                    let path = std::path::Path::new(&dir);
                    if !path.exists() {
                        std::fs::create_dir_all(path)?;
                    }
                    let dir = prpr::dir::Dir::new(dir)?;
                    match self.chart_type {
                        ChartType::Integrated => {
                            dir.create("offset")?.write_all(&offset.to_be_bytes())?;
                            if let Ok(Some(info)) = ASSET_CHART_INFO.lock().as_deref_mut() {
                                info.offset = offset;
                            }
                        }
                        _ => {
                            let mut info: ChartInfo = serde_yaml::from_reader(&dir.open("info.yml")?)?;
                            info.offset = offset;
                            dir.create("info.yml")?.write_all(serde_yaml::to_string(&info)?.as_bytes())?;
                            let path = thumbnail_path(self.local_path.as_ref().unwrap())?;
                            if path.exists() {
                                std::fs::remove_file(path)?;
                            }
                        }
                    }
                    show_message(tl!("edit-saved")).ok();
                }
                return Ok(());
            }
            Err(res) => res,
        };
        Ok(())
    }

    fn pause(&mut self, _tm: &mut TimeManager) -> Result<()> {
        if let Some(preview) = &mut self.preview {
            preview.pause()?;
        }
        Ok(())
    }

    fn resume(&mut self, _tm: &mut TimeManager) -> Result<()> {
        if let Some(preview) = &mut self.preview {
            preview.play()?;
        }
        Ok(())
    }

    fn on_covered(&mut self) {
        // 被外部点歌打开的新预览覆盖时，停止当前预览音乐的播放
        if let Some(preview) = &mut self.preview {
            let _ = preview.pause();
        }
    }

    fn replaceable_by_external_overlay(&self) -> bool {
        true
    }

    fn external_status(&self) -> Option<prpr::scene::ExternalStatus> {
        Some(prpr::scene::ExternalStatus::Preview {
            name: self.info.name.clone(),
        })
    }

    fn enter(&mut self, tm: &mut TimeManager, _target: Option<RenderTarget>) -> Result<()> {
        if self.first_in {
            self.first_in = false;
            tm.seek_to(-fade_in_time().unwrap_or_default() as _);
            self.load_ldb();
        }
        if let Some(music) = &mut self.preview {
            music.seek_to(0.)?;
            music.play()?;
        }
        self.update_menu();
        Ok(())
    }

    fn touch(&mut self, tm: &mut TimeManager, touch: &Touch) -> Result<bool> {
        if touch.id != crate::agent::SIMULATED_TOUCH_ID {
            match crate::agent::with_shared_agent(|agent, _| agent.handle_touch(touch, tm.real_time() as f32)) {
                crate::agent::AgentTouchDisposition::KeepForAgent => return Ok(false),
                crate::agent::AgentTouchDisposition::Consume => return Ok(true),
                crate::agent::AgentTouchDisposition::PassToPage => {}
            }
        }
        let t = tm.now() as f32;
        if self.scene_task.is_some()
            || self.save_task.is_some()
            || self.upload_task.is_some()
            || self.review_task.is_some()
            || self.edit_tags_task.is_some()
            || self.rate_task.is_some()
            || self.overwrite_task.is_some()
            || self.update_cksum_task.is_some()
            || self.toggle_fav_task.is_some()
            || self.export_task.is_some()
            || self.autocomplete_task.is_some()
        {
            return Ok(true);
        }
        if let Some(dl) = &mut self.downloading {
            if dl.touch(touch, t) {
                let atomicity = dl.atomicity.clone();
                let _guard = atomicity.lock().unwrap();
                self.downloading = None;
                return Ok(true);
            }
            return Ok(false);
        }
        let rt = tm.real_time() as f32;
        #[cfg(feature = "testing")]
        // 成员端：点“准备”后通知房主
        if self.lan_loaded_tuple.is_some() && !self.lan_ready && self.lan_ready_btn.touch(touch, t) {
            if let Some(mgr) = &self.lan_manager {
                if let Ok(mut m) = mgr.lock() {
                    let _ = m.ready(true);
                }
            }
            self.lan_ready = true;
            return Ok(true);
        }
        #[cfg(feature = "testing")]
        // 局域网联机面板优先处理触摸
        if let Some(panel) = &mut self.lan_panel {
            if panel.visible() {
                return Ok(panel.touch(touch, rt));
            }
        }
        if self.tags.touch(touch, rt) {
            return Ok(true);
        }
        if self.rate_dialog.touch(touch, rt) {
            return Ok(true);
        }
        if self.menu.showing() {
            self.menu.touch(touch, t);
            return Ok(true);
        }
        if self.fav_menu.showing() {
            self.fav_menu.touch(touch, t);
            return Ok(true);
        }
        if self.side_enter_time.is_finite() {
            if self.side_enter_time > 0. && tm.real_time() as f32 > self.side_enter_time + edit_transit().unwrap_or_default() {
                if touch.position.x < 1. - self.side_content.width() && touch.phase == TouchPhase::Started && self.save_task.is_none() {
                    if matches!(self.side_content, SideContent::Mods) {
                        if let Some(index) = get_data().find_chart_by_path(self.local_path.as_deref().unwrap()) {
                            let chart = &mut get_data_mut().charts[index];
                            if chart.mods != self.mods {
                                chart.mods = self.mods;
                                save_data()?;
                            }
                        }
                    }
                    if matches!(self.side_content, SideContent::Edit) && self.info_edit.as_ref().is_some_and(|it| it.updated) {
                        confirm_dialog(tl!("warn"), tl!("cancel-not-saved"), self.confirm_cancel_edit.clone());
                    } else {
                        self.hide_side(rt);
                    }
                    return Ok(true);
                }
                match self.side_content {
                    SideContent::Edit => {
                        if self.edit_scroll.touch(touch, t) {
                            return Ok(true);
                        }
                    }
                    SideContent::Leaderboard => {
                        if self.ldb_type_btn.touch(touch, rt) {
                            self.ldb_std ^= true;
                            self.ldb_scroll.y_scroller.offset = 0.;
                            self.load_ldb();
                            return Ok(true);
                        }
                        if self.ldb_scroll.touch(touch, t) {
                            return Ok(true);
                        }
                        if let Some((_, ldb)) = &mut self.ldb {
                            for item in ldb {
                                if item.btn.touch(touch) {
                                    button_hit();
                                    self.sf
                                        .goto(t, ProfileScene::new(item.inner.player.id, self.icons.user.clone(), self.rank_icons.clone()));
                                    return Ok(true);
                                }
                            }
                        }
                    }
                    SideContent::Info => {
                        if self.info_scroll.touch(touch, t) {
                            return Ok(true);
                        }
                        if !self.xcsim && self.uploader_btn.touch(touch) {
                            button_hit();
                            self.sf.goto(
                                t,
                                ProfileScene::new(self.info.uploader.as_ref().unwrap().id, self.icons.user.clone(), self.rank_icons.clone()),
                            );
                            return Ok(true);
                        }
                        if !self.xcsim && self.open_web_btn.touch(touch, rt) {
                            open_url(&format!("https://phira.moe/chart/{}", self.info.id.unwrap()))?;
                            return Ok(true);
                        }
                    }
                    SideContent::Mods => {
                        if self.mod_scroll.touch(touch, t) {
                            return Ok(true);
                        }
                        let rt = tm.real_time() as _;
                        for (btn, clicked) in &mut self.mod_btns {
                            if btn.touch(touch, rt) {
                                *clicked = true;
                                return Ok(true);
                            }
                        }
                    }
                }
            }
            return Ok(false);
        }
        if self.back_btn.touch(touch) {
            button_hit();
            self.next_scene = Some(NextScene::PopWithResult(Box::new(false)));
            return Ok(true);
        }
        if self.scene_task.is_none() && self.next_scene.is_none() && self.play_btn.touch(touch, t) {
            prpr::ui::start_playing_sfx();
            if self.local_path.is_some() {
                self.launch(GameMode::Normal, false)?;
            } else {
                self.start_download()?;
            }
            return Ok(true);
        }
        if !self.menu_options.is_empty() && self.menu_btn.touch(touch) {
            button_hit();
            self.need_show_menu = true;
            return Ok(true);
        }
        if self.fav_btn.touch(touch) {
            self.fav_long_touch.reset();
            button_hit();
            let data = get_data();
            if let Some(uuid) = data.collection_uuids().iter().find(|uuid| data.collection_info(uuid).is_default) {
                self.toggle_in(*uuid);
            }
            return Ok(true);
        }
        if self.fav_btn.long_touch(touch, t, &mut self.fav_long_touch) {
            button_hit();
            let options = self.get_fav_menu_options();
            self.fav_menu.set_options(options);
            self.need_show_fav_menu = true;
            return Ok(true);
        }
        if let Some(path) = &self.local_path {
            if self.edit_btn.touch(touch) {
                button_hit();
                let mut info: ChartInfo = serde_yaml::from_str(&std::fs::read_to_string(format!("{}/{path}/info.yml", dir::charts()?))?)?;
                info.id = self.info.id;
                UPLOAD_NOT_SAVED.store(false, Ordering::SeqCst);
                self.info_edit = Some(ChartInfoEdit::new(info));
                self.side_content = SideContent::Edit;
                self.side_enter_time = tm.real_time() as _;
                return Ok(true);
            }
            if self.mod_btn.touch(touch) {
                button_hit();
                self.side_content = SideContent::Mods;
                self.side_enter_time = tm.real_time() as _;
                return Ok(true);
            }
        }
        if self.info.id.is_some() && !self.xcsim && self.ldb_btn.touch(touch) {
            button_hit();
            self.side_content = SideContent::Leaderboard;
            self.side_enter_time = tm.real_time() as _;
        }
        if self.info_btn.touch(touch) {
            button_hit();
            if let Some(uploader) = &self.info.uploader {
                UserManager::request(uploader.id);
            }
            self.collaborators = parse_collaborators(&self.info.intro);
            for id in self.collaborators.keys() {
                UserManager::request(*id);
            }
            self.side_content = SideContent::Info;
            self.side_enter_time = tm.real_time() as _;
            return Ok(true);
        }

        Ok(false)
    }

    fn update(&mut self, tm: &mut TimeManager) -> Result<()> {
        let page = crate::agent::with_shared_agent(|agent, runner| {
            agent.update(tm.real_time() as f32);
            runner.update(agent, tm);
            agent.take_navigation()
        });
        if let Some(page) = page {
            crate::agent::with_shared_agent(|agent, _| agent.complete_navigation(&page, Err("此谱面预览界面暂不支持直接跳转游戏页面。".into())));
        }
        let t = tm.now() as f32;
        #[cfg(feature = "testing")]
        // 更新局域网联机面板（同步服务器列表）
        if let Some(panel) = &mut self.lan_panel {
            if panel.visible() {
                panel.update(t)?;
                // 检测房主开始游戏（lan_launched 防止重复触发）
                let started = !self.lan_launched
                    && self.lan_manager.as_ref().is_some_and(|m| {
                        let mgr = m.lock().unwrap();
                        mgr.is_started()
                    });
                if started {
                    self.lan_game = true;
                    self.lan_launched = true;
                    panel.hide();
                    let is_member = self.lan_manager.as_ref().is_some_and(|m| m.lock().unwrap().is_member());
                    if is_member {
                        // 成员端：先检查本地是否有相同 id 谱面，有则跳过下载；否则从房主下载
                        let mgr = self.lan_manager.clone().unwrap();
                        let black = BLACK_TEXTURE.clone();
                        self.lan_download_task = Some(Task::new(async move {
                            // 本地查重：若本地已有与房主相同 id 的谱面，直接用本地谱面
                            let host_id = mgr.lock().unwrap().started_chart_id();
                            if let Some(id) = host_id {
                                if let Some(existing) = get_data().charts.iter().find(|c| c.info.id == Some(id)) {
                                    let local_path = existing.local_path.clone();
                                    let root = format!("{}/{local_path}", dir::charts()?);
                                    let dir = prpr::dir::Dir::new(&root)?;
                                    let info: ChartInfo = serde_yaml::from_reader(dir.open("info.yml")?)?;
                                    let tuple = load_local_tuple(&local_path, black, info).await?;
                                    // 本地已有谱面，通知房主本成员已就绪（跳过下载）
                                    let _ = mgr.lock().unwrap().notify_sync_ready();
                                    return Ok(tuple);
                                }
                            }
                            // 否则从房主下载谱面
                            let chart_id = mgr.lock().unwrap().download_host_chart()?;
                            let local_path = format!("download/{}", chart_id);
                            let root = format!("{}/{local_path}", dir::charts()?);
                            let dir = prpr::dir::Dir::new(&root)?;
                            let info: ChartInfo = serde_yaml::from_reader(dir.open("info.yml")?)?;
                            let tuple = load_local_tuple(&local_path, black, info.clone()).await?;
                            // 注册到本地谱面库
                            get_data_mut().charts.push(LocalChart {
                                info: BriefChartInfo::from(info),
                                local_path,
                                record: None,
                                mods: Mods::default(),
                                played_unlock: false,
                            });
                            save_data()?;
                            NEED_UPDATE.store(true, Ordering::Relaxed);
                            Ok(tuple)
                        }));
                    } else {
                        // 房主：进入等待（房主本机谱面即就绪），等所有成员就绪后开始
                        self.lan_host_waiting = true;
                        self.lan_host_ready = true;
                    }
                }
            }
        }
        #[cfg(feature = "testing")]
        // 房主：即使处于加载/等待界面也持续监听，所有成员 + 自己就绪后才广播开始并进入
        if self.lan_host_waiting {
            let members_ready = self.lan_manager.as_ref().is_some_and(|m| m.lock().unwrap().host_all_ready());
            if members_ready && self.lan_host_ready {
                self.lan_host_waiting = false;
                if let Some(mgr) = &self.lan_manager {
                    if let Ok(mut m) = mgr.lock() {
                        let _ = m.host_start_playing();
                    }
                }
                self.launch(GameMode::Normal, false)?;
            }
        }
        self.menu.update(t);
        self.fav_menu.update(t);
        if self.fav_btn.update_long_touch(t, &mut self.fav_long_touch) {
            button_hit();
            let options = self.get_fav_menu_options();
            self.fav_menu.set_options(options);
            self.need_show_fav_menu = true;
        }
        self.illu.settle(t);
        let rt = tm.real_time() as f32;
        self.tags.update(rt);
        self.rate_dialog.update(rt);
        if self.tags.confirmed.take() == Some(true) {
            let mut tags = self.tags.tags.tags().to_vec();
            tags.push(self.tags.division.to_owned());
            if self.side_enter_time.is_finite() && matches!(self.side_content, SideContent::Edit) {
                let edit = self.info_edit.as_mut().unwrap();
                edit.info.tags = tags;
                edit.updated = true;
            } else {
                let id = self.info.id.unwrap();
                self.entity.as_mut().unwrap().tags = tags.clone();
                self.edit_tags_task = Some(Task::new(async move {
                    recv_raw(Client::post(
                        format!("/chart/{id}/edit-tags"),
                        &json!({
                            "tags": tags,
                        }),
                    ))
                    .await?;
                    Ok(())
                }));
            }
        }
        if self.rate_dialog.confirmed.take() == Some(true) {
            if let Some(id) = self.info.id {
                let score = self.rate_dialog.rate.score;
                self.rate_task = Some(Task::new(async move {
                    recv_raw(Client::post(
                        format!("/chart/{id}/rate"),
                        &json!({
                            "score": score,
                        }),
                    ))
                    .await?;
                    Ok(())
                }));
            }
        }
        if self.side_enter_time < 0. && -tm.real_time() as f32 + edit_transit().unwrap_or_default() < self.side_enter_time {
            self.side_enter_time = f32::INFINITY;
        }
        if CONFIRM_AUTOCOMPLETE.fetch_and(false, Ordering::SeqCst) {
            self.start_autocomplete();
        }
        if SKIP_AUTOCOMPLETE.fetch_and(false, Ordering::SeqCst) {
            self.save_edit();
        }
        if let Some(task) = &mut self.autocomplete_task {
            if let Some(res) = task.take() {
                self.autocomplete_task = None;
                match res {
                    Err(err) => {
                        show_error(err);
                    }
                    Ok(new_intro) => {
                        if let Some(edit) = self.info_edit.as_mut() {
                            edit.info.intro = new_intro;
                            edit.updated = true;
                        }
                        show_message(tl!("collab-autocomplete-done")).duration(1.).ok();
                        self.save_edit();
                    }
                }
            }
        }
        if let Some(task) = &mut self.load_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("load-charts-failed")));
                    }
                    Ok(chart) => {
                        if let Some(chart) = chart {
                            self.entity = Some(chart.as_ref().clone());
                            if self
                                .info
                                .updated
                                .map_or(chart.updated != chart.created, |local_updated| local_updated != chart.updated)
                                && self.local_path.is_some()
                            {
                                let chart_updated = self
                                    .info
                                    .chart_updated
                                    .map_or(chart.chart_updated != chart.created, |local_updated| local_updated != chart.chart_updated);
                                confirm_dialog(
                                    tl!("need-update"),
                                    if chart_updated {
                                        tl!("need-update-content")
                                    } else {
                                        tl!("need-update-info-only-content")
                                    },
                                    Arc::clone(&self.should_update),
                                );
                            }
                        } else if let Some(local) = &self.local_path {
                            let conf = format!("{}/{}/info.yml", dir::charts()?, local);
                            let mut info: ChartInfo = serde_yaml::from_reader(File::open(&conf)?)?;
                            info.id = None;
                            info.uploader = None;
                            info.created = None;
                            info.updated = None;
                            info.chart_updated = None;
                            serde_yaml::to_writer(File::create(conf)?, &info)?;
                            self.info = info.into();
                            self.update_chart_info()?;
                        }
                        self.update_menu();
                    }
                }
                self.load_task = None;
            }
        }
        if let Some(task) = &mut self.xcsim_uploader_task {
            if let Some(res) = task.take() {
                match res {
                    Ok(Some((name, avatar))) => {
                        self.xcsim_uploader_name = Some(name);
                        self.xcsim_uploader_avatar = avatar.map(|it| SafeTexture::from(it).with_mipmap());
                    }
                    _ => {}
                }
                self.xcsim_uploader_task = None;
            }
        }
        if let Some(task) = &mut self.preview_task {
            if let Some(result) = task.take() {
                match result {
                    Err(err) => {
                        show_error(err.context(tl!("load-preview-failed")));
                    }
                    Ok(clip) => {
                        self.preview = Some(create_music(clip)?);
                    }
                }
                self.preview_task = None;
            }
        }
        if let Some(dl) = &mut self.downloading {
            if let Some(tuple) = dl.check()? {
                self.local_path = dl.local_path.take();
                self.downloading = None;
                if let Some(tuple) = tuple {
                    self.load_tuple(tuple)?;
                }
                self.update_menu();
            }
        }
        #[cfg(feature = "testing")]
        // 成员端：从房主下载谱面完成（保留，等待所有人同步后开始）
        if let Some(task) = &mut self.lan_download_task {
            if let Some(res) = task.take() {
                self.lan_download_task = None;
                match res {
                    Ok(tuple) => {
                        self.lan_loaded_tuple = Some(tuple);
                        // 房主开启“等待其他玩家”时，成员需点“准备”；否则自动就绪
                        let waiting = self.lan_manager.as_ref().is_some_and(|m| m.lock().unwrap().is_waiting());
                        self.lan_ready = !waiting;
                        if !waiting {
                            if let Some(mgr) = &self.lan_manager {
                                if let Ok(mut m) = mgr.lock() {
                                    let _ = m.ready(true);
                                }
                            }
                        }
                    }
                    Err(e) => show_error(e),
                }
            }
        }
        #[cfg(feature = "testing")]
        // 成员端：已准备且收到开始游玩信号后进入
        if self.lan_loaded_tuple.is_some() && self.lan_ready {
            let start = self.lan_manager.as_ref().is_some_and(|m| m.lock().unwrap().member_start_playing());
            if start {
                if let Some(tuple) = self.lan_loaded_tuple.take() {
                    self.load_tuple(tuple)?;
                    self.launch(GameMode::Normal, false)?;
                }
            }
        }
        if let Some(task) = &mut self.scene_task {
            if let Some(res) = poll_future(task.as_mut()) {
                match res {
                    Err(err) => {
                        error!(?err, "failed to play");
                        *self.background.lock().unwrap() = None;
                        self.tr_start = f32::NAN;
                        let error = format!("{err:?}");
                        Dialog::plain(tl!("failed-to-play"), error)
                            .buttons(vec![tl!("play-cancel").into_owned(), tl!("play-switch-to-offline").into_owned()])
                            .listener(move |_dialog, pos| {
                                if pos == 1 {
                                    get_data_mut().config.offline_mode = true;
                                    let _ = save_data();
                                    show_message(tl!("switched-to-offline")).ok();
                                }
                                false
                            })
                            .show();
                    }
                    Ok(scene) => {
                        #[cfg(feature = "testing")]
                        // 联机游玩结束：返回后重新打开局域网联机面板
                        if self.lan_game {
                            self.lan_game = false;
                            self.lan_launched = false;
                            // 重置开始状态，避免返回时再次自动触发开始
                            if let Some(mgr) = &self.lan_manager {
                                if let Ok(mut m) = mgr.lock() {
                                    m.reset_start();
                                }
                            }
                            if let Some(panel) = &mut self.lan_panel {
                                panel.show(tm.real_time() as _);
                            }
                        }
                        self.next_scene = Some(scene);
                    }
                }
                self.scene_task = None;
            }
        }
        if let Some(task) = &mut self.fetch_best_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        warn!(?err, "failed to fetch best record");
                    }
                    Ok(rec) => {
                        self.update_record(rec)?;
                    }
                }
                self.fetch_best_task = None;
            }
        }
        if self.menu.changed() {
            let option = self.menu_options[self.menu.selected()];
            match option {
                "delete" => {
                    confirm_delete(self.should_delete.clone());
                }
                "rate" => {
                    self.rate_dialog.enter(tm.real_time() as _);
                }
                "exercise" => {
                    self.launch(GameMode::Exercise, false)?;
                }
                "offset" => {
                    self.launch(GameMode::TweakOffset, false)?;
                }
                "unlock" => {
                    self.launch(GameMode::Normal, true)?;
                }
                "review-approve" => {
                    confirm_dialog(tl!("warn"), tl!("review-approve-confirm"), Arc::clone(&self.should_review_approve));
                }
                "review-deny" => {
                    request_input("deny-reason", InputBox::new().mode(InputMode::Multiline));
                }
                "review-del" => {
                    confirm_delete(self.chart_should_delete.clone());
                }
                "review-edit-tags" => {
                    let Some(entity) = self.entity.as_ref() else {
                        show_message(tl!("review-not-loaded")).warn();
                        return Ok(());
                    };
                    self.tags.set(entity.tags.clone());
                    self.tags.enter(tm.real_time() as _);
                }
                "stabilize" => {
                    confirm_dialog(tl!("stabilize"), tl!("stabilize-warn"), Arc::clone(&self.should_stabilize));
                }
                "stabilize-approve" => {
                    confirm_dialog(tl!("warn"), tl!("stabilize-approve-confirm"), Arc::clone(&self.should_stabilize_approve));
                }
                "stabilize-approve-ranked" => {
                    confirm_dialog(tl!("warn"), tl!("stabilize-approve-confirm"), Arc::clone(&self.should_stabilize_approve_ranked));
                }
                "stabilize-comment" => {
                    request_input("stabilize-comment", InputBox::new().mode(InputMode::Multiline));
                }
                "stabilize-deny" => {
                    request_input("stabilize-deny-reason", InputBox::new().mode(InputMode::Multiline));
                }
                "export" => {
                    request_export(format!("{}.zip", sanitize(&self.info.name)));
                }
                #[cfg(not(any(target_os = "android", target_os = "ios", target_arch = "wasm32", target_env = "ohos")))]
                "render" => {
                    use crate::scene::RenderSettingsScene;
                    let local_path = self.local_path.clone().unwrap();
                    let chart_dir = format!("{}/{}", dir::charts()?, local_path);
                    // Load full ChartInfo from info.yml
                    let info_path = format!("{}/info.yml", chart_dir);
                    let info: prpr::info::ChartInfo = match std::fs::read_to_string(&info_path) {
                        Ok(text) => match serde_yaml::from_str(&text) {
                            Ok(i) => i,
                            Err(e) => {
                                show_message(format!("Failed to parse info.yml: {e}")).error();
                                return Ok(());
                            }
                        },
                        Err(e) => {
                            show_message(format!("Failed to read info.yml: {e}")).error();
                            return Ok(());
                        }
                    };
                    // Pause preview audio before going to render
                    if let Some(preview) = &mut self.preview {
                        let _ = preview.pause();
                    }
                    let pname = get_data().me.as_ref().map(|it| it.name.clone()).unwrap_or_else(|| "Guest".to_string());
                    let prks = get_data().me.as_ref().map(|it| it.rks).unwrap_or(0.0);
                    self.next_scene =
                        Some(NextScene::Overlay(Box::new(RenderSettingsScene::new(chart_dir, info, &get_data().config, pname, prks, None))));
                }
                #[cfg(feature = "testing")]
                "lan-multiplayer" => {
                    // 打开局域网联机面板
                    if let Some(manager) = self.lan_manager.clone() {
                        // 记录当前谱面路径与在线 id，用于开始游戏时同步谱面
                        if let Ok(mut mgr) = manager.lock() {
                            mgr.set_chart_path(self.local_path.clone());
                            mgr.set_chart_id(self.info.id);
                        }
                        let panel = self.lan_panel.get_or_insert_with(|| crate::lan::LanPanel::new(manager));
                        panel.show(tm.real_time() as _);
                    }
                }
                _ => {}
            }
        }
        if let Some(config) = take_export() {
            fn export_inner(path: String, output: File) -> Result<()> {
                let charts = dir::charts()?;
                compress_folder(Path::new(&format!("{charts}/{path}")), &mut BufWriter::new(output))?;
                Ok(())
            }

            match config {
                Err(err) => show_error(err.into()),
                Ok(config) => {
                    let path = self.local_path.clone().unwrap();
                    let (tx, rx) = mpsc::sync_channel(1);
                    std::thread::spawn(move || {
                        let result = export_inner(path, config.file);
                        if result.is_err() {
                            if let Err(err) = (config.deleter)() {
                                warn!("failed to delete export file: {:?}", err);
                            }
                        }
                        let _ = tx.send(result);
                    });
                    self.export_task = Some(rx);
                }
            }
        }
        if let Some(rx) = &mut self.export_task {
            match rx.try_recv() {
                Ok(Err(err)) => {
                    show_error(err);
                    self.export_task = None;
                }
                Ok(Ok(())) => {
                    resolve_export();
                    self.export_task = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    show_error(Error::msg("Export thread panicked"));
                    self.export_task = None;
                }
            }
        }
        if self.should_delete.fetch_and(false, Ordering::Relaxed) {
            self.next_scene = Some(NextScene::PopWithResult(Box::new(true)));
        }
        if self.fav_menu.changed() {
            let selected = self.fav_menu.selected();
            self.fav_menu.set_selected(usize::MAX);
            self.toggle_in(self.fav_menu_options[selected]);
            let _ = save_data();
            let options = self.get_fav_menu_options();
            self.fav_menu.set_options(options);
        }
        if self.chart_should_delete.fetch_and(false, Ordering::Relaxed) {
            let id = self.info.id.unwrap();
            self.review_task = Some(Task::new(async move {
                recv_raw(Client::delete(format!("/chart/{id}"))).await?;
                Ok(tl!("review-deleted").into_owned())
            }));
        }
        if self.should_review_approve.fetch_and(false, Ordering::Relaxed) {
            let id = self.info.id.unwrap();
            self.review_task = Some(Task::new(async move {
                #[derive(Deserialize)]
                struct Resp {
                    passed: bool,
                }
                let resp: Resp = recv_raw(Client::post(
                    format!("/chart/{id}/review"),
                    &json!({
                        "approve": true
                    }),
                ))
                .await?
                .json()
                .await?;
                Ok((if resp.passed { tl!("review-passed") } else { tl!("review-approved") }).into_owned())
            }));
        }
        if self.should_stabilize_approve.fetch_and(false, Ordering::Relaxed) {
            let id = self.info.id.unwrap();
            self.review_task = Some(Task::new(async move {
                let resp: StableR = recv_raw(Client::post(
                    format!("/chart/{id}/stabilize"),
                    &json!({
                        "kind": 0,
                    }),
                ))
                .await?
                .json()
                .await?;
                Ok((if resp.status == 0 {
                    tl!("stabilize-approved")
                } else {
                    tl!("stabilize-approved-passed")
                })
                .into())
            }));
        }
        if self.should_stabilize_approve_ranked.fetch_and(false, Ordering::Relaxed) {
            let id = self.info.id.unwrap();
            self.review_task = Some(Task::new(async move {
                let resp: StableR = recv_raw(Client::post(
                    format!("/chart/{id}/stabilize"),
                    &json!({
                        "kind": 1,
                    }),
                ))
                .await?
                .json()
                .await?;
                Ok((if resp.status == 0 {
                    tl!("stabilize-approved")
                } else {
                    tl!("stabilize-approved-passed")
                })
                .into())
            }));
        }
        if self.should_stabilize.fetch_and(false, Ordering::Relaxed) {
            let id = self.info.id.unwrap();
            self.stabilize_task = Some(Task::new(async move {
                recv_raw(Client::post(format!("/chart/{id}/req-stabilize"), &())).await?;
                Ok(())
            }));
        }
        if let Some(task) = &mut self.save_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("edit-save-failed")));
                    }
                    Ok(tuple) => {
                        self.info_edit.as_mut().unwrap().updated = false;
                        self.load_tuple(tuple)?;
                        show_message(tl!("edit-saved")).duration(1.).ok();
                    }
                }
                self.save_task = None;
            }
        }
        if let Some(task) = &mut self.upload_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("upload-failed")));
                    }
                    Ok(info) => {
                        show_message(tl!("upload-success")).ok();
                        self.info = info;
                        self.update_chart_info()?;
                        self.side_enter_time = -tm.real_time() as _;
                    }
                }
                self.upload_task = None;
            }
        }
        match self.side_content {
            SideContent::Edit => {
                self.edit_scroll.update(t);
            }
            SideContent::Leaderboard => {
                if self.ldb_scroll.y_scroller.pulled {
                    self.ldb_scroll.y_scroller.offset = 0.;
                    self.load_ldb();
                }
                self.ldb_scroll.update(t);
            }
            SideContent::Info => {
                self.info_scroll.update(t);
            }
            SideContent::Mods => {
                self.mod_scroll.update(t);
            }
        }
        if CONFIRM_UPLOAD.fetch_and(false, Ordering::Relaxed) {
            let local_path = self.local_path.clone().unwrap();
            let id = self.info.id;
            self.update_cksum_task = Some(Task::new(async move {
                if let Some(id) = id {
                    use hex::ToHex;
                    let mut fs = fs_from_path(&local_path)?;
                    let info = prpr::fs::load_info(fs.as_mut()).await?;
                    let chart = fs.load_file(&info.chart).await?;
                    let cksum: String = Sha256::digest(&chart).encode_hex();
                    #[derive(Deserialize)]
                    struct VerifyR {
                        ok: bool,
                    }
                    let resp: VerifyR = recv_raw(Client::get(format!("/chart/{id}/verify-cksum?checksum={cksum}")))
                        .await?
                        .json()
                        .await?;
                    Ok(resp.ok)
                } else {
                    Ok(true)
                }
            }));
        }
        if let Some(task) = &mut self.update_cksum_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("upload-failed")));
                    }
                    Ok(ok) => {
                        if ok {
                            CONFIRM_CKSUM.store(true, Ordering::Relaxed);
                        } else {
                            Dialog::simple(tl!("upload-confirm-clear-ldb"))
                                .buttons(vec![ttl!("cancel").into_owned(), ttl!("confirm").into_owned()])
                                .listener(move |_dialog, pos| {
                                    if pos == 1 {
                                        CONFIRM_CKSUM.store(true, Ordering::Relaxed);
                                    }
                                    false
                                })
                                .show();
                        }
                    }
                }
                self.update_cksum_task = None;
            }
        }
        if CONFIRM_CKSUM.fetch_and(false, Ordering::Relaxed) {
            let path = self.local_path.clone().unwrap();
            let info = self.info.clone();
            self.upload_task = Some(Task::new(async move {
                let root = format!("{}/{path}", dir::charts()?);
                let root = Path::new(&root);
                let mut chart_bytes = Vec::new();
                compress_folder(root, &mut Cursor::new(&mut chart_bytes))?;
                let file = Client::upload_file("chart.zip", chart_bytes)
                    .await
                    .with_context(|| tl!("upload-chart-failed"))?;
                if let Some(id) = info.id {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    struct Resp {
                        updated: DateTime<Utc>,
                        chart_updated: DateTime<Utc>,
                    }
                    let resp: Resp = recv_raw(Client::request(Method::PATCH, format!("/chart/{id}")).json(&json!({
                        "file": file,
                        "created": info.created.unwrap(),
                    })))
                    .await?
                    .json()
                    .await?;
                    let conf = root.join("info.yml");
                    let mut info: ChartInfo = serde_yaml::from_reader(File::open(&conf)?)?;
                    info.updated = Some(resp.updated);
                    info.chart_updated = Some(resp.chart_updated);
                    serde_yaml::to_writer(File::create(conf)?, &info)?;
                    Ok(info.into())
                } else {
                    #[derive(Deserialize)]
                    struct Resp {
                        id: i32,
                        created: DateTime<Utc>,
                    }
                    let resp: Resp = recv_raw(Client::post(
                        "/chart/upload",
                        &json!({
                            "file": file,
                        }),
                    ))
                    .await?
                    .json()
                    .await?;
                    let conf = root.join("info.yml");
                    let mut info: ChartInfo = serde_yaml::from_reader(File::open(&conf)?)?;
                    info.id = Some(resp.id);
                    info.created = Some(resp.created);
                    info.updated = Some(resp.created);
                    info.chart_updated = Some(resp.created);
                    info.uploader = Some(get_data().me.as_ref().unwrap().id);
                    serde_yaml::to_writer(File::create(conf)?, &info)?;
                    Ok(info.into())
                }
            }));
        }
        if let Some(task) = &mut self.ldb_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("ldb-load-failed")));
                    }
                    Ok(items) => {
                        let rank = get_data()
                            .me
                            .as_ref()
                            .and_then(|me| items.iter().find(|it| it.inner.player.id == me.id).map(|it| it.rank));
                        for item in &items {
                            UserManager::request(item.inner.player.id);
                        }
                        self.ldb = Some((rank, items));
                        self.ldb_fader.sub(tm.real_time() as _);
                    }
                }
                self.ldb_task = None;
            }
        }
        if let Some((id, text)) = take_input() {
            match id.as_str() {
                "deny-reason" => {
                    let id = self.info.id.unwrap();
                    self.review_task = Some(Task::new(async move {
                        recv_raw(Client::post(
                            format!("/chart/{id}/review"),
                            &json!({
                                "approve": false,
                                "reason": text,
                            }),
                        ))
                        .await?;
                        Ok(tl!("review-denied").into_owned())
                    }));
                }
                "stabilize-comment" => {
                    let id = self.info.id.unwrap();
                    self.review_task = Some(Task::new(async move {
                        recv_raw(Client::post(
                            format!("/chart/{id}/stabilize-comment"),
                            &json!({
                                "comment": text,
                            }),
                        ))
                        .await?;
                        Ok(tl!("stabilize-commented").into())
                    }));
                }
                "stabilize-deny-reason" => {
                    let id = self.info.id.unwrap();
                    self.review_task = Some(Task::new(async move {
                        let resp: StableR = recv_raw(Client::post(
                            format!("/chart/{id}/stabilize"),
                            &json!({
                                "kind": -1,
                                "reason": text,
                            }),
                        ))
                        .await?
                        .json()
                        .await?;
                        Ok((if resp.status == 0 {
                            tl!("stabilize-denied")
                        } else {
                            tl!("stabilize-denied-passed")
                        })
                        .into())
                    }));
                }
                _ => return_input(id, text),
            }
        }
        if let Some((id, file)) = take_file() {
            if id == "overwrite" {
                self.overwrite_from = Some(file);
                CONFIRM_OVERWRITE.store(false, Ordering::SeqCst);
                Dialog::simple(tl!("edit-overwrite-confirm"))
                    .buttons(vec![ttl!("cancel").into_owned(), ttl!("confirm").into_owned()])
                    .listener(move |_dialog, pos| {
                        if pos == 1 {
                            CONFIRM_OVERWRITE.store(true, Ordering::SeqCst);
                        }
                        false
                    })
                    .show();
            } else {
                return_file(id, file);
            }
        }
        if CONFIRM_OVERWRITE.fetch_and(false, Ordering::Relaxed) {
            let path = self.overwrite_from.take().unwrap();
            let local_path = self.local_path.clone().unwrap();
            let def_illu = self.illu.texture.1.clone();
            let chart_id = self.info.id.unwrap();
            let owner = self.info.uploader.as_ref().unwrap().id;
            self.overwrite_task = Some(Task::new(async move {
                let (dir, id) = gen_custom_dir()?;
                let to_path = format!("{}/{}/", dir::charts()?, local_path);
                let file = File::open(path).context("cannot open file")?;
                if let Err(err) = import_chart_to(&dir, format!("custom/{id}"), file).await {
                    std::fs::remove_dir_all(dir)?;
                    return Err(err);
                }
                let mut fs = prpr::fs::fs_from_file(&dir)?;
                let mut info = prpr::fs::load_info(fs.as_mut()).await?;
                drop(fs);
                info.id = Some(chart_id);
                info.uploader = Some(owner);
                serde_yaml::to_writer(File::create(dir.join("info.yml"))?, &info)?;

                std::fs::remove_dir_all(&to_path)?;
                std::fs::rename(&dir, &to_path)?;

                load_local_tuple(&local_path, def_illu, info).await
            }));
        }
        if let Some(task) = &mut self.overwrite_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("edit-overwrite-failed")));
                    }
                    Ok(tuple) => {
                        self.load_tuple(tuple)?;
                        show_message(tl!("edit-overwrite-success")).ok();
                    }
                }
                self.overwrite_task = None;
            }
        }
        if let Some(task) = &mut self.review_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("review-action-failed")));
                    }
                    Ok(msg) => {
                        show_message(msg).ok();
                    }
                }
                self.review_task = None;
            }
        }
        if let Some(task) = &mut self.stabilize_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("stabilize-failed")));
                    }
                    Ok(_) => {
                        show_message(tl!("stabilize-requested")).ok();
                    }
                }
                self.review_task = None;
            }
        }
        if let Some(task) = &mut self.edit_tags_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("review-edit-tags-failed")));
                    }
                    Ok(_) => {
                        show_message(tl!("review-edit-tags-done")).ok();
                    }
                }
                self.edit_tags_task = None;
            }
        }
        if let Some(task) = &mut self.rate_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err.context(tl!("rate-failed")));
                    }
                    Ok(_) => {
                        show_message(tl!("rate-done")).ok();
                    }
                }
                self.rate_dialog.dismiss(rt);
                self.rate_task = None;
            }
        }
        if self.should_update.fetch_and(false, Ordering::Relaxed) {
            self.start_download()?;
        }
        if let Some(task) = &mut self.my_rating_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        warn!(?err, "failed to fetch my rating status");
                    }
                    Ok(score) => {
                        self.rate_dialog.rate.score = score;
                        self.my_rate_score = Some(score);
                    }
                }
                self.my_rating_task = None;
            }
        }
        if let Some(task) = &mut self.scene_task {
            if let Some(res) = poll_future(task.as_mut()) {
                self.next_scene = Some(res?);
                self.scene_task = None;
            }
        }
        if let Some(task) = &mut self.toggle_fav_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        show_error(err);
                    }
                    Ok((col, added)) => {
                        let data = get_data();
                        if let Some(uuid) = data.collection_uuids().iter().find(|it| data.collection_info(it).id == Some(col.id)) {
                            let uuid = *uuid;
                            let local = data.collection_info(&uuid);
                            data.set_collection_info(&uuid, local.merge(&col))?;
                        }
                        if added {
                            show_message(tl!("fav-added")).duration(1.5).ok();
                        }
                        FAV_UPDATED.store(true, Ordering::SeqCst);
                        self.is_fav = None;
                    }
                }
                self.toggle_fav_task = None;
            }
        }
        if self.confirm_cancel_edit.swap(false, Ordering::Relaxed) {
            self.hide_side(rt);
        }
        if self.tr_start.is_nan() && self.background.lock().unwrap().is_some() && !get_data().prefer_reduced_motion {
            self.tr_start = rt;
        }

        Ok(())
    }

    fn render(&mut self, tm: &mut TimeManager, ui: &mut Ui) -> Result<()> {
        ui.set_text_capture(crate::agent::with_shared_agent(|agent, _| agent.open), 1.);
        if prpr::ui::PREFER_ALT_UI.load(Ordering::Relaxed) {
            self.render_a1(tm, ui)?;
            return self.render_agent_overlay(ui);
        }
        set_camera(&ui.camera());
        let t = tm.now() as f32;
        let top = ui.top;
        // XCHS UI 皮肤配色；官方皮肤保持原样。
        let xchs = prpr::ui::PREFER_ALT_UI.load(Ordering::Relaxed);
        let accent = Color::new(1.0, 0.58, 0.706, 1.);
        let accent_deep = Color::new(0.949, 0.412, 0.580, 1.);
        let cream = Color::new(0.984, 0.973, 0.886, 1.);
        let muted = Color::new(1.0, 0.776, 0.847, 0.62);
        let panel_border = Color::new(1.0, 0.776, 0.847, 0.45);
        ui.fill_rect(ui.screen_rect(), (self.illu.texture.1.clone().into_inner(), ui.screen_rect()));
        ui.fill_rect(ui.screen_rect(), if xchs { Color::new(0.10, 0.06, 0.12, 0.72) } else { semi_black(0.55) });

        let r = ui.back_rect();
        self.back_btn.set(ui, r);
        if !xchs {
            ui.fill_rect(r, (self.icons.back.clone().into_inner(), r, ScaleType::Fit));
        }

        let alpha = fade_in_time().map_or(1., |tt| ((t - self.fade_start) / tt).clamp(-1., 0.) + 1.);
        ui.alpha::<Result<()>>(alpha, |ui| {
            let r = if xchs {
                // XCHS 头部：返回胶囊 + 奶油色标题 + 爱心 + 下划线
                ui.fill_path(&r.feather(-0.004).rounded(0.02), Color::new(1.0, 0.58, 0.706, 0.14));
                ui.text("\u{2190}")
                    .pos(r.center().x, r.center().y)
                    .anchor(0.5, 0.5)
                    .no_baseline()
                    .size(0.5)
                    .color(accent)
                    .draw();
                let title = ui
                    .text(&self.info.name)
                    .pos(r.right() + 0.04, -top + 0.155 * 0.38)
                    .anchor(0., 0.5)
                    .no_baseline()
                    .size(0.9)
                    .max_width(0.62)
                    .color(cream)
                    .draw();
                let heart = ui
                    .text("\u{2665}")
                    .pos(title.right() + 0.028, title.center().y)
                    .anchor(0., 0.5)
                    .no_baseline()
                    .size(0.5)
                    .color(accent)
                    .draw();
                ui.fill_path(&Rect::new(title.x, -top + 0.155 - 0.014, 0.13, 0.006).rounded(0.003), accent);
                if !self.info.composer.is_empty() {
                    ui.text(&self.info.composer)
                        .pos(heart.right() + 0.03, title.center().y)
                        .anchor(0., 0.5)
                        .no_baseline()
                        .max_width((0.97 - heart.right()).max(0.05))
                        .size(0.45)
                        .color(muted)
                        .draw();
                }
                title
            } else {
                ui.text(&self.info.name)
                    .max_width(0.57 - r.right())
                    .size(1.2)
                    .pos(r.right() + 0.02, r.y)
                    .draw()
            };
            if !xchs {
                ui.text(&self.info.composer)
                    .size(0.5)
                    .pos(r.x + 0.02, r.bottom() + 0.03)
                    .color(semi_white(0.8))
                    .draw();
            }

            // bottom bar
            let s = 0.25;
            let r = Rect::new(-0.94, ui.top - s - 0.06, s, s);
            let icon = self.record.as_ref().map_or(0, |it| {
                if self.xcsim {
                    icon_index_xcsim(it.score as _)
                } else {
                    icon_index(it.score as _, it.full_combo)
                }
            });
            let r_draw = contain_rect(&self.rank_icons[icon], r);
            if xchs {
                // XCHS 最佳成绩卡片：粉色辉光 + 李子色面板 + 粉边
                let bp = Rect::new(-0.975, ui.top - 0.50, 0.78, 0.47);
                ui.fill_path(&bp.feather(0.009).rounded(0.032), Color::new(1.0, 0.58, 0.706, 0.14));
                ui.fill_path(&bp.rounded(0.028), Color::new(0.145, 0.098, 0.157, 0.98));
                ui.stroke_path(&bp.rounded(0.028), 0.0035, panel_border);
            }
            ui.fill_rect(r_draw, (self.rank_icons[icon].clone().into_inner(), r_draw, ScaleType::Fit));
            let score = self.record.as_ref().map(|it| it.score).unwrap_or_default();
            let accuracy = self.record.as_ref().map(|it| it.accuracy).unwrap_or_default();
            // XC-SIM 分数固定显示 8 位，官方/本地谱面显示 7 位。
            let score_text = if self.xcsim { format!("{score:08}") } else { format!("{score:07}") };
            let r = ui
                .text(score_text)
                .pos(r.right() + 0.01, r.center().y)
                .anchor(0., 1.)
                .size(1.2)
                .color(if xchs { cream } else { WHITE })
                .draw();
            ui.text(format!("{:.2}%", accuracy * 100.))
                .pos(r.x, r.bottom() + 0.01)
                .anchor(0., 0.)
                .size(0.7)
                .color(if xchs { muted } else { semi_white(0.7) })
                .draw();

            if self.info.id.is_some() && !self.xcsim {
                let h = 0.09;
                let mut r = Rect::new(r.x, r.y - h, h, h);
                ui.fill_rect(r, (self.icons.ldb.clone().into_inner(), r, ScaleType::Fit));
                if let Some((rank, _)) = &self.ldb {
                    let rank_text = if let Some(rank) = rank {
                        format!("#{rank}")
                    } else {
                        tl!("ldb-no-rank").into_owned()
                    };
                    if xchs {
                        // XCHS：名次胶囊
                        let tr = ui
                            .text(rank_text.as_str())
                            .pos(r.right() + 0.01, r.center().y)
                            .anchor(0., 0.5)
                            .no_baseline()
                            .size(0.7)
                            .measure();
                        let chip = tr.feather(0.014);
                        ui.fill_path(&chip.rounded(0.018), Color::new(0.255, 0.130, 0.190, 0.96));
                        ui.stroke_path(&chip.rounded(0.018), 0.0035, panel_border);
                    }
                    ui.text(rank_text.as_str())
                        .pos(r.right() + 0.01, r.center().y)
                        .anchor(0., 0.5)
                        .no_baseline()
                        .size(0.7)
                        .color(if xchs { cream } else { WHITE })
                        .draw();
                } else {
                    ui.loading(
                        r.right() + 0.04,
                        r.center().y,
                        t,
                        WHITE,
                        LoadingParams {
                            radius: 0.027,
                            width: 0.007,
                            ..Default::default()
                        },
                    );
                }
                r.w += 0.13;
                self.ldb_btn.set(ui, r);
            }

            // play button
            let w = 0.26;
            let pad = 0.08;
            let r = Rect::new(1. - pad - w, ui.top - pad - w, w, w);
            if xchs {
                // XCHS：主操作按钮的粉色辉光
                ui.fill_path(&r.feather(0.012).rounded(0.034), Color::new(1.0, 0.58, 0.706, 0.16));
            }
            self.play_btn.render_shadow(ui, r, t, |ui, path| {
                ui.fill_path(&path, if xchs { accent_deep } else { semi_white(0.3) });
                let r = r.feather(-0.04);
                ui.fill_rect(
                    r,
                    (
                        if self.local_path.is_some() {
                            self.icons.play.clone().into_inner()
                        } else {
                            self.icons.download.clone().into_inner()
                        },
                        r,
                        ScaleType::Fit,
                    ),
                );
            });

            ui.scope(|ui| {
                ui.dx(1. - 0.03);
                ui.dy(-ui.top + 0.03);
                let s = 0.08;
                let r = Rect::new(-s, 0., s, s);
                let cc = semi_white(0.4);
                let pill = |ui: &mut Ui, r: Rect| {
                    if xchs {
                        // XCHS：动作图标下的李子色胶囊
                        let pr = r.feather(0.008);
                        ui.fill_path(&pr.rounded(0.018), Color::new(0.255, 0.130, 0.190, 0.96));
                        ui.stroke_path(&pr.rounded(0.018), 0.0035, panel_border);
                    }
                };
                pill(ui, r);
                ui.fill_rect(r, (self.icons.menu.clone().into_inner(), r, ScaleType::Fit, if self.menu_options.is_empty() { cc } else { WHITE }));
                self.menu_btn.set(ui, r);
                if self.need_show_menu {
                    self.need_show_menu = false;
                    self.menu.set_bottom(true);
                    self.menu.set_selected(usize::MAX);
                    let d = 0.28;
                    let h = self.menu_options.len().min(5) as f32 * 0.1;
                    self.menu.show(ui, t, Rect::new(r.x - d, r.bottom() + 0.02, r.w + d, h));
                }
                ui.dx(-r.w - 0.03);
                pill(ui, r);
                ui.fill_rect(r, (self.icons.info.clone().into_inner(), r, ScaleType::Fit));
                self.info_btn.set(ui, r);
                ui.dx(-r.w - 0.03);

                if self.local_path.as_ref().is_none_or(|it| !it.starts_with(':')) {
                    // 收藏按钮 || Favorites button
                    // TODO cache
                    let is_fav = if let Some(fav) = self.is_fav {
                        fav
                    } else {
                        let chart_ref = self.to_bare_chart_ref();
                        let fav = get_data().collections().any(|col| col.charts.iter().any(|it| it == &chart_ref));
                        self.is_fav = Some(fav);
                        fav
                    };
                    let fav_icon = if is_fav { &self.icons.star } else { &self.icons.star_outline };
                    pill(ui, r);
                    ui.fill_rect(r, (fav_icon.clone().into_inner(), r, ScaleType::Fit));
                    self.fav_btn.set(ui, r);
                    if self.need_show_fav_menu {
                        self.need_show_fav_menu = false;
                        self.fav_menu.set_bottom(true);
                        self.fav_menu.set_selected(usize::MAX);
                        let d = 0.28;
                        let h = self.fav_menu_options.len().min(5) as f32 * 0.1;
                        self.fav_menu.show(ui, t, Rect::new(r.x - d, r.bottom() + 0.02, r.w + d, h));
                    }
                    ui.dx(-r.w - 0.03);

                    pill(ui, r);
                    ui.fill_rect(r, (self.icons.edit.clone().into_inner(), r, ScaleType::Fit, if self.local_path.is_some() { WHITE } else { cc }));
                    self.edit_btn.set(ui, r);
                    ui.dx(-r.w - 0.03);
                }
                pill(ui, r);
                ui.fill_rect(r, (self.icons.r#mod.clone().into_inner(), r, ScaleType::Fit, if self.local_path.is_some() { WHITE } else { cc }));
                self.mod_btn.set(ui, r);
            });

            if let Some(dl) = &mut self.downloading {
                dl.render(ui, t);
            }

            let rt = tm.real_time() as f32;
            if self.side_enter_time.is_finite() {
                let p = edit_transit().map_or(1., |t| ((rt - self.side_enter_time.abs()) / t).min(1.));
                let p = 1. - (1. - p).powi(3);
                let p = if self.side_enter_time < 0. { 1. - p } else { p };
                ui.fill_rect(ui.screen_rect(), semi_black(p * 0.6));
                let w = self.side_content.width();
                let lf = f32::tween(&1.04, &(1. - w), p);
                ui.scope(|ui| {
                    ui.dx(lf);
                    ui.dy(-ui.top);
                    let r = Rect::new(-0.2, 0., 0.2 + w, ui.top * 2.);
                    if xchs {
                        // XCHS：李子色侧栏 + 粉色左边缘
                        ui.fill_rect(r, (Color::new(0.165, 0.110, 0.180, p), (r.x, r.y), Color::new(0.10, 0.06, 0.12, p), (r.right(), r.y)));
                        ui.fill_rect(Rect::new(-0.2, 0., 0.006, ui.top * 2.), Color::new(1.0, 0.58, 0.706, 0.45 * p));
                    } else {
                        ui.fill_rect(r, (Color::default(), (r.x, r.y), Color::new(0., 0., 0., p * 0.7), (r.right(), r.y)));
                    }

                    match self.side_content {
                        SideContent::Edit => self.side_chart_info(ui, rt),
                        SideContent::Leaderboard => {
                            self.side_ldb(ui, rt);
                            Ok(())
                        }
                        SideContent::Info => {
                            self.side_info(ui, rt);
                            Ok(())
                        }
                        SideContent::Mods => {
                            self.side_mods(ui, rt);
                            Ok(())
                        }
                    }
                })?;
            }

            Ok(())
        })?;

        self.menu.render(ui, t, 1.);
        self.fav_menu.render(ui, t, 1.);

        if self.save_task.is_some() {
            ui.full_loading(tl!("edit-saving"), t);
        }
        if self.upload_task.is_some() {
            ui.full_loading(tl!("uploading"), t);
        }
        if self.review_task.is_some() {
            ui.full_loading(tl!("review-doing"), t);
        }
        if self.export_task.is_some() {
            ui.full_loading(tl!("exporting"), t);
        }
        if self.edit_tags_task.is_some()
            || self.rate_task.is_some()
            || self.overwrite_task.is_some()
            || self.update_cksum_task.is_some()
            || self.toggle_fav_task.is_some()
            || self.autocomplete_task.is_some()
        {
            ui.full_loading("", t);
        }
        #[cfg(feature = "testing")]
        // 联机同步阶段：成员下载 / 房主等待时显示加载动画
        if self.lan_download_task.is_some() {
            ui.full_loading("正在同步谱面...", t);
        } else if self.lan_host_waiting {
            ui.full_loading("正在等待玩家同步谱面...", t);
        } else if self.lan_loaded_tuple.is_some() && !self.lan_ready {
            // 房主开启“等待其他玩家”：成员需点准备
            let ct = ui.screen_rect().center();
            let r = Rect::new(ct.x, ct.y, 0., 0.).nonuniform_feather(0.14, 0.06);
            self.lan_ready_btn.render_text(ui, r, t, "准备", 0.6, true);
        } else if self.lan_loaded_tuple.is_some() {
            ui.full_loading("正在等待所有人同步完成...", t);
        }
        let rt = tm.real_time() as f32;
        self.tags.render(ui, rt);
        self.rate_dialog.render(ui, rt);

        if !self.tr_start.is_nan() {
            let p = ((rt - self.tr_start - 0.2) / 0.4).clamp(0., 1.);
            if p >= 1. {
                self.tr_start = f32::NAN;
            }
            let p = 1. - (1. - p).powi(3);
            let mut r = ui.screen_rect();
            r.y += r.h * (1. - p);
            rect_shadow(r, 0.01, 0.5);
            ui.fill_rect(r, (self.background.lock().unwrap().as_ref().unwrap().clone().into_inner(), r));
            ui.fill_rect(r, semi_black(0.3));
        }

        self.sf.render(ui, t);

        #[cfg(feature = "testing")]
        // 渲染局域网联机面板（覆盖在最上层）
        if let Some(panel) = &mut self.lan_panel {
            if panel.visible() {
                panel.render(ui, rt);
            }
        }

        self.render_agent_overlay(ui)
    }

    fn next_scene(&mut self, tm: &mut TimeManager) -> NextScene {
        if !self.tr_start.is_nan() {
            return NextScene::None;
        }
        // Handle gamepad B-key back
        if prpr::gamepad::take_back_pressed() && self.next_scene.is_none() {
            self.next_scene = Some(NextScene::PopWithResult(Box::new(false)));
        }
        if let Some(scene) = self.next_scene.take().or_else(|| self.sf.next_scene(tm.now() as _)) {
            *self.background.lock().unwrap() = None;
            if let Some(music) = &mut self.preview {
                let _ = music.pause();
            }
            scene
        } else {
            NextScene::None
        }
    }
}

pub fn compress_folder<W: Write + Seek>(src: &Path, dst: &mut W) -> Result<()> {
    let mut zip = ZipWriter::new(dst);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o755);
    for entry in WalkDir::new(src) {
        let entry = entry?;
        let path = entry.path();
        let name = path.strip_prefix(src)?;
        if path.is_file() {
            zip.start_file_from_path(name, options)?;
            let mut f = File::open(path)?;
            std::io::copy(&mut f, &mut zip)?;
        } else if !name.as_os_str().is_empty() {
            zip.add_directory_from_path(name, options)?;
        }
    }
    zip.finish()?;
    Ok(())
}
