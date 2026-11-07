//! 外部网页点歌。
//!
//! 开启「启用外部网页点歌」后，游戏会在 `0.0.0.0:12356` 上启动一个极简 HTTP 服务，
//! 同一局域网内的其它设备（手机/平板）访问 `http://<本机内网 IP>:12356` 即可浏览谱面列表，
//! 点击点歌后游戏会进入对应谱面的预览界面。
//!
//! 谱面列表、播放列表与当前游玩状态通过 `/ws` 上的 WebSocket 实时同步；静态页面、封面与
//! 各类操作（点歌、增删列表）仍走普通 HTTP。服务端只使用 `std::net`，WebSocket 握手与
//! 帧格式手工实现，异步任务在独立的 tokio 运行时里执行。

use crate::{
    client::{xcsim, Chart, Client, File},
    data::BriefChartInfo,
    dir, get_data,
    icons::Icons,
    page::{local_illustration, ChartItem, ChartType, Illustration},
    scene::SongScene,
};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use prpr::{
    ext::{SafeTexture, BLACK_TEXTURE},
    scene::{ExternalStatus, Scene},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream, UdpSocket},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tracing::{debug, info, warn};

/// 网页点歌服务监听的端口。
pub const PORT: u16 = 12356;

/// 网页上每个分区每页展示的谱面数量。
const WEB_PAGE_SIZE: u64 = 50;

/// 官方接口单页请求数量（接口单页上限为 30，取 25 以便两页正好拼成一页的 50 张）。
const API_PAGE_SIZE: u64 = 25;

/// XC-SIM 每页的谱面数量。
const XCSIM_PAGE_NUM: u64 = 50;

const INDEX_HTML: &str = include_str!("../../assets/songselect.html");

/// 取网页内容：优先读取运行目录下的 `assets/songselect.html`（改完刷新浏览器即可生效），
/// 读不到时回退到编译期内嵌的副本（移动端/打包场景）。
fn index_html() -> Vec<u8> {
    match std::fs::read("assets/songselect.html") {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => INDEX_HTML.as_bytes().to_vec(),
    }
}

thread_local! {
    static SCENE_CONTEXT: RefCell<Option<SceneContext>> = const { RefCell::new(None) };
}

struct SceneContext {
    icons: Arc<Icons>,
    rank_icons: [SafeTexture; 8],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChartKind {
    Local,
    Phira,
    XcSim,
}

/// 网页上可以被点歌的谱面条目。
#[derive(Clone)]
pub struct SongEntry {
    key: String,
    kind: ChartKind,
    info: BriefChartInfo,
    local_path: Option<String>,
    cover_url: Option<String>,
}

impl ChartKind {
    fn name(self) -> &'static str {
        match self {
            ChartKind::Local => "local",
            ChartKind::Phira => "phira",
            ChartKind::XcSim => "xcsim",
        }
    }
}

/// 网页播放列表：带顺序/随机与列表内循环两个开关。
#[derive(Default)]
struct Playlist {
    items: Vec<SongEntry>,
    shuffle: bool,
    repeat: bool,
    /// 最近一次点歌（或播放）的谱面 key，用于计算下一首。
    current: Option<String>,
    /// 随机播放且未开启循环时，已播放过的 key，避免重复。
    played: Vec<String>,
}

static PENDING: Mutex<Option<SongEntry>> = Mutex::new(None);
static INDEX: Mutex<Option<HashMap<String, SongEntry>>> = Mutex::new(None);
static PLAYLIST: Mutex<Playlist> = Mutex::new(Playlist {
    items: Vec::new(),
    shuffle: false,
    repeat: false,
    current: None,
    played: Vec::new(),
});
static SERVER: Mutex<Option<ServerHandle>> = Mutex::new(None);
static LOCAL_IP: Mutex<Option<(std::time::Instant, String)>> = Mutex::new(None);
static READY: AtomicBool = AtomicBool::new(false);

struct ServerHandle {
    running: Arc<AtomicBool>,
}

/// 记录主界面已经就绪（引导/启动画面前不处理点歌请求）。
pub fn mark_ready() {
    READY.store(true, Ordering::Relaxed);
}

/// 主界面创建完成后注册渲染所需的图标，用于构造谱面预览场景。
pub fn set_scene_context(icons: Arc<Icons>, rank_icons: [SafeTexture; 8]) {
    SCENE_CONTEXT.with(|it| *it.borrow_mut() = Some(SceneContext { icons, rank_icons }));
}

/// 本机内网 IP（无法获取时回退到 `127.0.0.1`）。
pub fn local_ip() -> String {
    if let Some((time, ip)) = LOCAL_IP.lock().unwrap().as_ref() {
        if time.elapsed() < Duration::from_secs(10) {
            return ip.clone();
        }
    }
    let ip = detect_local_ip();
    *LOCAL_IP.lock().unwrap() = Some((std::time::Instant::now(), ip.clone()));
    ip
}

