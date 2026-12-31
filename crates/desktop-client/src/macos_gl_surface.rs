//! macOS zero-copy IOSurface-backed `GL_TEXTURE_RECTANGLE` presenter for `egui_glow`.
//!
//! Renders Metal compute output textures directly inside both the main cockpit viewport and
//! `show_viewport_immediate` satellite viewports via `egui_glow::CallbackFn` and
//! `CGLTexImageIOSurface2D`, eliminating CPU readback and `glTexSubImage2D` uploads on every frame.

#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::glow::{self, HasContext as _};
use tracing::{debug, warn};

use crate::decode::metal_csc::MacIoSurfaceFrame;

const VERT_SRC: &str = r#"#version 150
uniform vec2 u_tex_size;
out vec2 v_uv;
void main() {
    vec2 pos = vec2((gl_VertexID == 1) ? 3.0 : -1.0, (gl_VertexID == 2) ? 3.0 : -1.0);
    gl_Position = vec4(pos, 0.0, 1.0);
    vec2 uv_norm = pos * 0.5 + 0.5;
    v_uv = vec2(uv_norm.x * u_tex_size.x, (1.0 - uv_norm.y) * u_tex_size.y);
}
"#;

const FRAG_SRC: &str = r#"#version 150
uniform sampler2DRect u_tex;
in vec2 v_uv;
out vec4 f_color;
void main() {
    f_color = vec4(texture(u_tex, v_uv).rgb, 1.0);
}
"#;

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn CGLGetCurrentContext() -> *mut c_void;
    fn CGLTexImageIOSurface2D(
        ctx: *mut c_void,
        target: u32,
        internal_format: i32,
        width: i32,
        height: i32,
        format: u32,
        type_: u32,
        io_surface: *mut c_void,
        plane: u32,
    ) -> i32;
}

/// Returns whether macOS zero-copy IOSurface Metal -> OpenGL rendering is enabled.
///
/// Defaults to `true`. Set `PRISMADESK_MACOS_ZEROCOPY=0` (or `false`/`off`) to force the CPU
/// `ColorImage` + `glTexSubImage2D` path for A/B benchmarking.
pub fn macos_zerocopy_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let Ok(raw) = std::env::var("PRISMADESK_MACOS_ZEROCOPY") else {
            return true;
        };
        let norm = raw.trim().to_ascii_lowercase();
        !matches!(norm.as_str(), "0" | "false" | "off" | "no")
    })
}

/// Per-context OpenGL program and empty VAO used for fullscreen rectangle-texture sampling.
struct GlContextPipeline {
    program: glow::Program,
    vao: glow::VertexArray,
    u_tex: Option<glow::UniformLocation>,
    u_tex_size: Option<glow::UniformLocation>,
}

/// Reusable `GL_TEXTURE_RECTANGLE` binding state for one `(cgl_ctx, session_id, track_id)`.
struct BoundGlSlot {
    texture: glow::Texture,
    last_surface_id: u32,
    last_write_seq: u64,
    last_width: u32,
    last_height: u32,
    last_nearest: bool,
    filter_initialized: bool,
}

/// Manages lazily compiled `#version 150` shaders and per-context IOSurface texture slots.
///
/// Safe to share across `egui_glow::CallbackFn` closures through `Arc<Mutex<_>>` because
/// `eframe` executes every viewport's paint callback on the UI thread with the target GL context
/// made current.
pub struct MacGlIoSurfaceRenderer {
    pipelines: HashMap<usize, GlContextPipeline>,
    slots: HashMap<(usize, u64, u16), BoundGlSlot>,
    disabled: bool,
    fallback_triggered: AtomicBool,
}

impl Default for MacGlIoSurfaceRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl MacGlIoSurfaceRenderer {
    /// Creates an uninitialized renderer; GL resources are compiled on first paint callback.
    pub fn new() -> Self {
        Self {
            pipelines: HashMap::new(),
            slots: HashMap::new(),
            disabled: false,
            fallback_triggered: AtomicBool::new(false),
        }
    }

