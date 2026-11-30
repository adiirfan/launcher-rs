//! Window graphics backend: optimized OpenGL ES 3.0 (default) or experimental
//! Vulkan (`Settings.renderer == Vulkan`, or `adb shell setprop debug.launcherrs.gpu vulkan`).
//! Falls back automatically to OpenGL ES 3.0 if Vulkan cannot initialize.

use std::cell::RefCell;

use launcher_core::settings::RendererBackend;
use ndk::native_window::NativeWindow;

use crate::gl_surface::GlSurface;
use crate::render::RendererConfig;
use crate::sys;
use crate::vk_surface::VkSurface;

pub enum Gpu {
    Gl(GlSurface),
    /// Interior mutability keeps `&Gpu` ergonomic across draw/upload helpers.
    Vk(Box<RefCell<VkSurface>>),
}

impl Gpu {
    pub fn effective_backend(requested: RendererBackend) -> RendererBackend {
        match sys::property(c"debug.launcherrs.gpu").as_deref() {
            Some("vulkan") => RendererBackend::Vulkan,
            Some("gles") | Some("gl") | Some("opengl") => RendererBackend::GlEs,
            _ => requested,
        }
    }

    pub fn new(window: &NativeWindow, requested: RendererBackend, cfg: RendererConfig) -> Result<Gpu, String> {
        let want_vulkan = Self::effective_backend(requested) == RendererBackend::Vulkan;
        if want_vulkan {
            let images = sys::property(c"debug.launcherrs.vkimages")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(3)
                .clamp(2, 4);
            match VkSurface::new(window, cfg.image_atlas, cfg.glyph_atlas, images) {
                Ok(v) => {
                    log::info!("graphics backend: Vulkan ({images} requested swapchain images)");
                    return Ok(Gpu::Vk(Box::new(RefCell::new(v))));
                }
                Err(e) => log::warn!("Vulkan init failed ({e}); falling back to OpenGL ES 3.0"),
            }
        }
        let gl = GlSurface::new(window)?;
        log::info!("graphics backend: OpenGL ES 3.0");
        Ok(Gpu::Gl(gl))
    }

    pub fn backend(&self) -> RendererBackend {
        match self {
            Gpu::Gl(_) => RendererBackend::GlEs,
            Gpu::Vk(_) => RendererBackend::Vulkan,
        }
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend().name()
    }

    pub fn resume(&mut self, window: &NativeWindow) -> Result<(), String> {
        match self {
            Gpu::Gl(g) => g.resume(window),
            Gpu::Vk(v) => v.get_mut().resume(window),
        }
    }

    pub fn suspend(&mut self) {
        match self {
            Gpu::Gl(g) => g.suspend(),
            Gpu::Vk(v) => v.get_mut().suspend(),
        }
    }

    pub fn outgrown(&self, window: &NativeWindow) -> bool {
        match self {
            Gpu::Gl(g) => g.outgrown(window),
            Gpu::Vk(v) => v.borrow().outgrown(window),
        }
    }

    pub fn has_surface(&self) -> bool {
        match self {
            Gpu::Gl(g) => g.has_surface(),
            Gpu::Vk(v) => v.borrow().has_surface(),
        }
    }

    pub fn size(&self) -> (i32, i32) {
        match self {
            Gpu::Gl(g) => g.size(),
            Gpu::Vk(v) => v.borrow().size(),
        }
    }

    pub fn swap(&self) -> Result<(), String> {
        match self {
            Gpu::Gl(g) => g.swap(),
            Gpu::Vk(v) => v.borrow_mut().swap(),
        }
    }

    /// Release temporary GPU upload staging memory when idle (Vulkan).
    pub fn trim_staging(&self) {
        if let Gpu::Vk(v) = self {
            v.borrow_mut().trim_staging();
        }
    }

    pub fn gl(&self) -> Option<&glow::Context> {
        match self {
            Gpu::Gl(g) => Some(g.gl()),
            Gpu::Vk(_) => None,
        }
    }

    pub(crate) fn vk(&self) -> Option<&RefCell<VkSurface>> {
        match self {
            Gpu::Gl(_) => None,
            Gpu::Vk(v) => Some(v),
        }
    }
}
