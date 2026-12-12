//! Sample two imported NV12 planes into the current egui viewport.

use super::egl::{ContextKey, Display};
use crate::client::LinuxGpuFrame;
use eframe::glow::{self, HasContext as _};
use std::{
    cell::RefCell,
    sync::{Arc, Weak},
};

const VERTEX: &str = r"
out vec2 uv;
void main() {
    vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    uv = vec2(p.x, 1.0 - p.y);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
";

const FRAGMENT: &str = r"
in vec2 uv;
out vec4 color;
uniform sampler2D luma_plane;
uniform sampler2D chroma_plane;
uniform vec3 range_params;
uniform vec4 coefficients;
uniform bool swap_chroma;
void main() {
    float y = (texture(luma_plane, uv).r - range_params.x) * range_params.y;
    vec2 c = (texture(chroma_plane, uv).rg - vec2(128.0 / 255.0)) * range_params.z;
    if (swap_chroma) c = c.gr;
    vec3 rgb = vec3(y + coefficients.x * c.y,
                    y + dot(coefficients.yz, c),
                    y + coefficients.w * c.x);
    color = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
";

#[derive(Clone)]
struct Program {
    name: glow::Program,
    luma: glow::UniformLocation,
    chroma: glow::UniformLocation,
    range: glow::UniformLocation,
    coefficients: glow::UniformLocation,
    swap_chroma: glow::UniformLocation,
}

impl Program {
    unsafe fn new(gl: &glow::Context) -> Result<Self, &'static str> {
        let name = gl
            .create_program()
            .map_err(|_| "could not create NV12 shader program")?;
        let result = Self::link(gl, name);
        if result.is_err() {
            gl.delete_program(name);
        }
        result
    }

    unsafe fn link(gl: &glow::Context, name: glow::Program) -> Result<Self, &'static str> {
        let version = if gl.version().is_embedded {
            "#version 300 es\nprecision highp float;\n"
        } else {
            "#version 130\n"
        };
        for (kind, source) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, FRAGMENT),
        ] {
            let shader = gl
                .create_shader(kind)
                .map_err(|_| "could not create NV12 shader")?;
            gl.shader_source(shader, &format!("{version}{source}"));
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                gl.delete_shader(shader);
                return Err("could not compile NV12 shader");
            }
            gl.attach_shader(name, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(name);
        if !gl.get_program_link_status(name) {
            return Err("could not link NV12 shader");
        }
        let uniform = |uniform| {
            gl.get_uniform_location(name, uniform)
                .ok_or("NV12 uniform unavailable")
        };
        Ok(Self {
            name,
            luma: uniform("luma_plane")?,
            chroma: uniform("chroma_plane")?,
            range: uniform("range_params")?,
            coefficients: uniform("coefficients")?,
            swap_chroma: uniform("swap_chroma")?,
        })
    }

    unsafe fn configure(&self, gl: &glow::Context, frame: &LinuxGpuFrame) {
        let (matrix, full_range) = frame.color();
        let (kr, kb) = match matrix {
            1 => (0.2126, 0.0722), // BT.709
            2 => (0.2627, 0.0593), // BT.2020 non-constant luminance
            _ => (0.299, 0.114),   // BT.601
        };
        let kg = 1.0 - kr - kb;
        let rv = 2.0 * (1.0 - kr);
        let bu = 2.0 * (1.0 - kb);
        let (y_offset, y_scale, uv_scale) = if full_range {
            (0.0, 1.0, 1.0)
        } else {
            (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0)
        };
        gl.use_program(Some(self.name));
        gl.uniform_1_i32(Some(&self.luma), 0);
        gl.uniform_1_i32(Some(&self.chroma), 1);
        gl.uniform_3_f32(Some(&self.range), y_offset, y_scale, uv_scale);
        gl.uniform_4_f32(
            Some(&self.coefficients),
            rv,
            -kb * bu / kg,
            -kr * rv / kg,
            bu,
        );
        // DRM fourcc lists components most-significant first. RG88 has U in G.
        let swap = frame.planes()[1].1.fourcc == u32::from_le_bytes(*b"RG88");
        gl.uniform_1_i32(Some(&self.swap_chroma), i32::from(swap));
    }
}

struct CachedProgram {
    context: ContextKey,
    glow: Weak<glow::Context>,
    program: Program,
}

thread_local! {
    // Eframe uses one EGL context with multiple viewport surfaces. Keep one
    // program per actual renderer context, including between session windows.
    // EGL reclaims published programs with its context/share group. Dropping
    // these Rust entries never issues GL calls in some other current context.
    static PROGRAMS: RefCell<Vec<CachedProgram>> = const { RefCell::new(Vec::new()) };
}

fn program(gl: &Arc<glow::Context>, context: ContextKey) -> Result<Program, &'static str> {
    PROGRAMS.with(|programs| {
        let mut programs = programs.borrow_mut();
        programs.retain(|entry| entry.glow.strong_count() != 0);
        let glow = Arc::downgrade(gl);
        if let Some(entry) = programs
            .iter()
            .find(|entry| entry.context == context && entry.glow.ptr_eq(&glow))
        {
            return Ok(entry.program.clone());
        }
        // The caller obtained this context key from EGL inside the Glow callback.
        let program = unsafe { Program::new(gl)? };
        programs.push(CachedProgram {
            context,
            glow,
            program: program.clone(),
        });
        Ok(program)
    })
}

struct Draw<'a> {
    gl: &'a glow::Context,
    vao: glow::VertexArray,
    textures: [Option<glow::Texture>; 2],
}

impl Drop for Draw<'_> {
    fn drop(&mut self) {
        unsafe {
            for (unit, texture) in self.textures.into_iter().enumerate() {
                if let Some(texture) = texture {
                    self.gl.active_texture(glow::TEXTURE0 + unit as u32);
                    self.gl.bind_texture(glow::TEXTURE_2D, None);
                    self.gl.delete_texture(texture);
                }
            }
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_vertex_array(None);
            self.gl.delete_vertex_array(self.vao);
            self.gl.use_program(None);
            // egui_glow restores its mesh state after calling us.
        }
    }
}

pub(super) fn present(
    gl: &Arc<glow::Context>,
    display: &Display,
    frame: &LinuxGpuFrame,
) -> Result<(), &'static str> {
    let images = display.import(frame)?;
    let program = program(gl, display.context_key())?;
    unsafe {
        let mut draw = Draw {
            gl,
            vao: gl
                .create_vertex_array()
                .map_err(|_| "could not allocate an NV12 vertex array")?,
            textures: [None; 2],
        };
        gl.bind_vertex_array(Some(draw.vao));
        for (unit, image) in images.iter().enumerate() {
            let texture = gl
                .create_texture()
                .map_err(|_| "could not allocate an NV12 texture")?;
            draw.textures[unit] = Some(texture);
            gl.active_texture(glow::TEXTURE0 + unit as u32);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            image.bind_to_texture();
            for (parameter, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, value as i32);
            }
            if gl.get_error() != glow::NO_ERROR {
                return Err("GL rejected an EGLImage texture");
            }
        }
        program.configure(gl, frame);
        gl.draw_arrays(glow::TRIANGLES, 0, 3);
        // Finish the GPU consumer before destroying the EGLImages or allowing
        // the decoder to recycle the surface. No CPU pixels are transferred.
        gl.finish();
        if gl.get_error() != glow::NO_ERROR {
            return Err("GL video draw failed");
        }
    }
    Ok(())
}