    /// Returns `true` once any unrecoverable OpenGL error switched rendering back to CPU upload.
    pub fn fallback_triggered(&self) -> bool {
        self.fallback_triggered.load(Ordering::Acquire)
    }

    /// Records a fatal GL zero-copy error and latches fallback so subsequent frames use CPU upload.
    pub fn trigger_fallback(&mut self, err: &str) {
        if !self.fallback_triggered.swap(true, Ordering::AcqRel) {
            warn!("macOS zero-copy GL renderer disabled ({err}); falling back to CPU texture upload");
        }
        self.disabled = true;
    }

    /// Binds `frame`'s IOSurface into a `GL_TEXTURE_RECTANGLE` for the current CGL context and
    /// draws a clipped fullscreen triangle into the viewport prepared by `egui_glow`.
    pub fn paint_frame(
        &mut self,
        gl: &glow::Context,
        session_id: u64,
        track_id: u16,
        frame: &MacIoSurfaceFrame,
        nearest: bool,
    ) -> Result<(), String> {
        if self.disabled {
            return Err("zero-copy GL renderer disabled".into());
        }
        // SAFETY: `CGLGetCurrentContext` queries the calling thread's active OpenGL context.
        let cgl_ctx = unsafe { CGLGetCurrentContext() };
        if cgl_ctx.is_null() {
            return Err("CGLGetCurrentContext returned null".into());
        }
        let ctx_key = cgl_ctx as usize;
        if !self.pipelines.contains_key(&ctx_key) {
            let pipe = create_pipeline(gl)?;
            debug!(cgl_ctx = ctx_key, "initialized macOS zero-copy GL_TEXTURE_RECTANGLE pipeline");
            self.pipelines.insert(ctx_key, pipe);
        }
        let pipe = self.pipelines.get(&ctx_key).expect("pipeline inserted above");

        let slot_key = (ctx_key, session_id, track_id);
        let width = frame.width();
        let height = frame.height();
        if width == 0 || height == 0 {
            return Err("empty MacIoSurfaceFrame dimensions".into());
        }
        let surface_id = frame.surface_id();
        let write_seq = frame.write_seq();
        let io_surface = frame.iosurface_ptr();
        if io_surface.is_null() {
            return Err("MacIoSurfaceFrame has null IOSurfaceRef".into());
        }

        if !self.slots.contains_key(&slot_key) {
            // SAFETY: called on the active GL context inside `egui_glow::CallbackFn`.
            let texture = unsafe { gl.create_texture() }
                .map_err(|e| format!("gl.create_texture failed: {e}"))?;
            self.slots.insert(
                slot_key,
                BoundGlSlot {
                    texture,
                    last_surface_id: 0,
                    last_write_seq: 0,
                    last_width: 0,
                    last_height: 0,
                    last_nearest: nearest,
                    filter_initialized: false,
                },
            );
        }
        let slot = self.slots.get_mut(&slot_key).expect("slot inserted above");

        // SAFETY: active CGL context is current, `io_surface` is kept alive by `frame`'s
        // `CFRetained<CVImageBuffer>`, and `glow` constants match macOS Core Profile 3.2+.
        unsafe {
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_RECTANGLE, Some(slot.texture));

            let needs_rebind = slot.last_surface_id != surface_id
                || slot.last_write_seq != write_seq
                || slot.last_width != width
                || slot.last_height != height;
            if needs_rebind {
                let err = CGLTexImageIOSurface2D(
                    cgl_ctx,
                    glow::TEXTURE_RECTANGLE,
                    glow::RGBA as i32,
                    width as i32,
                    height as i32,
                    glow::BGRA,
                    glow::UNSIGNED_INT_8_8_8_8_REV,
                    io_surface,
                    0,
                );
                if err != 0 {
                    gl.bind_texture(glow::TEXTURE_RECTANGLE, None);
                    return Err(format!("CGLTexImageIOSurface2D failed (CGLError {err})"));
                }
                slot.last_surface_id = surface_id;
                slot.last_write_seq = write_seq;
                slot.last_width = width;
                slot.last_height = height;
            }

            if !slot.filter_initialized || slot.last_nearest != nearest {
                let filter = if nearest {
                    glow::NEAREST as i32
                } else {
                    glow::LINEAR as i32
                };
                gl.tex_parameter_i32(
                    glow::TEXTURE_RECTANGLE,
                    glow::TEXTURE_MIN_FILTER,
                    filter,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_RECTANGLE,
                    glow::TEXTURE_MAG_FILTER,
                    filter,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_RECTANGLE,
                    glow::TEXTURE_WRAP_S,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_RECTANGLE,
                    glow::TEXTURE_WRAP_T,
                    glow::CLAMP_TO_EDGE as i32,
                );
                slot.last_nearest = nearest;
                slot.filter_initialized = true;
            }

            gl.disable(glow::BLEND);
            gl.use_program(Some(pipe.program));
            if let Some(loc) = &pipe.u_tex {
                gl.uniform_1_i32(Some(loc), 0);
            }
            if let Some(loc) = &pipe.u_tex_size {
                gl.uniform_2_f32(Some(loc), width as f32, height as f32);
            }
            gl.bind_vertex_array(Some(pipe.vao));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_vertex_array(None);
            gl.bind_texture(glow::TEXTURE_RECTANGLE, None);
        }
        Ok(())
    }

    /// Releases cached OpenGL textures, VAOs and shader programs on application shutdown.
    pub fn destroy(&mut self, gl: &glow::Context) {
        // SAFETY: called from `eframe::App::on_exit` with the live `glow::Context`.
        unsafe {
            for (_, slot) in self.slots.drain() {
                gl.delete_texture(slot.texture);
            }
            for (_, pipe) in self.pipelines.drain() {
                gl.delete_vertex_array(pipe.vao);
                gl.delete_program(pipe.program);
            }
        }
    }
}

