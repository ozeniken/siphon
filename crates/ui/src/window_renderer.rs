//! The window's renderer, which can let go of the graphics device.
//!
//! A window in the tray has nothing to draw, but its device,
//! swapchain, textures and shaders would still hold video memory. [`Sleeper`]
//! drops all of it and builds it again when the window comes back. ZGUI keeps
//! its renderer for as long as the window lives, so what it is given is
//! [`WindowRenderer`], a stand-in that outlives the device.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::StreamKey;
use zgui::atlas::SinkError;
use zgui::atlas::TextureFormat;
use zgui::atlas::TextureId;
use zgui::atlas::TextureSink;
use zgui::bits::DamageSet;
use zgui::geom::Device;
use zgui::geom::Rect;
use zgui::geom::Size;
use zgui::platform::Surface;
use zgui::render::ExternalTexture;
use zgui::render::FrameOutcome;
use zgui::render::MemoryReport;
use zgui::render::RenderCapabilities;
use zgui::render::RenderTarget;
use zgui::render::Renderer;
use zgui::render::ScrollShift;
use zgui::render::SkipReason;
use zgui::render::TargetPoolReport;
use zgui::render::TextureHandle;
use zgui::render::VectorStatus;
use zgui::runtime::AppError;
use zgui::scene::Scene;
use zgui_render_wgpu::Gpu;
use zgui_render_wgpu::SharedGraphics;

use crate::atlas_copy::AtlasCopy;
use crate::atlas_copy::Shape;
use crate::decode::VideoSlot;
use crate::renderer::UiRenderer;
use crate::renderer::VideoRect;
use crate::settings::Display;

/// The device a window draws with, and what ZGUI shares on it.
pub struct Graphics {
    pub shared: SharedGraphics,
    pub gpu: Arc<Gpu>,
}

impl Graphics {
    pub fn open() -> eros::Result<Self> {
        let (gpu, dmabuf) = crate::gpu::create()?;
        // VA-API frames arrive as dmabufs; Windows imports D3D12 textures.
        if cfg!(target_os = "linux") && !dmabuf.supported() {
            // The window still works; only decoded video cannot reach it.
            // The player reports the same pair again, with the remedy, when
            // a lane is actually opened.
            tracing::warn!(
                target: "ui",
                external_memory_dma_buf = dmabuf.external_memory_dma_buf,
                image_drm_format_modifier = dmabuf.image_drm_format_modifier,
                "this device cannot import decoded video frames"
            );
        }
        Ok(Self {
            shared: SharedGraphics::with_gpu(Arc::clone(&gpu)),
            gpu,
        })
    }
}

/// What a renderer is built from besides the device.
#[derive(Clone)]
pub struct Sources {
    pub display: Rc<Display>,
    pub video: Arc<Mutex<HashMap<StreamKey, Arc<VideoSlot>>>>,
    pub video_rect: Arc<Mutex<HashMap<u64, VideoRect>>>,
}

enum State {
    Awake(Box<UiRenderer>),
    Asleep(AtlasCopy),
}

struct Shared {
    state: State,
    surface: Arc<dyn Surface>,
    sources: Sources,
    target: RenderTarget,
    /// The atlas textures there are, to read them back by.
    shapes: BTreeMap<TextureId, Shape>,
    /// A new device holds nothing that was drawn, so ZGUI is told to draw
    /// everything again.
    fresh: bool,
    /// Whether the window is wanted back.
    wanted: bool,
}

impl Shared {
    fn build(&self, graphics: &Graphics) -> Result<Box<UiRenderer>, AppError> {
        crate::chain::renderer(graphics, &self.surface, self.target, &self.sources).map(Box::new)
    }

    fn sleep(&mut self) {
        self.wanted = false;
        let State::Awake(renderer) = &mut self.state else {
            return;
        };
        let atlas = match renderer.copy_atlas(&self.shapes) {
            Ok(atlas) => atlas,
            Err(error) => {
                tracing::warn!(target: "ui", "the graphics device stays open: {error:?}");
                return;
            }
        };
        let gpu = renderer.gpu();
        tracing::info!(target: "ui", atlas_bytes = atlas.bytes(), "graphics device closed");
        self.state = State::Asleep(atlas);
        if gpu.strong_count() > 0 {
            tracing::warn!(target: "ui", "something still holds the graphics device");
        }
    }

