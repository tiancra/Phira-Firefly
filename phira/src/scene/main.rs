use super::{import_chart, L10N_LOCAL};
use crate::{
    charts_view::NEED_UPDATE,
    data::LocalChart,
    dir, get_data, get_data_mut,
    mp::MPPanel,
    page::{ExportInfo, HomePage, LibraryPage, MessagePage, NextPage, Page, ResPackItem, SettingsPage, SharedState},
    save_data,
    scene::{confirm_dialog, import_chart_to, parse_warnings_to_string, TEX_BACKGROUND, TEX_ICON_BACK},
};
use anyhow::{anyhow, Context, Result};
use macroquad::prelude::*;
use miniquad::ShaderSource;
use once_cell::sync::Lazy;
use prpr::{
    core::ResPackInfo,
    ext::{unzip_into, RectExt, SafeTexture},
    info::ChartInfo,
    parse::ParseWarnings,
    scene::{return_file, show_error, show_message, take_file, NextScene, Scene},
    task::Task,
    time::TimeManager,
    ui::{button_hit, Dialog, FontArc, RectButton, Ui, PREFER_ALT_UI, UI_AUDIO},
};
use sasa::{AudioClip, Music};
use std::{
    any::Any,
    cell::RefCell,
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    mem,
    path::{Component, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread_local,
    time::{Duration, Instant},
};
use tempfile::tempfile;
use uuid::Uuid;

const LOW_PASS: f32 = 0.95;

pub static BGM_VOLUME_UPDATED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static RESPACK_ITEM: RefCell<Option<ResPackItem>> = RefCell::default();
    pub static MP_PANEL: RefCell<Option<MPPanel>> = RefCell::default();
}

#[inline]
fn position_file() -> Result<String> {
    Ok(format!("{}/mp-pos", dir::root()?))
}

pub struct MainScene {
    state: SharedState,
    agent_icons: Option<std::sync::Arc<crate::icons::Icons>>,

    bgm: Option<Music>,

    background: SafeTexture,
    btn_back: RectButton,
    icon_back: SafeTexture,

    pages: Vec<Box<dyn Page>>,

    /// 是否为启动阶段（由 BootScene 接管音频，BGM 由 `start_boot_bgm` 控制）
    boot: bool,

    import_task: Option<Task<Result<(LocalChart, ParseWarnings)>>>,

    mp_btn: RectButton,
    mp_icon: SafeTexture,
    mp_btn_pos: Vec2,
    mp_move: Option<(u64, Vec2, Vec2)>,
    mp_moved: bool,
    mp_save_pos_at: Option<Instant>,

    // batch import
    batch_import_confirm: Arc<AtomicBool>,
    batch_import: Option<(String, ExportInfo)>,
    batch_import_task: Option<Task<Result<()>>>,
    batch_import_rx: Option<mpsc::Receiver<ImportChart>>,
    batch_imported_charts: Vec<ImportChart>,
    batch_import_total: usize,
}

enum ImportChart {
    Imported(Box<LocalChart>, ParseWarnings),
    Skipped(String),
}

impl MainScene {
    // shall be call exactly once
    pub async fn new(fallback: FontArc) -> Result<Self> {
        Self::init().await?;

        let bgm = {
            match AudioClip::new(prpr::theme::load_asset_file("bgm.mp3").await?) {
                Ok(clip) => Some(UI_AUDIO.with(|it| {
                    it.borrow_mut().create_music(
                        clip,
                        sasa::MusicParams {
                            amplifier: get_data().config.volume_bgm,
                            loop_mix_time: 5.46,
                            command_buffer_size: 64,
                            ..Default::default()
                        },
                    )
                })?),
                Err(err) => {
                    warn!("failed to create audio clip: {:?}", err);
                    None
                }
            }
        };

        let mut sf = Self::new_inner(bgm, fallback).await?;
        let home = HomePage::new().await?;
        sf.agent_icons = Some(home.icons());
        // 外部网页点歌需要图标来构造谱面预览场景
        crate::web_select::set_scene_context(home.icons(), sf.state.icons.clone());
        sf.pages.push(Box::new(home));
        Ok(sf)
    }

