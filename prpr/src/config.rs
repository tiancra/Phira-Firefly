//! Configuration module of the playing environment.\
//! e.g. player name, volume, speed, autoplay, etc.

use bitflags::bitflags;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

pub static TIPS: Lazy<Vec<String>> = Lazy::new(|| include_str!("tips.txt").split('\n').map(str::to_owned).collect());

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DynamicBackgroundMode {
    #[default]
    Off,
    StaticBrightness,
    DynamicBrightness,
}

/// Rendering backend selection.
///
/// Selects the native Miniquad renderer.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RenderBackend {
    #[serde(alias = "wgpu", alias = "ash")]
    Vulkan,
    /// The renderer used by the game today.
    #[default]
    OpenGl,
}

impl DynamicBackgroundMode {
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::StaticBrightness => 1,
            Self::DynamicBrightness => 2,
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, Debug)]
    #[serde(transparent)]
    pub struct Mods: i32 {
        const AUTOPLAY = 0x0001;
        const FLIP_X = 0x0002;
        const FADE_OUT = 0x0004;
        const FADE_IN = 0x0008;
        const NIGHTCORE = 0x0010;
        const RAINBOW = 0x0020;
        const NO_SHADER = 0x0040;
        const INSTANT_DEATH_AP = 0x0080;
        const INSTANT_DEATH_FC = 0x0100;
        const HEALTH_BAR = 0x0200;

        const UNRATED = Self::AUTOPLAY.bits() | Self::NO_SHADER.bits();
    }
}

impl Mods {
    pub fn toggle_mod(&mut self, flag: Mods) {
        if self.contains(flag) {
            self.remove(flag);
        } else {
            for &conflict in Mods::conflicts(flag) {
                self.remove(conflict);
            }
            self.insert(flag);
        }
    }
    fn conflicts(flag: Mods) -> &'static [Mods] {
        match flag {
            Mods::FADE_IN => &[Mods::FADE_OUT],
            Mods::FADE_OUT => &[Mods::FADE_IN],
            Mods::INSTANT_DEATH_AP => &[Mods::INSTANT_DEATH_FC],
            Mods::INSTANT_DEATH_FC => &[Mods::INSTANT_DEATH_AP],
            _ => &[],
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, Debug)]
pub struct MpServer {
    pub name: String,
    pub address: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(rename = "adjust_time_new")]
    pub adjust_time: bool,
    pub aggressive: bool,
    pub ap_fc_indicator: bool,
    pub aspect_ratio: Option<f32>,
    pub audio_buffer_size: Option<u32>,
    pub chart_debug: bool,
    pub disable_effect: bool,
    pub double_click_to_pause: bool,
    pub dynamic_background: DynamicBackgroundMode,
    pub double_hint: bool,
    pub fullscreen_mode: bool,
    pub fxaa: bool,
    pub interactive: bool,
    pub mods: Mods,
    pub mp_address: String,
    #[serde(default)]
    pub mp_servers: Vec<MpServer>,
    pub mp_enabled: bool,
    pub note_scale: f32,
    pub offline_mode: bool,
    pub offset: f32,
    pub particle: bool,
    pub player_name: String,
    pub player_rks: f32,
    pub preferred_sample_rate: Option<u32>,
    pub res_pack_path: Option<String>,
    pub render_backend: RenderBackend,
    #[serde(default)]
    pub smtc_integration: bool,
    pub sample_count: u32,
    pub show_acc: bool,
    pub show_avg_fps: bool,
    pub performance_monitor: bool,
    pub speed: f32,
    pub touch_debug: bool,
    pub use_keyboard: bool,

    /// Whether to use the system-provided input dialog instead of the built-in one.
    /// When enabled, the game stops owning the input box; all text input is provided
    /// by the system (Windows PowerShell WinForms / Android native / OHOS ArkTS).
    #[serde(default)]
    pub use_system_inputbox: bool,
    pub volume_bgm: f32,
    pub volume_music: f32,
    pub volume_sfx: f32,
    pub vsync: bool,

    /// XC-SIM chart server base URL (empty = use the built-in default).
    #[serde(default)]
    pub xcsim_server: String,

    /// Whether to automatically record a replay file for each play.
    pub auto_record: bool,

    /// Whether to mirror player info and gameplay stats to a fullscreen window
    /// on a secondary monitor. Windows only.
    #[serde(default)]
    pub secondary_display: bool,

    /// Whether to show the console window at startup. Windows only.
    #[serde(default)]
    pub debug_console: bool,

    /// Whether to show an in-game overlay of recent log messages.
    #[serde(default)]
    pub log_overlay: bool,

    /// Whether to serve the LAN song-select web page (`http://<lan-ip>:12356`).
    #[serde(default)]
    pub web_song_select: bool,

    /// Whether to run the arcade-style hardware/file self test before boot.
    #[serde(default)]
    pub startup_post: bool,

    // for compatibility
    autoplay: Option<bool>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            adjust_time: false,
            aggressive: true,
            ap_fc_indicator: true,
            aspect_ratio: None,
            audio_buffer_size: None,
            chart_debug: false,
            disable_effect: false,
            double_click_to_pause: true,
            dynamic_background: DynamicBackgroundMode::Off,
            double_hint: true,
            fxaa: false,
            interactive: true,
            mods: Mods::default(),
            mp_address: "mp2.phira.cn:12345".to_owned(),
            mp_servers: vec![MpServer {
                name: "mp2.phira.cn:12345".to_owned(),
                address: "mp2.phira.cn:12345".to_owned(),
            }],
            mp_enabled: false,
            note_scale: 1.0,
            offline_mode: false,
            fullscreen_mode: false,
            offset: 0.,
            particle: true,
            player_name: "Mivik".to_string(),
            player_rks: 15.,
            preferred_sample_rate: None,
            res_pack_path: None,
            render_backend: RenderBackend::default(),
            smtc_integration: false,
            sample_count: 1,
            show_acc: false,
            show_avg_fps: false,
            performance_monitor: false,
            speed: 1.,
            touch_debug: false,
            use_keyboard: false,
            use_system_inputbox: false,
            volume_music: 1.,
            volume_sfx: 1.,
            volume_bgm: 1.,
            vsync: false,

            xcsim_server: String::new(),

            auto_record: true,

            secondary_display: false,

            debug_console: false,
            log_overlay: false,
            web_song_select: false,
            startup_post: false,

            autoplay: None,
        }
    }
}