fn detect_local_ip() -> String {
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
        return "127.0.0.1".to_owned();
    };
    for target in ["8.8.8.8:80", "1.1.1.1:80", "192.168.1.1:1", "255.255.255.255:9"] {
        if socket.connect(target).is_ok() {
            if let Ok(addr) = socket.local_addr() {
                let ip = addr.ip().to_string();
                if ip != "0.0.0.0" {
                    return ip;
                }
            }
        }
    }
    "127.0.0.1".to_owned()
}

/// 展示给用户的访问地址，如 `192.168.1.5:12356`。
pub fn address() -> String {
    format!("{}:{PORT}", local_ip())
}

/// 按当前配置启动或停止服务。
pub fn apply_config() -> Result<()> {
    if get_data().config.web_song_select {
        start()
    } else {
        stop();
        Ok(())
    }
}

/// 启动网页点歌服务（已在运行时不重复启动）。
pub fn start() -> Result<()> {
    let mut guard = SERVER.lock().unwrap();
    if guard.is_some() {
        return Ok(());
    }
    let listener = TcpListener::bind(("0.0.0.0", PORT)).with_context(|| format!("failed to bind port {PORT}"))?;
    listener.set_nonblocking(true)?;
    let running = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&running);
    thread::Builder::new()
        .name("web-song-select".to_owned())
        .spawn(move || run_server(listener, flag))
        .context("failed to spawn web server thread")?;
    info!("web song-select server started on {}", address());
    *guard = Some(ServerHandle { running });
    Ok(())
}

/// 停止网页点歌服务。
pub fn stop() {
    if let Some(handle) = SERVER.lock().unwrap().take() {
        handle.running.store(false, Ordering::Relaxed);
        info!("web song-select server stopped");
    }
}

fn run_server(listener: TcpListener, running: Arc<AtomicBool>) {
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => Arc::new(rt),
        Err(err) => {
            warn!(?err, "failed to create web song-select runtime");
            return;
        }
    };
    while running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let rt = Arc::clone(&rt);
                thread::spawn(move || {
                    if let Err(err) = handle_connection(stream, &rt) {
                        debug!(?err, "web song-select request failed");
                    }
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(30)),
            Err(err) => {
                warn!(?err, "web song-select accept failed");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

enum Reply {
    Content { content_type: String, body: Vec<u8>, cache: bool },
    Status(u16, String),
}

impl Reply {
    fn html(body: impl Into<Vec<u8>>) -> Self {
        Reply::Content {
            content_type: "text/html; charset=utf-8".to_owned(),
            body: body.into(),
            cache: false,
        }
    }

    fn json(value: &Value) -> Self {
        Reply::Content {
            content_type: "application/json; charset=utf-8".to_owned(),
            body: value.to_string().into_bytes(),
            cache: false,
        }
    }

    fn image(bytes: Vec<u8>) -> Self {
        Reply::Content {
            content_type: image_content_type(&bytes).to_owned(),
            body: bytes,
            cache: true,
        }
    }
}

fn handle_connection(mut stream: TcpStream, rt: &tokio::runtime::Runtime) -> Result<()> {
    // Windows 上 accept 出来的套接字会继承监听套接字的非阻塞标志，必须先切回阻塞模式
    stream.set_nonblocking(false)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let req = read_request(&mut stream)?;
    if req.path == "/ws" && req.header("upgrade").is_some_and(|it| it.eq_ignore_ascii_case("websocket")) {
        return handle_websocket(stream, &req, rt);
    }
    let reply = rt.block_on(route(&req));
    write_reply(&mut stream, reply)
}

fn read_request(stream: &mut TcpStream) -> Result<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|it| it == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            bail!("request header too large");
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            bail!("unexpected eof");
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or("/").to_owned();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), parse_query(query)),
        None => (target, HashMap::new()),
    };
    let mut content_length = 0usize;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if key == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.insert(key, value);
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf.get(body_start..body_start + content_length).unwrap_or_default().to_vec();
    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn write_reply(stream: &mut TcpStream, reply: Reply) -> Result<()> {
    let (status, content_type, body, cache) = match reply {
        Reply::Content { content_type, body, cache } => ("200 OK", content_type, body, cache),
        Reply::Status(code, text) => (
            match code {
                400 => "400 Bad Request",
                404 => "404 Not Found",
                500 => "500 Internal Server Error",
                _ => "200 OK",
            },
            "text/plain; charset=utf-8".to_owned(),
            text.into_bytes(),
            false,
        ),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: {}\r\nConnection: close\r\n\r\n",
        body.len(),
        if cache { "public, max-age=3600" } else { "no-store" }
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    Ok(())
}

async fn route(req: &Request) -> Reply {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => Reply::html(index_html()),
        ("GET", "/api/ping") => Reply::json(&json!({ "ok": true, "port": PORT })),
        ("GET", "/api/charts") => {
            let group = req.query.get("group").map(String::as_str).unwrap_or("local").to_owned();
            let page = req.query.get("page").and_then(|it| it.parse::<u64>().ok()).unwrap_or(0);
            let search = req.query.get("search").cloned().unwrap_or_default();
            Reply::json(&charts_page(&group, page, &search).await)
        }
        ("GET", "/api/cover") => match req.query.get("k") {
            Some(key) => match cover_bytes(key).await {
                Ok(bytes) => Reply::image(bytes),
                Err(err) => {
                    debug!(?err, "failed to load cover");
                    Reply::Status(404, "cover not found".to_owned())
                }
            },
            None => Reply::Status(400, "missing key".to_owned()),
        },
        ("GET", "/api/chart") => {
            let kind = req.query.get("kind").map(String::as_str).unwrap_or("phira");
            let id = req.query.get("id").and_then(|it| it.parse::<i32>().ok());
            match id {
                Some(id) => match chart_detail(kind, id).await {
                    Ok(value) => Reply::json(&value),
                    Err(err) => Reply::Status(404, format!("{err:?}")),
                },
                None => Reply::Status(400, "missing id".to_owned()),
            }
        }
        ("POST", "/api/select") => select(&req.body),
        ("GET", "/api/playlist") => Reply::json(&playlist_value()),
        ("POST", "/api/playlist/add") => playlist_add(&req.body),
        ("POST", "/api/playlist/remove") => playlist_remove(&req.body),
        ("POST", "/api/playlist/clear") => playlist_clear(),
        ("POST", "/api/playlist/mode") => playlist_mode(&req.body),
        ("POST", "/api/playlist/move") => playlist_move(&req.body),
        _ => Reply::Status(404, "not found".to_owned()),
    }
}

