//! 副屏显示：在非主显示器上全屏显示玩家信息与当前游玩状态。
//!
//! 主进程负责：
//! * 监听显示器数量变化，按需启停副屏子进程（未连接副屏时不显示，连接后立即显示，
//!   断开后自动关闭窗口）；
//! * 把玩家信息、游玩状态、头像与曲绘写入缓存目录；
//!
//! 子进程（`phira --secondary-display`）独占一个窗口渲染，并轮询该缓存目录同步状态。

#![cfg(target_os = "windows")]

use crate::{dir, get_data};
use anyhow::Result;
use macroquad::prelude::*;
use once_cell::sync::Lazy;
use prpr::{
    core::{BOLD_FONT, PGR_FONT},
    ext::{semi_black, semi_white, RectExt, SafeTexture, ScaleType},
    task::Task,
    ui::{FontArc, TextPainter, Ui},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, SetForegroundWindow, SetWindowLongW, SetWindowPos,
    ShowWindow, GWL_EXSTYLE, GWL_STYLE, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
};

/// 子进程启动参数。
const CHILD_ARG: &str = "--secondary-display";
/// 状态与图片的缓存目录名。
const DIR_NAME: &str = "secondary-display";
const STATE_FILE: &str = "state.json";
const AVATAR_FILE: &str = "avatar.png";
const COVER_FILE: &str = "cover.png";
const LOG_FILE: &str = "error.log";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `STILL_ACTIVE`
const STILL_ACTIVE: u32 = 259;
/// `MONITORINFOF_PRIMARY`（当前 windows crate 版本未导出）
const MONITORINFOF_PRIMARY: u32 = 1;

/// 主进程与子进程之间同步的状态。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    player_name: String,
    rks: f32,
    /// 头像文件的版本号，变化时子进程重新加载
    avatar_gen: u64,
    chart: String,
    /// 曲绘文件的版本号
    cover_gen: u64,
    /// 是否处于游玩界面
    playing: bool,
    /// 是否为 XC-SIM 谱面（计分 8 位、额外 Perfect+ 判定）
    xcsim: bool,
    score: u32,
    perfect: u32,
    perfect_plus: u32,
    good: u32,
    bad: u32,
    miss: u32,
    accuracy: f32,
}

static DATA_DIR: Lazy<PathBuf> = Lazy::new(|| match dir::cache() {
    Ok(cache) => Path::new(&cache).join(DIR_NAME),
    Err(_) => PathBuf::from(DIR_NAME),
});

fn state_path() -> PathBuf {
    DATA_DIR.join(STATE_FILE)
}

fn image_path(name: &str) -> PathBuf {
    DATA_DIR.join(name)
}

/// 写入文件：先写临时文件再改名，避免子进程读到半截内容。
fn write_file(path: &Path, bytes: &[u8]) {
    if fs::create_dir_all(&*DATA_DIR).is_err() {
        return;
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, bytes).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

/// 判断是否为副屏子进程。
pub fn is_child() -> bool {
    std::env::args().any(|arg| arg == CHILD_ARG)
}

// ============================== 主进程：控制器 ==============================

struct Controller {
    child: Option<Child>,
    /// 已检测到的显示器数量
    monitors: usize,
    last_monitor_check: f64,
    last_write: f64,
    /// 最近一次写入的状态，避免重复写盘
    written: Option<State>,
    /// 当前头像地址，变化时重新下载
    avatar_url: Option<String>,
    avatar_task: Option<Task<Result<Vec<u8>>>>,
    avatar_gen: u64,
    cover_gen: u64,
    /// 最近一次强制重写状态文件的时间
    last_persist: f64,
    /// 子进程自行退出（或被关闭）后不再自动拉起
    blocked: bool,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            child: None,
            monitors: 0,
            last_monitor_check: f64::NEG_INFINITY,
            last_write: f64::NEG_INFINITY,
            written: None,
            avatar_url: None,
            avatar_task: None,
            avatar_gen: 0,
            cover_gen: 0,
            last_persist: f64::NEG_INFINITY,
            blocked: false,
        }
    }
}

static CTL: Mutex<Option<Controller>> = Mutex::new(None);

/// 初始化副屏显示（在数据加载完成后调用一次）。
pub fn init() {
    let mut guard = CTL.lock().unwrap();
    if guard.is_none() {
        *guard = Some(Controller::default());
    }
    drop(guard);
    refresh();
}