fn create_pipeline(gl: &glow::Context) -> Result<GlContextPipeline, String> {
    // SAFETY: called with an active OpenGL Core Profile 3.2+ context.
    unsafe {
        let program = gl
            .create_program()
            .map_err(|e| format!("gl.create_program failed: {e}"))?;
        let vs = compile_shader(gl, glow::VERTEX_SHADER, VERT_SRC)?;
        let fs = match compile_shader(gl, glow::FRAGMENT_SHADER, FRAG_SRC) {
            Ok(fs) => fs,
            Err(err) => {
                gl.delete_shader(vs);
                gl.delete_program(program);
                return Err(err);
            }
        };
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.detach_shader(program, vs);
        gl.detach_shader(program, fs);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(format!("GL_TEXTURE_RECTANGLE program link failed: {log}"));
        }
        let vao = match gl.create_vertex_array() {
            Ok(vao) => vao,
            Err(e) => {
                gl.delete_program(program);
                return Err(format!("gl.create_vertex_array failed: {e}"));
            }
        };
        let u_tex = gl.get_uniform_location(program, "u_tex");
        let u_tex_size = gl.get_uniform_location(program, "u_tex_size");
        Ok(GlContextPipeline {
            program,
            vao,
            u_tex,
            u_tex_size,
        })
    }
}

fn compile_shader(gl: &glow::Context, shader_type: u32, src: &str) -> Result<glow::Shader, String> {
    // SAFETY: called with an active OpenGL context; shader handle is deleted on failure.
    unsafe {
        let shader = gl
            .create_shader(shader_type)
            .map_err(|e| format!("gl.create_shader failed: {e}"))?;
        gl.shader_source(shader, src);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            return Err(format!("GL shader compile failed: {log}"));
        }
        Ok(shader)
    }
}