    fn wake(&mut self) {
        self.wanted = true;
        let State::Asleep(atlas) = &self.state else {
            return;
        };
        let started = Instant::now();
        let built = Graphics::open()
            .map_err(|error| crate::chain::gpu_error(format!("{error:?}")))
            .and_then(|graphics| self.build(&graphics));
        let mut renderer = match built {
            Ok(renderer) => renderer,
            Err(error) => {
                tracing::warn!(target: "ui", "the graphics device did not open: {error}");
                return;
            }
        };
        renderer.declare(self.target);
        if let Err(error) = atlas.write(renderer.texture_sink()) {
            tracing::warn!(target: "ui", "the interface's pictures were lost: {error}");
        }
        self.state = State::Awake(renderer);
        self.fresh = true;
        tracing::info!(target: "ui", took = ?started.elapsed(), "graphics device opened again");
    }

    fn sink(&mut self) -> &mut dyn TextureSink {
        match &mut self.state {
            State::Awake(renderer) => renderer.texture_sink(),
            State::Asleep(atlas) => atlas,
        }
    }

    fn awake(&self) -> Option<&UiRenderer> {
        match &self.state {
            State::Awake(renderer) => Some(renderer),
            State::Asleep(_) => None,
        }
    }

    fn awake_mut(&mut self) -> Option<&mut UiRenderer> {
        match &mut self.state {
            State::Awake(renderer) => Some(renderer),
            State::Asleep(_) => None,
        }
    }

    fn draw(&mut self, scene: &Scene, damage: &DamageSet) -> FrameOutcome {
        if self.wanted && self.awake().is_none() {
            self.wake();
        }
        let State::Awake(renderer) = &mut self.state else {
            // A timeout is asked again after a growing wait, a hidden window
            // is not.
            return FrameOutcome::Skipped(if self.wanted {
                SkipReason::Timeout
            } else {
                SkipReason::Occluded
            });
        };
        if std::mem::take(&mut self.fresh) {
            // Frames came in while the device opened.
            let slots = self.sources.video.lock();
            for slot in slots.unwrap_or_else(PoisonError::into_inner).values() {
                slot.keep_newest();
            }
            return FrameOutcome::Recovered;
        }
        renderer.draw(scene, damage)
    }
}

/// Closes and opens the window's graphics device. Empty until the window has a
/// renderer.
#[derive(Clone, Default)]
pub struct Sleeper(Rc<RefCell<Option<Rc<RefCell<Shared>>>>>);

#[cfg_attr(not(windows), allow(dead_code, reason = "only Windows has a tray"))]
impl Sleeper {
    fn with(&self, act: impl FnOnce(&mut Shared)) {
        if let Some(shared) = &*self.0.borrow() {
            act(&mut shared.borrow_mut());
        }
    }

    pub fn is_asleep(&self) -> bool {
        let shared = self.0.borrow();
        shared
            .as_ref()
            .is_some_and(|shared| shared.borrow().awake().is_none())
    }

    /// Gives the device and everything on it back. Nothing is drawn until
    /// [`Self::wake`].
    pub fn sleep(&self) {
        self.with(Shared::sleep);
    }

    /// Opens the device again, for the next frame to draw with.
    pub fn wake(&self) {
        self.with(Shared::wake);
    }
}

/// The renderer ZGUI holds. Its frames and uploads go to whatever is there now.
pub struct WindowRenderer {
    shared: Rc<RefCell<Shared>>,
    capabilities: RenderCapabilities,
}

impl WindowRenderer {
    pub fn new(
        graphics: &Graphics,
        surface: &Arc<dyn Surface>,
        target: RenderTarget,
        sources: Sources,
        sleeper: &Sleeper,
    ) -> Result<Self, AppError> {
        let renderer = crate::chain::renderer(graphics, surface, target, &sources)?;
        let capabilities = renderer.capabilities();
        let shared = Rc::new(RefCell::new(Shared {
            state: State::Awake(Box::new(renderer)),
            surface: Arc::clone(surface),
            sources,
            target,
            shapes: BTreeMap::new(),
            fresh: false,
            wanted: true,
        }));
        *sleeper.0.borrow_mut() = Some(Rc::clone(&shared));
        Ok(Self {
            shared,
            capabilities,
        })
    }

    fn ask<T>(&self, asleep: T, ask: impl FnOnce(&UiRenderer) -> T) -> T {
        self.shared.borrow().awake().map_or(asleep, ask)
    }

    fn act<T>(&self, asleep: T, act: impl FnOnce(&mut UiRenderer) -> T) -> T {
        self.shared.borrow_mut().awake_mut().map_or(asleep, act)
    }
}

impl Renderer for WindowRenderer {
    fn capabilities(&self) -> RenderCapabilities {
        self.capabilities
    }

