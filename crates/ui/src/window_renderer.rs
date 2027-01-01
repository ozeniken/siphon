//! The window's renderer, which two threads draw with, and which can let go of
//! the graphics device.
//!
//! ZGUI draws the interface on the window's thread when something in it changes.
//! Video needs a new picture at the display's pace, whatever that thread is busy
//! with, so a thread of its own waits for each refresh and puts the frame that
//! belongs there under the interface as it was last drawn. One lock covers all of
//! it: the device's one queue, the swapchain and the interface's texture.
//!
//! A window in the tray has nothing to draw, but its device,
//! swapchain, textures and shaders would still hold video memory. [`Stage`]
//! drops all of it and builds it again when the window comes back. ZGUI keeps
//! its renderer for as long as the window lives, so what it is given is
//! [`WindowRenderer`], a stand-in that outlives the device.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::TryLockError;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::few::FewMap;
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
use crate::decode::Refresh;
use crate::decode::VideoSlot;
use crate::refresh;
use crate::refresh::LastTick;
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
    pub video: Arc<Mutex<FewMap<StreamKey, Arc<VideoSlot>>>>,
    pub video_rect: Arc<Mutex<FewMap<u64, VideoRect>>>,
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

#[allow(
    clippy::non_send_fields_in_send_ty,
    reason = "each kind of them is argued above"
)]
// SAFETY: what is in here that cannot be sent is reference counts and cells, of
// four kinds. The renderer's own (libplacebo's) have every one of their references
// in here, so the lock around this covers them. The settings are only read by
// `UiRenderer::follow` and `Chain::apply_display`, and the drag's state by what
// draws with `Wait::Compositor`: all on the window's thread. ZGUI's renderer and
// atlas are only used by ZGUI, there too. The video thread calls nothing but
// `present_video`, which stays away from the last three, and it never drops this:
// `WindowRenderer` ends it before it lets go.
unsafe impl Send for Shared {}

impl Shared {
    /// Puts the video frames that belong to a refresh on screen.
    fn present_video(&mut self, refresh: Refresh, own_thread: bool) {
        // A new device first gets the whole interface.
        if !self.fresh
            && let Some(renderer) = self.awake_mut()
        {
            renderer.present_video(refresh, own_thread);
        }
    }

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

    fn draw(&mut self, scene: &Scene, damage: &DamageSet, refresh: Refresh) -> FrameOutcome {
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
            return FrameOutcome::Recovered;
        }
        renderer.aim(refresh);
        renderer.draw(scene, damage)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the video thread is to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Task {
    /// Nothing, until this changes.
    Rest,
    Present,
    End,
}

/// The [`Task`], and what rings when it changes.
struct Orders {
    task: Mutex<Task>,
    changed: Condvar,
}

impl Orders {
    fn give(&self, task: Task) {
        let mut current = lock(&self.task);
        // One that has ended does not start again.
        if *current != Task::End {
            *current = task;
        }
        drop(current);
        self.changed.notify_all();
    }

    /// Waits while there is nothing to do. Returns whether to go on.
    fn wait(&self) -> bool {
        let task = self
            .changed
            .wait_while(lock(&self.task), |task| *task == Task::Rest)
            .unwrap_or_else(PoisonError::into_inner);
        *task == Task::Present
    }
}

/// Puts video on screen at each refresh of the display, while it is told to.
fn present_video(
    shared: &Mutex<Shared>,
    orders: &Orders,
    ticks: &LastTick,
    mut display: refresh::Display,
) {
    while orders.wait() {
        let tick = display.wait();
        ticks.set(tick);
        // After a long wait for the lock, the refresh that comes next.
        lock(shared).present_video(tick.next_after(Instant::now()), false);
    }
}

/// What the app has to say to the window's renderer.
#[derive(Clone)]
struct Handle {
    shared: Arc<Mutex<Shared>>,
    orders: Arc<Orders>,
    ticks: LastTick,
}

/// The app's side of the window's renderer. Empty until the window has one.
#[derive(Clone, Default)]
pub struct Stage(Rc<RefCell<Option<Handle>>>);

impl Stage {
    /// Whether there is video to show. Without any, nothing wakes at the display's
    /// refreshes.
    pub fn play(&self, playing: bool) {
        if let Some(handle) = &*self.0.borrow() {
            handle
                .orders
                .give(if playing { Task::Present } else { Task::Rest });
        }
    }