#[derive(Deserialize)]
struct SelectRequest {
    k: String,
}

fn select(body: &[u8]) -> Reply {
    let Ok(req) = serde_json::from_slice::<SelectRequest>(body) else {
        return Reply::Status(400, "invalid request".to_owned());
    };
    let entry = INDEX.lock().unwrap().as_ref().and_then(|index| index.get(&req.k).cloned());
    match entry {
        Some(entry) => {
            info!("web song select: {} - {}", entry.info.name, entry.info.charter);
            {
                let mut playlist = PLAYLIST.lock().unwrap();
                playlist.current = Some(entry.key.clone());
                if !playlist.played.contains(&entry.key) {
                    playlist.played.push(entry.key.clone());
                }
            }
            *PENDING.lock().unwrap() = Some(entry);
            Reply::json(&json!({ "ok": true }))
        }
        None => Reply::Status(404, "chart not found, please refresh the list".to_owned()),
    }
}

fn playlist_item_json(entry: &SongEntry) -> Value {
    entry_json(&entry.key, entry.kind.name(), &entry.info, entry.local_path.is_some())
}

fn playlist_value() -> Value {
    let playlist = PLAYLIST.lock().unwrap();
    json!({
        "items": playlist.items.iter().map(playlist_item_json).collect::<Vec<_>>(),
        "shuffle": playlist.shuffle,
        "repeat": playlist.repeat,
        "current": playlist.current,
    })
}

fn playlist_add(body: &[u8]) -> Reply {
    let Ok(req) = serde_json::from_slice::<SelectRequest>(body) else {
        return Reply::Status(400, "invalid request".to_owned());
    };
    let entry = INDEX.lock().unwrap().as_ref().and_then(|index| index.get(&req.k).cloned());
    let Some(entry) = entry else {
        return Reply::Status(404, "chart not found, please refresh the list".to_owned());
    };
    let added = {
        let mut playlist = PLAYLIST.lock().unwrap();
        if playlist.items.iter().any(|it| it.key == entry.key) {
            false
        } else {
            playlist.items.push(entry);
            true
        }
    };
    if added {
        broadcast_playlist();
    }
    Reply::json(&json!({ "ok": true, "added": added, "playlist": playlist_value() }))
}

fn playlist_remove(body: &[u8]) -> Reply {
    let Ok(req) = serde_json::from_slice::<SelectRequest>(body) else {
        return Reply::Status(400, "invalid request".to_owned());
    };
    {
        let mut playlist = PLAYLIST.lock().unwrap();
        playlist.items.retain(|it| it.key != req.k);
        playlist.played.retain(|it| it != &req.k);
    }
    broadcast_playlist();
    Reply::json(&json!({ "ok": true, "playlist": playlist_value() }))
}