    fn configure(&mut self, target: RenderTarget) {
        let shared = &mut *self.shared.borrow_mut();
        // A minimized window is nothing to build a renderer for.
        if target.size.width > 0 && target.size.height > 0 {
            shared.target = target;
        }
        if let Some(renderer) = shared.awake_mut() {
            renderer.configure(target);
        }
    }

    fn target(&self) -> Option<RenderTarget> {
        let shared = self.shared.borrow();
        match shared.awake() {
            Some(renderer) => renderer.target(),
            None => Some(shared.target),
        }
    }

    fn draw(&mut self, scene: &Scene, damage: &DamageSet) -> FrameOutcome {
        self.shared.borrow_mut().draw(scene, damage)
    }

    fn shifts_composed_pixels(&self) -> bool {
        self.ask(false, Renderer::shifts_composed_pixels)
    }

    fn composed_survives_configure(&self) -> bool {
        self.ask(false, Renderer::composed_survives_configure)
    }

    fn shift_composed(&mut self, shift: ScrollShift) {
        self.act((), |renderer| renderer.shift_composed(shift));
    }

    // Siphon draws no texture of its own through ZGUI, so there is none to
    // carry over to a new device.
    fn register_external(&mut self, texture: ExternalTexture) -> TextureHandle {
        self.act(TextureHandle(0), |renderer| {
            renderer.register_external(texture)
        })
    }

    fn release_external(&mut self, handle: TextureHandle) {
        self.act((), |renderer| renderer.release_external(handle));
    }

    fn memory(&self) -> MemoryReport {
        self.ask(MemoryReport::default(), Renderer::memory)
    }

    fn vector_status(&self) -> VectorStatus {
        self.ask(VectorStatus::default(), Renderer::vector_status)
    }

    fn target_pool(&self) -> TargetPoolReport {
        self.ask(TargetPoolReport::EMPTY, Renderer::target_pool)
    }

    fn release_cached_targets(&mut self) -> u64 {
        self.act(0, Renderer::release_cached_targets)
    }

    fn release_idle_resources(&mut self) -> u64 {
        self.act(0, Renderer::release_idle_resources)
    }

    fn acquire_block(&self) -> Duration {
        self.ask(Duration::ZERO, Renderer::acquire_block)
    }

    fn present_held(&mut self) -> FrameOutcome {
        self.act(
            FrameOutcome::Skipped(SkipReason::Occluded),
            Renderer::present_held,
        )
    }

    fn texture_sink(&mut self) -> &mut dyn TextureSink {
        self
    }
}

impl TextureSink for WindowRenderer {
    fn create_texture(
        &mut self,
        texture: TextureId,
        size: Size<i32, Device>,
        format: TextureFormat,
    ) -> Result<(), SinkError> {
        self.create_texture_with_mips(texture, size, format, 1)
    }

    fn create_texture_with_mips(
        &mut self,
        texture: TextureId,
        size: Size<i32, Device>,
        format: TextureFormat,
        mip_levels: u32,
    ) -> Result<(), SinkError> {
        let shared = &mut *self.shared.borrow_mut();
        shared
            .sink()
            .create_texture_with_mips(texture, size, format, mip_levels)?;
        shared.shapes.insert(
            texture,
            Shape {
                size,
                format,
                mips: mip_levels.max(1),
            },
        );
        Ok(())
    }

    fn begin_uploads(&mut self) -> Result<(), SinkError> {
        self.shared.borrow_mut().sink().begin_uploads()
    }

    fn write_texture(
        &mut self,
        texture: TextureId,
        bounds: Rect<i32, Device>,
        format: TextureFormat,
        bytes: &[u8],
    ) -> Result<(), SinkError> {
        let mut shared = self.shared.borrow_mut();
        shared.sink().write_texture(texture, bounds, format, bytes)
    }

    fn write_texture_mip(
        &mut self,
        texture: TextureId,
        mip: u32,
        bounds: Rect<i32, Device>,
        format: TextureFormat,
        bytes: &[u8],
    ) -> Result<(), SinkError> {
        let mut shared = self.shared.borrow_mut();
        shared
            .sink()
            .write_texture_mip(texture, mip, bounds, format, bytes)
    }

    fn finish_uploads(&mut self) {
        self.shared.borrow_mut().sink().finish_uploads();
    }

    fn destroy_texture(&mut self, texture: TextureId) {
        let shared = &mut *self.shared.borrow_mut();
        shared.sink().destroy_texture(texture);
        shared.shapes.remove(&texture);
    }
}