/// 设置项变化时调用：立即按新配置启停副屏窗口。
pub fn refresh() {
    let mut guard = CTL.lock().unwrap();
    if let Some(ctl) = guard.as_mut() {
        ctl.last_monitor_check = f64::NEG_INFINITY;
        ctl.blocked = false;
        ctl.written = None;
    }
}

/// 退出游戏时调用：关闭副屏窗口。
pub fn shutdown() {
    let mut guard = CTL.lock().unwrap();
    if let Some(ctl) = guard.as_mut() {
        kill_child(ctl);
    }
}

/// 每帧调用：同步状态到缓存目录，并维护副屏窗口的启停。
pub fn tick() {
    let now = get_time();
    let mut guard = CTL.lock().unwrap();
    let Some(ctl) = guard.as_mut() else { return };

    if now - ctl.last_monitor_check >= 0.7 {
        ctl.last_monitor_check = now;
        sync_child(ctl);
    } else if let Some(child) = ctl.child.as_mut() {
        if matches!(child.try_wait(), Ok(Some(_))) {
            ctl.child = None;
            ctl.blocked = true;
        }
    }

    // 只有副屏窗口在运行时才需要同步状态与头像
    if ctl.child.is_none() {
        return;
    }
    poll_avatar(ctl);
    if now - ctl.last_write >= 0.06 {
        ctl.last_write = now;
        sync_state(ctl, now);
    }
}

