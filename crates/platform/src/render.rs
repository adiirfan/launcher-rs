//! The one renderer: every shape, icon and glyph in a single instanced draw call.
//! Runs on either optimized OpenGL ES 3.0 (triple-buffered VBO ring + fence-paced
//! uploads + mediump fragment colors) or experimental Vulkan (`ash`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use glow::HasContext;
use launcher_draw::atlas::ShelfPacker;
use launcher_draw::batch::{Batch, Instance};
use launcher_draw::font::FontSet;

use crate::fonts::{self, Weight};
use crate::gpu::Gpu;
use crate::vk_surface::AtlasId;
use launcher_draw::slots::SlotPool;
use launcher_draw::text::layout_line;
use launcher_draw::{Rect, Rgba};

const GL_RING: usize = 3;

/// Texture sizes, set by each app.
#[derive(Clone, Copy, Debug)]
pub struct RendererConfig {
    /// Picture atlas (icons, thumbnails): its starting size. It grows
    /// taller, up to `image_atlas_max_h`, when asked to hold more.
    pub image_atlas: (u32, u32),
    pub image_atlas_max_h: u32,
    pub glyph_atlas: (u32, u32),
}

impl RendererConfig {
    /// Starts 2048×1024 (about 72 home-size icons) and grows to hold every
    /// app, so no icon is pushed out and drawn grey while scrolling. 4096 is
    /// safe on every OpenGL ES 3 phone.
    pub const LAUNCHER: RendererConfig =
        RendererConfig { image_atlas: (2048, 1024), image_atlas_max_h: 4096, glyph_atlas: (1024, 1024) };
    /// 96 thumbnail slots of 256 px (24 MB); grows to 128 (32 MB) when a
    /// big screen or small tiles need more than 96 at once.
    pub const GALLERY: RendererConfig =
        RendererConfig { image_atlas: (2048, 3072), image_atlas_max_h: 4096, glyph_atlas: (1024, 1024) };
}

const VS: &str = r#"#version 300 es
layout(location = 0) in vec4 a_rect;
layout(location = 1) in vec4 a_color;
layout(location = 2) in vec4 a_uv;
layout(location = 3) in vec4 a_params;
layout(location = 4) in vec4 a_extra;
uniform vec2 u_screen;
out vec2 v_local;
out mediump vec2 v_uv;
flat out mediump vec4 v_color;
flat out vec4 v_params;
flat out vec4 v_extra;
flat out vec2 v_size;
void main() {
    vec2 c = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    vec2 p = a_rect.xy + c * a_rect.zw;
    v_local = c * a_rect.zw;
    v_uv = mix(a_uv.xy, a_uv.zw, c);
    v_color = a_color;
    v_params = a_params;
    v_extra = a_extra;
    v_size = a_rect.zw;
    gl_Position = vec4(p.x / u_screen.x * 2.0 - 1.0, 1.0 - p.y / u_screen.y * 2.0, 0.0, 1.0);
}"#;

// Keep SDF coordinates highp for crisp edges on tall screens; colors/UVs/alpha run in mediump (fp16 on mobile GPUs).
const FS: &str = r#"#version 300 es
precision highp float;
in vec2 v_local;
in mediump vec2 v_uv;
flat in mediump vec4 v_color;
flat in vec4 v_params;
flat in vec4 v_extra;
flat in vec2 v_size;
uniform mediump sampler2D u_icons;
uniform mediump sampler2D u_glyphs;
out mediump vec4 o;