fn playlist_clear() -> Reply {
    {
        let mut playlist = PLAYLIST.lock().unwrap();
        playlist.items.clear();
        playlist.played.clear();
        playlist.current = None;
    }
    broadcast_playlist();
    Reply::json(&json!({ "ok": true, "playlist": playlist_value() }))
}

#[derive(Deserialize, Default)]
struct PlaylistMode {
    #[serde(default)]
    shuffle: Option<bool>,
    #[serde(default)]
    repeat: Option<bool>,
}

fn playlist_mode(body: &[u8]) -> Reply {
    let mode: PlaylistMode = serde_json::from_slice(body).unwrap_or_default();
    {
        let mut playlist = PLAYLIST.lock().unwrap();
        if let Some(shuffle) = mode.shuffle {
            playlist.shuffle = shuffle;
            playlist.played.clear();
        }
        if let Some(repeat) = mode.repeat {
            playlist.repeat = repeat;
        }
    }
    broadcast_playlist();
    Reply::json(&json!({ "ok": true, "playlist": playlist_value() }))
}

#[derive(Deserialize)]
struct PlaylistMove {
    keys: Vec<String>,
}

/// 拖动排序：按给定的 key 顺序重排播放列表。
fn playlist_move(body: &[u8]) -> Reply {
    let Ok(req) = serde_json::from_slice::<PlaylistMove>(body) else {
        return Reply::Status(400, "invalid request".to_owned());
    };
    {
        let mut playlist = PLAYLIST.lock().unwrap();
        let mut reordered = Vec::with_capacity(playlist.items.len());
        for key in &req.keys {
            if let Some(pos) = playlist.items.iter().position(|it| &it.key == key) {
                reordered.push(playlist.items.remove(pos));
            }
        }
        reordered.append(&mut playlist.items);
        playlist.items = reordered;
    }
    broadcast_playlist();
    Reply::json(&json!({ "ok": true, "playlist": playlist_value() }))
}

/// 游玩结束后取播放列表里的下一首（顺序/随机 + 列表内循环）。
/// 未开启循环时，会先把刚刚播完的那首从列表里移除（边播边消耗）。
pub fn advance_queue() -> Option<SongEntry> {
    let (entry, consumed) = {
        let mut playlist = PLAYLIST.lock().unwrap();
        advance_queue_locked(&mut playlist)
    };
    if consumed {
        // 列表内容变了，同步给所有网页
        broadcast_playlist();
    }
    entry
}

fn advance_queue_locked(playlist: &mut Playlist) -> (Option<SongEntry>, bool) {
    use rand::Rng;

    if playlist.items.is_empty() {
        return (None, false);
    }
    let current = playlist.current.clone();

    // 未开启循环：先把刚刚播完的那首从列表里移除（边播边消耗）
    let mut consumed = false;
    let mut consumed_at = None;
    if !playlist.repeat {
        if let Some(key) = &current {
            if let Some(pos) = playlist.items.iter().position(|it| &it.key == key) {
                playlist.items.remove(pos);
                consumed = true;
                consumed_at = Some(pos);
                info!("web playlist: consumed {key}");
            }
        }
        if playlist.items.is_empty() {
            playlist.current = None;
            return (None, consumed);
        }
    }

    let next = if playlist.shuffle {
        let mut candidates = playlist
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| Some(&it.key) != current.as_ref() && !playlist.played.contains(&it.key))
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            if !playlist.repeat {
                return (None, consumed);
            }
            playlist.played.clear();
            candidates = playlist
                .items
                .iter()
                .enumerate()
                .filter(|(_, it)| Some(&it.key) != current.as_ref())
                .map(|(i, _)| i)
                .collect();
            if candidates.is_empty() {
                candidates.push(0);
            }
        }
        let pick = rand::thread_rng().gen_range(0..candidates.len());
        candidates[pick]
    } else if let Some(pos) = consumed_at {
        // 移除后原位置上的下一首会顶上来；移除的是最后一首则列表播完
        if pos >= playlist.items.len() {
            playlist.current = None;
            return (None, consumed);
        }
        pos
    } else {
        let next = match &current {
            Some(key) => playlist.items.iter().position(|it| &it.key == key).map_or(0, |it| it + 1),
            None => 0,
        };
        if next >= playlist.items.len() {
            if !playlist.repeat {
                return (None, consumed);
            }
            0
        } else {
            next
        }
    };
    let entry = playlist.items[next].clone();
    playlist.current = Some(entry.key.clone());
    if !playlist.played.contains(&entry.key) {
        playlist.played.push(entry.key.clone());
    }
    (Some(entry), consumed)
}

