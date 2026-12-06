//! This is from https://raw.githubusercontent.com/not-fl3/macroquad/master/particles/src/lib.rs
//! We can't use macroquad-particles directly, since it implicitly depends on quad-snd (which is
//! obviously a mistake) and that conflicts with kira.

//! Edits:
//! 1. nanoserde related parts are removed for simplicity's sake.
//! 2. apply_viewport
//! 3. clippy
//! 4. time can be customized by input argument
//! 5. Remove EmittersCache

use macroquad::prelude::*;
use macroquad::window::miniquad::*;
use miniquad::RenderPass as MiniquadRenderPass;

// Compatibility helpers for the old immediate resource constructors. These
// still create resources through Miniquad's selected backend, including Vulkan.
struct Buffer;
impl Buffer {
    fn immutable<T>(ctx: &mut Context, kind: BufferType, data: &[T]) -> BufferId {
        ctx.new_buffer(kind, BufferUsage::Immutable, BufferSource::slice(data))
    }
    fn stream(ctx: &mut Context, kind: BufferType, size: usize) -> BufferId {
        ctx.new_buffer(kind, BufferUsage::Stream, BufferSource::empty::<u8>(size))
    }
}

struct Texture;
impl Texture {
    fn new_render_texture(ctx: &mut Context, params: TextureParams) -> TextureId {
        ctx.new_render_texture(params)
    }
    fn from_rgba8(ctx: &mut Context, width: u16, height: u16, bytes: &[u8]) -> TextureId {
        ctx.new_texture_from_rgba8(width, height, bytes)
    }
}

struct Shader;
impl Shader {
    fn new(ctx: &mut Context, vertex: &str, fragment: &str, meta: ShaderMeta) -> ShaderId {
        ctx.new_shader(ShaderSource::Glsl { vertex, fragment }, meta)
            .expect("particle shader compilation failed")
    }
}

trait BufferCompat {
    fn update<T>(&self, ctx: &mut Context, data: &[T]);
    fn size(&self) -> usize;
}
impl BufferCompat for BufferId {
    fn update<T>(&self, ctx: &mut Context, data: &[T]) {
        ctx.buffer_update(*self, BufferSource::slice(data));
    }
    fn size(&self) -> usize {
        unsafe { get_internal_gl() }.quad_context.buffer_size(*self)
    }
}

trait TextureCompat {
    fn set_filter(&self, ctx: &mut Context, filter: FilterMode);
}
impl TextureCompat for TextureId {
    fn set_filter(&self, ctx: &mut Context, filter: FilterMode) {
        ctx.texture_set_filter(*self, filter, MipmapFilterMode::None);
    }
}

trait RenderPassCompat {
    fn new(ctx: &mut Context, color: TextureId, depth: Option<TextureId>) -> Self;
    fn texture(&self, ctx: &mut Context) -> TextureId;
}
impl RenderPassCompat for MiniquadRenderPass {
    fn new(ctx: &mut Context, color: TextureId, depth: Option<TextureId>) -> Self {
        ctx.new_render_pass(color, depth)
    }
    fn texture(&self, ctx: &mut Context) -> TextureId {
        ctx.render_pass_color_attachments(*self)[0]
    }
}