// Signed distance to a rounded rectangle centred on 0 (negative inside), in px.
float sd_round_rect(vec2 p, vec2 half_size, float r) {
    r = min(r, min(half_size.x, half_size.y));
    vec2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

void main() {
    vec2 half_size = v_size * 0.5;
    vec2 p = v_local - half_size;
    float kind = v_params.w;
    if (kind > 1.5) {                                   // glyph
        o = v_color * texture(u_glyphs, v_uv).r;
        return;
    }
    if (kind > 0.5) {                                   // image
        mediump vec4 c = texture(u_icons, v_uv) * v_color.a;
        if (v_extra.x > 0.0) {
            mediump float mask = clamp(0.5 - sd_round_rect(p, half_size, v_extra.x), 0.0, 1.0);
            c *= mask;
        }
        o = c;
        return;
    }
    float d = sd_round_rect(p, half_size, v_params.x);  // shape
    float soft = v_params.z;
    mediump float a = soft > 0.0 ? 1.0 - smoothstep(-soft, 0.0, d) : clamp(0.5 - d, 0.0, 1.0);
    if (v_params.y > 0.0) {
        a *= clamp(0.5 + d + v_params.y, 0.0, 1.0);
    }
    o = v_color * a;
}"#;

#[derive(Clone, Copy)]
struct GlyphSlot {
    uv: [f32; 4],
    w: f32,
    h: f32,
    left: f32,
    top: f32,
}

struct GlState {
    program: glow::Program,
    vaos: [glow::VertexArray; GL_RING],
    vbos: [glow::Buffer; GL_RING],
    vbo_caps: [usize; GL_RING],
    vbo_idx: usize,
    u_screen: Option<glow::UniformLocation>,
    icon_tex: glow::Texture,
    glyph_tex: glow::Texture,
    /// Previous preload upload fence: lets us bound Adreno staging copies without a hard glFinish().
    upload_fence: Option<glow::Fence>,
}

struct GlyphAtlas {
    packer: ShelfPacker,
    full: bool,
}

fn create_gl_texture(gl: &glow::Context, internal: u32, format: u32, (w, h): (u32, u32)) -> glow::Texture {
    unsafe {
        let tex = gl.create_texture().expect("atlas texture");
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        for (k, v) in [
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
        }
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            internal as i32,
            w as i32,
            h as i32,
            0,
            format,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        tex
    }
}

pub struct Renderer {
    gl_state: Option<GlState>,
    /// Icon slots inside the icon atlas; sized by the first icon drawn.
    icon_slots: Option<SlotPool>,
    /// Current height of the icon atlas (its width stays cfg.image_atlas.0).
    icon_h: u32,
    cfg: RendererConfig,
    glyphs: GlyphAtlas,
    glyph_keys: HashMap<(char, u32, Weight), Option<GlyphSlot>>,
    /// One set per weight, loaded the first time that weight is drawn.
    fonts: [Option<FontSet>; 4],
    last_log: Instant,
    redraw: bool,
    /// Time spent this frame rasterising new glyphs and loading font weights.
    pub spent_glyphs: Duration,
    pub spent_fonts: Duration,
    /// Letter drawing allowed per frame; a line needing more waits a frame.
    glyph_budget: Duration,
}

impl Renderer {
    pub fn new(gpu: &Gpu, cfg: RendererConfig) -> Renderer {
        let gl_state = gpu.gl().map(|gl| unsafe {
            let program = gl.create_program().expect("program");
            let mut shaders = Vec::with_capacity(2);
            for (kind, src) in [(glow::VERTEX_SHADER, VS), (glow::FRAGMENT_SHADER, FS)] {
                let sh = gl.create_shader(kind).expect("shader");
                gl.shader_source(sh, src);
                gl.compile_shader(sh);
                if !gl.get_shader_compile_status(sh) {
                    log::error!("shader: {}", gl.get_shader_info_log(sh));
                }
                gl.attach_shader(program, sh);
                shaders.push(sh);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                log::error!("link: {}", gl.get_program_info_log(program));
            }
            for sh in shaders {
                gl.detach_shader(program, sh);
                gl.delete_shader(sh);
            }
            gl.use_program(Some(program));
            gl.uniform_1_i32(gl.get_uniform_location(program, "u_icons").as_ref(), 0);
            gl.uniform_1_i32(gl.get_uniform_location(program, "u_glyphs").as_ref(), 1);

            let stride = std::mem::size_of::<Instance>() as i32;
            let mut vaos = Vec::with_capacity(GL_RING);
            let mut vbos = Vec::with_capacity(GL_RING);
            for _ in 0..GL_RING {
                let vao = gl.create_vertex_array().expect("vao");
                let vbo = gl.create_buffer().expect("vbo");
                gl.bind_vertex_array(Some(vao));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
                for loc in 0..5u32 {
                    gl.enable_vertex_attrib_array(loc);
                    gl.vertex_attrib_pointer_f32(loc, 4, glow::FLOAT, false, stride, (loc * 16) as i32);
                    gl.vertex_attrib_divisor(loc, 1);
                }
                vaos.push(vao);
                vbos.push(vbo);
            }
            let vaos: [glow::VertexArray; GL_RING] = vaos.try_into().expect("vaos");
            let vbos: [glow::Buffer; GL_RING] = vbos.try_into().expect("vbos");

            let icon_tex = create_gl_texture(gl, glow::RGBA8, glow::RGBA, cfg.image_atlas);
            let glyph_tex = create_gl_texture(gl, glow::R8, glow::RED, cfg.glyph_atlas);

            GlState {
                u_screen: gl.get_uniform_location(program, "u_screen"),
                program,
                vaos,
                vbos,
                vbo_caps: [0; GL_RING],
                vbo_idx: 0,
                icon_tex,
                glyph_tex,
                upload_fence: None,
            }
        });

        Renderer {
            gl_state,
            icon_slots: None,
            icon_h: cfg.image_atlas.1,
            cfg,
            glyphs: GlyphAtlas {
                packer: ShelfPacker::new(cfg.glyph_atlas.0, cfg.glyph_atlas.1),
                full: false,
            },
            glyph_keys: HashMap::new(),
            // Regular is needed by every screen (and for line heights): load it now.
            fonts: [None, Some(fonts::load_weight(Weight::Regular)), None, None],
            last_log: Instant::now() - Duration::from_secs(60),
            redraw: false,
            spent_glyphs: Duration::ZERO,
            spent_fonts: Duration::ZERO,
            glyph_budget: Duration::from_millis(3),
        }
    }

    /// Returns the old budget, so a caller can lift it for a while.
    pub fn set_glyph_budget(&mut self, budget: Duration) -> Duration {
        std::mem::replace(&mut self.glyph_budget, budget)
    }

    /// Load every font weight now, so none is first loaded mid-movement.
    pub fn load_fonts(&mut self) {
        for w in [Weight::Light, Weight::Regular, Weight::Medium, Weight::Bold] {
            self.font(w);
        }
    }

    /// Call before building each frame: empties any atlas that filled up last frame.
    pub fn begin_frame(&mut self) {
        self.redraw = false;
        self.spent_glyphs = Duration::ZERO;
        self.spent_fonts = Duration::ZERO;
        if let Some(slots) = self.icon_slots.as_mut() {
            slots.begin_frame();
        }
        if self.glyphs.full {
            log::info!("glyph atlas full, reset");
            self.glyphs.packer.reset();
            self.glyphs.full = false;
            self.glyph_keys.clear();
        }
    }

    /// Forget every rasterised glyph; they're drawn again when next used.
    pub fn trim_glyphs(&mut self) {
        self.glyphs.packer.reset();
        self.glyphs.full = false;
        self.glyph_keys = HashMap::new();
    }

    pub fn wants_redraw(&self) -> bool {
        self.redraw
    }

    /// Pace background texture uploads without stalling the current chunk:
    /// - GLES 3.0: waits only on the *previous* preload fence, then places a new fence + glFlush()
    ///   (avoids Adreno staging copy pileup without blocking on `glFinish()`).
    /// - Vulkan: flushes queued staging uploads into the atlas via the 2-slot ring.
    pub fn settle_uploads(&mut self, gpu: &Gpu) {
        if let (Some(gl), Some(state)) = (gpu.gl(), self.gl_state.as_mut()) {
            unsafe {
                if let Some(prev) = state.upload_fence.take() {
                    let _ = gl.client_wait_sync(prev, glow::SYNC_FLUSH_COMMANDS_BIT, 50_000_000);
                    gl.delete_sync(prev);
                }
                state.upload_fence = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0).ok();
                gl.flush();
            }
        } else if let Some(vk) = gpu.vk() {
            if let Err(e) = vk.borrow_mut().flush_uploads() {
                log::warn!("vulkan flush_uploads: {e}");
            }
        }
    }

    fn slot_uv(&self, (x, y): (u32, u32), size: u32) -> [f32; 4] {
        let (sw, sh) = (self.cfg.image_atlas.0 as f32, self.icon_h as f32);
        [x as f32 / sw, y as f32 / sh, (x + size) as f32 / sw, (y + size) as f32 / sh]
    }

    /// Where an icon already in the atlas sits, without needing its pixels.
    pub fn icon_uv(&mut self, key: &str) -> Option<[f32; 4]> {
        let slots = self.icon_slots.as_mut()?;
        let size = slots.slot_size();
        let at = slots.get(key)?;
        Some(self.slot_uv(at, size))
    }

    /// Make room for `count` icons of `px` pixels: the atlas grows taller,
    /// copying what's in it, so every icon stays where it is.
    pub fn reserve_icons(&mut self, gpu: &Gpu, count: usize, px: u32) {
        if px == 0 || self.icon_slots.as_ref().is_some_and(|p| p.slot_size() != px) {
            return;
        }
        let need = SlotPool::height_for(self.cfg.image_atlas.0, count, px).min(self.cfg.image_atlas_max_h);
        if need <= self.icon_h {
            return;
        }
        if let (Some(gl), Some(state)) = (gpu.gl(), self.gl_state.as_mut()) {
            let w = self.cfg.image_atlas.0 as i32;
            unsafe {
                let old = state.icon_tex;
                let new = create_gl_texture(gl, glow::RGBA8, glow::RGBA, (self.cfg.image_atlas.0, need));
                let fbo = gl.create_framebuffer().expect("framebuffer");
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                gl.framebuffer_texture_2d(
                    glow::READ_FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(old),
                    0,
                );
                gl.bind_texture(glow::TEXTURE_2D, Some(new));
                gl.copy_tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, 0, 0, w, self.icon_h as i32);
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                gl.delete_framebuffer(fbo);
                gl.delete_texture(old);
                state.icon_tex = new;
            }
            log::info!(
                "icon atlas grown {}x{} -> {}x{need} for {count} icons",
                self.cfg.image_atlas.0,
                self.icon_h,
                self.cfg.image_atlas.0
            );
        } else if let Some(vk) = gpu.vk() {
            if let Err(e) = vk.borrow_mut().resize_icon_atlas(need) {
                log::error!("vulkan resize_icon_atlas failed: {e}");
                return;
            }
        }
        self.icon_h = need;
        if let Some(p) = self.icon_slots.as_mut() {
            p.grow(need);
        }
    }

    /// How many icons the atlas holds now (0 before the first one).
    pub fn icon_capacity(&self) -> usize {
        self.icon_slots.as_ref().map_or(0, SlotPool::capacity)
    }

    /// An icon can go in without pushing another out.
    pub fn icon_room(&self) -> bool {
        self.icon_slots.as_ref().is_none_or(SlotPool::has_free)
    }

    /// Drop an icon whose app changed.
    pub fn forget_icon(&mut self, key: &str) {
        if let Some(slots) = self.icon_slots.as_mut() {
            slots.forget(key);
        }
    }

    /// Put a square icon in a slot (reusing the slot drawn longest ago when
    /// all are taken); returns its uv. `None` when every slot is already
    /// drawn this frame.
    pub fn icon(&mut self, gpu: &Gpu, key: &str, rgba: &[u8], w: u32, h: u32) -> Option<[f32; 4]> {
        if w != h || rgba.len() != (w * h * 4) as usize {
            log::warn!("icon {key}: not a square RGBA image ({w}x{h})");
            return None;
        }
        if self.icon_slots.as_ref().is_none_or(|p| p.slot_size() != w) {
            let pool = SlotPool::new(self.cfg.image_atlas.0, self.icon_h, w);
            log::info!("icon slots: {} of {w}px", pool.capacity());
            self.icon_slots = Some(pool);
        }
        let slots = self.icon_slots.as_mut()?;
        if let Some(at) = slots.get(key) {
            return Some(self.slot_uv(at, w));
        }
        let Some((x, y)) = slots.insert(key) else {
            return None;
        };
        if let (Some(gl), Some(state)) = (gpu.gl(), self.gl_state.as_ref()) {
            unsafe {
                gl.bind_texture(glow::TEXTURE_2D, Some(state.icon_tex));
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    x as i32,
                    y as i32,
                    w as i32,
                    h as i32,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(rgba)),
                );
            }
        } else if let Some(vk) = gpu.vk() {
            vk.borrow_mut().queue_upload(AtlasId::Icons, x, y, w, h, rgba);
        }
        Some(self.slot_uv((x, y), w))
    }

    fn upload_glyph(&mut self, gpu: &Gpu, w: u32, h: u32, coverage: &[u8]) -> Option<[f32; 4]> {
        if self.glyphs.full {
            return None;
        }
        let Some((x, y)) = self.glyphs.packer.alloc(w, h) else {
            self.glyphs.full = true;
            return None;
        };
        if let (Some(gl), Some(state)) = (gpu.gl(), self.gl_state.as_ref()) {
            unsafe {
                gl.bind_texture(glow::TEXTURE_2D, Some(state.glyph_tex));
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    x as i32,
                    y as i32,
                    w as i32,
                    h as i32,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(coverage)),
                );
            }
        } else if let Some(vk) = gpu.vk() {
            vk.borrow_mut().queue_upload(AtlasId::Glyphs, x, y, w, h, coverage);
        }
        let (sw, sh) = self.glyphs.packer.size();
        let (sw, sh) = (sw as f32, sh as f32);
        Some([x as f32 / sw, y as f32 / sh, (x + w) as f32 / sw, (y + h) as f32 / sh])
    }

    fn font(&mut self, weight: Weight) -> &FontSet {
        if self.fonts[weight as usize].is_none() {
            let t = Instant::now();
            self.fonts[weight as usize] = Some(fonts::load_weight(weight));
            self.spent_fonts += t.elapsed();
        }
        self.fonts[weight as usize].as_ref().expect("just loaded")
    }

    /// Width of one line of text, without drawing it.
    pub fn measure(&mut self, s: &str, em_px: f32, max_w: f32, weight: Weight) -> f32 {
        let fonts = self.font(weight);
        layout_line(s, fonts.px_for_em(em_px), max_w, fonts).width
    }

    /// Width with `spacing_px` added after every glyph but the last.
    pub fn measure_spaced(&mut self, s: &str, em_px: f32, spacing_px: f32, weight: Weight) -> f32 {
        let n = s.chars().count();
        self.measure(s, em_px, f32::MAX, weight) + spacing_px * n.saturating_sub(1) as f32
    }

    /// Height from baseline to the top of capitals-and-ascenders for `em_px`.
    pub fn ascent(&self, em_px: f32) -> f32 {
        let fonts = self.fonts[Weight::Regular as usize].as_ref().expect("loaded in new");
        fonts.ascent(fonts.px_for_em(em_px))
    }

    /// Lay out one line at an Android-style em size and queue its glyphs.
    /// Returns the laid-out width.
    #[allow(clippy::too_many_arguments)]
    pub fn text(
        &mut self,
        gpu: &Gpu,
        batch: &mut Batch,
        s: &str,
        x: f32,
        baseline: f32,
        em_px: f32,
        max_w: f32,
        color: Rgba,
        weight: Weight,
    ) -> f32 {
        self.text_spaced(gpu, batch, s, x, baseline, em_px, 0.0, max_w, color, weight)
    }

    /// As `text`, with `spacing_px` added after every glyph (letter spacing).
    #[allow(clippy::too_many_arguments)]
    pub fn text_spaced(
        &mut self,
        gpu: &Gpu,
        batch: &mut Batch,
        s: &str,
        x: f32,
        baseline: f32,
        em_px: f32,
        spacing_px: f32,
        max_w: f32,
        color: Rgba,
        weight: Weight,
    ) -> f32 {
        self.font(weight);
        let fonts = self.fonts[weight as usize].as_ref().expect("loaded above");
        let px = fonts.px_for_em(em_px);
        let line = layout_line(s, px, max_w, fonts);
        let size_key = (px * 2.0).round() as u32;
        let width = line.width + spacing_px * line.glyphs.len().saturating_sub(1) as f32;
        // Out of time this frame and this line needs new letters: next frame.
        if self.spent_glyphs >= self.glyph_budget
            && line.glyphs.iter().any(|&(c, _)| !self.glyph_keys.contains_key(&(c, size_key, weight)))
        {
            self.redraw = true;
            return width;
        }
        for (n, &(c, gx)) in line.glyphs.iter().enumerate() {
            let key = (c, size_key, weight);
            let slot = match self.glyph_keys.get(&key) {
                Some(slot) => *slot,
                None => {
                    let t = Instant::now();
                    let rastered = self.fonts[weight as usize].as_ref().expect("loaded above").raster(c, px);
                    let slot = match rastered {
                        None => Some(None),
                        Some(g) => self.upload_glyph(gpu, g.w, g.h, &g.coverage).map(|uv| {
                            Some(GlyphSlot { uv, w: g.w as f32, h: g.h as f32, left: g.left, top: g.top })
                        }),
                    };
                    self.spent_glyphs += t.elapsed();
                    match slot {
                        Some(slot) => {
                            self.glyph_keys.insert(key, slot);
                            slot
                        }
                        None => {
                            self.redraw = true;
                            None
                        }
                    }
                }
            };
            if let Some(g) = slot {
                let gx = gx + n as f32 * spacing_px;
                batch.glyph(Rect::new(x + gx + g.left, baseline + g.top, g.w, g.h), g.uv, color);
            }
        }
        line.width + spacing_px * line.glyphs.len().saturating_sub(1) as f32
    }

    pub fn draw(&mut self, gpu: &Gpu, batch: &Batch, screen: (i32, i32)) {
        self.draw_layer(gpu, batch, screen, true);
    }

    /// `clear: false` draws over what's already there (the gallery's photo).
    pub fn draw_layer(&mut self, gpu: &Gpu, batch: &Batch, screen: (i32, i32), clear: bool) {
        let items = batch.instances();
        if let (Some(gl), Some(state)) = (gpu.gl(), self.gl_state.as_mut()) {
            unsafe {
                gl.viewport(0, 0, screen.0, screen.1);
                if clear {
                    gl.clear_color(0.0, 0.0, 0.0, 0.0);
                    gl.clear(glow::COLOR_BUFFER_BIT);
                }
                if items.is_empty() {
                    return;
                }
                let bytes = bytemuck::cast_slice(items);
                let idx = state.vbo_idx;
                state.vbo_idx = (idx + 1) % GL_RING;

                gl.use_program(Some(state.program));
                gl.uniform_2_f32(state.u_screen.as_ref(), screen.0 as f32, screen.1 as f32);
                gl.bind_vertex_array(Some(state.vaos[idx]));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(state.vbos[idx]));
                if bytes.len() > state.vbo_caps[idx] {
                    let cap = bytes.len().next_power_of_two().max(16 * 1024);
                    gl.buffer_data_size(glow::ARRAY_BUFFER, cap as i32, glow::STREAM_DRAW);
                    state.vbo_caps[idx] = cap;
                }
                gl.buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, bytes);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(state.icon_tex));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(state.glyph_tex));
                gl.enable(glow::BLEND);
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, items.len() as i32);
            }
        } else if let Some(vk) = gpu.vk() {
            let bytes = bytemuck::cast_slice(items);
            if let Err(e) = vk.borrow_mut().draw(screen, bytes, items.len() as u32) {
                log::error!("vulkan draw failed: {e}");
            }
        }
        if self.last_log.elapsed() >= Duration::from_secs(5) {
            log::info!("[{}] draw calls: 1, instances: {}", gpu.backend_name(), items.len());
            self.last_log = Instant::now();
        }
    }
}