/// 取出待处理的点歌请求（不消费）。
pub fn pending() -> Option<SongEntry> {
    PENDING.lock().unwrap().clone()
}

/// 消费待处理的点歌请求。
pub fn take_pending() -> Option<SongEntry> {
    PENDING.lock().unwrap().take()
}

/// 主界面是否已经就绪。
pub fn is_ready() -> bool {
    READY.load(Ordering::Relaxed)
}

/// 根据点歌请求构造谱面预览场景（必须在游戏主线程调用）。
pub fn build_scene(song: &SongEntry) -> Result<Box<dyn Scene>> {
    SCENE_CONTEXT.with(|ctx| {
        let ctx = ctx.borrow();
        let ctx = ctx.as_ref().ok_or_else(|| anyhow!("主界面尚未就绪"))?;
        let icons = Arc::clone(&ctx.icons);
        let rank_icons = ctx.rank_icons.clone();
        let local_path = song.local_path.clone();
        let illu = if let Some(path) = &local_path {
            local_illustration(path.clone(), BLACK_TEXTURE.clone(), false)
        } else if let Some(url) = &song.cover_url {
            Illustration::from_file_thumbnail(File { url: url.clone() })
        } else {
            Illustration::from_done(BLACK_TEXTURE.clone())
        };
        let mods = local_path
            .as_ref()
            .and_then(|path| get_data().charts.iter().find(|it| &it.local_path == path).map(|it| it.mods))
            .unwrap_or_default();
        let item = ChartItem {
            info: song.info.clone(),
            local_path: local_path.clone(),
            illu,
            chart_type: ChartType::Downloaded,
        };
        let mut scene = match song.kind {
            ChartKind::XcSim => SongScene::new_xcsim(item, local_path, icons, rank_icons, mods, true),
            _ => SongScene::new(item, local_path, icons, rank_icons, mods),
        };
        scene.set_from_web();
        Ok(Box::new(scene) as Box<dyn Scene>)
    })
}

fn local_chart_exists(local_path: &str) -> bool {
    dir::charts().map(|charts| Path::new(&format!("{charts}/{local_path}")).exists()).unwrap_or(false)
}

fn entry_json(key: &str, kind: &str, info: &BriefChartInfo, downloaded: bool) -> Value {
    json!({
        "key": key,
        "kind": kind,
        "id": info.id,
        "name": info.name,
        "level": info.level,
        "difficulty": info.difficulty,
        "composer": info.composer,
        "charter": info.charter,
        "illustrator": info.illustrator,
        "downloaded": downloaded,
        "cover": format!("/api/cover?k={}", url_encode(key)),
    })
}

/// 分页结果：`{ charts, page, totalPage, count, error }`。
fn page_json(charts: Vec<Value>, page: u64, count: u64, error: Option<String>) -> Value {
    let total_page = if count == 0 { 0 } else { (count - 1) / WEB_PAGE_SIZE + 1 };
    json!({
        "charts": charts,
        "page": page,
        "totalPage": total_page,
        "count": count,
        "error": error,
    })
}

/// 按 `group` / `page` / `search` 返回一页谱面，同时把这一页的谱面登记到点歌索引。
async fn charts_page(group: &str, page: u64, search: &str) -> Value {
    let (value, entries) = match group {
        "local" => local_json(),
        "ranked" => phira_json(Some(0), page, &search).await,
        "special" => phira_json(Some(1), page, &search).await,
        "unstable" => phira_json(Some(2), page, &search).await,
        "popular" => phira_json(None, page, &search).await,
        "xcsim" => xcsim_json(page, &search).await,
        other => (page_json(Vec::new(), 0, 0, Some(format!("未知分区: {other}"))), HashMap::new()),
    };
    if !entries.is_empty() {
        INDEX.lock().unwrap().get_or_insert_with(HashMap::new).extend(entries);
    }
    value
}

/// 本地谱面一次性返回（由网页在本地分页），并登记点歌索引。
fn local_json() -> (Value, HashMap<String, SongEntry>) {
    let mut entries = HashMap::new();
    let mut list = Vec::new();
    for chart in &get_data().charts {
        let key = format!("local:{}", chart.local_path);
        entries.insert(
            key.clone(),
            SongEntry {
                key: key.clone(),
                kind: ChartKind::Local,
                info: chart.info.clone(),
                local_path: Some(chart.local_path.clone()),
                cover_url: None,
            },
        );
        list.push(entry_json(&key, "local", &chart.info, true));
    }
    let count = list.len() as u64;
    (page_json(list, 0, count, None), entries)
}

