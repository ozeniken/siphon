//! ZGUI's renderer, presenting through the platform's chain.
//!
//! ZGUI composes the interface into an ordinary `Bgra8Unorm` texture and
//! libplacebo draws it into the frame the chain acquired. What that frame is,
//! and how it reaches the screen, is the chain's business, not this module's.
//!
//! A frame comes about in two ways. ZGUI draws when the interface changes
//! ([`UiRenderer::draw`]), and [`UiRenderer::present_video`] puts a new video
//! picture under the interface as it was last drawn, from another thread and
//! without ZGUI.

use std::any::Any;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use libplacebo_sys as pl;
use siphon_shared::few::FewMap;
use siphon_shared::riffle::StreamKey;
use zgui::atlas::TextureId;
use zgui::atlas::TextureSink;
use zgui::bits::DamageSet;
use zgui::render::ExternalTexture;
use zgui::render::FrameOutcome;
use zgui::render::FrameStats;
use zgui::render::MemoryReport;
use zgui::render::RenderCapabilities;
use zgui::render::RenderTarget;
use zgui::render::Renderer;
use zgui::render::ScrollShift;
use zgui::render::TargetPoolReport;
use zgui::render::TextureHandle;
use zgui::render::VectorStatus;
use zgui::scene::Scene;
use zgui::surface::wgpu;
use zgui_render_wgpu::Gpu;
use zgui_render_wgpu::SharedGraphics;
use zgui_render_wgpu::WgpuRenderer;

use crate::atlas_copy::AtlasCopy;
use crate::atlas_copy::Shape;
use crate::chain::Chain;
use crate::chain::Wait;
use crate::decode::Refresh;
use crate::decode::VideoSlot;
use crate::placebo::Drawn;
use crate::placebo::LoadedPreset;
use crate::placebo::Picture;
use crate::placebo::PictureRenderer;
use crate::placebo::Placebo;
use crate::settings::Display;

/// Where the video surface sits in the window, in physical pixels
/// (`x`, `y`, `width`, `height`), published by the Watch tab.
pub type VideoRect = (f32, f32, f32, f32);

/// A decoded frame mapped into libplacebo textures for presenting.
/// The frame reference is kept so the surfaces outlive the map.
struct MappedVideo {
    frame: crate::decode::DecodedFrame,
    pl_frame: pl::pl_frame,
    /// Its place in the order frames were mapped in, over all streams.
    serial: u64,
}

pub struct UiRenderer {
    inner: WgpuRenderer,
    /// The platform's present chain: swapchain, its textures and its policy.
    chain: Option<Chain>,
    placebo: Rc<Placebo>,
    /// The settings and the presets, read per frame so a change shows on the
    /// next one.
    display: Rc<Display>,
    /// ZGUI's interface, wrapped for the overlay pass.
    ui: pl::pl_tex,
    /// Keeps the image behind `ui` alive; dropped after `ui` in `Drop`.
    ui_texture: wgpu::Texture,
    handover: pl::VkSemaphore,
    handover_value: Cell<u64>,
    /// Whether wgpu drew into the interface texture since libplacebo last had it.
    interface_drawn: bool,
    /// The handover value at which the last work on the interface texture is done.
    interface_done: u64,
    /// The extent the UI texture and inner renderer are built for.
    width: u32,
    height: u32,
    /// Every watched lane's frame slot, by stream (set by the app when
    /// a lane's player starts, removed when it stops).
    video: Arc<Mutex<FewMap<StreamKey, Arc<VideoSlot>>>>,
    /// Where each wall tile sits, by channel id, re-read every present.
    video_rect: Arc<Mutex<FewMap<u64, VideoRect>>>,
    /// The same as of the interface in `ui`. A picture must not move before the
    /// hole for it does.
    rects: FewMap<u64, VideoRect>,
    /// The channels that do not get the main preset, as of the last [`Self::follow`].
    auxiliary: Vec<u64>,
    /// What failed while drawing with the main preset, or the other, until
    /// [`Self::follow`] passes it on.
    problems: Vec<(bool, Vec<String>)>,
    /// The refresh ZGUI's next frame is for.
    refresh: Refresh,
    /// When the interface last drew a frame.
    interface_at: Instant,
    /// Whether a new picture is mapped that has not been on screen.
    owed: bool,
    /// The frame currently mapped for presenting, per stream.
    mapped: FewMap<StreamKey, MappedVideo>,
    /// The slot each mapped frame came from: a new player brings a new slot,
    /// and the old one's last picture must not stay up in its place.
    mapped_slots: FewMap<StreamKey, Arc<VideoSlot>>,
    /// The decoder backend's frame-to-libplacebo bridge.
    mapper: crate::decode::Mapper,
    /// What each stream is drawn with, kept while its frame is mapped.
    renderers: FewMap<StreamKey, StreamRenderer>,
    /// The presets in use, loaded for this GPU: the main stream's and the
    /// other tiles'.
    main_preset: Option<LoadedPreset>,
    tile_preset: Option<LoadedPreset>,
    /// How many frames were mapped so far, which numbers the next one.
    frames_mapped: u64,
    tally: Tally,
    /// Replaced mapped frames awaiting unmap: retired during
    /// `update_mapped_all`, unmapped at its end once the GPU is done with
    /// each one's own textures, without draining the whole pipeline.
    retired: Vec<MappedVideo>,
    /// When the last frame-import refusal was logged. Refusals are
    /// transient at a low rate (measured: a few per minute, the next
    /// frame maps fine), so they retry every frame and warn at most
    /// this often — never latch: a latched refusal froze the picture
    /// for good while the decoder kept putting frames.
    last_import_warn: Option<Instant>,
    /// Last, so that the device is there until everything above has let go of
    /// what it has on it.
    graphics: SharedGraphics,
    gpu: Arc<Gpu>,
}