    async fn init() -> Result<()> {
        // init button hitsound
        macro_rules! load_sfx {
            ($name:ident, $path:literal) => {{
                let clip = AudioClip::new(prpr::theme::load_asset_file($path).await?)?;
                let sound = UI_AUDIO.with(|it| it.borrow_mut().create_sfx(clip, None))?;
                prpr::ui::$name.with(|it| *it.borrow_mut() = Some(sound));
            }};
        }
        load_sfx!(UI_BTN_HITSOUND_LARGE, "button_large.ogg");
        load_sfx!(UI_BTN_HITSOUND, "button.ogg");
        load_sfx!(UI_SWITCH_SOUND, "switch.ogg");

        // 主题音频挂载点：进入谱面库 / 进入谱面预览 / 开始游玩（文件缺失时静默跳过，不影响启动）
        macro_rules! load_optional_sfx {
            ($name:ident, $path:literal) => {{
                if let Ok(bytes) = prpr::theme::load_asset_file($path).await {
                    if let Ok(clip) = AudioClip::new(bytes) {
                        if let Ok(sound) = UI_AUDIO.with(|it| it.borrow_mut().create_sfx(clip, None)) {
                            prpr::ui::$name.with(|it| *it.borrow_mut() = Some(sound));
                        }
                    }
                }
            }};
        }
        load_optional_sfx!(UI_SFX_ENTER_LIBRARY, "enterlibrary.ogg");
        load_optional_sfx!(UI_SFX_CHART_PREVIEW, "chartpreview.ogg");
        load_optional_sfx!(UI_SFX_START_PLAYING, "startplaying.ogg");
        load_optional_sfx!(UI_SFX_ENTER_SPLASH, "entersplash.ogg");
        load_optional_sfx!(UI_SFX_TRACK_SKIP, "trackskip.ogg");
        load_optional_sfx!(UI_SFX_ENTER, "enter.ogg");
        load_optional_sfx!(UI_SFX_TOAST_OK, "toast_ok.ogg");
        load_optional_sfx!(UI_SFX_TOAST_WARNING, "toast_warning.ogg");
        load_optional_sfx!(UI_SFX_TOAST_ERROR, "toast_error.ogg");

        let background: SafeTexture = prpr::theme::load_asset_texture("background.jpg").await?.into();
        let icon_back: SafeTexture = load_texture("back.png").await?.into();

        TEX_BACKGROUND.with(|it| *it.borrow_mut() = Some(background));
        TEX_ICON_BACK.with(|it| *it.borrow_mut() = Some(icon_back));

        Ok(())
    }

    async fn new_inner(bgm: Option<Music>, fallback: FontArc) -> Result<Self> {
        let state = SharedState::new(fallback).await?;
        let icon_user = load_texture("user.png").await?;
        MP_PANEL.with(|it| *it.borrow_mut() = Some(MPPanel::new(icon_user.into())));
        Ok(Self {
            state,
            agent_icons: None,

            bgm,

            background: TEX_BACKGROUND.with(|it| it.borrow().clone().unwrap()),
            btn_back: RectButton::new(),
            icon_back: TEX_ICON_BACK.with(|it| it.borrow().clone().unwrap()),

            pages: Vec::new(),

            boot: true,

            import_task: None,

            mp_btn: RectButton::new(),
            mp_icon: SafeTexture::from(load_texture("multiplayer.png").await?).with_mipmap(),
            mp_btn_pos: (|| -> Result<Vec2> {
                let s = std::fs::read_to_string(position_file()?)?;
                let (x, y) = s.split_once(',').ok_or_else(|| anyhow!("invalid"))?;
                Ok(vec2(x.parse()?, y.parse()?))
            })()
            .unwrap_or_default(),
            mp_move: None,
            mp_moved: false,
            mp_save_pos_at: None,

            batch_import_confirm: Arc::default(),
            batch_import: None,
            batch_import_task: None,
            batch_import_rx: None,
            batch_imported_charts: Vec::new(),
            batch_import_total: 0,
        })
    }

    fn pop(&mut self) {
        if !self.pages.last().unwrap().can_play_bgm() && self.pages[self.pages.len() - 2].can_play_bgm() {
            if let Some(bgm) = &mut self.bgm {
                let _ = bgm.fade_in(0.5);
            }
        }
        self.state.fader.back(self.state.t);
    }

    fn open_agent_page(&mut self, name: &str) -> Result<()> {
        if self.state.fader.transiting() {
            return Ok(());
        }
        let Some(icons) = self.agent_icons.clone() else { return Ok(()) };
        let page: Box<dyn Page> = match name {
            "settings" => Box::new(SettingsPage::new(icons.icon.clone(), icons.lang.clone())),
            "library" => Box::new(LibraryPage::new(icons.clone(), self.state.icons.clone())?),
            "inbox" => Box::new(MessagePage::new(icons, self.state.icons.clone())),
            _ => return Ok(()),
        };
        let mut page = page;
        page.enter(&mut self.state)?;
        if !page.can_play_bgm() {
            if let Some(bgm) = &mut self.bgm {
                let _ = bgm.fade_out(0.5);
            }
        }
        self.pages.push(page);
        self.state.fader.sub(self.state.t);
        Ok(())
    }

    pub fn take_imported_respack() -> Option<ResPackItem> {
        RESPACK_ITEM.with(|it| it.borrow_mut().take())
    }