/// 官方分区的一页（上架 / 特殊 / 未上架 / 热门）。
async fn phira_json(ty: Option<i32>, page: u64, search: &str) -> (Value, HashMap<String, SongEntry>) {
    let error = if get_data().config.offline_mode {
        Some("离线模式下无法获取在线谱面".to_owned())
    } else if get_data().me.is_none() {
        Some("请先在游戏中登录".to_owned())
    } else {
        None
    };
    if let Some(error) = error {
        return (page_json(Vec::new(), page, 0, Some(error)), HashMap::new());
    }
    match fetch_phira_page(ty, page, search).await {
        Ok((charts, count)) => {
            let mut entries = HashMap::new();
            let mut list = Vec::new();
            for chart in charts {
                let key = format!("phira:{}", chart.id);
                let local_path = format!("download/{}", chart.id);
                let downloaded = local_chart_exists(&local_path);
                let info = chart.to_info();
                entries.insert(
                    key.clone(),
                    SongEntry {
                        key: key.clone(),
                        kind: ChartKind::Phira,
                        info: info.clone(),
                        local_path: downloaded.then(|| local_path.clone()),
                        cover_url: Some(chart.illustration.url.clone()),
                    },
                );
                list.push(entry_json(&key, "phira", &info, downloaded));
            }
            (page_json(list, page, count, None), entries)
        }
        Err(err) => (page_json(Vec::new(), page, 0, Some(err)), HashMap::new()),
    }
}

/// XC-SIM 的一页谱面。
async fn xcsim_json(page: u64, search: &str) -> (Value, HashMap<String, SongEntry>) {
    let error = if get_data().config.offline_mode {
        Some("离线模式下无法获取在线谱面".to_owned())
    } else if !xcsim::is_logged_in() {
        Some("请先在游戏中登录 XC-SIM".to_owned())
    } else {
        None
    };
    if let Some(error) = error {
        return (page_json(Vec::new(), page, 0, Some(error)), HashMap::new());
    }
    match xcsim::query_charts(search, "updated", "", -1, page, XCSIM_PAGE_NUM).await {
        Ok((charts, count)) => {
            let mut entries = HashMap::new();
            let mut list = Vec::new();
            for chart in charts {
                let key = format!("xcsim:{}", chart.id);
                let local_path = format!("xcsim/{}", chart.id);
                let downloaded = local_chart_exists(&local_path);
                let info = chart.to_info();
                entries.insert(
                    key.clone(),
                    SongEntry {
                        key: key.clone(),
                        kind: ChartKind::XcSim,
                        info: info.clone(),
                        local_path: downloaded.then(|| local_path.clone()),
                        cover_url: Some(chart.illustration.url.clone()),
                    },
                );
                list.push(entry_json(&key, "xcsim", &info, downloaded));
            }
            (page_json(list, page, count, None), entries)
        }
        Err(err) => (page_json(Vec::new(), page, 0, Some(format!("{err:?}"))), HashMap::new()),
    }
}

/// 拉取官方分区的一页网页数据（50 张 = 两次 25 张的接口请求）。
async fn fetch_phira_page(ty: Option<i32>, page: u64, search: &str) -> Result<(Vec<Chart>, u64), String> {
    let first = page * (WEB_PAGE_SIZE / API_PAGE_SIZE);
    let (first_res, second_res) = futures_util::future::join(
        query_phira_page(ty, first, API_PAGE_SIZE, search),
        query_phira_page(ty, first + 1, API_PAGE_SIZE, search),
    )
    .await;
    let (mut charts, count) = first_res?;
    // 超出末页时第二次请求会失败，直接忽略
    if let Ok((mut rest, _)) = second_res {
        charts.append(&mut rest);
    }
    charts.truncate(WEB_PAGE_SIZE as usize);
    Ok((charts, count))
}

async fn query_phira_page(ty: Option<i32>, page: u64, page_num: u64, search: &str) -> Result<(Vec<Chart>, u64), String> {
    let query = |page_num: u64| {
        let mut query = Client::query::<Chart>();
        if let Some(ty) = ty {
            query = query.query("type", ty.to_string()).query("division", "regular");
        } else {
            query = query.suffix("/popular");
        }
        if !search.is_empty() {
            query = query.search(search.to_owned());
        }
        async move { query.page(page).page_num(page_num).send().await }
    };
    match query(page_num).await {
        Ok(res) => Ok(res),
        // 服务器收紧单页上限时退化到更小的页大小
        Err(err) if page_num > 20 && format!("{err:?}").contains("单页实体数量过多") => {
            query(20).await.map_err(|err| format!("{err:?}"))
        }
        Err(err) => Err(format!("{err:?}")),
    }
}

