use super::{DynamicBackground, MSRenderTarget, Matrix, Point, RealtimePlaylist, NOTE_WIDTH_RATIO_BASE};
use crate::{
    config::Config,
    ext::{create_audio_manger, nalgebra_to_glm, SafeTexture},
    fs::FileSystem,
    info::ChartInfo,
    particle::{AtlasConfig, ColorCurve, Emitter, EmitterConfig},
    theme::load_asset_image,
};
use anyhow::{bail, Context, Result};
use macroquad::prelude::*;
use miniquad::{gl::GL_LINEAR, TextureWrap};
use sasa::{AudioClip, AudioManager, Music, MusicParams, Sfx};
use serde::Deserialize;
use std::{cell::RefCell, collections::HashMap, ops::DerefMut, path::Path, sync::atomic::AtomicU32};

/// Override the music track length when running in headless render mode.
thread_local! {
    pub static TRACK_LENGTH_OVERRIDE: RefCell<Option<f64>> = const { RefCell::new(None) };
}
pub const MAX_SIZE: usize = 256; // 每个 mesh 最多 256 个四边形，减少 draw call 拆分
pub static DPI_VALUE: AtomicU32 = AtomicU32::new(250);
pub const BUFFER_SIZE: usize = 1024;

#[inline]
fn default_scale() -> f32 {
    1.
}

#[inline]
fn default_duration() -> f32 {
    0.5
}

#[inline]
fn default_perfect() -> u32 {
    0xe1ffec9f
}

#[inline]
fn default_good() -> u32 {
    0xebb4e1ff
}