    /// 启动阶段由 BootScene 在点击时调用：主界面 BGM 在给定秒数内渐入至最大。
    pub(crate) fn start_boot_bgm(&mut self, fade_time: f64) {
        if let Some(bgm) = &mut self.bgm {
            let _ = bgm.fade_in(fade_time);
        }
    }

    /// 暂停/恢复主页背景音乐（新手教程等覆盖场景使用）。
    pub fn set_bgm_paused(&mut self, paused: bool) {
        if let Some(bgm) = &mut self.bgm {
            let _ = if paused { bgm.pause() } else { bgm.play() };
        }
    }
}

impl Scene for MainScene {
    fn on_result(&mut self, _tm: &mut TimeManager, result: Box<dyn Any>) -> Result<()> {
        self.pages.last_mut().unwrap().on_result(result, &mut self.state)
    }

    fn enter(&mut self, tm: &mut TimeManager, _target: Option<RenderTarget>) -> Result<()> {
        if self.boot {
            // 启动阶段：BGM 已由 BootScene 的 start_boot_bgm 控制，不再自动播放
            self.boot = false;
        } else if let Some(bgm) = &mut self.bgm {
            let _ = bgm.fade_in(1.3);
        }
        self.state.update(tm);
        self.pages.last_mut().unwrap().enter(&mut self.state)?;
        #[cfg(feature = "intest")]
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            static SHOWN: AtomicBool = AtomicBool::new(false);
            if !SHOWN.swap(true, Ordering::SeqCst) {
                Dialog::plain(
                    "该版本为内部测试版本",
                    concat!(
                        "当前版本的Phira-Firefly（",
                        env!("CARGO_PKG_VERSION"),
                        "）为内部测试版本，可能存在一定问题，严禁对外传播，如有发现将会受到处罚，包括但不限于被踢出内测群聊并加入黑名单等"
                    ),
                )
                .show();
            }
        }
        MP_PANEL.with(|it| {
            if let Some(panel) = it.borrow_mut().as_mut() {
                panel.enter();
            }
        });
        Ok(())
    }

    fn resume(&mut self, tm: &mut TimeManager) -> Result<()> {
        if let Some(bgm) = &mut self.bgm {
            bgm.play()?;
        }
        self.state.update(tm);
        self.pages.last_mut().unwrap().resume()?;
        Ok(())
    }

    fn pause(&mut self, tm: &mut TimeManager) -> Result<()> {
        if let Some(bgm) = &mut self.bgm {
            bgm.pause()?;
        }
        self.state.update(tm);
        self.pages.last_mut().unwrap().pause()?;
        Ok(())
    }

    fn on_covered(&mut self) {
        // 外部（网页点歌）打开的谱面预览等价于正常进入：淡出主页 BGM
        if let Some(bgm) = &mut self.bgm {
            let _ = bgm.fade_out(0.5);
        }
    }

    fn touch(&mut self, tm: &mut TimeManager, touch: &Touch) -> Result<bool> {
        if touch.id != crate::agent::SIMULATED_TOUCH_ID {
            match crate::agent::with_shared_agent(|agent, _| agent.handle_touch(touch, tm.real_time() as f32)) {
                crate::agent::AgentTouchDisposition::KeepForAgent => return Ok(false),
                crate::agent::AgentTouchDisposition::Consume => return Ok(true),
                crate::agent::AgentTouchDisposition::PassToPage => {}
            }
        }
        if self.state.fader.transiting() {
            return Ok(true);
        }
        if self.import_task.is_some() {
            return Ok(true);
        }

        if touch.id != crate::agent::SIMULATED_TOUCH_ID && get_data().config.mp_enabled {
            if MP_PANEL.with(|it| it.borrow_mut().as_mut().is_some_and(|it| it.touch(tm, touch))) {
                return Ok(true);
            }
            if self.mp_btn.touch(touch) && !self.mp_moved {
                MP_PANEL.with(|it| {
                    if let Some(panel) = it.borrow_mut().as_mut() {
                        panel.show(tm.real_time() as _);
                    }
                });
                self.mp_move = None;
                self.mp_moved = false;
                return Ok(true);
            }
            if let Some((id, pos, btn_pos)) = self.mp_move {
                if touch.id == id {
                    if matches!(touch.phase, TouchPhase::Cancelled | TouchPhase::Ended) {
                        self.mp_move = None;
                        self.mp_moved = false;
                        return Ok(true);
                    }
                    let new_pos = touch.position;
                    if !self.mp_moved && (new_pos - pos).length() > 0.03 {
                        self.mp_moved = true;
                    }
                    if self.mp_moved {
                        self.mp_btn_pos = new_pos - pos + btn_pos;
                        self.mp_save_pos_at = Some(Instant::now() + Duration::from_secs(1));
                    }
                }
                return Ok(true);
            } else if self.mp_btn.touching() {
                self.mp_move = Some((touch.id, touch.position, self.mp_btn_pos));
                return Ok(true);
            }
        }

        let s = &mut self.state;
        s.update(tm);
        if self.pages.last_mut().unwrap().touch(touch, s)? {
            return Ok(true);
        }
        if self.btn_back.touch(touch) && self.pages.len() > 1 && !self.pages.last().unwrap().hide_back() {
            button_hit();
            if !self.pages.last_mut().unwrap().on_back_pressed(&mut self.state) {
                if self.pages.len() == 2 {
                    if let Some(bgm) = &mut self.bgm {
                        bgm.set_low_pass(0.)?;
                    }
                }
                self.pop();
            }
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
            let result = self.open_agent_page(&page).map_err(|e| e.to_string());
            crate::agent::with_shared_agent(|agent, _| agent.complete_navigation(&page, result));
        }
        if prpr::gamepad::take_multilang_pressed() && get_data().config.mp_enabled {
            MP_PANEL.with(|it| {
                if let Some(panel) = it.borrow_mut().as_mut() {
                    panel.show(tm.real_time() as _);
                }
            });
        }

        // Handle gamepad B-key back within MainScene pages
        if prpr::gamepad::take_back_pressed() && self.pages.len() > 1 && !self.state.fader.transiting() {
            if !self.pages.last_mut().unwrap().on_back_pressed(&mut self.state) {
                if self.pages.len() == 2 {
                    if let Some(bgm) = &mut self.bgm {
                        bgm.set_low_pass(0.)?;
                    }
                }
                self.pop();
            }
        }
        UI_AUDIO.with(|it| it.borrow_mut().recover_if_needed())?;
        if get_data().config.mp_enabled {
            MP_PANEL.with(|it| {
                if let Some(panel) = it.borrow_mut().as_mut() {
                    panel.update(tm)
                } else {
                    Ok(())
                }
            })?;
        }
        let s = &mut self.state;
        s.update(tm);
        if s.fader.transiting() {
            let pos = self.pages.len() - 2;
            self.pages[pos].update(s)?;
        }
        self.pages.last_mut().unwrap().update(s)?;
        if !s.fader.transiting() {
            match self.pages.last_mut().unwrap().next_page() {
                NextPage::Overlay(mut sub) => {
                    if self.pages.len() == 1 {
                        if let Some(bgm) = &mut self.bgm {
                            bgm.set_low_pass(LOW_PASS)?;
                        }
                    }
                    sub.enter(s)?;
                    if !sub.can_play_bgm() {
                        if let Some(bgm) = &mut self.bgm {
                            let _ = bgm.fade_out(0.5);
                        }
                    }
                    self.pages.push(sub);
                    s.fader.sub(s.t);
                }
                NextPage::Pop => {
                    self.pop();
                }
                NextPage::None => {}
            }
        } else if let Some(true) = s.fader.done(s.t) {
            self.pages.pop().unwrap().exit()?;
            self.pages.last_mut().unwrap().enter(s)?;
        }
        if let Some(bgm) = &mut self.bgm {
            if BGM_VOLUME_UPDATED.fetch_and(false, Ordering::Relaxed) {
                bgm.set_amplifier(get_data().config.volume_bgm)?;
            }
        }
        if let Some(task) = &mut self.import_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        crate::agent::with_shared_agent(|agent, _| agent.complete_agent_import(Err(err.to_string())));
                        show_error(err.context(itl!("import-failed")));
                    }
                    Ok((chart, warnings)) => {
                        let imported_name = chart.info.name.clone();
                        if let Some(warn) = parse_warnings_to_string(&warnings) {
                            Dialog::plain(itl!("warning"), warn).show();
                        }
                        show_message(itl!("import-success")).ok();
                        get_data_mut().charts.push(chart);
                        if let Err(err) = save_data() {
                            crate::agent::with_shared_agent(|agent, _| {
                                agent.complete_agent_import(Err(format!("谱面已导入内存，但保存到本地失败：{err}")))
                            });
                            return Err(err);
                        }
                        self.state.reload_local_charts();
                        NEED_UPDATE.store(true, Ordering::Relaxed);
                        crate::agent::with_shared_agent(|agent, _| agent.complete_agent_import(Ok(imported_name)));
                    }
                }
                self.import_task = None;
            }
        }
        if let Some((id, file)) = take_file() {
            match id.as_str() {
                "_agent_read" => {
                    crate::agent::with_shared_agent(|agent, _| agent.accept_local_file(file));
                }
                "_import_auto" => {
                    let new_id = match File::open(&file).map(BufReader::new).map(zip::ZipArchive::new) {
                        Ok(Ok(zip)) => {
                            if zip.file_names().any(|name| name.ends_with("click.png")) {
                                "_import_respack"
                            } else {
                                "_import"
                            }
                        }
                        _ => "_import",
                    };
                    return_file(new_id.to_owned(), file);
                }
                "_import" => {
                    let export_info = (|| -> Result<Option<(ExportInfo, usize)>> {
                        let file = File::open(&file)?;
                        let mut archive = zip::ZipArchive::new(file)?;
                        let export_info = match archive.by_name("export.json") {
                            Err(zip::result::ZipError::FileNotFound) => {
                                return Ok(None);
                            }
                            Err(err) => {
                                return Err(err.into());
                            }
                            Ok(file) => serde_json::from_reader(file)?,
                        };
                        let mut count = 0;
                        for i in 0..archive.len() {
                            let file = archive.by_index(i)?;
                            if file.enclosed_name().is_some_and(|it| it.extension().is_some_and(|ext| ext == "zip")) {
                                count += 1;
                            }
                        }
                        Ok(Some((export_info, count)))
                    })();
                    match export_info {
                        Err(err) => {
                            crate::agent::with_shared_agent(|agent, _| agent.complete_agent_import(Err(err.to_string())));
                            show_error(err.context(itl!("import-failed")));
                        }
                        Ok(None) => {
                            self.import_task = Some(Task::new(async move {
                                let file = File::open(&file).context("cannot open file")?;
                                import_chart(file).await
                            }));
                        }
                        Ok(Some((info, count))) => {
                            self.batch_import = Some((file, info));
                            self.batch_import_total = count;
                            confirm_dialog(itl!("batch-import"), itl!("batch-import-confirm", "count" => count), self.batch_import_confirm.clone());
                        }
                    };
                }
                "_import_respack" => {
                    let root = dir::respacks()?;
                    let dir = prpr::dir::Dir::new(&root)?;
                    let mut dir_id: Option<String> = None;
                    let item: Result<ResPackItem> = (|| {
                        let config = {
                            let mut zip = zip::ZipArchive::new(BufReader::new(File::open(&file)?))?;
                            let config: ResPackInfo =
                                serde_yaml::from_reader(zip.by_name("info.yml").context("missing info.yml")?).context("invalid info.yml")?;
                            config.verify()?;
                            let mut buffer = Vec::new();
                            for file in [
                                "click.png",
                                "click_mh.png",
                                "drag.png",
                                "drag_mh.png",
                                "flick.png",
                                "flick_mh.png",
                                "hold.png",
                                "hold_mh.png",
                                "hit_fx.png",
                            ] {
                                let mut entry = zip.by_name(file).with_context(|| format!("missing file: {file}"))?;
                                buffer.clear();
                                entry.read_to_end(&mut buffer)?;
                                image::load_from_memory(&buffer).with_context(|| format!("failed to load image: {file}"))?;
                            }

                            for audio in ["click", "drag", "flick", "ending"] {
                                for ext in [".ogg", ".wav", ".mp3"] {
                                    let mut entry = match zip.by_name(format!("{audio}{ext}").as_str()) {
                                        Err(zip::result::ZipError::FileNotFound) => continue,
                                        Err(err) => return Err(err.into()),
                                        Ok(file) => file,
                                    };
                                    buffer.clear();
                                    entry.read_to_end(&mut buffer)?;
                                    AudioClip::new(mem::take(&mut buffer)).with_context(|| format!("failed to load audio: {audio}"))?;
                                    break;
                                }
                            }
                            config
                        };

                        let mut uuid = Uuid::new_v4();
                        while dir.exists(uuid.to_string())? {
                            uuid = Uuid::new_v4();
                        }
                        let id = uuid.to_string();
                        dir.create_dir_all(&id)?;
                        let dir = dir.open_dir(&id)?;
                        dir_id = Some(id.clone());
                        unzip_into(BufReader::new(File::open(file)?), &dir, false).context("failed to unzip")?;
                        get_data_mut().respacks.push(id.clone());
                        save_data()?;
                        Ok(ResPackItem::new(Some(format!("{root}/{id}").into()), config.name))
                    })();
                    match item {
                        Err(err) => {
                            crate::agent::with_shared_agent(|agent, _| agent.complete_agent_import(Err(err.to_string())));
                            show_error(err.context(itl!("import-respack-failed")));
                            if let Some(id) = &dir_id {
                                dir.remove_dir_all(id)?;
                            }
                        }
                        Ok(item) => {
                            RESPACK_ITEM.with(|it| *it.borrow_mut() = Some(item));
                            show_message(itl!("import-respack-success"));
                            crate::agent::with_shared_agent(|agent, _| agent.complete_agent_import(Ok("资源包".into())));
                        }
                    }
                }
                "_import_theme" => match crate::theme::import_theme_from_zip(file) {
                    Ok(name) => {
                        crate::theme::THEME_IMPORTED.store(true, Ordering::Relaxed);
                        show_message(itl!("import-theme-success", "name" => name)).ok();
                    }
                    Err(err) => show_error(err.context(itl!("import-theme-failed"))),
                },
                _ => return_file(id, file),
            }
        }
        if self.batch_import_confirm.swap(false, Ordering::Relaxed) {
            if let Some((file, _info)) = self.batch_import.take() {
                let (tx, rx) = mpsc::channel();
                self.batch_import_rx = Some(rx);
                self.batch_imported_charts.clear();
                self.batch_import_task = Some(Task::new(async move {
                    let mut archive = zip::ZipArchive::new(BufReader::new(File::open(&file)?))?;
                    let charts_dir = dir::charts()?;
                    for i in 0..archive.len() {
                        let mut file = archive.by_index(i)?;
                        let Some(name) = file.enclosed_name() else {
                            continue;
                        };
                        if name.extension().is_none_or(|it| it != "zip") {
                            continue;
                        }
                        let [Component::Normal(dir), Component::Normal(name)] = name.components().collect::<Vec<_>>()[..] else {
                            continue;
                        };
                        let mut to_tempfile = || -> std::io::Result<_> {
                            let mut tf = tempfile()?;
                            std::io::copy(&mut file, &mut tf)?;
                            tf.seek(SeekFrom::Start(0))?;
                            Ok(tf)
                        };
                        match dir.to_str() {
                            Some("custom") => {
                                let tf = to_tempfile()?;
                                let (chart, warnings) = import_chart(tf)
                                    .await
                                    .with_context(|| itl!("batch-import-failed-chart", "chart" => name.display().to_string()))?;
                                let _ = tx.send(ImportChart::Imported(Box::new(chart), warnings)).ok();
                            }
                            Some("download") => {
                                let Some(id) = name.to_str().and_then(|it| it.strip_suffix(".zip")).and_then(|it| it.parse::<i32>().ok()) else {
                                    warn!("invalid batch import download id: {:?}", name);
                                    continue;
                                };
                                let local_path = format!("download/{id}");
                                let path = PathBuf::from(format!("{charts_dir}/{local_path}"));
                                if std::fs::exists(&path)? {
                                    let info: ChartInfo = serde_yaml::from_reader(File::open(path.join("info.yml"))?)?;
                                    let _ = tx.send(ImportChart::Skipped(info.name));
                                    continue;
                                }
                                std::fs::create_dir(&path)?;
                                let tf = to_tempfile()?;
                                let (chart, warnings) = import_chart_to(&path, local_path, tf)
                                    .await
                                    .with_context(|| itl!("batch-import-failed-chart", "chart" => name.display().to_string()))?;
                                let _ = tx.send(ImportChart::Imported(Box::new(chart), warnings)).ok();
                            }
                            _ => {
                                warn!("invalid batch import dir: {:?}", dir);
                            }
                        }
                    }
                    Ok(())
                }));
            }
        }

        if let Some(rx) = &mut self.batch_import_rx {
            match rx.try_recv() {
                Ok(chart) => {
                    self.batch_imported_charts.push(chart);
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    warn!("import thread panicked");
                    self.batch_import_rx = None;
                }
            }
        }

        if let Some(task) = &mut self.batch_import_task {
            if let Some(res) = task.take() {
                match res {
                    Err(err) => {
                        crate::agent::with_shared_agent(|agent, _| agent.complete_agent_import(Err(err.to_string())));
                        let charts = dir::charts()?;
                        for chart in self.batch_imported_charts.drain(..) {
                            if let ImportChart::Imported(chart, _) = chart {
                                let path = format!("{charts}{}", chart.local_path);
                                let _ = std::fs::remove_dir_all(path);
                            }
                        }
                        show_error(err.context(itl!("batch-import-failed")));
                    }
                    Ok(()) => {
                        let mut warning_messages = vec![];
                        let data = get_data_mut();
                        let mut count = 0;
                        let mut skipped = String::new();
                        for chart in self.batch_imported_charts.drain(..) {
                            match chart {
                                ImportChart::Imported(chart, warnings) => {
                                    if let Some(warn) = parse_warnings_to_string(&warnings) {
                                        warning_messages.push(format!("{}\n{warn}", chart.info.name));
                                    }
                                    data.charts.push(*chart);
                                    count += 1;
                                }
                                ImportChart::Skipped(name) => {
                                    if !skipped.is_empty() {
                                        skipped.push_str(", ");
                                    }
                                    skipped.push_str(&name);
                                }
                            }
                        }
                        if let Err(err) = save_data() {
                            crate::agent::with_shared_agent(|agent, _| {
                                agent.complete_agent_import(Err(format!("已完成谱面导入，但保存数据失败：{err}")))
                            });
                            return Err(err);
                        }
                        self.state.reload_local_charts();
                        NEED_UPDATE.store(true, Ordering::Relaxed);

                        let mut message = itl!("batch-import-success", "count" => count);
                        if !skipped.is_empty() {
                            message.push('\n');
                            message += &itl!("batch-import-downloaded-skipped", "charts" => skipped);
                        }

                        if !warning_messages.is_empty() {
                            message += "\n\n";
                            message += &warning_messages.join("\n\n");
                        }
                        Dialog::simple(message).show();
                        crate::agent::with_shared_agent(|agent, _| agent.complete_agent_import(Ok(format!("{count} 张谱面"))));
                    }
                }
                self.batch_import_task = None;
                self.batch_import_rx = None;
            }
        }

        if self.mp_save_pos_at.is_some_and(|it| it < Instant::now()) {
            std::fs::write(position_file()?, format!("{},{}", self.mp_btn_pos.x, self.mp_btn_pos.y))?;
            self.mp_save_pos_at = None;
        }

        Ok(())
    }

    fn render(&mut self, tm: &mut TimeManager, ui: &mut Ui) -> Result<()> {
        set_camera(&ui.camera());

        STRIPE_MATERIAL.set_uniform("time", ((tm.real_time() * 0.025) % (std::f64::consts::PI * 2.)) as f32);
        gl_use_material(&STRIPE_MATERIAL);
        ui.fill_rect(ui.screen_rect(), (self.background.clone().into_inner(), ui.screen_rect()));
        gl_use_default_material();

        // XCHS UI: plum tint + pink top ribbon + scattered hearts over every page
        if PREFER_ALT_UI.load(Ordering::Relaxed) {
            let top = ui.top;
            ui.fill_rect(ui.screen_rect(), Color::new(0.133, 0.071, 0.137, 0.92));
            ui.fill_rect(Rect::new(-1., -top, 2., 0.155), Color::new(1.0, 0.58, 0.706, 0.08));
            ui.fill_rect(Rect::new(-1., top - 0.06, 2., 0.06), Color::new(0.10, 0.05, 0.09, 0.6));
            for i in 0..8 {
                ui.text("\u{2665}")
                    .pos(-0.9 + i as f32 * 0.27, -top + 0.05)
                    .anchor(0.5, 0.5)
                    .no_baseline()
                    .size(0.28)
                    .color(Color::new(1.0, 0.776, 0.847, 0.12))
                    .draw();
            }
            for i in 0..5 {
                ui.text("\u{2665}")
                    .pos(-0.85 + i as f32 * 0.42, top - 0.035)
                    .anchor(0.5, 0.5)
                    .no_baseline()
                    .size(0.22)
                    .color(Color::new(1.0, 0.776, 0.847, 0.08))
                    .draw();
            }
        }

        let s = &mut self.state;
        s.update(tm);

        // 启动入场整体渐显（Out Sine, 1s）
        let entry_p = crate::scene::boot::boot_entry_progress(s.t, 1.0);
        let entry_alpha = (entry_p * std::f32::consts::PI / 2.).sin();
        let old_entry_alpha = ui.alpha;
        ui.alpha = old_entry_alpha * entry_alpha;

        ui.set_text_capture(crate::agent::with_shared_agent(|agent, _| agent.open), 1.);
        // 1. page
        if s.fader.transiting() {
            let pos = self.pages.len() - 2;
            let old = s.fader.distance;
            s.fader.distance *= -0.6;
            self.pages[pos].render(ui, s)?;
            s.fader.distance = old;
            // Keep the agent snapshot scoped to the active page, not both pages in the transition.
            ui.take_captured_text();
            prpr::ui::clear_focus_targets();
        }
        s.fader.sub = true;
        s.fader.reset();
        self.pages.last_mut().unwrap().render(ui, s)?;
        s.fader.sub = false;

        // 2. title
        if !PREFER_ALT_UI.load(Ordering::Relaxed) {
            if s.fader.transiting() {
                let pos = self.pages.len() - 2;
                s.fader.reset();
                s.fader.render_title(ui, s.t, &self.pages[pos].label());
            }
            s.fader.for_sub(|f| f.render_title(ui, s.t, &self.pages.last().unwrap().label()));
        }

        // 3. back
        if self.pages.len() >= 2 {
            let xchs = PREFER_ALT_UI.load(Ordering::Relaxed);
            let mut r = ui.back_rect();
            if self.pages.last().unwrap().hide_back() {
                // 不可返回的页面：清空按钮命中区域，避免误触
                self.btn_back = RectButton::new();
            } else {
                self.btn_back.set(ui, r);
                if !xchs {
                    ui.scissor(r, |ui| {
                        r.y += match self.pages.len() {
                            1 => 1.,
                            2 => s.fader.for_sub(|f| f.progress(s.t)),
                            _ => 0.,
                        } * r.h;
                        ui.fill_rect(r, (self.icon_back.clone().into_inner(), r));
                    });
                }
            }
        }

        self.pages.last_mut().unwrap().render_top(ui, s)?;

        let current_page = self.pages.last().unwrap().label().into_owned();
        let page_text = ui.take_captured_text();
        ui.set_text_capture(false, 1.);
        let page_snapshot = if crate::agent::with_shared_agent(|agent, _| agent.open) {
            crate::agent::page_snapshot(&current_page, page_text, prpr::ui::get_focus_targets(), ui.top, 1.)
        } else {
            serde_json::Value::Null
        };
        let agent_save = {
            let data = get_data_mut();
            let mut private_context = if crate::agent::with_shared_agent(|agent, _| agent.open) {
                crate::agent::private_context(data)
            } else {
                serde_json::Value::Null
            };
            if crate::agent::with_shared_agent(|agent, _| agent.open) {
                private_context["page_content"] = page_snapshot;
            }
            ui.discard_touch(crate::agent::SIMULATED_TOUCH_ID);
            crate::agent::with_shared_agent(|agent, _| {
                agent.render(ui, &mut data.agent, &mut data.config, &current_page, &private_context, &mut data.charts);
                agent.take_needs_save()
            })
        };
        if agent_save {
            save_data()?;
        }

        if get_data().config.mp_enabled {
            let r = 0.06;
            self.mp_btn_pos.y = self.mp_btn_pos.y.clamp(-ui.top, ui.top);
            self.mp_btn_pos.x = self.mp_btn_pos.x.clamp(-1., 1.);
            ui.fill_circle(self.mp_btn_pos.x, self.mp_btn_pos.y, r, ui.background());
            let r = Rect::new(self.mp_btn_pos.x, self.mp_btn_pos.y, 0., 0.).feather(r);
            self.mp_btn.set(ui, r);
            let r = r.feather(-0.02);
            ui.fill_rect(r, (self.mp_icon.clone().into_inner(), r));

            if prpr::gamepad::is_connected() {
                let focus_rect = Rect::new(self.mp_btn_pos.x - r.w / 2., self.mp_btn_pos.y - r.h / 2., r.w, r.h);
                prpr::ui::register_focus_target(focus_rect, prpr::ui::FocusType::Button, "mp_panel_toggle");
            }

            MP_PANEL.with(|it| {
                if let Some(panel) = it.borrow_mut().as_mut() {
                    panel.render(tm, ui);
                }
            });
        }

        if self.import_task.is_some() {
            ui.full_loading(itl!("importing"), s.t);
        }
        if self.batch_import_task.is_some() {
            let current = self.batch_imported_charts.len();
            let total = self.batch_import_total;
            ui.full_loading(itl!("batch-importing", "current" => current, "total" => total), s.t);
        }

        ui.alpha = old_entry_alpha;
        Ok(())
    }

    fn next_scene(&mut self, _tm: &mut TimeManager) -> NextScene {
        let res = MP_PANEL
            .with(|it| it.borrow_mut().as_mut().and_then(|it| it.next_scene()))
            .unwrap_or(self.pages.last_mut().unwrap().next_scene(&mut self.state));
        if !matches!(res, NextScene::None) {
            if let Some(bgm) = &mut self.bgm {
                let _ = bgm.fade_out(0.5);
            }
        }
        res
    }
}

