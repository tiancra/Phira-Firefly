//! 副屏显示所需的数据中转。
//!
//! 副屏窗口运行在独立的子进程中（`phira --secondary-display`），因此这里只负责
//! 把主进程中的数据暂存下来：游玩中的实时状态由 [`GameScene`](crate::scene::GameScene)
//! 发布，曲绘原始字节在加载谱面时交接给上层写入缓存。

use std::sync::Mutex;

/// 一次游玩中的实时状态。
#[derive(Clone, Debug, Default)]
pub struct GameplayState {
    /// 谱面名称
    pub name: String,
    pub score: u32,
    /// `[Perfect, Good, Bad, Miss]`，XC-SIM 谱面的 `Perfect` 已包含 Perfect+
    pub counts: [u32; 4],
    /// 实时准确率（`0..=1`，XC-SIM 谱面可能超过 1）
    pub accuracy: f32,
    /// 是否为 XC-SIM 谱面（计分方式与判定项不同）
    pub xcsim: bool,
    /// XC-SIM 的 Perfect+（|diff| <= 50ms）数量
    pub shiny_perfect: u32,
}

static GAMEPLAY: Mutex<Option<GameplayState>> = Mutex::new(None);
static COVER: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// 发布当前游玩状态，离开游玩界面时传 `None`。
pub fn publish_gameplay(state: Option<GameplayState>) {
    *GAMEPLAY.lock().unwrap() = state;
}

/// 读取最近一次发布的游玩状态。
pub fn gameplay() -> Option<GameplayState> {
    GAMEPLAY.lock().unwrap().clone()
}

/// 记录待交给副屏窗口的曲绘原始字节。
pub fn publish_cover(bytes: Vec<u8>) {
    *COVER.lock().unwrap() = Some(bytes);
}

/// 取走待写入的曲绘原始字节。
pub fn take_cover() -> Option<Vec<u8>> {
    COVER.lock().unwrap().take()
}