fn spawn_child(ctl: &mut Controller) {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = Command::new(exe);
    cmd.arg(CHILD_ARG)
        .arg(format!("--parent={}", std::process::id()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.spawn() {
        Ok(child) => {
            ctl.child = Some(child);
            // 子进程启动后会读取缓存目录，强制重写一次
            ctl.written = None;
        }
        Err(err) => {
            tracing::warn!(?err, "failed to start secondary display");
            ctl.blocked = true;
        }
    }
}

fn kill_child(ctl: &mut Controller) {
    if let Some(mut child) = ctl.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn sync_child(ctl: &mut Controller) {
    if let Some(child) = ctl.child.as_mut() {
        if matches!(child.try_wait(), Ok(Some(_))) {
            ctl.child = None;
            ctl.blocked = true;
        }
    }

    let monitors = enumerate_monitors().len();
    if monitors != ctl.monitors {
        ctl.monitors = monitors;
        // 显示器配置变化后允许重新拉起
        ctl.blocked = false;
    }
    if ctl.monitors < 2 {
        ctl.blocked = false;
        kill_child(ctl);
        return;
    }
    if !get_data().config.secondary_display || ctl.blocked || ctl.child.is_some() {
        if !get_data().config.secondary_display {
            kill_child(ctl);
        }
        return;
    }
    spawn_child(ctl);
}

fn poll_avatar(ctl: &mut Controller) {
    let url = get_data().me.as_ref().and_then(|me| me.avatar.as_ref()).map(|file| file.url.clone());
    if ctl.avatar_url != url {
        ctl.avatar_url = url.clone();
        ctl.avatar_task = url.map(|url| {
            Task::new(async move {
                let file = crate::client::File { url };
                Ok(file.fetch().await?.to_vec())
            })
        });
    }
    let Some(bytes) = ctl.avatar_task.as_mut().and_then(|task| task.take()) else {
        return;
    };
    ctl.avatar_task = None;
    match bytes {
        Ok(bytes) if image::load_from_memory(&bytes).is_ok() => {
            write_file(&image_path(AVATAR_FILE), &bytes);
            ctl.avatar_gen += 1;
        }
        Ok(_) => tracing::warn!("secondary display: avatar is not a valid image"),
        Err(err) => tracing::warn!(?err, "secondary display: failed to fetch avatar"),
    }
}

fn sync_state(ctl: &mut Controller, now: f64) {
    // 沿用上一次运行留下的图片，避免副屏窗口刚出现时一片空白
    if ctl.cover_gen == 0 && image_path(COVER_FILE).exists() {
        ctl.cover_gen = 1;
    }
    if ctl.avatar_gen == 0 && image_path(AVATAR_FILE).exists() {
        ctl.avatar_gen = 1;
    }

    let data = get_data();
    let mut state = State {
        player_name: data
            .me
            .as_ref()
            .map(|me| me.name.clone())
            .unwrap_or_else(|| data.config.player_name.clone()),
        rks: data.me.as_ref().map(|me| me.rks).unwrap_or(data.config.player_rks),
        avatar_gen: ctl.avatar_gen,
        cover_gen: ctl.cover_gen,
        ..Default::default()
    };

    if let Some(cover) = prpr::secondary::take_cover() {
        if image::load_from_memory(&cover).is_ok() {
            write_file(&image_path(COVER_FILE), &cover);
            ctl.cover_gen += 1;
            state.cover_gen = ctl.cover_gen;
        }
    }
    if let Some(gameplay) = prpr::secondary::gameplay() {
        state.chart = gameplay.name;
        state.playing = true;
        state.xcsim = gameplay.xcsim;
        state.score = gameplay.score;
        state.perfect = gameplay.counts[0];
        state.perfect_plus = gameplay.shiny_perfect;
        state.good = gameplay.counts[1];
        state.bad = gameplay.counts[2];
        state.miss = gameplay.counts[3];
        state.accuracy = gameplay.accuracy;
    }

    let unchanged = ctl.written.as_ref().is_some_and(|old| {
        old.player_name == state.player_name
            && old.rks == state.rks
            && old.avatar_gen == state.avatar_gen
            && old.chart == state.chart
            && old.cover_gen == state.cover_gen
            && old.playing == state.playing
            && old.xcsim == state.xcsim
            && old.score == state.score
            && old.perfect == state.perfect
            && old.perfect_plus == state.perfect_plus
            && old.good == state.good
            && old.bad == state.bad
            && old.miss == state.miss
            && old.accuracy == state.accuracy
    });
    // 定期强制重写，避免缓存目录被清理后状态文件缺失
    let force = now - ctl.last_persist >= 30.;
    if unchanged && !force {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(&state) {
        write_file(&state_path(), &bytes);
        ctl.written = Some(state);
        ctl.last_persist = now;
    }
}

// ============================== Win32 辅助 ==============================

#[derive(Clone, Copy)]
struct Monitor {
    rect: RECT,
    primary: bool,
}

fn enumerate_monitors() -> Vec<Monitor> {
    unsafe extern "system" fn callback(hmon: HMONITOR, _hdc: HDC, _rect: *mut RECT, data: LPARAM) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<Monitor>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info.monitorInfo).as_bool() {
            list.push(Monitor {
                rect: info.monitorInfo.rcMonitor,
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        TRUE
    }

    let mut list = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None::<&HDC>, None, Some(callback), LPARAM(&mut list as *mut _ as isize));
    }
    list
}

fn secondary_monitor() -> Option<Monitor> {
    let list = enumerate_monitors();
    list.iter().copied().find(|it| !it.primary)
}

fn process_alive(pid: u32) -> bool {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code).is_ok();
        let _ = CloseHandle(handle);
        ok && code == STILL_ACTIVE
    }
}

fn find_own_window() -> Option<HWND> {
    unsafe extern "system" fn callback(hwnd: HWND, data: LPARAM) -> BOOL {
        let found = &mut *(data.0 as *mut Option<HWND>);
        if found.is_some() {
            return TRUE;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != std::process::id() {
            return TRUE;
        }
        // 显卡驱动也会在本进程内创建窗口，这里按 miniquad 的窗口类名筛选
        let mut class_name = [0u16; 64];
        let len = GetClassNameW(hwnd, &mut class_name);
        if len <= 0 || String::from_utf16_lossy(&class_name[..len as usize]) != "MINIQUADAPP" {
            return TRUE;
        }
        // 忽略 miniquad 的 1x1 消息窗口
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() && rect.right - rect.left > 200 && rect.bottom - rect.top > 200 {
            *found = Some(hwnd);
        }
        TRUE
    }

    let mut found = None;
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut found as *mut _ as isize));
    }
    found
}

/// 把子进程窗口无边框地铺满副屏，且不抢走游戏窗口的焦点。
fn place_window(monitor: Monitor, previous_foreground: HWND) {
    let Some(hwnd) = find_own_window() else { return };
    let rect = monitor.rect;
    unsafe {
        let style = WS_POPUP | WS_VISIBLE;
        SetWindowLongW(hwnd, GWL_STYLE, style.0 as i32);
        let ex_style = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style.0 as i32);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOACTIVATE,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetForegroundWindow(previous_foreground);
    }
}

fn log_error(message: &str) {
    if fs::create_dir_all(&*DATA_DIR).is_err() {
        return;
    }
    let _ = fs::write(DATA_DIR.join(LOG_FILE), message);
}