/// How long the window waits for the graphics card to be done with a replaced
/// frame. That takes milliseconds, unless the card hangs; Windows resets one
/// that does after two seconds.
const GPU_WAIT: Duration = Duration::from_secs(2);

/// Whether the card has gone past [`GPU_WAIT`] and has not answered since.
static GPU_STUCK: AtomicBool = AtomicBool::new(false);

/// Whether the graphics card stopped answering. The videos then stand still.
pub fn gpu_is_stuck() -> bool {
    GPU_STUCK.load(Ordering::Relaxed)
}

/// One stream's renderer, and whether it last drew the main stream.
struct StreamRenderer {
    picture: PictureRenderer,
    main: bool,
}

impl StreamRenderer {
    /// Puts one frame into `target`'s crop with its preset.
    fn present(
        &mut self,
        picture: &Picture<'_>,
        target: &pl::pl_frame,
        preset: &LoadedPreset,
        white: Option<f32>,
        failed: &mut Vec<(bool, Vec<String>)>,
    ) -> Drawn {
        let drawn = self.picture.present(picture, target, preset, white);
        if drawn != Drawn::Reused {
            let problems = self.picture.problems(preset);
            if !problems.is_empty() {
                let known = failed
                    .iter()
                    .any(|(main, known)| *main == self.main && *known == problems);
                if !known {
                    failed.push((self.main, problems));
                }
            }
        }
        drawn
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How often the tally is logged.
const TALLY_EVERY: Duration = Duration::from_secs(10);

/// How many pictures the window was put together from since the last log line,
/// how many of them had to be filtered, and how many frames there were to
/// filter.
struct Tally {
    since: Instant,
    windows: u32,
    frames: u32,
    filtered: u32,
    reused: u32,
}

impl Tally {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            windows: 0,
            frames: 0,
            filtered: 0,
            reused: 0,
        }
    }

    const fn count(&mut self, drawn: Drawn) {
        match drawn {
            Drawn::Filtered | Drawn::Failed => self.filtered += 1,
            Drawn::Reused => self.reused += 1,
        }
    }

    /// Counts one window with video in it, and logs what came together.
    fn window(&mut self) {
        self.windows += 1;
        if self.since.elapsed() < TALLY_EVERY {
            return;
        }
        tracing::debug!(
            target: "ui",
            windows = self.windows,
            frames = self.frames,
            filtered = self.filtered,
            reused = self.reused,
            "video pictures drawn"
        );
        *self = Self::new();
    }
}