async fn cover_bytes(key: &str) -> Result<Vec<u8>> {
    let (kind, rest) = key.split_once(':').ok_or_else(|| anyhow!("invalid key"))?;
    Ok(match kind {
        "local" => {
            let mut fs = crate::scene::fs_from_path(rest)?;
            let info = prpr::fs::load_info(fs.as_mut()).await?;
            fs.load_file(&info.illustration).await?
        }
        "phira" => {
            let id: i32 = rest.parse().context("invalid chart id")?;
            let chart = Client::fetch::<Chart>(id).await?;
            encode_jpeg(&chart.illustration.load_thumbnail().await?)?
        }
        "xcsim" => {
            let id: i32 = rest.parse().context("invalid chart id")?;
            let chart = xcsim::get_chart(id).await?.ok_or_else(|| anyhow!("chart not found"))?;
            encode_jpeg(&chart.illustration.load_thumbnail().await?)?
        }
        _ => bail!("unknown cover kind"),
    })
}

/// 在线谱面的封面统一压缩成缩略图，避免手机端加载数 MB 的原图。
fn encode_jpeg(image: &image::DynamicImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
    encoder.encode_image(image)?;
    Ok(out)
}

async fn chart_detail(kind: &str, id: i32) -> Result<Value> {
    if kind == "xcsim" {
        let chart = xcsim::get_chart(id).await?.ok_or_else(|| anyhow!("chart not found"))?;
        return Ok(chart_json(chart.as_ref(), None));
    }
    let chart = Client::fetch::<Chart>(id).await?;
    let uploader = chart.uploader.load().await.ok().map(|user| user.name.clone());
    Ok(chart_json(chart.as_ref(), uploader.as_deref()))
}

fn chart_json(chart: &Chart, uploader: Option<&str>) -> Value {
    json!({
        "id": chart.id,
        "name": chart.name,
        "level": chart.level,
        "difficulty": chart.difficulty,
        "composer": chart.composer,
        "charter": chart.charter,
        "illustrator": chart.illustrator,
        "description": chart.description,
        "uploader": uploader,
        "ranked": chart.ranked,
        "reviewed": chart.reviewed,
        "stable": chart.stable,
        "tags": chart.tags,
        "rating": chart.rating,
        "created": chart.created,
        "updated": chart.updated,
        "chartUpdated": chart.chart_updated,
    })
}

