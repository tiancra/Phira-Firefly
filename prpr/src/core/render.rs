use macroquad::{
    camera::{set_camera, Camera2D},
    color::WHITE,
    prelude::{pop_camera_state, push_camera_state},
    texture::{draw_texture_ex, render_target_ex, DrawTextureParams, RenderTarget, RenderTargetParams},
    window::get_internal_gl,
};
use miniquad::gl::GLuint;

pub fn copy_fbo(_src: GLuint, _dst: GLuint, _dim: (u32, u32)) -> bool {
    false
}

pub fn internal_id(_target: RenderTarget) -> GLuint {
    0
}

pub struct MSRenderTarget {
    dim: (u32, u32),
    input: RenderTarget,
    output: [Option<RenderTarget>; 2],
}

impl MSRenderTarget {
    pub fn new(dim: (u32, u32), samples: u32) -> Self {
        let input = render_target_ex(
            dim.0,
            dim.1,
            RenderTargetParams {
                sample_count: samples as i32,
                ..Default::default()
            },
        );
        let first = render_target_ex(dim.0, dim.1, Default::default());
        // Allocate both ping-pong surfaces up front. The first shader frame
        // must not allocate a target and copy the chart while playback is live.
        let second = render_target_ex(dim.0, dim.1, Default::default());
        Self {
            dim,
            input,
            output: [Some(first), Some(second)],
        }
    }

    fn copy_texture(src: &RenderTarget, dst: &RenderTarget, dim: (u32, u32)) {
        let mut gl = unsafe { get_internal_gl() };
        gl.flush();
        let old_pass = gl.quad_gl.get_active_render_pass();
        let old_viewport = gl.quad_gl.get_viewport();
        push_camera_state();
        gl.quad_gl.viewport(None);
        set_camera(&Camera2D {
            render_target: Some(dst.clone()),
            ..Camera2D::from_display_rect(macroquad::math::Rect::new(0., 0., dim.0 as f32, dim.1 as f32))
        });
        draw_texture_ex(
            &src.texture,
            0.,
            0.,
            WHITE,
            DrawTextureParams {
                dest_size: Some(macroquad::math::vec2(dim.0 as f32, dim.1 as f32)),
                ..Default::default()
            },
        );
        gl.flush();
        pop_camera_state();
        gl.quad_gl.render_pass(old_pass);
        gl.quad_gl.viewport(Some(old_viewport));
    }

    pub fn blit(&self) {
        if let Some(target) = &self.output[0] {
            Self::copy_texture(&self.input, target, self.dim);
        }
    }

    pub fn swap(&mut self) {
        self.output.swap(0, 1);
        if self.output[0].is_none() {
            self.output[0] = Some(render_target_ex(self.dim.0, self.dim.1, Default::default()));
            if let (Some(src), Some(dst)) = (&self.output[1], &self.output[0]) {
                Self::copy_texture(src, dst, self.dim);
            }
        }
    }

    pub fn input(&self) -> RenderTarget {
        self.input.clone()
    }
    pub fn output(&self) -> RenderTarget {
        self.output[0].as_ref().unwrap().clone()
    }
    pub fn old(&self) -> RenderTarget {
        self.output[1].as_ref().unwrap_or(&self.input).clone()
    }
}