/// The texture ZGUI composes a window of this size into.
pub fn ui_texture(gpu: &Gpu, width: u32, height: u32) -> wgpu::Texture {
    gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("siphon.ui"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        // COPY_SRC/COPY_DST: a rebuilt texture is seeded with the one it
        // replaces, because ZGUI only copies its damage into a supplied one.
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

/// ZGUI's renderer into `texture`.
pub fn compose_renderer(
    graphics: &SharedGraphics,
    target: RenderTarget,
    texture: &wgpu::Texture,
) -> Result<WgpuRenderer, zgui::render::GpuUnavailable> {
    let size = target.size;
    let mut inner = graphics.renderer_supplied(target, vec![texture.clone()])?;
    // Outlined text (a painted name) and complex icons are drawn by this, and
    // are silently blank without it.
    zgui_render_vector_vello::attach(&mut inner, size);
    Ok(inner)
}

impl UiRenderer {
    #[allow(clippy::too_many_arguments, reason = "one renderer wiring call")]
    pub fn new(
        inner: WgpuRenderer,
        chain: Chain,
        placebo: Rc<Placebo>,
        display: Rc<Display>,
        ui_texture: wgpu::Texture,
        graphics: SharedGraphics,
        gpu: Arc<Gpu>,
        video: Arc<Mutex<FewMap<StreamKey, Arc<VideoSlot>>>>,
        video_rect: Arc<Mutex<FewMap<u64, VideoRect>>>,
        target: RenderTarget,
    ) -> eros::Result<Self> {
        let ui = placebo.wrap_wgpu(&ui_texture)?;
        let (width, height) = (
            u32::try_from(target.size.width).unwrap_or(1),
            u32::try_from(target.size.height).unwrap_or(1),
        );

        let handover = placebo.create_semaphore();
        eros::ensure!(
            !handover.is_null(),
            "libplacebo refused to create the handover semaphore"
        );

        Ok(Self {
            inner,
            chain: Some(chain),
            placebo,
            display,
            ui,
            ui_texture,
            handover,
            handover_value: Cell::new(0),
            interface_drawn: true,
            interface_done: 0,
            graphics,
            gpu,
            width,
            height,
            video,
            video_rect,
            rects: FewMap::new(),
            auxiliary: Vec::new(),
            problems: Vec::new(),
            refresh: Refresh {
                shown_at: Instant::now(),
                interval: Duration::ZERO,
            },
            interface_at: Instant::now(),
            owed: false,
            mapped: FewMap::new(),
            mapped_slots: FewMap::new(),
            mapper: crate::decode::Mapper::new(),
            renderers: FewMap::new(),
            main_preset: None,
            tile_preset: None,
            frames_mapped: 0,
            tally: Tally::new(),
            retired: Vec::new(),
            last_import_warn: None,
        })
    }

    /// Says which refresh ZGUI's next frame is for.
    pub const fn aim(&mut self, refresh: Refresh) {
        self.refresh = refresh;
    }

    /// The atlas textures named by `shapes`, copied into memory.
    pub fn copy_atlas(&mut self, shapes: &BTreeMap<TextureId, Shape>) -> eros::Result<AtlasCopy> {
        let atlas = self.inner.atlas();
        AtlasCopy::read(&self.gpu, shapes, |texture| atlas.bind_group(texture))
    }

    /// Tells the desktop the size of the frames to come. A window whose size
    /// changed while it had no renderer would otherwise keep the old one, which
    /// Wayland ends the connection for.
    pub fn declare(&self, target: RenderTarget) {
        if let Some(chain) = &self.chain {
            chain.declare(self.width, self.height, target.scale.get());
        }
    }

    /// The device this draws on, without keeping it open.
    pub fn gpu(&self) -> Weak<Gpu> {
        Arc::downgrade(&self.gpu)
    }

    /// The interface overlay, in ZGUI's sRGB space.
    fn ui_overlay(&self, part: &pl::pl_overlay_part) -> pl::pl_overlay {
        // The nits white (1.0) sits at. An SDR target leaves it unspecified,
        // for libplacebo to infer nominal white: anything declared there makes
        // the interface over-range, and tone mapping shifts its gamma.
        let white = match &self.chain {
            Some(chain) if chain.hdr() => crate::chain::sdr_white(),
            _ => 0.0,
        };
        pl::pl_overlay {
            tex: self.ui,
            mode: pl::pl_overlay_mode::PL_OVERLAY_NORMAL,
            coords: pl::pl_overlay_coords::PL_OVERLAY_COORDS_DST_FRAME,
            repr: pl::pl_color_repr {
                sys: pl::pl_color_system::PL_COLOR_SYSTEM_RGB,
                levels: pl::pl_color_levels::PL_COLOR_LEVELS_FULL,
                alpha: pl::pl_alpha_mode::PL_ALPHA_PREMULTIPLIED,
                ..Default::default()
            },
            color: pl::pl_color_space {
                primaries: pl::pl_color_primaries::PL_COLOR_PRIM_BT_709,
                transfer: pl::pl_color_transfer::PL_COLOR_TRC_SRGB,
                hdr: pl::pl_hdr_metadata {
                    max_luma: white,
                    max_cll: white,
                    ..Default::default()
                },
            },
            parts: std::ptr::from_ref(part),
            num_parts: 1,
        }
    }

    /// Paints the interface texture with the page background.
    ///
    /// ZGUI composes the regions it considers damaged, so a texture that was
    /// just created can be presented with rows nobody wrote yet. Those rows are
    /// transparent black, which shows as a hole in the overlay; starting from
    /// the page background makes a not-yet-painted row look like the interface
    /// instead of a band.
    fn clear_ui_texture(&self, texture: &wgpu::Texture) {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("siphon.ui.background"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // The page background, sRGB-encoded (#090E14).
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 9.0 / 255.0,
                            g: 14.0 / 255.0,
                            b: 18.0 / 255.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        self.gpu.queue().submit(Some(encoder.finish()));
    }

    /// Copies the interface's previous pixels into a freshly created texture.
    ///
    /// The overlap is 1:1 from the top-left, which is where the interface is
    /// anchored; pixels outside it stay at the background the clear left.
    fn carry_ui_texture(&self, texture: &wgpu::Texture) {
        let (old_width, old_height) = (self.width, self.height);
        let (new_width, new_height) = (texture.width(), texture.height());
        let width = old_width.min(new_width);
        let height = old_height.min(new_height);
        if width == 0 || height == 0 {
            return;
        }
        let mut encoder = self
            .gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.ui_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.gpu.queue().submit(Some(encoder.finish()));
    }

    /// Rebuilds the UI side of the presentation for a new target extent: the
    /// texture, its libplacebo view and the inner renderer. The chain resizes
    /// itself in [`Chain::configure`].
    fn rebuild(&mut self, target: RenderTarget, width: u32, height: u32) {
        // Nothing is replaced until its replacement exists: a step below that
        // fails returns with the interface this renderer already had, where
        // destroying it first would leave the frame that follows drawing
        // through a texture libplacebo has freed.
        let ui_texture = ui_texture(&self.gpu, width, height);
        // A supplied texture is copied into by damage only and otherwise keeps
        // what it holds, so a fresh one has to start as the frame that was on
        // screen, not as a blank: the rows ZGUI is not owed this frame would
        // otherwise show as bands.
        self.clear_ui_texture(&ui_texture);
        self.carry_ui_texture(&ui_texture);
        let ui = match self.placebo.wrap_wgpu(&ui_texture) {
            Ok(ui) => ui,
            Err(error) => {
                tracing::warn!(target: "ui", "libplacebo: resized interface wrap failed: {error:?}");
                return;
            }
        };
        let mut inner = match compose_renderer(&self.graphics, target, &ui_texture) {
            Ok(inner) => inner,
            Err(error) => {
                tracing::warn!(target: "ui", "ZGUI: resize renderer failed: {error}");
                return;
            }
        };
        // The atlas *policy* lives above the renderer: the scene names its
        // glyph and image tiles by texture id and the window's content cache
        // believes those tiles are resident. A fresh renderer starts with
        // empty atlas textures, so without moving the old ones over every
        // piece of text would be sampled from a texture that no longer
        // exists. Rects are plain geometry and survive either way.
        std::mem::swap(self.inner.atlas(), inner.atlas());

        self.placebo.destroy_texture(&mut self.ui);
        self.ui = ui;
        self.ui_texture = ui_texture;
        self.interface_drawn = true;
        self.inner = inner;
        self.width = width;
        self.height = height;
    }

    /// Applies a deferred configure: resize the chain, then rebuild the UI for
    /// the extent the chain actually granted.
    fn apply_configure(&mut self, target: RenderTarget) {
        let requested = (
            u32::try_from(target.size.width).unwrap_or(1),
            u32::try_from(target.size.height).unwrap_or(1),
        );
        let (width, height) = self
            .chain
            .as_mut()
            .map_or(requested, |chain| chain.configure(requested));
        self.rebuild(target, width, height);
    }

    /// Maps, for every visible tile, the frame that belongs to `refresh`, if that
    /// is not the one already up. The one before it is unmapped only after the GPU
    /// has finished with it (the map's textures alias the frame's surfaces). A
    /// failed import retries at the next refresh (refusals are transient at a low
    /// rate; the warning is rate-limited instead of latching the picture off).
    fn update_mapped_all(&mut self, refresh: Refresh) {
        // Frames are only left here by a card that hangs. No others are mapped
        // until it is done with them.
        if !self.unmap_retired(Duration::ZERO) {
            return;
        }
        // Snapshot the slot map and visible channels first: the guards
        // borrow `self` immutably, and the per-key work below needs
        // `&mut self`. Tiles without a rect are not on screen: their frames
        // stay queued (the slot bound recycles surfaces by eviction).
        let on_screen: Vec<(StreamKey, Arc<VideoSlot>)>;
        let stale: Vec<StreamKey>;
        {
            let slots = self
                .video
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            on_screen = slots
                .iter()
                .filter(|(key, _)| self.rects.contains_key(&key.channel))
                .map(|(key, slot)| (key.clone(), Arc::clone(slot)))
                .collect();
            // Prune mapped frames whose player has gone.
            stale = self
                .mapped
                .keys()
                .filter(|key| !slots.contains_key(key))
                .cloned()
                .collect();
            drop(slots);
        }
        self.owed |= !stale.is_empty();
        for key in stale {
            self.retire_key(&key);
            self.mapped_slots.remove(&key);
            self.renderers.remove(&key);
        }
        for (key, slot) in &on_screen {
            let identity_changed = !self
                .mapped_slots
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current, slot));
            if identity_changed {
                self.retire_key(key);
                self.mapped_slots.insert(key.clone(), Arc::clone(slot));
            }
            let Some(current) = slot.take(refresh) else {
                continue;
            };
            match self.mapper.map(&self.placebo, &current.frame) {
                Ok(pl_frame) => {
                    self.retire_key(key);
                    self.frames_mapped += 1;
                    self.tally.frames += 1;
                    self.mapped.insert(
                        key.clone(),
                        MappedVideo {
                            frame: current.frame,
                            pl_frame,
                            serial: self.frames_mapped,
                        },
                    );
                    slot.note_presented();
                    self.owed = true;
                }
                Err(failure) => {
                    // The picture already mapped stays up until the retry.
                    slot.put_front(current);
                    let now = Instant::now();
                    let stale = self
                        .last_import_warn
                        .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(5));
                    if stale {
                        self.last_import_warn = Some(now);
                        tracing::warn!(target: "ui", "video frame import failed: {failure}");
                    }
                }
            }
        }
        self.unmap_retired(GPU_WAIT);
        self.mapper.trim(&self.placebo);
    }

    /// Unmaps the retired frames that the GPU is done with, waiting for up to
    /// `wait` in all. The others stay for the next draw, because their memory is
    /// still being read. Returns whether none are left.
    ///
    /// It waits only for each frame's own last use (its mapped textures alias
    /// surfaces the GPU may still be reading from the last present). A full
    /// `pl_gpu_finish` here stalled VAAPI decode submissions queued behind the
    /// renders (measured: decode threads blocking in bursts at every present).
    fn unmap_retired(&mut self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        for mut mapped in std::mem::take(&mut self.retired) {
            let planes = &mapped.pl_frame.planes[..mapped.pl_frame.num_planes.max(0) as usize];
            let is_done = planes
                .iter()
                .all(|plane| self.placebo.wait_texture(plane.texture, deadline));
            if is_done {
                self.mapper.unmap(&self.placebo, &mut mapped.pl_frame);
            } else {
                self.retired.push(mapped);
            }
        }
        let stuck = !self.retired.is_empty();
        if GPU_STUCK.swap(stuck, Ordering::Relaxed) != stuck {
            if stuck {
                tracing::error!(target: "ui", "the graphics card did not finish a frame in {wait:?}");
            } else {
                tracing::info!(target: "ui", "the graphics card answers again");
            }
        }
        !stuck
    }

    /// Retires the key's mapped frame for the batched unmap at the end
    /// of `update_mapped_all` (see the `retired` field).
    fn retire_key(&mut self, key: &StreamKey) {
        if let Some(old) = self.mapped.remove(key) {
            self.retired.push(old);
        }
    }

    /// Unmaps one mapped frame now. The caller finishes the GPU first:
    /// the mapped textures alias the frame's surfaces until then.
    fn unmap_key(&mut self, key: &StreamKey) {
        if let Some(mut mapped) = self.mapped.remove(key) {
            self.mapper.unmap(&self.placebo, &mut mapped.pl_frame);
        }
    }

    /// Follows what the app says: where the tiles are, the preset settings, the
    /// files behind them and which stream is the main one. Tells it what became of
    /// the presets. Only for the app's thread, whose the settings are.
    pub fn follow(&mut self) {
        self.rects = lock(&self.video_rect).clone();
        let presets = self.display.presets();
        if let Some(chain) = &self.chain {
            presets.set_hdr(chain.hdr());
        }
        for (main, problems) in self.problems.drain(..) {
            presets.add_shader_problems(&self.display.preset(main), problems);
        }
        self.auxiliary = presets.auxiliary();
        for main in [true, false] {
            let name = self.display.preset(main);
            let preset = self.display.presets().get(&name);
            let loaded = if main {
                &mut self.main_preset
            } else {
                &mut self.tile_preset
            };
            if loaded
                .as_ref()
                .is_some_and(|loaded| Arc::ptr_eq(&loaded.preset, &preset))
            {
                continue;
            }
            let (preset, problems) = LoadedPreset::new(&self.placebo, preset);
            self.display.presets().set_shader_problems(&name, &problems);
            tracing::info!(target: "ui", main, preset = name.name(), "video preset loaded");
            *loaded = Some(preset);
            for renderer in self.renderers.values() {
                if renderer.main == main {
                    renderer.picture.forget_errors();
                }
            }
        }
    }

    /// Gives every mapped stream a renderer for the preset it gets.
    fn update_renderers(&mut self) {
        for key in self.mapped.keys() {
            let main = !self.auxiliary.contains(&key.channel);
            if let Some(renderer) = self.renderers.get_mut(key) {
                if renderer.main != main {
                    renderer.main = main;
                    renderer.picture.forget_errors();
                }
                continue;
            }
            match PictureRenderer::new(&self.placebo) {
                Ok(picture) => {
                    self.renderers
                        .insert(key.clone(), StreamRenderer { picture, main });
                }
                Err(error) => tracing::warn!(target: "ui", "a stream cannot be drawn: {error}"),
            }
        }
    }

    /// Whether the size of the window is being dragged.
    fn is_resizing(&self) -> bool {
        self.chain.as_ref().is_some_and(Chain::is_resizing)
    }

    fn is_stepping(&self) -> bool {
        self.chain.as_ref().is_some_and(Chain::is_stepping)
    }

    /// Whether the chain waits for a frame of the interface.
    pub fn wants_frame(&self) -> bool {
        self.chain.as_ref().is_some_and(Chain::wants_frame)
    }

    fn is_minimized(&self) -> bool {
        self.chain.as_ref().is_some_and(Chain::is_minimized)
    }

    /// Puts the frames that belong to `refresh` on screen, under the interface as
    /// it was last drawn. Does nothing when there are no new ones,
    /// and draws nothing while the window is minimized.
    ///
    /// Not while a step of a resize is under way: the window's thread answers that
    /// with a frame of its own, which has the video too. Nor right after one, when
    /// it would only take a buffer from the next. In a pause of the drag nothing but
    /// this shows the video.
    pub fn present_video(&mut self, refresh: Refresh) {
        let just_drawn = self.interface_at.elapsed() < refresh.interval;
        if self.is_stepping() || (self.is_resizing() && just_drawn) {
            return;
        }
        // The pictures are taken all the same, or they would pile up.
        self.update_mapped_all(refresh);
        if self.owed && !self.is_minimized() {
            self.update_renderers();
            self.compose(Wait::No);
        }
    }

    /// The next value of the handover semaphore.
    fn next_handover(&self) -> u64 {
        let value = self.handover_value.get() + 1;
        self.handover_value.set(value);
        value
    }

    /// Draws the mapped pictures and the interface into the next frame of the
    /// chain and shows it. Returns whether that worked.
    #[allow(
        clippy::cast_precision_loss,
        reason = "window and video sizes are well inside f32's exact integer range"
    )]
    fn compose(&mut self, wait: Wait) -> bool {
        let Some(chain) = self.chain.as_ref() else {
            return false;
        };
        let Some(acquired) = chain.begin(wait) else {
            return false;
        };
        let (width, height) = (acquired.width, acquired.height);

        #[allow(
            clippy::cast_precision_loss,
            reason = "window sizes are well inside f32's exact integer range"
        )]
        let (ui_width_f, ui_height_f) = (self.width as f32, self.height as f32);
        let mut target = acquired.frame;
        let full = pl::pl_rect2df {
            x0: 0.0,
            y0: 0.0,
            x1: ui_width_f,
            y1: ui_height_f,
        };

        // Per-tile video passes: each mapped frame letterboxed into its
        // tile's rect.
        let (passes, pass_count) = {
            let zero = pl::pl_rect2df {
                x0: 0.0,
                y0: 0.0,
                x1: 0.0,
                y1: 0.0,
            };
            let mut passes = [(zero, None); MAX_PASSES];
            let mut n = 0;
            for (key, mapped) in &self.mapped {
                if n >= passes.len() {
                    break;
                }
                if let Some(rect) = self.rects.get(&key.channel) {
                    passes[n] = (
                        fit_rect(*rect, mapped.frame.width(), mapped.frame.height()),
                        Some((key, mapped)),
                    );
                    n += 1;
                }
            }
            (passes, n)
        };
        for (key, renderer) in &mut self.renderers {
            let shown = passes[..pass_count]
                .iter()
                .any(|(_, stream)| stream.is_some_and(|(shown, _)| shown == key));
            if !shown {
                renderer.picture.forget_picture();
            }
        }

        // The interface is transparent wherever nothing is painted, so the video
        // shows through it and controls can sit on the picture.
        let part = pl::pl_overlay_part {
            src: full,
            dst: full,
            color: [1.0, 1.0, 1.0, 1.0],
        };
        let overlay = self.ui_overlay(&part);

        // ZGUI just finished a pass into the interface texture, so it is in
        // `COLOR_ATTACHMENT_OPTIMAL`; hand it to libplacebo and take it back.
        // Being on one queue puts that pass first and does not make libplacebo wait
        // for its pixels. Only the semaphore does.
        if std::mem::take(&mut self.interface_drawn) {
            self.interface_done = self.next_handover();
            Placebo::signal_after(&self.gpu, self.handover, self.interface_done);
        }
        self.placebo.release(
            self.ui,
            pl::VkImageLayout::VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            pl::pl_vulkan_sem {
                sem: self.handover,
                value: self.interface_done,
            },
        );
        // Video first (no overlays), then the interface blended over it.
        // The target is cleared once: here when there is video, otherwise
        // by the overlay pass, which clears unless told not to (measured
        // black tiles when it did).
        let window_crop = target.crop;
        target.overlays = std::ptr::null();
        target.num_overlays = 0;
        let mut rendered = true;
        if pass_count > 0 {
            self.placebo.clear(&target);
            let white = chain.hdr().then(crate::chain::sdr_white);
            for (crop, stream) in &passes[..pass_count] {
                let Some((key, mapped)) = stream else {
                    continue;
                };
                let drawn = self.renderers.get_mut(*key).and_then(|renderer| {
                    let preset = if renderer.main {
                        self.main_preset.as_ref()
                    } else {
                        self.tile_preset.as_ref()
                    };
                    target.crop = *crop;
                    let picture = Picture {
                        frame: &mapped.pl_frame,
                        serial: mapped.serial,
                    };
                    Some(renderer.present(&picture, &target, preset?, white, &mut self.problems))
                });
                let drawn = drawn.unwrap_or(Drawn::Failed);
                self.tally.count(drawn);
                rendered &= drawn != Drawn::Failed;
            }
            self.tally.window();
        }
        target.crop = window_crop;
        target.overlays = &raw const overlay;
        target.num_overlays = 1;
        rendered &= self.placebo.render_overlays(&target, pass_count > 0);
        if !rendered {
            tracing::warn!(target: "ui", "libplacebo: render failed for {width}x{height}");
        }

        let value = self.next_handover();
        let held = self.placebo.hold(
            self.ui,
            pl::VkImageLayout::VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            pl::pl_vulkan_sem {
                sem: self.handover,
                value,
            },
        );
        if held {
            self.interface_done = value;
            self.placebo.stage_wait(&self.gpu, self.handover, value);
        } else {
            tracing::warn!(target: "ui", "libplacebo: failed to take the interface texture back");
        }

        // Declare the frame's own extent, not the surface's possibly stale one.
        let scale = self
            .inner
            .target()
            .map_or(1.0, |target| f64::from(target.scale.get()));
        let shown = chain.end(width, height, scale, wait);
        self.owed &= !shown;
        shown
    }

    /// What became of a frame of ZGUI's.
    fn present(&mut self, outcome: FrameOutcome) -> FrameOutcome {
        self.interface_at = Instant::now();
        self.follow();
        self.update_mapped_all(self.refresh);
        self.update_renderers();
        if !self.compose(Wait::Compositor) {
            return outcome;
        }
        // The frame reached the screen through this chain, whatever the
        // inner wgpu renderer's own present outcome was: it renders into
        // a texture for the composite above and never presents to a
        // surface itself, so it commonly reports `Skipped`. Passing that
        // through asks the loop for an immediate retry frame
        // (`wants_another_frame`), doubling every tick's draw+composite
        // work on the shared iGPU (measured: ~123 draws/s against a
        // 16 ms tick, presented frames capped near half the put rate).
        match outcome {
            FrameOutcome::Presented(_) => outcome,
            _ => FrameOutcome::Presented(FrameStats {
                draw_calls: 1,
                vector_passes: 0,
                damage_px: 0,
                bytes_uploaded: 0,
                memory: self.memory(),
            }),
        }
    }
}