impl Config {
    pub fn init(&mut self) {
        if let Some(flag) = self.autoplay {
            self.mods.set(Mods::AUTOPLAY, flag);
        }
        if self.mp_servers.is_empty() && !self.mp_address.is_empty() {
            self.mp_servers.push(MpServer {
                name: self.mp_address.clone(),
                address: self.mp_address.clone(),
            });
        } else if !self.mp_address.is_empty() && !self.mp_servers.iter().any(|server| server.address == self.mp_address) {
            self.mp_address.clone_from(&self.mp_servers[0].address);
        }
        #[cfg(target_env = "ohos")]
        {
            // Due to the fucking poor performance of the Maloon GPU, the sample count must be set to 1.
            self.sample_count = 1;
        }
    }

    #[inline]
    pub fn has_mod(&self, m: Mods) -> bool {
        self.mods.contains(m)
    }

    #[inline]
    pub fn autoplay(&self) -> bool {
        self.has_mod(Mods::AUTOPLAY)
    }

    #[inline]
    pub fn flip_x(&self) -> bool {
        self.has_mod(Mods::FLIP_X)
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn default_config_stores_its_multiplayer_server() {
        let config = Config::default();

        assert_eq!(config.mp_servers.len(), 1);
        assert_eq!(config.mp_servers[0].name, config.mp_address);
        assert_eq!(config.mp_servers[0].address, config.mp_address);
    }

    #[test]
    fn migrates_legacy_multiplayer_address() {
        let mut config: Config = serde_json::from_str(r#"{"mpAddress":"example.com:12345"}"#).unwrap();

        config.init();

        assert_eq!(config.mp_servers.len(), 1);
        assert_eq!(config.mp_servers[0].name, "example.com:12345");
        assert_eq!(config.mp_servers[0].address, "example.com:12345");
    }

    #[test]
    fn preserves_an_intentionally_empty_multiplayer_server_list() {
        let mut config: Config = serde_json::from_str(r#"{"mpAddress":"","mpServers":[]}"#).unwrap();

        config.init();

        assert!(config.mp_servers.is_empty());
        assert!(config.mp_address.is_empty());

        let serialized = serde_json::to_string(&config).unwrap();
        let mut restored: Config = serde_json::from_str(&serialized).unwrap();
        restored.init();
        assert!(restored.mp_servers.is_empty());
        assert!(restored.mp_address.is_empty());
    }
}