trait PipelineCompat {
    fn with_params(ctx: &mut Context, layouts: &[BufferLayout], attributes: &[VertexAttribute], shader: ShaderId, params: PipelineParams) -> Self;
    fn set_blend(&self, ctx: &mut Context, blend: Option<BlendState>);
}
impl PipelineCompat for Pipeline {
    fn with_params(ctx: &mut Context, layouts: &[BufferLayout], attributes: &[VertexAttribute], shader: ShaderId, params: PipelineParams) -> Self {
        ctx.new_pipeline(layouts, attributes, shader, params)
    }
    fn set_blend(&self, _ctx: &mut Context, _blend: Option<BlendState>) {
        // Pipeline state is immutable in the current Miniquad API.
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interpolation {
    Linear,
    Bezier,
}

#[derive(Debug, Clone)]
pub struct Curve {
    /// Key points for building a curve
    pub points: Vec<(f32, f32)>,
    /// The way middle points is interpolated during building a curve
    /// Only Linear is implemented now
    pub interpolation: Interpolation,
    /// Interpolation steps used to build the curve from the key points
    pub resolution: usize,
}

impl Curve {
    fn batch(&self) -> BatchedCurve {
        if self.interpolation == Interpolation::Bezier {
            unimplemented!()
        }

        let step_f32 = 1.0 / self.resolution as f32;
        let mut x = 0.0;
        let mut points = Vec::with_capacity(self.resolution);

        for curve_part in self.points.windows(2) {
            let start = curve_part[0];
            let end = curve_part[1];

            while x <= end.0 {
                let t = (x - start.0) / (end.0 - start.0);
                let point = start.1 + (end.1 - start.1) * t;
                points.push(point);
                x += step_f32;
            }
        }

        BatchedCurve { points }
    }
}

#[derive(Debug, Clone)]
pub struct BatchedCurve {
    pub points: Vec<f32>,
}

impl BatchedCurve {
    fn get(&self, t: f32) -> f32 {
        let t_scaled = t * self.points.len() as f32;
        let previous_ix = (t_scaled as usize).min(self.points.len() - 1);
        let next_ix = (previous_ix + 1).min(self.points.len() - 1);
        let previous = self.points[previous_ix];
        let next = self.points[next_ix];

        previous + (next - previous) * (t_scaled - previous_ix as f32)
    }
}
impl Default for Curve {
    fn default() -> Curve {
        Curve {
            points: vec![],
            interpolation: Interpolation::Linear,
            resolution: 20,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub enum EmissionShape {
    Point,
    Rect { width: f32, height: f32 },
    Sphere { radius: f32 },
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub struct ColorCurve {
    pub start: Color,
    pub mid: Color,
    pub end: Color,
}

impl Default for ColorCurve {
    fn default() -> ColorCurve {
        ColorCurve {
            start: WHITE,
            mid: WHITE,
            end: WHITE,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmitterConfig {
    /// If false - particles spawns at position supplied to .draw(), but afterwards lives in current camera coordinate system.
    /// If false particles use coordinate system originated to the emitter draw position
    pub local_coords: bool,
    /// Particles will be emitted inside that region.
    pub emission_shape: EmissionShape,
    /// If true only one emission cycle occurs. May be re-emitted by .emit() call.
    pub one_shot: bool,
    /// Lifespan of individual particle.
    pub lifetime: f32,
    /// Particle lifetime randomness ratio.
    /// Each particle will spawned with "lifetime = lifetime - lifetime * rand::gen_range(0.0, lifetime_randomness)".
    pub lifetime_randomness: f32,
    /// 0..1 value, how rapidly particles in emission cycle are emitted.
    /// With 0 particles will be emitted with equal gap.
    /// With 1 all the particles will be emitted at the beginning of the cycle.
    pub explosiveness: f32,
    /// Amount of particles emitted in one emission cycle.
    pub amount: u32,
    /// Shape of each individual particle mesh.
    pub shape: ParticleShape,
    /// Particles are emitting when "emitting" is true.
    /// If its a "one-shot" emitter, emitting will switch to false after active emission cycle.
    pub emitting: bool,
    /// Unit vector specifying emission direction.
    pub initial_direction: Vec2,
    /// Angle from 0 to "2 * Pi" for random fluctuation for direction vector.
    pub initial_direction_spread: f32,
    /// Initial speed for each emitted particle.
    /// Direction of the initial speed vector is affected by "direction" and "spread"
    pub initial_velocity: f32,
    /// Initial velocity randomness ratio.
    /// Each particle will spawned with "initial_velocity = initial_velocity - initial_velocity * rand::gen_range(0.0, initial_velocity_randomness)".
    pub initial_velocity_randomness: f32,
    /// Velocity acceleration applied to each particle in the direction of motion.
    pub linear_accel: f32,

    // Initial rotation for each emitted particle.
    pub initial_rotation: f32,
    /// Initial rotation randomness.
    /// Each particle will spawned with "initial_rotation = initial_rotation - initial_rotation * rand::gen_range(0.0, initial_rotation_randomness)".
    pub initial_rotation_randomness: f32,
    // Initial rotational speed
    pub initial_angular_velocity: f32,
    /// Initial angular velocity randomness.
    /// Each particle will spawned with "initial_angular_velocity = initial_angular_velocity - initial_angular_velocity * rand::gen_range(0.0, initial_angular_velocity_randomness)".
    pub initial_angular_velocity_randomness: f32,
    /// Angular velocity acceleration applied to each particle .
    pub angular_accel: f32,
    /// Angluar velocity damping
    /// Each frame angular velocity will be transformed "angular_velocity *= (1.0 - angular_damping)".
    pub angular_damping: f32,
    /// Each particle is a "size x size" square.
    pub size: f32,
    /// Each particle will spawned with "size = size - size * rand::gen_range(0.0, size_randomness)".
    pub size_randomness: f32,
    /// If curve is present in each moment of particle lifetime size would be multiplied by the value from the curve
    pub size_curve: Option<Curve>,

    /// Particles rendering mode.
    pub blend_mode: BlendMode,

    pub base_color: Color,
    /// How particles should change base color along the lifetime.
    pub colors_curve: ColorCurve,

    /// Gravity applied to each individual particle.
    pub gravity: Vec2,

    /// Particle texture. If none particles going to be white squares.
    pub texture: Option<Texture2D>,

    /// For animated texture specify spritesheet layout.
    /// If none the whole texture will be used.
    pub atlas: Option<AtlasConfig>,

    /// Custom material used to shade each particle.
    pub material: Option<ParticleMaterial>,

    /// If none particles will be rendered directly to the screen.
    /// If not none all the particles will be rendered to a rectangle and than this rectangle
    /// will be rendered to the screen.
    /// This will allows some effects affecting particles as a whole.
    /// NOTE: this is not really implemented and now Some will just make hardcoded downscaling
    pub post_processing: Option<PostProcessing>,
    /// If true, particle updates (position/color/UV) are done in vertex shader based on birth time. CPU only handles emit.
    pub gpu_driven: bool,
}

impl EmissionShape {
    fn gen_random_point(&self) -> Vec2 {
        match self {
            EmissionShape::Point => vec2(0., 0.),
            EmissionShape::Rect { width, height } => vec2(rand::gen_range(-width / 2., width / 2.0), rand::gen_range(-height / 2., height / 2.0)),
            EmissionShape::Sphere { radius } => {
                let ro = rand::gen_range(0., radius * radius).sqrt();
                let phi = rand::gen_range(0., std::f32::consts::PI * 2.);

                macroquad::math::polar_to_cartesian(ro, phi)
            }
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PostProcessing;

#[derive(Clone, Debug, PartialEq)]
pub enum ParticleShape {
    Rectangle { aspect_ratio: f32 },
    Circle { subdivisions: u32 },
    CustomMesh { vertices: Vec<f32>, indices: Vec<u16> },
}

impl ParticleShape {
    fn build_bindings(&self, ctx: &mut miniquad::Context, positions_vertex_buffer: BufferId, texture: Option<Texture2D>) -> Bindings {
        let (geometry_vertex_buffer, index_buffer) = match self {
            ParticleShape::Rectangle { aspect_ratio } => {
                #[rustfmt::skip]
                let vertices: &[f32] = &[
                    // positions          uv          colors
                    -1.0 * aspect_ratio, -1.0, 0.0,   0.0, 0.0,  1.0, 1.0, 1.0, 1.0,
                     1.0 * aspect_ratio, -1.0, 0.0,   1.0, 0.0,  1.0, 1.0, 1.0, 1.0,
                     1.0 * aspect_ratio,  1.0, 0.0,   1.0, 1.0,  1.0, 1.0, 1.0, 1.0,
                    -1.0 * aspect_ratio,  1.0, 0.0,   0.0, 1.0,  1.0, 1.0, 1.0, 1.0,
                ];

                let vertex_buffer = Buffer::immutable(ctx, BufferType::VertexBuffer, vertices);

                #[rustfmt::skip]
                let indices: &[u16] = &[
                    0, 1, 2, 0, 2, 3
                ];
                let index_buffer = Buffer::immutable(ctx, BufferType::IndexBuffer, indices);

                (vertex_buffer, index_buffer)
            }
            ParticleShape::Circle { subdivisions } => {
                let mut vertices = Vec::<f32>::new();
                let mut indices = Vec::<u16>::new();

                let rot = 0.0;
                vertices.extend_from_slice(&[0., 0., 0., 0., 0., 1.0, 1.0, 1.0, 1.0]);
                for i in 0..subdivisions + 1 {
                    let rx = (i as f32 / *subdivisions as f32 * std::f32::consts::PI * 2. + rot).cos();
                    let ry = (i as f32 / *subdivisions as f32 * std::f32::consts::PI * 2. + rot).sin();
                    vertices.extend_from_slice(&[rx, ry, 0., rx, ry, 1., 1., 1., 1.]);

                    if i != *subdivisions {
                        indices.extend_from_slice(&[0, i as u16 + 1, i as u16 + 2]);
                    }
                }

                let vertex_buffer = Buffer::immutable(ctx, BufferType::VertexBuffer, &vertices);
                let index_buffer = Buffer::immutable(ctx, BufferType::IndexBuffer, &indices);
                (vertex_buffer, index_buffer)
            }
            ParticleShape::CustomMesh { vertices, indices } => {
                let vertex_buffer = Buffer::immutable(ctx, BufferType::VertexBuffer, vertices);
                let index_buffer = Buffer::immutable(ctx, BufferType::IndexBuffer, indices);
                (vertex_buffer, index_buffer)
            }
        };

        Bindings {
            vertex_buffers: vec![geometry_vertex_buffer, positions_vertex_buffer],
            index_buffer,
            images: vec![texture.map_or_else(|| Texture::from_rgba8(ctx, 1, 1, &[255, 255, 255, 255]), |texture| texture.raw_miniquad_id())],
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParticleMaterial {
    vertex: String,
    fragment: String,
}

impl ParticleMaterial {
    pub fn new(vertex: &str, fragment: &str) -> ParticleMaterial {
        ParticleMaterial {
            vertex: vertex.to_owned(),
            fragment: fragment.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendMode {
    /// Colors of overlapped particles will be blended by alpha channel.
    Alpha,
    /// Colors of overlapped particles will be added to each other.
    Additive,
}

impl BlendMode {
    fn blend_state(&self) -> BlendState {
        match self {
            BlendMode::Alpha => {
                BlendState::new(Equation::Add, BlendFactor::Value(BlendValue::SourceAlpha), BlendFactor::OneMinusValue(BlendValue::SourceAlpha))
            }
            BlendMode::Additive => BlendState::new(Equation::Add, BlendFactor::Value(BlendValue::SourceAlpha), BlendFactor::One),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AtlasConfig {
    n: u16,
    m: u16,
    start_index: u16,
    end_index: u16,
}

impl AtlasConfig {
    pub fn new<T: std::ops::RangeBounds<u16>>(n: u16, m: u16, range: T) -> AtlasConfig {
        let start_index = match range.start_bound() {
            std::ops::Bound::Unbounded => 0,
            std::ops::Bound::Included(i) => *i,
            std::ops::Bound::Excluded(i) => i + 1,
        };
        let end_index = match range.end_bound() {
            std::ops::Bound::Unbounded => n * m,
            std::ops::Bound::Included(i) => i - 1,
            std::ops::Bound::Excluded(i) => *i,
        };

        AtlasConfig {
            n,
            m,
            start_index,
            end_index,
        }
    }
}

impl Default for EmitterConfig {
    fn default() -> EmitterConfig {
        EmitterConfig {
            local_coords: false,
            emission_shape: EmissionShape::Point,
            one_shot: false,
            lifetime: 1.0,
            lifetime_randomness: 0.0,
            amount: 8,
            shape: ParticleShape::Rectangle { aspect_ratio: 1.0 },
            explosiveness: 0.0,
            emitting: true,
            initial_direction: vec2(0., -1.),
            initial_direction_spread: 0.,
            initial_velocity: 50.0,
            initial_velocity_randomness: 0.0,
            linear_accel: 0.0,
            initial_rotation: 0.0,
            initial_rotation_randomness: 0.0,
            initial_angular_velocity: 0.0,
            initial_angular_velocity_randomness: 0.0,
            angular_accel: 0.0,
            angular_damping: 0.0,
            size: 10.0,
            size_randomness: 0.0,
            size_curve: None,
            blend_mode: BlendMode::Alpha,
            base_color: WHITE,
            colors_curve: ColorCurve::default(),
            gravity: vec2(0.0, 0.0),
            texture: None,
            atlas: None,
            material: None,
            post_processing: None,
            gpu_driven: false,
        }
    }
}

#[repr(C)]
struct GpuParticle {
    pos: Vec4,
    uv: Vec4,
    data: Vec4,
    color: Vec4,
}

struct CpuParticle {
    velocity: Vec2,
    angular_velocity: f32,
    lived: f32,
    lifetime: f32,
    frame: u16,
    initial_size: f32,
    color: Color,
}

pub struct Emitter {
    pipeline: Pipeline,
    bindings: Bindings,
    post_processing_pass: MiniquadRenderPass,
    post_processing_pipeline: Pipeline,
    post_processing_bindings: Bindings,

    gpu_particles: Vec<GpuParticle>,
    cpu_counterpart: Vec<CpuParticle>,

    last_emit_time: f32,
    time_passed: f32,

    particles_spawned: u64,
    position: Vec2,

    batched_size_curve: Option<BatchedCurve>,

    blend_mode: BlendMode,
    mesh_dirty: bool,
    current_time: f32,
    buffer_dirty: bool,

    pub config: EmitterConfig,
}

impl Emitter {
    const MAX_PARTICLES: usize = 12000;
    const GPU_DRIVEN_MAX_PARTICLES: usize = 512;

    pub fn new(config: EmitterConfig) -> Emitter {
        let InternalGlContext { quad_context: ctx, .. } = unsafe { get_internal_gl() };

        // empty, dynamic instance-data vertex buffer
        let positions_vertex_buffer = Buffer::stream(ctx, BufferType::VertexBuffer, Self::MAX_PARTICLES * std::mem::size_of::<GpuParticle>());

        let bindings = config.shape.build_bindings(ctx, positions_vertex_buffer, config.texture.clone());

        let (vertex, fragment) = config
            .material
            .as_ref()
            .map_or_else(|| (shader::VERTEX, shader::FRAGMENT), |material| (&material.vertex, &material.fragment));

        let shader = {
            use macroquad::material::shaders::{preprocess_shader, PreprocessorConfig};

            let config = PreprocessorConfig {
                includes: vec![("particles.glsl".to_string(), include_str!("particles.glsl").to_owned())],
            };

            let vertex = preprocess_shader(vertex, &config);
            let fragment = preprocess_shader(fragment, &config);

            Shader::new(ctx, &vertex, &fragment, shader::meta())
        };

        let blend_mode = config.blend_mode.blend_state();
        let pipeline = Pipeline::with_params(
            ctx,
            &[
                BufferLayout::default(),
                BufferLayout {
                    step_func: VertexStep::PerInstance,
                    ..Default::default()
                },
            ],
            &[
                VertexAttribute::with_buffer("in_attr_pos", VertexFormat::Float3, 0),
                VertexAttribute::with_buffer("in_attr_uv", VertexFormat::Float2, 0),
                VertexAttribute::with_buffer("in_attr_color", VertexFormat::Float4, 0),
                VertexAttribute::with_buffer("in_attr_inst_pos", VertexFormat::Float4, 1),
                VertexAttribute::with_buffer("in_attr_inst_uv", VertexFormat::Float4, 1),
                VertexAttribute::with_buffer("in_attr_inst_data", VertexFormat::Float4, 1),
                VertexAttribute::with_buffer("in_attr_inst_color", VertexFormat::Float4, 1),
            ],
            shader,
            PipelineParams {
                color_blend: Some(blend_mode),
                alpha_blend: Some(BlendState::new(Equation::Add, BlendFactor::Zero, BlendFactor::One)),
                ..Default::default()
            },
        );

        let post_processing_shader =
            Shader::new(ctx, post_processing_shader::VERTEX, post_processing_shader::FRAGMENT, post_processing_shader::meta());

        let post_processing_pipeline = Pipeline::with_params(
            ctx,
            &[BufferLayout::default(), BufferLayout::default()],
            &[
                VertexAttribute::with_buffer("pos", VertexFormat::Float2, 0),
                VertexAttribute::with_buffer("uv", VertexFormat::Float2, 0),
            ],
            post_processing_shader,
            PipelineParams {
                color_blend: Some(BlendState::new(
                    Equation::Add,
                    BlendFactor::Value(BlendValue::SourceAlpha),
                    BlendFactor::OneMinusValue(BlendValue::SourceAlpha),
                )),
                ..Default::default()
            },
        );
        let post_processing_pass = {
            let color_img = Texture::new_render_texture(
                ctx,
                TextureParams {
                    width: 320,
                    height: 200,
                    format: TextureFormat::RGBA8,
                    ..Default::default()
                },
            );
            color_img.set_filter(ctx, FilterMode::Nearest);

            MiniquadRenderPass::new(ctx, color_img, None)
        };

        let post_processing_bindings = {
            #[rustfmt::skip]
            let vertices: &[f32] = &[
                // positions   uv
                -1.0, -1.0,    0.0, 0.0,
                 1.0, -1.0,    1.0, 0.0,
                 1.0,  1.0,    1.0, 1.0,
                -1.0,  1.0,    0.0, 1.0,
            ];

            let vertex_buffer = Buffer::immutable(ctx, BufferType::VertexBuffer, vertices);

            #[rustfmt::skip]
            let indices: &[u16] = &[
                0, 1, 2, 0, 2, 3
            ];
            let index_buffer = Buffer::immutable(ctx, BufferType::IndexBuffer, indices);
            Bindings {
                vertex_buffers: vec![vertex_buffer],
                index_buffer,
                images: vec![post_processing_pass.texture(ctx)],
            }
        };

        Emitter {
            blend_mode: config.blend_mode,
            batched_size_curve: config.size_curve.as_ref().map(|curve| curve.batch()),
            post_processing_pass,
            post_processing_pipeline,
            post_processing_bindings,
            config,
            pipeline,
            bindings,
            position: vec2(0.0, 0.0),
            gpu_particles: Vec::with_capacity(Self::MAX_PARTICLES),
            cpu_counterpart: Vec::with_capacity(Self::MAX_PARTICLES),
            particles_spawned: 0,
            last_emit_time: 0.0,
            time_passed: 0.0,
            mesh_dirty: false,
            current_time: 0.0,
            buffer_dirty: false,
        }
    }

    pub fn rebuild_size_curve(&mut self) {
        self.batched_size_curve = self.config.size_curve.as_ref().map(|curve| curve.batch());
    }

    pub fn update_particle_mesh(&mut self) {
        self.mesh_dirty = true;
    }

    fn emit_particle(&mut self, offset: Vec2) {
        if self.gpu_particles.len() >= Self::MAX_PARTICLES {
            return;
        }
        let offset = offset + self.config.emission_shape.gen_random_point();

        fn random_initial_vector(dir: Vec2, spread: f32, velocity: f32) -> Vec2 {
            let angle = rand::gen_range(-spread / 2.0, spread / 2.0);
            let quat = glam::Quat::from_rotation_z(angle);
            let dir = quat * vec3(dir.x, dir.y, 0.0);
            let res = dir * velocity;
            vec2(res.x, res.y)
        }

        let r = self.config.size - self.config.size * rand::gen_range(0.0, self.config.size_randomness);
        let rotation = self.config.initial_rotation - self.config.initial_rotation * rand::gen_range(0.0, self.config.initial_rotation_randomness);
        let velocity = random_initial_vector(
            vec2(self.config.initial_direction.x, self.config.initial_direction.y),
            self.config.initial_direction_spread,
            self.config.initial_velocity - self.config.initial_velocity * rand::gen_range(0.0, self.config.initial_velocity_randomness),
        );
        let lifetime = self.config.lifetime - self.config.lifetime * rand::gen_range(0.0, self.config.lifetime_randomness);
        let angular_velocity = self.config.initial_angular_velocity
            - self.config.initial_angular_velocity * rand::gen_range(0.0, self.config.initial_angular_velocity_randomness);

        let pos = if self.config.local_coords {
            vec4(offset.x, offset.y, rotation, r)
        } else {
            vec4(self.position.x + offset.x, self.position.y + offset.y, rotation, r)
        };

        let particle = if self.config.gpu_driven {
            // GPU-driven: data = (birth_time, lifetime, vel_x, vel_y), color = base_color
            GpuParticle {
                pos,
                uv: vec4(0.0, 0.0, 1.0, 1.0),
                data: vec4(self.current_time, lifetime, velocity.x, velocity.y),
                color: self.config.base_color.to_vec(),
            }
        } else {
            GpuParticle {
                pos,
                uv: vec4(1.0, 1.0, 0.0, 0.0),
                data: vec4(self.particles_spawned as f32, 0.0, 0.0, 0.0),
                color: self.config.colors_curve.start.to_vec(),
            }
        };

        self.particles_spawned += 1;
        self.gpu_particles.push(particle);
        self.buffer_dirty = true;
        self.cpu_counterpart.push(CpuParticle {
            velocity,
            angular_velocity,
            lived: 0.0,
            lifetime,
            frame: 0,
            initial_size: r,
            color: self.config.base_color,
        });
    }

    fn update(&mut self, ctx: &mut Context, dt: f32) {
        self.current_time += dt;
        if self.mesh_dirty {
            self.bindings = self
                .config
                .shape
                .build_bindings(ctx, self.bindings.vertex_buffers[1], self.config.texture.clone());
            self.mesh_dirty = false;
        }
        if self.config.emitting {
            self.time_passed += dt;

            let gap = (self.config.lifetime / self.config.amount as f32) * (1.0 - self.config.explosiveness);

            let spawn_amount = if gap < 0.001 {
                // to prevent division by 0 problems
                self.config.amount as usize
            } else {
                // how many particles fits into this delta time
                ((self.time_passed - self.last_emit_time) / gap) as usize
            };

            for _ in 0..spawn_amount {
                self.last_emit_time = self.time_passed;

                if self.particles_spawned < self.config.amount as u64 {
                    self.emit_particle(vec2(0.0, 0.0));
                }

                if self.gpu_particles.len() >= self.config.amount as usize {
                    break;
                }
            }
        }

        if self.config.one_shot && self.time_passed > self.config.lifetime {
            self.time_passed = 0.0;
            self.last_emit_time = 0.0;
            self.config.emitting = false;
        }

        if !self.config.gpu_driven {
            use rayon::prelude::*;
            self.gpu_particles
                .par_iter_mut()
                .zip(self.cpu_counterpart.par_iter_mut())
                .for_each(|(gpu, cpu)| {
                    // TODO: this is not quite the way to apply acceleration, this is not
                    // fps independent and just wrong
                    cpu.velocity += cpu.velocity * self.config.linear_accel * dt;
                    cpu.angular_velocity += cpu.angular_velocity * self.config.angular_accel * dt;
                    cpu.angular_velocity *= 1.0 - self.config.angular_damping;

                    gpu.color = {
                        let t = cpu.lived / cpu.lifetime;
                        if t < 0.5 {
                            let t = t * 2.;
                            self.config.colors_curve.start.to_vec() * (1.0 - t) + self.config.colors_curve.mid.to_vec() * t
                        } else {
                            let t = (t - 0.5) * 2.;
                            self.config.colors_curve.mid.to_vec() * (1.0 - t) + self.config.colors_curve.end.to_vec() * t
                        }
                    };
                    gpu.color *= cpu.color.to_vec();
                    gpu.pos += vec4(cpu.velocity.x, cpu.velocity.y, cpu.angular_velocity, 0.0) * dt;

                    gpu.pos.w = cpu.initial_size * self.batched_size_curve.as_ref().map_or(1.0, |curve| curve.get(cpu.lived / cpu.lifetime));

                    if cpu.lifetime != 0.0 {
                        gpu.data.y = cpu.lived / cpu.lifetime;
                    }

                    cpu.lived += dt;
                    cpu.velocity += self.config.gravity * dt;

                    if let Some(atlas) = &self.config.atlas {
                        if cpu.lifetime != 0.0 {
                            cpu.frame = (cpu.lived / cpu.lifetime * (atlas.end_index - atlas.start_index) as f32) as u16 + atlas.start_index;
                        }

                        let x = cpu.frame % atlas.n;
                        let y = cpu.frame / atlas.n;

                        gpu.uv = vec4(x as f32 / atlas.n as f32, y as f32 / atlas.m as f32, 1.0 / atlas.n as f32, 1.0 / atlas.m as f32);
                    } else {
                        gpu.uv = vec4(0.0, 0.0, 1.0, 1.0);
                    }
                });
        }

        if self.config.gpu_driven {
            // CPU only does death collection (retain compare), no physics/color/UV update
            // 并行收集死亡粒子索引，然后批量移除
            use rayon::prelude::*;
            let current_time = self.current_time;
            let mut dead: Vec<usize> = (0..self.gpu_particles.len())
                .into_par_iter()
                .filter(|&i| current_time - self.gpu_particles[i].data.x >= self.gpu_particles[i].data.y)
                .collect();
            // 按索引从大到小排序，确保 swap_remove 不影响未处理索引
            dead.sort_unstable_by(|a, b| b.cmp(a));
            if !dead.is_empty() {
                for i in dead {
                    self.gpu_particles.swap_remove(i);
                    self.cpu_counterpart.swap_remove(i);
                }
                self.buffer_dirty = true;
            }
            // GPU-driven 模式下粒子初始数据生命周期内不变，仅发射/死亡时更新缓冲
            if self.buffer_dirty {
                self.bindings.vertex_buffers[1].update(ctx, &self.gpu_particles[..]);
                self.buffer_dirty = false;
            }
        } else {
            for i in (0..self.gpu_particles.len()).rev() {
                if self.cpu_counterpart[i].lived >= self.cpu_counterpart[i].lifetime || self.cpu_counterpart[i].lived > self.config.lifetime {
                    if self.cpu_counterpart[i].lived != self.cpu_counterpart[i].lifetime {
                        self.particles_spawned -= 1;
                    }
                    self.gpu_particles.swap_remove(i);
                    self.cpu_counterpart.swap_remove(i);
                }
            }
            self.bindings.vertex_buffers[1].update(ctx, &self.gpu_particles[..]);
        }
    }

    /// 当前活跃粒子数
    pub fn particle_count(&self) -> usize {
        self.gpu_particles.len()
    }

    /// Immediately emit N particles, ignoring "emitting" and "amount" params of EmitterConfig
    pub fn emit(&mut self, pos: Vec2, n: usize) {
        for _ in 0..n {
            self.emit_particle(pos);
            self.particles_spawned += 1;
        }
    }

    fn perform_render_pass(&mut self, quad_gl: &QuadGl, ctx: &mut Context) {
        ctx.apply_bindings(&self.bindings);
        let uniforms = shader::Uniforms {
            mvp: quad_gl.get_projection_matrix(),
            emitter_position: vec3(self.position.x, self.position.y, 0.0),
            local_coords: if self.config.local_coords { 1.0 } else { 0.0 },
            time: self.current_time,
            gpu_driven: if self.config.gpu_driven { 1.0 } else { 0.0 },
            color_start: self.config.colors_curve.start.to_vec(),
            color_mid: self.config.colors_curve.mid.to_vec(),
            color_end: self.config.colors_curve.end.to_vec(),
            atlas_n: self.config.atlas.as_ref().map_or(1.0, |a| a.n as f32),
            atlas_m: self.config.atlas.as_ref().map_or(1.0, |a| a.m as f32),
            atlas_start: self.config.atlas.as_ref().map_or(0.0, |a| a.start_index as f32),
            atlas_end: self.config.atlas.as_ref().map_or(1.0, |a| a.end_index as f32),
            gravity: self.config.gravity,
            linear_accel: self.config.linear_accel,
        };
        ctx.apply_uniforms(UniformsSource::table(&uniforms));

        ctx.draw(0, self.bindings.index_buffer.size() as i32 / std::mem::size_of::<u16>() as i32, self.gpu_particles.len() as i32);
    }

    pub fn setup_render_pass(&mut self, quad_gl: &QuadGl, ctx: &mut Context) {
        if self.config.blend_mode != self.blend_mode {
            self.pipeline.set_blend(ctx, Some(self.config.blend_mode.blend_state()));
            self.blend_mode = self.config.blend_mode;
        }

        if self.config.post_processing.is_none() {
            let pass = quad_gl.get_active_render_pass();
            if let Some(pass) = pass {
                ctx.begin_pass(Some(pass), PassAction::Nothing);
            } else {
                ctx.begin_default_pass(PassAction::Nothing);
            }
        } else {
            ctx.begin_pass(Some(self.post_processing_pass), PassAction::clear_color(0.0, 0.0, 0.0, 0.0));
        };

        ctx.apply_pipeline(&self.pipeline);
        // This is made
        let (x, y, w, h) = quad_gl.get_viewport();
        ctx.apply_viewport(x, y, w, h);
    }

    pub fn end_render_pass(&mut self, quad_gl: &QuadGl, ctx: &mut Context) {
        ctx.end_render_pass();

        if self.config.post_processing.is_some() {
            let pass = quad_gl.get_active_render_pass();
            if let Some(pass) = pass {
                ctx.begin_pass(Some(pass), PassAction::Nothing);
            } else {
                ctx.begin_default_pass(PassAction::Nothing);
            }

            ctx.apply_pipeline(&self.post_processing_pipeline);
            let (x, y, w, h) = quad_gl.get_viewport();
            ctx.apply_viewport(x, y, w, h);

            ctx.apply_bindings(&self.post_processing_bindings);

            ctx.draw(0, 6, 1);

            ctx.end_render_pass();
        }
    }

    pub fn draw(&mut self, pos: Vec2, dt: f32) {
        // Keep the simulation clock moving, but avoid flushing the whole
        // renderer and opening a native pass for idle emitters.
        if self.gpu_particles.is_empty() && !self.config.emitting {
            self.current_time += dt;
            return;
        }

        let mut gl = unsafe { get_internal_gl() };

        gl.flush();

        let InternalGlContext { quad_context: ctx, quad_gl } = gl;

        self.position = pos;

        self.update(ctx, dt);

        self.setup_render_pass(quad_gl, ctx);
        self.perform_render_pass(quad_gl, ctx);
        self.end_render_pass(quad_gl, ctx);
    }
}

mod shader {
    use super::*;

    pub const VERTEX: &str = r#"#version 100
    #define DEF_VERTEX_ATTRIBUTES
    #include "particles.glsl"

    varying lowp vec2 texcoord;
    varying lowp vec4 color;

    void main() {
        if (_gpu_driven > 0.5) {
            float birth = in_attr_inst_data.x;
            float lifetime = in_attr_inst_data.y;
            float age = _time - birth;
            if (age >= lifetime || lifetime <= 0.0) {
                color = vec4(0.0);
                texcoord = vec2(0.0);
                gl_Position = vec4(0.0, 0.0, -1000.0, 1.0);
            } else {
                float t = age / lifetime;
                vec2 vel = in_attr_inst_data.zw;
                vec2 pos = in_attr_inst_pos.xy + vel * age + 0.5 * _gravity * age * age;
                if (length(vel) > 0.001) {
                    pos += normalize(vel) * _linear_accel * 0.5 * age * age;
                }
                float rotation = in_attr_inst_pos.z;
                float size = in_attr_inst_pos.w;
                // Color curve (match CPU logic)
                vec4 col;
                if (t < 0.5) {
                    col = mix(_color_start, _color_mid, t * 2.0);
                } else {
                    col = mix(_color_mid, _color_end, (t - 0.5) * 2.0);
                }
                color = col * in_attr_inst_color;
                // Atlas UV (floor version)
                float frame_count = _atlas_end - _atlas_start;
                float frame = floor(t * frame_count) + _atlas_start;
                if (frame >= _atlas_end) frame = _atlas_end - 1.0;
                float fx = mod(frame, _atlas_n);
                float fy = floor(frame / _atlas_n);
                texcoord = in_attr_uv * vec2(1.0 / _atlas_n, 1.0 / _atlas_m) + vec2(fx / _atlas_n, fy / _atlas_m);
                mat2 rot = rotate2d(rotation);
                vec4 transformed;
                if (_local_coords == 0.0) {
                    transformed = vec4(vec3(rot * in_attr_pos.xy, in_attr_pos.z) * size + vec3(pos, 0.0), 1.0);
                } else {
                    transformed = vec4(vec3(rot * in_attr_pos.xy, in_attr_pos.z) * size + vec3(pos, 0.0) + _emitter_position.xyz, 1.0);
                }
                gl_Position = _mvp * transformed;
            }
        } else {
            gl_Position = particle_transform_vertex();
            color = in_attr_inst_color;
            texcoord = particle_transform_uv();
        }
    }
    "#;

    pub const FRAGMENT: &str = r#"#version 100
    varying lowp vec2 texcoord;
    varying lowp vec4 color;

    uniform sampler2D texture;

    void main() {
        gl_FragColor = texture2D(texture, texcoord) * color;
    }
    "#;

    pub fn meta() -> ShaderMeta {
        ShaderMeta {
            images: vec!["texture".to_string()],
            uniforms: UniformBlockLayout {
                uniforms: vec![
                    UniformDesc::new("_mvp", UniformType::Mat4),
                    UniformDesc::new("_local_coords", UniformType::Float1),
                    UniformDesc::new("_emitter_position", UniformType::Float3),
                    UniformDesc::new("_time", UniformType::Float1),
                    UniformDesc::new("_gpu_driven", UniformType::Float1),
                    UniformDesc::new("_color_start", UniformType::Float4),
                    UniformDesc::new("_color_mid", UniformType::Float4),
                    UniformDesc::new("_color_end", UniformType::Float4),
                    UniformDesc::new("_atlas_n", UniformType::Float1),
                    UniformDesc::new("_atlas_m", UniformType::Float1),
                    UniformDesc::new("_atlas_start", UniformType::Float1),
                    UniformDesc::new("_atlas_end", UniformType::Float1),
                    UniformDesc::new("_gravity", UniformType::Float2),
                    UniformDesc::new("_linear_accel", UniformType::Float1),
                ],
            },
        }
    }

    #[repr(C)]
    pub struct Uniforms {
        pub mvp: Mat4,
        pub local_coords: f32,
        pub emitter_position: Vec3,
        pub time: f32,
        pub gpu_driven: f32,
        pub color_start: Vec4,
        pub color_mid: Vec4,
        pub color_end: Vec4,
        pub atlas_n: f32,
        pub atlas_m: f32,
        pub atlas_start: f32,
        pub atlas_end: f32,
        pub gravity: Vec2,
        pub linear_accel: f32,
    }
}

mod post_processing_shader {
    use super::*;

    pub const VERTEX: &str = r#"#version 100
    attribute vec2 pos;
    attribute vec2 uv;

    varying lowp vec2 texcoord;

    void main() {
        gl_Position = vec4(pos, 0, 1);
        texcoord = uv;
    }
    "#;

    pub const FRAGMENT: &str = r#"#version 100
    precision lowp float;

    varying vec2 texcoord;
    uniform sampler2D tex;

    void main() {
        gl_FragColor = texture2D(tex, texcoord);
    }
    "#;

    pub fn meta() -> ShaderMeta {
        ShaderMeta {
            images: vec!["tex".to_string()],
            uniforms: UniformBlockLayout { uniforms: vec![] },
        }
    }
}