static STRIPE_MATERIAL: Lazy<Material> = Lazy::new(|| {
    load_material(
        ShaderSource::Glsl {
            vertex: shader::VERTEX,
            fragment: shader::FRAGMENT,
        },
        MaterialParams {
            uniforms: vec![miniquad::UniformDesc::new("time", UniformType::Float1)],
            ..Default::default()
        },
    )
    .unwrap()
});

mod shader {
    pub const VERTEX: &str = r#"#version 100
attribute vec3 position;
attribute vec2 texcoord;
attribute vec4 color0;

varying lowp vec4 color;
varying lowp vec2 pos0;
varying lowp vec2 uv;

uniform mat4 Model;
uniform mat4 Projection;

void main() {
    gl_Position = Projection * Model * vec4(position, 1);
    color = color0 / 255.0;
    pos0 = position.xy;
    uv = texcoord;
}"#;

    pub const FRAGMENT: &str = r#"#version 100
precision highp float;

varying lowp vec4 color;
varying lowp vec2 pos0;
varying lowp vec2 uv;

uniform sampler2D Texture;
uniform float time;

void main() {
    float angle = 0.66;
    float w = sin(angle) * pos0.y + cos(angle) * pos0.x - time;
    float t = mod(w, 0.02);
    float p = step(t, 0.012) * 0.07;
    gl_FragColor = texture2D(Texture, uv);
    gl_FragColor += (vec4(1.0) - gl_FragColor) * p;
}"#;
}