/// Most video passes one frame draws: every tile of a full wall.
const MAX_PASSES: usize = crate::app::WALL_CAP;

/// Letterboxes a `video_width`×`video_height` image into `area`
/// (physical px), centered, preserving aspect.
#[allow(
    clippy::cast_precision_loss,
    reason = "video sizes are well inside f32's exact integer range"
)]
fn fit_rect(area: VideoRect, video_width: u32, video_height: u32) -> pl::pl_rect2df {
    let (x, y, w, h) = area;
    let vw = video_width.max(1) as f32;
    let vh = video_height.max(1) as f32;
    let scale = (w / vw).min(h / vh);
    let (dw, dh) = (vw * scale, vh * scale);
    pl::pl_rect2df {
        x0: x + (w - dw) / 2.0,
        y0: y + (h - dh) / 2.0,
        x1: x + (w - dw) / 2.0 + dw,
        y1: y + (h - dh) / 2.0 + dh,
    }
}

impl Drop for UiRenderer {
    fn drop(&mut self) {
        self.placebo.finish();
        let keys: Vec<StreamKey> = self.mapped.keys().cloned().collect();
        for key in keys {
            self.unmap_key(&key);
        }
        for mut mapped in self.retired.drain(..) {
            self.mapper.unmap(&self.placebo, &mut mapped.pl_frame);
        }
        GPU_STUCK.store(false, Ordering::Relaxed);
        self.mapper.destroy(&self.placebo);
        self.placebo.destroy_texture(&mut self.ui);
        self.placebo
            .destroy_semaphore(&self.gpu, &mut self.handover);
    }
}