fn image_content_type(bytes: &[u8]) -> &'static str {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::Png) => "image/png",
        Ok(image::ImageFormat::Jpeg) => "image/jpeg",
        Ok(image::ImageFormat::Gif) => "image/gif",
        Ok(image::ImageFormat::WebP) => "image/webp",
        Ok(image::ImageFormat::Bmp) => "image/bmp",
        _ => "application/octet-stream",
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|it| !it.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (url_decode(key), url_decode(value)),
            None => (url_decode(pair), String::new()),
        })
        .collect()
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| (b as char).to_digit(16).map(|it| it as u8);
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => {
                        out.push(hi * 16 + lo);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ==== WebSocket：谱面列表 / 播放列表 / 当前游玩状态实时同步 ====

/// 已连接的 WebSocket 客户端（每条连接一个消息队列）。
static WS_CLIENTS: Mutex<Vec<(u64, mpsc::Sender<String>)>> = Mutex::new(Vec::new());
static WS_NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// 最新的游玩状态文本（新连接建立时先补发一次）。
static STATUS_TEXT: Mutex<Option<String>> = Mutex::new(None);
/// 最近一次广播的状态文本与时间（用于限流）。
static STATUS_SENT: Mutex<Option<(Instant, String)>> = Mutex::new(None);

fn broadcast(text: &str) {
    let mut clients = WS_CLIENTS.lock().unwrap();
    clients.retain(|(_, tx)| tx.send(text.to_owned()).is_ok());
}

fn playlist_text() -> String {
    json!({ "type": "playlist", "data": playlist_value() }).to_string()
}

fn broadcast_playlist() {
    broadcast(&playlist_text());
}

/// 由主线程每帧调用：把当前场景的实时状态同步给网页（限流 10Hz）。
pub fn update_status(status: Option<ExternalStatus>) {
    let value = match status {
        None => json!({ "type": "now", "state": "idle" }),
        Some(ExternalStatus::Preview { name }) => json!({ "type": "now", "state": "preview", "name": name }),
        Some(ExternalStatus::Playing { name, perfect, good, bad, miss }) => json!({
            "type": "now",
            "state": "playing",
            "name": name,
            "perfect": perfect,
            "good": good,
            "bad": bad,
            "miss": miss,
        }),
    };
    let text = value.to_string();
    {
        let mut latest = STATUS_TEXT.lock().unwrap();
        if latest.as_deref() == Some(text.as_str()) {
            return;
        }
        *latest = Some(text.clone());
    }
    let mut sent = STATUS_SENT.lock().unwrap();
    if let Some((at, last)) = sent.as_ref() {
        if *last == text || at.elapsed() < Duration::from_millis(100) {
            return;
        }
    }
    *sent = Some((Instant::now(), text.clone()));
    drop(sent);
    broadcast(&text);
}

/// `Sec-WebSocket-Accept`：base64(sha1(key + GUID))。
fn ws_accept(key: &str) -> String {
    let mut data = key.trim().as_bytes().to_vec();
    data.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(sha1(&data))
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bits = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> Result<()> {
    let len = payload.len();
    let mut header = Vec::with_capacity(10);
    header.push(0x80 | (opcode & 0x0f));
    if len < 126 {
        header.push(len as u8);
    } else if len < 65536 {
        header.push(126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    stream.write_all(&header)?;
    stream.write_all(payload)?;
    stream.flush()?;
    Ok(())
}

/// 解析客户端发来的帧（客户端 → 服务端的帧必须带掩码）。
fn parse_ws_frames(buf: &mut Vec<u8>) -> Result<Vec<(u8, Vec<u8>)>> {
    let mut frames = Vec::new();
    loop {
        if buf.len() < 2 {
            break;
        }
        let opcode = buf[0] & 0x0f;
        let masked = buf[1] & 0x80 != 0;
        let mut len = (buf[1] & 0x7f) as usize;
        let mut offset = 2;
        if len == 126 {
            if buf.len() < 4 {
                break;
            }
            len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            offset = 4;
        } else if len == 127 {
            if buf.len() < 10 {
                break;
            }
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&buf[2..10]);
            len = u64::from_be_bytes(raw) as usize;
            offset = 10;
        }
        let mask = if masked {
            if buf.len() < offset + 4 {
                break;
            }
            let mask = [buf[offset], buf[offset + 1], buf[offset + 2], buf[offset + 3]];
            offset += 4;
            Some(mask)
        } else {
            None
        };
        if buf.len() < offset + len {
            break;
        }
        let mut payload = buf[offset..offset + len].to_vec();
        if let Some(mask) = mask {
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
        }
        buf.drain(..offset + len);
        frames.push((opcode, payload));
    }
    Ok(frames)
}

#[derive(Deserialize, Default)]
struct WsCommand {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    page: Option<u64>,
    #[serde(default)]
    search: Option<String>,
}

fn handle_ws_text(stream: &mut TcpStream, rt: &tokio::runtime::Runtime, payload: &[u8]) -> Result<()> {
    let Ok(cmd) = serde_json::from_slice::<WsCommand>(payload) else {
        return Ok(());
    };
    match cmd.kind.as_str() {
        "charts" => {
            let group = cmd.group.as_deref().unwrap_or("local").to_owned();
            let page = cmd.page.unwrap_or(0);
            let search = cmd.search.unwrap_or_default();
            let value = rt.block_on(charts_page(&group, page, &search));
            let msg = json!({ "type": "charts", "id": cmd.id, "data": value }).to_string();
            write_ws_frame(stream, 0x1, msg.as_bytes())?;
        }
        "playlist" => {
            let msg = json!({ "type": "playlist", "id": cmd.id, "data": playlist_value() }).to_string();
            write_ws_frame(stream, 0x1, msg.as_bytes())?;
        }
        _ => {}
    }
    Ok(())
}

fn handle_websocket(mut stream: TcpStream, req: &Request, rt: &tokio::runtime::Runtime) -> Result<()> {
    let key = req.header("sec-websocket-key").context("missing Sec-WebSocket-Key")?;
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        ws_accept(key)
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let (tx, rx) = mpsc::channel::<String>();
    let id = WS_NEXT_ID.fetch_add(1, Ordering::Relaxed);
    WS_CLIENTS.lock().unwrap().push((id, tx.clone()));
    info!("web song-select websocket connected");

    // 新连接先补发一次快照
    if let Some(status) = STATUS_TEXT.lock().unwrap().clone() {
        let _ = tx.send(status);
    }
    let _ = tx.send(playlist_text());

    let mut pending = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        while let Ok(msg) = rx.try_recv() {
            if write_ws_frame(&mut stream, 0x1, msg.as_bytes()).is_err() {
                return Ok(());
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&chunk[..n]);
                for (opcode, payload) in parse_ws_frames(&mut pending)? {
                    match opcode {
                        0x1 => handle_ws_text(&mut stream, rt, &payload)?,
                        0x8 => {
                            let _ = write_ws_frame(&mut stream, 0x8, &[]);
                            return Ok(());
                        }
                        0x9 => {
                            let _ = write_ws_frame(&mut stream, 0xA, &payload);
                        }
                        _ => {}
                    }
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    WS_CLIENTS.lock().unwrap().retain(|(it, _)| *it != id);
    Ok(())
}