// ============================== 子进程：副屏窗口 ==============================

/// 副屏子进程入口：创建窗口并进入渲染循环，正常退出时直接结束进程。
pub fn run_child() {
    // 副屏与主屏可能处于不同的缩放比例：进程必须按显示器 DPI 感知，
    // 否则窗口坐标与尺寸会被系统按主屏缩放二次换算，无法精确铺满副屏。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let parent = std::env::args()
        .find_map(|arg| arg.strip_prefix("--parent=").and_then(|it| it.parse::<u32>().ok()))
        .unwrap_or_default();
    let previous_foreground = unsafe { GetForegroundWindow() };

    let mut conf = prpr::build_conf();
    conf.window_title = "Phira-Firefly 副屏".to_string();
    conf.window_width = 1280;
    conf.window_height = 720;
    conf.window_resizable = false;
    conf.platform.swap_interval = Some(1);
    // 先以隐藏窗口创建，等定位到副屏后再显示，避免在主屏上闪一下
    conf.headless = true;

    macroquad::Window::from_config(conf, async move {
        prpr::core::init_assets();
        if let Err(err) = child_main(parent, previous_foreground).await {
            log_error(&format!("{err:?}"));
        }
        std::process::exit(0);
    });
    std::process::exit(0);
}

struct Panel {
    background: SafeTexture,
    avatar: Option<SafeTexture>,
    avatar_gen: u64,
    cover: Option<SafeTexture>,
    cover_gen: u64,
    state: State,
    fade: f32,
    last_poll: f64,
}

impl Panel {
    fn new(background: SafeTexture) -> Self {
        Self {
            background,
            avatar: None,
            avatar_gen: 0,
            cover: None,
            cover_gen: 0,
            state: State::default(),
            fade: 0.,
            last_poll: f64::NEG_INFINITY,
        }
    }

    fn poll(&mut self) {
        let now = get_time();
        if now - self.last_poll < 0.05 {
            return;
        }
        self.last_poll = now;
        let Ok(text) = fs::read_to_string(state_path()) else { return };
        let Ok(state) = serde_json::from_str::<State>(&text) else { return };

        if state.avatar_gen != self.avatar_gen {
            self.avatar_gen = state.avatar_gen;
            self.avatar = load_texture_from_cache(AVATAR_FILE);
        }
        if state.cover_gen != self.cover_gen {
            self.cover_gen = state.cover_gen;
            self.cover = load_texture_from_cache(COVER_FILE);
        }
        self.state = state;
    }

    fn update(&mut self) {
        let target = if self.state.playing { 1. } else { 0. };
        let k = 1. - (-get_frame_time().max(0.) * 4.5).exp();
        self.fade += (target - self.fade) * k;
        if (target - self.fade).abs() < 0.002 {
            self.fade = target;
        }
    }

    fn render(&mut self, painter: &mut TextPainter) {
        let mut ui = Ui::new(painter, None);
        set_camera(&ui.camera());
        let screen = ui.screen_rect();
        ui.fill_rect(screen, (self.background.clone().into_inner(), screen, ScaleType::CropCenter));
        ui.fill_rect(screen, semi_black(0.28));
        self.render_player_card(&mut ui, screen);
        if self.fade > 0.001 {
            self.render_gameplay(&mut ui, screen);
        }
        unsafe { get_internal_gl() }.flush();
    }

    fn render_player_card(&self, ui: &mut Ui, screen: Rect) {
        let top = -screen.y;
        let card = Rect::new(-1. + MARGIN, -top + MARGIN, 0.62, 0.20);
        soft_shadow(ui, card, 0.03, 0.018, 0.35);
        ui.fill_path(&card.rounded(0.03), semi_black(0.42));

        let pad = 0.018;
        let art = Rect::new(card.x + pad, card.y + pad, card.h - pad * 2., card.h - pad * 2.);
        let border = art.feather(0.004);
        ui.fill_path(&border.rounded(0.03), semi_white(0.9));
        match &self.avatar {
            Some(avatar) => ui.fill_path(&art.rounded(0.026), (avatar.clone().into_inner(), art, ScaleType::CropCenter)),
            None => ui.fill_path(&art.rounded(0.026), semi_black(0.5)),
        }

        let tx = art.right() + 0.035;
        let tw = card.right() - pad - tx;
        ui.text(&self.state.player_name)
            .pos(tx, card.y + card.h * 0.29)
            .anchor(0., 0.5)
            .size(0.62)
            .max_width(tw)
            .draw_using(&BOLD_FONT);
        ui.fill_rect(Rect::new(tx, card.center().y + 0.004, tw, 0.0025), semi_white(0.35));
        ui.text(format!("RKS {:.2}", self.state.rks))
            .pos(tx, card.bottom() - card.h * 0.26)
            .anchor(0., 0.5)
            .size(0.5)
            .color(semi_white(0.85))
            .draw_using(&BOLD_FONT);
    }