impl Renderer for UiRenderer {
    fn capabilities(&self) -> RenderCapabilities {
        self.inner.capabilities()
    }

    fn configure(&mut self, target: RenderTarget) {
        let width = u32::try_from(target.size.width).unwrap_or(0);
        let height = u32::try_from(target.size.height).unwrap_or(0);
        if width == 0 || height == 0 {
            self.inner.configure(target);
            return;
        }
        if width == self.width && height == self.height {
            self.inner.configure(target);
            return;
        }
        // KWin computes the final frame position from the geometry declared at
        // the start of a maximize. Declare the new extent now, before the
        // swapchain is rebuilt, so the window lands at the origin instead of
        // centered on its old size.
        if let Some(chain) = self.chain.as_ref() {
            chain.declare(width, height, target.scale.get());
        }
        self.apply_configure(target);
    }

    fn target(&self) -> Option<RenderTarget> {
        self.inner.target()
    }

    fn draw(&mut self, scene: &Scene, damage: &DamageSet) -> FrameOutcome {
        if let Some(chain) = self.chain.as_mut() {
            // A display setting that needs a new chain is followed before this
            // frame acquires one: a chain's color space is fixed at its creation.
            chain.apply_display();
        }
        if !self.inner.present_into(0) {
            tracing::warn!(target: "ui", "the UI texture was not supplied");
        }
        let outcome = self.inner.draw(scene, damage);
        self.interface_drawn = true;
        self.present(outcome)
    }