    /// Has the video follow the settings and the wall, which ZGUI's frames do on
    /// their own. While a border is held it also shows the video: that is up to
    /// this thread then. Returns whether it has to be called again within a frame or
    /// so, and not only at the next tick.
    pub fn follow(&self) -> bool {
        let handle = self.0.borrow();
        let Some(handle) = &*handle else {
            return false;
        };
        let mut shared = match handle.shared.try_lock() {
            Ok(shared) => shared,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            // A picture is being shown.
            Err(TryLockError::WouldBlock) => return true,
        };
        if let Some(renderer) = shared.awake_mut() {
            renderer.follow();
        }
        // Video alone draws no frame of the interface for a long time.
        if shared.awake().is_some_and(UiRenderer::wants_frame) {
            shared.surface.request_redraw();
        }
        let resizing = shared.awake().is_some_and(UiRenderer::is_resizing);
        if resizing {
            shared.present_video(handle.ticks.next(), true);
        }
        resizing
    }
}

#[cfg_attr(not(windows), allow(dead_code, reason = "only Windows has a tray"))]
impl Stage {
    fn with(&self, act: impl FnOnce(&mut Shared)) {
        if let Some(handle) = &*self.0.borrow() {
            act(&mut lock(&handle.shared));
        }
    }

    pub fn is_asleep(&self) -> bool {
        let handle = self.0.borrow();
        handle
            .as_ref()
            .is_some_and(|handle| lock(&handle.shared).awake().is_none())
    }

    /// Gives the device and everything on it back. Nothing is drawn until
    /// [`Self::wake`].
    pub fn sleep(&self) {
        self.play(false);
        self.with(Shared::sleep);
    }

    /// Opens the device again, for the next frame to draw with.
    pub fn wake(&self) {
        self.with(Shared::wake);
    }
}

/// The renderer ZGUI holds. Its frames and uploads go to whatever is there now.
pub struct WindowRenderer {
    handle: Handle,
    video: Option<JoinHandle<()>>,
    capabilities: RenderCapabilities,
}

impl Drop for WindowRenderer {
    fn drop(&mut self) {
        self.handle.orders.give(Task::End);
        if let Some(video) = self.video.take() {
            let _ = video.join();
        }
    }
}

impl WindowRenderer {
    pub fn new(
        graphics: &Graphics,
        surface: &Arc<dyn Surface>,
        target: RenderTarget,
        sources: Sources,
        stage: &Stage,
    ) -> Result<Self, AppError> {
        let renderer = crate::chain::renderer(graphics, surface, target, &sources)?;
        let capabilities = renderer.capabilities();
        let handle = Handle {
            shared: Arc::new(Mutex::new(Shared {
                state: State::Awake(Box::new(renderer)),
                surface: Arc::clone(surface),
                sources,
                target,
                shapes: BTreeMap::new(),
                fresh: false,
                wanted: true,
            })),
            orders: Arc::new(Orders {
                task: Mutex::new(Task::Rest),
                changed: Condvar::new(),
            }),
            ticks: LastTick::new(),
        };
        let video = std::thread::Builder::new()
            .name("siphon-present".to_owned())
            .spawn({
                let handle = handle.clone();
                let window = refresh::Window::of(surface);
                move || {
                    let display = refresh::Display::new(&window);
                    present_video(&handle.shared, &handle.orders, &handle.ticks, display);
                }
            })
            .map_err(|error| crate::chain::gpu_error(format!("the video thread: {error}")))?;
        *stage.0.borrow_mut() = Some(handle.clone());
        Ok(Self {
            handle,
            video: Some(video),
            capabilities,
        })
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        lock(&self.handle.shared)
    }

    fn ask<T>(&self, asleep: T, ask: impl FnOnce(&UiRenderer) -> T) -> T {
        self.shared().awake().map_or(asleep, ask)
    }

    fn act<T>(&self, asleep: T, act: impl FnOnce(&mut UiRenderer) -> T) -> T {
        self.shared().awake_mut().map_or(asleep, act)
    }
}

impl Renderer for WindowRenderer {
    fn capabilities(&self) -> RenderCapabilities {
        self.capabilities
    }

    fn configure(&mut self, target: RenderTarget) {
        let shared = &mut *self.shared();
        // A minimized window is nothing to build a renderer for.
        if target.size.width > 0 && target.size.height > 0 {
            shared.target = target;
        }
        if let Some(renderer) = shared.awake_mut() {
            renderer.configure(target);
        }
    }

    fn target(&self) -> Option<RenderTarget> {
        let shared = self.shared();
        shared.awake().map_or(Some(shared.target), Renderer::target)
    }

    fn draw(&mut self, scene: &Scene, damage: &DamageSet) -> FrameOutcome {
        self.shared().draw(scene, damage, self.handle.ticks.next())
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
        let shared = &mut *self.shared();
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
        self.shared().sink().begin_uploads()
    }

    fn write_texture(
        &mut self,
        texture: TextureId,
        bounds: Rect<i32, Device>,
        format: TextureFormat,
        bytes: &[u8],
    ) -> Result<(), SinkError> {
        let mut shared = self.shared();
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
        let mut shared = self.shared();
        shared
            .sink()
            .write_texture_mip(texture, mip, bounds, format, bytes)
    }

    fn finish_uploads(&mut self) {
        self.shared().sink().finish_uploads();
    }

    fn destroy_texture(&mut self, texture: TextureId) {
        let shared = &mut *self.shared();
        shared.sink().destroy_texture(texture);
        shared.shapes.remove(&texture);
    }
}