    fn render_gameplay(&self, ui: &mut Ui, screen: Rect) {
        // 渐隐系数直接乘进颜色：文字顶点会被字形图集缓存复用（ReDraw），
        // 只靠 ui.alpha 无法让不变化的文字跟着变透明。
        let a = self.fade;
        let top = -screen.y;
        let panel = Rect::new(-1. + MARGIN, 0.012, 2. - MARGIN * 2., top - 0.012 - MARGIN);
        soft_shadow(ui, panel, 0.035, 0.022, 0.35 * a);
        ui.fill_path(&panel.rounded(0.035), semi_black(0.42 * a));

        // 以 16:9 为基准缩放文字，避免超宽/超窄屏幕下内容互相重叠
        let s = (panel.h / 0.5175).clamp(0.66, 1.12);
        let inset = 0.03;
        let art = Rect::new(panel.x + inset, panel.y + inset, panel.h - inset * 2., panel.h - inset * 2.);
        match &self.cover {
            Some(cover) => {
                ui.fill_path(&art.rounded(0.03), (cover.clone().into_inner(), art, ScaleType::CropCenter, semi_white(a)));
                ui.stroke_path(&art.rounded(0.03), 0.003, semi_white(0.25 * a));
            }
            None => ui.fill_path(&art.rounded(0.03), semi_black(0.45 * a)),
        }

        let rx = art.right() + 0.04;
        let rw = panel.right() - inset - rx;

        // 曲名
        let title = Rect::new(rx, art.y, rw, 0.085 * s);
        ui.fill_path(&title.rounded(0.016), semi_black(0.5 * a));
        ui.text(&self.state.chart)
            .pos(title.x + 0.025, title.center().y)
            .anchor(0., 0.5)
            .size(0.55 * s)
            .max_width(title.w - 0.05)
            .color(semi_white(a))
            .draw_using(&BOLD_FONT);

        // 分数：普通谱面 7 位、XC-SIM 谱面 8 位，不足补 0
        let score_width = if self.state.xcsim { 8 } else { 7 };
        ui.text(format!("{:0width$}", self.state.score, width = score_width))
            .pos(rx, title.bottom() + 0.035 * s)
            .anchor(0., 0.)
            .size(2.0 * s)
            .color(semi_white(a))
            .draw_using(&PGR_FONT);

        // 判定与准确率（XC-SIM 额外显示 Perfect+，准确率上限 101%）
        let xcsim = self.state.xcsim;
        let perfect = if xcsim {
            self.state.perfect.saturating_sub(self.state.perfect_plus)
        } else {
            self.state.perfect
        };
        // 尚未产生任何判定时，直接显示该计分规则的上限，
        // 避免开局 100% 打中第一个 Perfect+ 后突然跳到 101%。
        let judged = self.state.perfect + self.state.good + self.state.bad + self.state.miss;
        let raw_accuracy = if judged == 0 {
            if xcsim {
                1.01
            } else {
                1.
            }
        } else {
            self.state.accuracy
        };
        let accuracy = raw_accuracy.clamp(0., if xcsim { 1.01 } else { 1. });
        let mut labels: Vec<&str> = Vec::with_capacity(6);
        let mut values: Vec<String> = Vec::with_capacity(6);
        let mut colors: Vec<Color> = Vec::with_capacity(6);
        if xcsim {
            labels.push("Perfect+");
            values.push(self.state.perfect_plus.to_string());
            colors.push(Color::new(1., 0.96, 0.66, 1.));
        }
        labels.push("Perfect");
        values.push(perfect.to_string());
        colors.push(Color::new(1., 0.88, 0.4, 1.));
        labels.extend_from_slice(&["Good", "Bad", "Miss"]);
        values.push(self.state.good.to_string());
        values.push(self.state.bad.to_string());
        values.push(self.state.miss.to_string());
        colors.push(Color::new(0.43, 0.78, 1., 1.));
        colors.push(Color::new(0.7, 0.75, 0.8, 1.));
        colors.push(Color::new(1., 0.54, 0.5, 1.));
        labels.push("Accuracy");
        values.push(format!("{:.2}%", accuracy * 100.));
        colors.push(WHITE);

        let y = panel.bottom() - inset - 0.105 * s;
        let step = rw / labels.len() as f32;
        for (i, label) in labels.iter().enumerate() {
            let x = rx + step * i as f32;
            ui.text(*label)
                .pos(x, y)
                .anchor(0., 0.)
                .size(0.34 * s)
                .color(semi_white(0.6 * a))
                .draw_using(&BOLD_FONT);
            ui.text(&values[i])
                .pos(x, y + 0.045 * s)
                .anchor(0., 0.)
                .size(0.62 * s)
                .color(with_alpha(colors[i], a))
                .draw_using(&BOLD_FONT);
        }
    }
}