#[inline]
fn default_tinted() -> bool {
    true
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResPackInfo {
    pub name: String,
    pub author: String,

    pub hit_fx: (u32, u32),
    #[serde(default = "default_duration")]
    pub hit_fx_duration: f32,
    #[serde(default = "default_scale")]
    pub hit_fx_scale: f32,
    #[serde(default)]
    pub hit_fx_rotate: bool,
    #[serde(default)]
    pub hide_particles: bool,
    #[serde(default = "default_tinted")]
    pub hit_fx_tinted: bool,

    pub hold_atlas: (u16, u16),
    #[serde(rename = "holdAtlasMH")]
    pub hold_atlas_mh: (u16, u16),

    #[serde(default)]
    pub hold_keep_head: bool,
    #[serde(default)]
    pub hold_repeat: bool,
    #[serde(default)]
    pub hold_compact: bool,

    #[serde(default = "default_perfect")]
    color_perfect: u32,
    #[serde(default = "default_good")]
    color_good: u32,

    #[serde(default)]
    pub description: String,
}

fn parse_color_guess_alpha(c: u32) -> Color {
    if c > 0xffffff {
        Color::from_hex_argb(c)
    } else {
        Color::from_hex_rgb(c)
    }
}

impl ResPackInfo {
    pub fn verify(&self) -> Result<()> {
        if self.name.is_empty() {
            bail!("empty name");
        }
        if self.name.len() > 100 {
            bail!("name too long");
        }
        if self.description.len() > 1000 {
            bail!("description too long");
        }
        if !(1..=10240).contains(&self.hit_fx.0.saturating_mul(self.hit_fx.1)) {
            bail!("Invalid hit_fx");
        }
        Ok(())
    }
    pub fn color_perfect(&self) -> Color {
        parse_color_guess_alpha(self.color_perfect)
    }

    pub fn color_good(&self) -> Color {
        parse_color_guess_alpha(self.color_good)
    }

    pub fn fx_perfect(&self) -> Color {
        if self.hit_fx_tinted {
            self.color_perfect()
        } else {
            WHITE
        }
    }

    pub fn fx_good(&self) -> Color {
        if self.hit_fx_tinted {
            self.color_good()
        } else {
            WHITE
        }
    }
}

pub struct NoteStyle {
    pub click: SafeTexture,
    pub hold: SafeTexture,
    pub flick: SafeTexture,
    pub drag: SafeTexture,
    pub hold_body: Option<SafeTexture>,
    pub hold_atlas: (u16, u16),
}

impl NoteStyle {
    pub fn verify(&self) -> Result<()> {
        if self.hold_atlas.0.saturating_add(self.hold_atlas.1) as f32 >= self.hold.height() {
            bail!("Invalid atlas");
        }
        Ok(())
    }

    #[inline]
    fn to_uv(&self, t: u16) -> f32 {
        t as f32 / self.hold.height()
    }

    pub fn hold_ratio(&self) -> f32 {
        self.hold.height() / self.hold.width()
    }

    pub fn hold_head_rect(&self) -> Rect {
        let sy = self.to_uv(self.hold_atlas.1);
        Rect::new(0., 1. - sy, 1., sy)
    }

    pub fn hold_body_rect(&self) -> Rect {
        let sy = self.to_uv(self.hold_atlas.0);
        let ey = 1. - self.to_uv(self.hold_atlas.1);
        Rect::new(0., sy, 1., ey - sy)
    }

    pub fn hold_tail_rect(&self) -> Rect {
        let ey = self.to_uv(self.hold_atlas.0);
        Rect::new(0., 0., 1., ey)
    }
}

pub struct ResourcePack {
    pub info: ResPackInfo,
    pub note_style: NoteStyle,
    pub note_style_mh: NoteStyle,
    pub sfx_click: AudioClip,
    pub sfx_drag: AudioClip,
    pub sfx_flick: AudioClip,
    pub ending: AudioClip,
    pub hit_fx: SafeTexture,
}

impl ResourcePack {
    pub async fn from_path<T: AsRef<Path>>(path: Option<T>) -> Result<Self> {
        Self::load(
            if let Some(path) = path {
                crate::fs::fs_from_file(path.as_ref())?
            } else {
                crate::fs::fs_from_assets("respack/")?
            }
            .deref_mut(),
        )
        .await
    }

    pub async fn load(fs: &mut dyn FileSystem) -> Result<Self> {
        macro_rules! load_tex {
            ($path:literal) => {
                SafeTexture::from(image::load_from_memory(&fs.load_file($path).await.with_context(|| format!("Missing {}", $path))?)?)
                    .with_filter(GL_LINEAR)
            };
        }
        let info: ResPackInfo = serde_yaml::from_str(&String::from_utf8(fs.load_file("info.yml").await.context("Missing info.yml")?)?)?;
        info.verify()?;
        let mut note_style = NoteStyle {
            click: load_tex!("click.png"),
            hold: load_tex!("hold.png"),
            flick: load_tex!("flick.png"),
            drag: load_tex!("drag.png"),
            hold_body: None,
            hold_atlas: info.hold_atlas,
        };
        note_style.verify()?;
        let mut note_style_mh = NoteStyle {
            click: load_tex!("click_mh.png"),
            hold: load_tex!("hold_mh.png"),
            flick: load_tex!("flick_mh.png"),
            drag: load_tex!("drag_mh.png"),
            hold_body: None,
            hold_atlas: info.hold_atlas_mh,
        };
        note_style_mh.verify()?;

        if info.hold_repeat {
            fn get_body(style: &mut NoteStyle) {
                let pixels = style.hold.get_texture_data();
                let width = style.hold.width() as u16;
                let height = style.hold.height() as u16;
                let atlas = style.hold_atlas;
                let res = Texture2D::from_rgba8(
                    width,
                    height - atlas.0 - atlas.1,
                    &pixels.bytes[(atlas.0 as usize * width as usize * 4)..(pixels.bytes.len() - atlas.1 as usize * width as usize * 4)],
                );
                unsafe { get_internal_gl() }
                    .quad_context
                    .texture_set_wrap(res.raw_miniquad_id(), TextureWrap::Repeat, TextureWrap::Repeat);
                style.hold_body = Some(res.into());
            }
            get_body(&mut note_style);
            get_body(&mut note_style_mh);
        }
        let hit_fx = image::load_from_memory(&fs.load_file("hit_fx.png").await.context("Missing hit_fx.png")?)?.into();

        macro_rules! load_clip {
            ($path:literal) => {
                if let Some(sfx) = fs
                    .load_file(format!("{}.ogg", $path).as_str())
                    .await
                    .ok()
                    .map(|it| AudioClip::new(it))
                    .transpose()?
                {
                    sfx
                } else if let Some(sfx) = fs
                    .load_file(format!("{}.wav", $path).as_str())
                    .await
                    .ok()
                    .map(|it| AudioClip::new(it))
                    .transpose()?
                {
                    sfx
                } else if let Some(sfx) = fs
                    .load_file(format!("{}.mp3", $path).as_str())
                    .await
                    .ok()
                    .map(|it| AudioClip::new(it))
                    .transpose()?
                {
                    sfx
                } else {
                    AudioClip::new(load_file(format!("{}.ogg", $path).as_str()).await?)?
                }
            };
        }

        Ok(Self {
            info,
            note_style,
            note_style_mh,
            sfx_click: load_clip!("click"),
            sfx_drag: load_clip!("drag"),
            sfx_flick: load_clip!("flick"),
            ending: match crate::theme::load_asset_file("ending.ogg").await {
                Ok(bytes) => AudioClip::new(bytes)?,
                Err(_) => load_clip!("ending"),
            },
            hit_fx,
        })
    }
}

pub struct ParticleEmitter {
    pub scale: f32,
    pub emitter: Emitter,
    pub emitter_square: Emitter,
    pub hide_particles: bool,
}

impl ParticleEmitter {
    pub fn new(res_pack: &ResourcePack, scale: f32, hide_particles: bool) -> Result<Self> {
        let colors_curve = {
            let start = WHITE;
            let mut mid = start;
            let mut end = start;
            mid.a *= 0.7;
            end.a = 0.;
            ColorCurve { start, mid, end }
        };
        let mut res = Self {
            scale: res_pack.info.hit_fx_scale,
            emitter: Emitter::new(EmitterConfig {
                local_coords: false,
                texture: Some(res_pack.hit_fx.clone().into_inner()),
                lifetime: res_pack.info.hit_fx_duration,
                lifetime_randomness: 0.0,
                initial_rotation_randomness: 0.0,
                initial_direction_spread: 0.0,
                initial_velocity: 0.0,
                atlas: Some(AtlasConfig::new(res_pack.info.hit_fx.0 as _, res_pack.info.hit_fx.1 as _, ..)),
                emitting: false,
                colors_curve,
                // Keep judgement flashes on the CPU-updated particle path.
                // The instanced GPU animation path flickers when gameplay
                // switches between direct swapchain and offscreen passes.
                gpu_driven: false,
                ..Default::default()
            }),
            emitter_square: Emitter::new(EmitterConfig {
                local_coords: false,
                lifetime: res_pack.info.hit_fx_duration,
                lifetime_randomness: 0.0,
                initial_direction_spread: 2. * std::f32::consts::PI,
                size_randomness: 0.3,
                emitting: false,
                initial_velocity: 2.5 * scale,
                initial_velocity_randomness: 1. / 10.,
                linear_accel: -6. / 1.,
                colors_curve,
                // Match the main hit flash so both particle layers advance
                // from the same per-frame simulation clock.
                gpu_driven: false,
                ..Default::default()
            }),
            hide_particles,
        };
        res.set_scale(scale);
        Ok(res)
    }

    /// 方形扩散粒子同时存在的上限
    const MAX_PARTICLES: usize = 20;
    const MAX_HIT_FX_PARTICLES: usize = 65536;

    pub fn emit_at(&mut self, pt: Vec2, rotation: f32, color: Color) {
        self.emitter.config.initial_rotation = rotation;
        self.emitter.config.base_color = color;
        // 打击特效（序列帧）最多同时存在65536个
        if self.emitter.particle_count() < Self::MAX_HIT_FX_PARTICLES {
            self.emitter.emit(pt, 1);
        }
        // 方形扩散粒子：最多同时存在20个Note的粒子效果
        if !self.hide_particles && self.emitter_square.particle_count() < Self::MAX_PARTICLES {
            self.emitter_square.config.base_color = color;
            self.emitter_square.emit(pt, 4);
        }
    }

    pub fn draw(&mut self, dt: f32) {
        self.emitter.draw(vec2(0., 0.), dt);
        self.emitter_square.draw(vec2(0., 0.), dt);
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.emitter.config.size = self.scale * scale / 5.;
        self.emitter_square.config.size = self.scale * scale / 44.;
    }
}

type NoteBufferMap = Vec<(i8, Texture2D, Vec<(Vec<Vertex>, Vec<u16>)>)>;

#[derive(Default)]
pub struct NoteBuffer(NoteBufferMap);

impl NoteBuffer {
    pub fn push(&mut self, order: i8, texture: Texture2D, vertices: [Vertex; 4]) {
        let texture_id = texture.raw_miniquad_id();
        let index = self
            .0
            .iter()
            .position(|(existing_order, existing, _)| *existing_order == order && existing.raw_miniquad_id() == texture_id);
        let index = index.unwrap_or_else(|| {
            self.0.push((order, texture, Vec::new()));
            self.0.len() - 1
        });
        let meshes = &mut self.0[index].2;
        if meshes.last().is_none_or(|it| it.0.len() + 4 > MAX_SIZE * 4) {
            meshes.push(Default::default());
        }
        let mesh = meshes.last_mut().unwrap();
        let i = mesh.0.len() as u16;
        mesh.0.extend_from_slice(&vertices);
        mesh.1.extend_from_slice(&[i, i + 1, i + 2, i, i + 2, i + 3]);
    }

    pub fn draw_all(&mut self) {
        let mut gl = unsafe { get_internal_gl() };
        gl.flush();
        let gl = gl.quad_gl;
        gl.draw_mode(DrawMode::Triangles);
        self.0.sort_by_key(|(order, _, _)| *order);
        for (_, texture, meshes) in std::mem::take(&mut self.0).into_iter() {
            gl.texture(Some(&texture));
            for mesh in meshes {
                gl.geometry(&mesh.0, &mesh.1);
            }
        }
    }
}

pub type SfxMap = HashMap<String, Sfx>;

pub struct Resource {
    pub config: Config,
    pub info: ChartInfo,
    pub aspect_ratio: f32,
    pub dpi: u32,
    pub last_vp: (i32, i32, i32, i32),
    pub note_width: f32,

    pub time: f64,

    pub alpha: f32,
    pub judge_line_color: Color,

    pub camera: Camera2D,

    pub background: SafeTexture,
    pub illustration: SafeTexture,
    pub dynamic_bg: Option<DynamicBackground>,
    pub realtime_bg: Option<RealtimePlaylist>,
    pub icons: [SafeTexture; 8],
    pub mod_icons: [SafeTexture; 7],
    pub res_pack: ResourcePack,
    pub player: SafeTexture,
    pub icon_back: SafeTexture,
    pub icon_retry: SafeTexture,
    pub icon_resume: SafeTexture,
    pub icon_proceed: SafeTexture,

    pub emitter: ParticleEmitter,

    pub audio: AudioManager,
    pub music: AudioClip,
    pub track_length: f64,
    pub sfx_click: Sfx,
    pub sfx_drag: Sfx,
    pub sfx_flick: Sfx,

    pub extra_sfxs: SfxMap,

    /// 定点音频（media）用音乐通道播放，索引与 chart.extra.media 对应
    pub media_musics: Vec<Option<Music>>,

    pub chart_target: Option<MSRenderTarget>,
    pub no_effect: bool,

    pub note_buffer: RefCell<NoteBuffer>,

    pub model_stack: Vec<Matrix>,
}

macro_rules! loads {
    ($($path:literal),*) => {
        [$(loads!(@detail $path)),*]
    };

    (@detail $path:literal) => {
        crate::theme::texture_from_image(&load_asset_image($path).await?).into()
    };
}

// 安全保证：rayon 并行更新阶段只只读访问 Resource，
// 不访问 emitter（粒子发射分离到串行阶段）和 note_buffer（仅渲染时使用）。
unsafe impl Sync for Resource {}

impl Resource {
    pub async fn load_icons() -> Result<[SafeTexture; 8]> {
        Ok(loads![
            "rank/F.png",
            "rank/C.png",
            "rank/B.png",
            "rank/A.png",
            "rank/S.png",
            "rank/V.png",
            "rank/FC.png",
            "rank/phi.png"
        ])
    }
    pub async fn load_mod_icons() -> Result<[SafeTexture; 7]> {
        // FLIP_X, FADE_OUT, FADE_IN, NIGHTCORE, RAINBOW, AUTOPLAY, NO_SHADER
        Ok(loads![
            "mod/flip_x.png",
            "mod/fade_out.png",
            "mod/fade_in.png",
            "mod/nightcore.png",
            "mod/rainbow.png",
            "mod/autoplay.png",
            "mod/no-shader.png"
        ])
    }

    pub async fn new(
        config: Config,
        info: ChartInfo,
        mut fs: Box<dyn FileSystem>,
        player: Option<SafeTexture>,
        background: SafeTexture,
        illustration: SafeTexture,
        mut dynamic_bg: Option<DynamicBackground>,
        realtime_bg: Option<RealtimePlaylist>,
        has_no_effect: bool,
    ) -> Result<Self> {
        macro_rules! load_tex {
            ($path:literal) => {
                SafeTexture::from(crate::theme::texture_from_image(&load_asset_image($path).await?))
            };
        }
        let res_pack = ResourcePack::from_path(config.res_pack_path.as_ref())
            .await
            .context("Failed to load resource pack")?;
        let camera = Camera2D {
            target: vec2(0., 0.),
            zoom: vec2(1., -config.aspect_ratio.unwrap_or(info.aspect_ratio)),
            ..Default::default()
        };

        let mut audio = create_audio_manger(&config)?;
        let music_bytes = fs.load_file(&info.music).await?;
        let music = AudioClip::new(music_bytes.clone())?;
        if let Some(dbg) = &mut dynamic_bg {
            if dbg.mode() == 2 {
                if let Ok(spectrum) = DynamicBackground::decode_audio(&music_bytes) {
                    dbg.set_audio(spectrum);
                }
            }
        }
        let track_length = TRACK_LENGTH_OVERRIDE.with(|o| o.borrow().unwrap_or_else(|| music.length()));
        let buffer_size = Some(BUFFER_SIZE);
        let sfx_click = audio.create_sfx(res_pack.sfx_click.clone(), buffer_size)?;
        let sfx_drag = audio.create_sfx(res_pack.sfx_drag.clone(), buffer_size)?;
        let sfx_flick = audio.create_sfx(res_pack.sfx_flick.clone(), buffer_size)?;

        let aspect_ratio = config.aspect_ratio.unwrap_or(info.aspect_ratio);
        let note_width = config.note_scale * NOTE_WIDTH_RATIO_BASE as f32;
        let note_scale = config.note_scale;

        let emitter = ParticleEmitter::new(&res_pack, note_scale, res_pack.info.hide_particles)?;

        let no_effect = config.disable_effect || has_no_effect;

        macroquad::window::gl_set_drawcall_buffer_capacity(MAX_SIZE * 4, MAX_SIZE * 6);
        Ok(Self {
            config,
            info,
            aspect_ratio,
            dpi: DPI_VALUE.load(std::sync::atomic::Ordering::SeqCst),
            last_vp: (0, 0, 0, 0),
            note_width,

            time: 0.,

            alpha: 1.,
            judge_line_color: res_pack.info.fx_perfect(),

            camera,

            background,
            illustration,
            dynamic_bg,
            realtime_bg,
            icons: Self::load_icons().await?,
            mod_icons: Self::load_mod_icons().await?,
            res_pack,
            player: if let Some(player) = player { player } else { load_tex!("player.jpg") },
            icon_back: load_tex!("back.png"),
            icon_retry: load_tex!("retry.png").with_mipmap(),
            icon_resume: load_tex!("resume.png"),
            icon_proceed: load_tex!("proceed.png").with_mipmap(),

            emitter,

            audio,
            music,
            track_length,
            sfx_click,
            sfx_drag,
            sfx_flick,
            extra_sfxs: SfxMap::new(),
            media_musics: Vec::new(),

            chart_target: None,
            no_effect,

            note_buffer: RefCell::new(NoteBuffer::default()),

            model_stack: vec![Matrix::identity()],
        })
    }

    pub fn create_sfx(&mut self, clip: AudioClip) -> Result<Sfx> {
        self.audio.create_sfx(clip, Some(BUFFER_SIZE))
    }

    pub fn emit_at_origin(&mut self, rotation: f32, color: Color) {
        if !self.config.particle {
            return;
        }
        let pt = self.world_to_screen(Point::default());
        self.emitter.emit_at(
            vec2(if self.config.flip_x() { -pt.x } else { pt.x }, -pt.y),
            if self.res_pack.info.hit_fx_rotate { rotation.to_radians() } else { 0. },
            color,
        );
    }

    pub fn update_size(&mut self, vp: (i32, i32, i32, i32)) -> bool {
        if self.last_vp == vp {
            return false;
        }
        self.last_vp = vp;
        if !self.no_effect || self.config.sample_count != 1 {
            self.chart_target = Some(MSRenderTarget::new((vp.2 as u32, vp.3 as u32), self.config.sample_count));
        }
        fn viewport(aspect_ratio: f32, (x, y, w, h): (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
            let w = w as f32;
            let h = h as f32;
            let (rw, rh) = {
                let ew = h * aspect_ratio;
                if ew > w {
                    let eh = w / aspect_ratio;
                    (w, eh)
                } else {
                    (ew, h)
                }
            };
            (x + ((w - rw) / 2.).round() as i32, y + ((h - rh) / 2.).round() as i32, rw as i32, rh as i32)
        }
        let aspect_ratio = self.config.aspect_ratio.unwrap_or(self.info.aspect_ratio);
        if self.info.force_aspect_ratio {
            self.aspect_ratio = aspect_ratio;
            self.camera.viewport = Some(viewport(aspect_ratio, vp));
        } else {
            self.aspect_ratio = aspect_ratio.min(vp.2 as f32 / vp.3 as f32);
            self.camera.zoom.y = -self.aspect_ratio;
            self.camera.viewport = Some(viewport(self.aspect_ratio, vp));
        };
        true
    }

    pub fn world_to_screen(&self, pt: Point) -> Point {
        self.model_stack.last().unwrap().transform_point(&pt)
    }

    pub fn screen_to_world(&self, pt: Point) -> Point {
        self.model_stack.last().unwrap().try_inverse().unwrap().transform_point(&pt)
    }

    #[inline]
    pub fn with_model(&mut self, model: Matrix, f: impl FnOnce(&mut Self)) {
        let model = self.model_stack.last().unwrap() * model;
        self.model_stack.push(model);
        f(self);
        self.model_stack.pop();
    }

    #[inline]
    pub fn apply_model(&mut self, f: impl FnOnce(&mut Self)) {
        self.apply_model_of(&self.model_stack.last().unwrap().clone(), f);
    }

    #[inline]
    pub fn apply_model_of(&mut self, mat: &Matrix, f: impl FnOnce(&mut Self)) {
        let transform = nalgebra_to_glm(mat);
        unsafe { get_internal_gl() }.quad_gl.push_model_matrix(transform);
        f(self);
        unsafe { get_internal_gl() }.quad_gl.pop_model_matrix();
    }
}