    fn shifts_composed_pixels(&self) -> bool {
        self.inner.shifts_composed_pixels()
    }

    fn composed_survives_configure(&self) -> bool {
        self.inner.composed_survives_configure()
    }

    fn shift_composed(&mut self, shift: ScrollShift) {
        self.inner.shift_composed(shift);
    }

    fn register_external(&mut self, texture: ExternalTexture) -> TextureHandle {
        self.inner.register_external(texture)
    }

    fn release_external(&mut self, handle: TextureHandle) {
        self.inner.release_external(handle);
    }

    fn memory(&self) -> MemoryReport {
        self.inner.memory()
    }

    fn vector_status(&self) -> VectorStatus {
        self.inner.vector_status()
    }

    fn target_pool(&self) -> TargetPoolReport {
        self.inner.target_pool()
    }

    fn release_cached_targets(&mut self) -> u64 {
        self.inner.release_cached_targets()
    }

    fn release_idle_resources(&mut self) -> u64 {
        self.inner.release_idle_resources()
    }

    fn acquire_block(&self) -> Duration {
        self.inner.acquire_block()
    }

    fn present_held(&mut self) -> FrameOutcome {
        self.inner.present_held()
    }

    fn texture_sink(&mut self) -> &mut dyn TextureSink {
        self.inner.texture_sink()
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        self.inner.as_any_mut()
    }

    fn as_any(&self) -> Option<&dyn Any> {
        self.inner.as_any()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterboxing_centers_and_preserves_aspect() {
        // 16:9 into a square area: full width, centered vertically.
        let rect = fit_rect((10.0, 20.0, 1920.0, 1920.0), 1920, 1080);
        assert_eq!(
            (rect.x0, rect.y0, rect.x1, rect.y1),
            (10.0, 440.0, 1930.0, 1520.0)
        );
        // Portrait into landscape: full height, centered horizontally.
        let rect = fit_rect((0.0, 0.0, 1920.0, 1080.0), 1080, 1920);
        assert_eq!(
            (rect.x0, rect.y0, rect.x1, rect.y1),
            (656.25, 0.0, 1263.75, 1080.0)
        );
        // Exact fit is the identity.
        let rect = fit_rect((5.0, 5.0, 1280.0, 720.0), 1280, 720);
        assert_eq!(
            (rect.x0, rect.y0, rect.x1, rect.y1),
            (5.0, 5.0, 1285.0, 725.0)
        );
    }
}