async fn child_main(parent_pid: u32, previous_foreground: HWND) -> Result<()> {
    let Some(monitor) = secondary_monitor() else {
        // 副屏已被拔掉
        return Ok(());
    };

    // 背景跟随当前主题：子进程没有完整存档，这里单独读取主题 id 并注册资源覆盖
    let applied_theme = crate::dir::root()
        .ok()
        .and_then(|root| fs::read_to_string(Path::new(&root).join("data.json")).ok())
        .and_then(|text| serde_json::from_str::<crate::data::Data>(&text).ok())
        .and_then(|data| data.applied_theme);
    crate::theme::apply_theme(applied_theme);

    let font = FontArc::try_from_vec(load_file("font.ttf").await?)?;
    let mut painter = TextPainter::new(font, None);
    if let Ok(bytes) = load_file("bold.ttf").await {
        if let Ok(font) = FontArc::try_from_vec(bytes) {
            BOLD_FONT.with(|it| *it.borrow_mut() = Some(TextPainter::new(font, None)));
        }
    }
    if let Ok(bytes) = load_file("phigros.ttf").await {
        if let Ok(font) = FontArc::try_from_vec(bytes) {
            PGR_FONT.with(|it| *it.borrow_mut() = Some(TextPainter::new(font, None)));
        }
    }

    let background = SafeTexture::from(prpr::theme::load_asset_texture("background.jpg").await?);
    let mut panel = Panel::new(background);
    panel.poll();

    let mut frame = 0u64;
    loop {
        if frame == 0 {
            place_window(monitor, previous_foreground);
        } else if frame < 30 && frame % 6 == 0 {
            // 窗口刚出现时可能夺走游戏的焦点，这里再补几次
            unsafe {
                let _ = SetForegroundWindow(previous_foreground);
            }
        }

        panel.poll();
        panel.update();
        panel.render(&mut painter);

        next_frame().await;
        frame += 1;

        if parent_pid != 0 && frame % 30 == 0 && !process_alive(parent_pid) {
            break;
        }
        // 显示器配置变化（副屏被拔掉）时自行退出，由主进程重新拉起
        if frame % 60 == 0 && secondary_monitor().is_none() {
            break;
        }
    }
    Ok(())
}

fn load_texture_from_cache(name: &str) -> Option<SafeTexture> {
    let bytes = fs::read(image_path(name)).ok()?;
    let image = Image::from_file_with_format(&bytes, None);
    Some(SafeTexture::from(Texture2D::from_image(&image.ok()?)))
}

/// 圆角软阴影：由多层向外扩大的圆角矩形叠加而成。
/// （`prpr::ext::rect_shadow` 的外缘是直角，会在圆角卡片四周露出方形阴影。）
fn soft_shadow(ui: &mut Ui, rect: Rect, radius: f32, spread: f32, alpha: f32) {
    const LAYERS: u32 = 10;
    let layer_alpha = alpha / LAYERS as f32;
    for i in 0..LAYERS {
        let grow = spread * (1. - i as f32 / LAYERS as f32);
        ui.fill_path(&rect.feather(grow).rounded(radius + grow), semi_black(layer_alpha));
    }
}

/// 按系数缩放颜色透明度。
fn with_alpha(color: Color, alpha: f32) -> Color {
    Color { a: color.a * alpha, ..color }
}

/// 玩家卡片与游玩面板共用的左边距。
const MARGIN: f32 = 0.035;
