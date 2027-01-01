//! libplacebo on the wgpu Vulkan device.
//!
//! The device is imported, not created: wgpu owns it and libplacebo shares the
//! instance, physical device, device and graphics queue.

use std::cell::RefCell;
use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::c_char;
use std::path::Path;
use std::ptr;
use std::rc::Rc;
use std::rc::Weak;
use std::sync::Arc;
use std::time::Instant;

use ash::vk;
use ash::vk::Handle as _;
use eros::Context as _;
use libplacebo_sys as pl;
use zgui::surface::wgpu;
use zgui_render_wgpu::Gpu;

use crate::presets::Preset;

pub struct Placebo {
    log: pl::pl_log,
    vulkan: pl::pl_vulkan,
    gpu: pl::pl_gpu,
    /// Draws the interface. The streams are drawn by [`Filter`]s.
    renderer: pl::pl_renderer,
    /// The filters there are, for the next stream that needs one like them.
    filters: RefCell<Vec<Weak<Filter>>>,
    /// Compiled shaders, kept between runs.
    cache: pl::pl_cache,
    /// The folder `cache` reads and writes, which holds a pointer to this.
    _cache_folder: Option<CString>,
    /// The imported device's function tables, for what libplacebo cannot do
    /// itself (importing D3D12 textures).
    #[cfg(windows)]
    device: ash::Device,
    #[cfg(windows)]
    instance: ash::Instance,
    /// Keeps the Vulkan loader alive for the `get_proc_addr` pointer below.
    _entry: ash::Entry,
}

impl Placebo {
    pub fn import(gpu: &Gpu) -> eros::Result<Self> {
        // SAFETY: `as_hal` only asks that the resource behind the guard is not
        // destroyed while borrowed. Both wgpu handles live for the call.
        let hal_adapter = unsafe { gpu.adapter().as_hal::<wgpu::hal::api::Vulkan>() }
            .context("the video device is not Vulkan")?;
        // SAFETY: as above.
        let hal_device = unsafe { gpu.device().as_hal::<wgpu::hal::api::Vulkan>() }
            .context("the video device is not Vulkan")?;

        let log_params = pl::pl_log_params {
            log_cb: Some(log_message),
            log_level: pl::pl_log_level::PL_LOG_INFO,
            ..Default::default()
        };
        // SAFETY: the parameters are a live local and libplacebo returns an
        // owned log or null.
        let mut log = unsafe { pl::siphon_pl_log_create(&log_params) };
        eros::ensure!(!log.is_null(), "libplacebo refused to create a log");

        let instance = hal_adapter.shared_instance().raw_instance();
        // SAFETY: loading the system Vulkan loader; `Placebo` owns the entry for
        // as long as any pointer derived from it is used.
        let entry = unsafe { ash::Entry::load() }.context("load vulkan-1.dll")?;
        // SAFETY: both are the same Vulkan entry point, differing only in the
        // bindings' spelling of the handle types. The ABI and size are identical.
        let get_proc_addr: pl::PFN_vkGetInstanceProcAddr =
            unsafe { std::mem::transmute(entry.static_fn().get_instance_proc_addr) };
        let extensions: Vec<*const c_char> = hal_device
            .enabled_device_extensions()
            .iter()
            .map(|name| name.as_ptr())
            .collect();

        // libplacebo's required features, built here instead of referencing its
        // exported data symbol, which the import library does not alias directly.
        let mut vk12 = vk::PhysicalDeviceVulkan12Features::default()
            .host_query_reset(true)
            .timeline_semaphore(true);
        let mut barriers = vk::PhysicalDeviceSynchronization2Features::default()
            .synchronization2(crate::gpu::synchronization2(&hal_adapter));
        vk12.p_next = (&raw mut barriers).cast();
        let features = pl::VkPhysicalDeviceFeatures2 {
            sType: pl::VkStructureType::VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            pNext: (&raw mut vk12).cast(),
            ..Default::default()
        };

        #[allow(
            clippy::needless_update,
            reason = "`pl_vulkan_queue` gains `flags` after libplacebo 7.360; the update keeps this compiling on both"
        )]
        let params = pl::pl_vulkan_import_params {
            instance: instance.handle().as_raw() as usize as *mut pl::VkInstance_T,
            get_proc_addr,
            phys_device: hal_device.raw_physical_device().as_raw() as usize
                as *mut pl::VkPhysicalDevice_T,
            device: hal_device.raw_device().handle().as_raw() as usize as *mut pl::VkDevice_T,
            extensions: extensions.as_ptr(),
            num_extensions: std::os::raw::c_int::try_from(extensions.len()).unwrap_or(0),
            // `pl_vulkan_queue` gained `flags` after 7.360, which is what
            // Fedora ships; the default fills it in where it exists.
            queue_graphics: pl::pl_vulkan_queue {
                index: hal_device.queue_family_index(),
                count: 1,
                ..Default::default()
            },
            // No dedicated compute or transfer queues: libplacebo falls back to
            // the graphics queue.
            queue_compute: pl::pl_vulkan_queue::default(),
            queue_transfer: pl::pl_vulkan_queue::default(),
            features: &raw const features,
            lock_queue: None,
            unlock_queue: None,
            queue_ctx: ptr::null_mut(),
            // Peak detection, error diffusion and many user shaders are compute
            // shaders, and polar scalers are faster as one. The switch is for a
            // driver that turns out not to cope.
            no_compute: std::env::var_os("SIPHON_NO_COMPUTE").is_some(),
            max_glsl_version: 0,
            max_api_version: 0,
        };

        // SAFETY: every handle and extension pointer above belongs to the live
        // wgpu device, and the required-features structure is libplacebo's own.
        let mut vulkan = unsafe { pl::pl_vulkan_import(log, &params) };
        if vulkan.is_null() {
            // SAFETY: the log was created just above and is destroyed once.
            unsafe { pl::pl_log_destroy(&raw mut log) };
            eros::bail!("libplacebo refused to import the Vulkan device");
        }

        // SAFETY: a successfully imported `pl_vulkan` owns a `pl_gpu`.
        let gpu = unsafe { (*vulkan).gpu };
        // SAFETY: the log and GPU are live; libplacebo returns a renderer or null.
        let renderer = unsafe { pl::pl_renderer_create(log, gpu) };
        if renderer.is_null() {
            // SAFETY: both were created above, are owned here, and are
            // destroyed once, in dependency order.
            unsafe {
                pl::pl_vulkan_destroy(&raw mut vulkan);
                pl::pl_log_destroy(&raw mut log);
            }
            eros::bail!("libplacebo refused to create a renderer");
        }

        let cache_folder = shader_cache_folder();
        let cache = create_cache(log, cache_folder.as_deref());
        // SAFETY: the GPU is live, and the cache is destroyed after it.
        unsafe { pl::pl_gpu_set_cache(gpu, cache) };

        Ok(Self {
            cache,
            _cache_folder: cache_folder,
            #[cfg(windows)]
            device: hal_device.raw_device().clone(),
            #[cfg(windows)]
            instance: instance.clone(),
            log,
            vulkan,
            gpu,
            renderer,
            filters: RefCell::default(),
            _entry: entry,
        })
    }

    #[cfg(any(test, target_os = "linux"))]
    pub const fn gpu(&self) -> pl::pl_gpu {
        self.gpu
    }

    /// The imported Vulkan context, used to create a swapchain on this device.
    pub const fn vulkan(&self) -> pl::pl_vulkan {
        self.vulkan
    }

    #[cfg(windows)]
    pub const fn device(&self) -> &ash::Device {
        &self.device
    }

    #[cfg(windows)]
    pub const fn instance(&self) -> &ash::Instance {
        &self.instance
    }

    /// Releases a wrapped image another API wrote: libplacebo acquires it
    /// from the external queue family once `semaphore` reaches `value`.
    #[cfg(windows)]
    pub fn release_external(&self, texture: pl::pl_tex, semaphore: u64, value: u64) {
        let params = pl::pl_vulkan_release_params {
            tex: texture,
            layout: pl::VkImageLayout::VK_IMAGE_LAYOUT_GENERAL,
            qf: vk::QUEUE_FAMILY_EXTERNAL,
            semaphore: pl::pl_vulkan_sem {
                sem: semaphore as usize as *mut pl::VkSemaphore_T,
                value,
            },
        };
        // SAFETY: the texture is held by us, the semaphore is a live timeline
        // semaphore, and the writer leaves the image in the general layout.
        unsafe { pl::pl_vulkan_release_ex(self.gpu, &params) };
    }

    /// Releases a wrapped image whose content is not needed: libplacebo draws into
    /// it once `semaphore` reaches `value`.
    #[cfg(windows)]
    pub fn release_discarded(&self, texture: pl::pl_tex, semaphore: vk::Semaphore, value: u64) {
        let params = pl::pl_vulkan_release_params {
            tex: texture,
            layout: pl::VkImageLayout::VK_IMAGE_LAYOUT_UNDEFINED,
            qf: vk::QUEUE_FAMILY_IGNORED,
            semaphore: pl::pl_vulkan_sem {
                sem: semaphore.as_raw() as usize as *mut pl::VkSemaphore_T,
                value,
            },
        };
        // SAFETY: the texture is held by us and the semaphore is a live timeline
        // semaphore.
        unsafe { pl::pl_vulkan_release_ex(self.gpu, &params) };
    }

    /// Wraps a `VkImage` someone else owns into a libplacebo texture.
    ///
    /// The image must have been created with `usage` and stay alive until
    /// [`Placebo::destroy_texture`] has run on the returned texture.
    pub fn wrap(
        &self,
        image: vk::Image,
        width: u32,
        height: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> eros::Result<pl::pl_tex> {
        let params = pl::pl_vulkan_wrap_params {
            image: image.as_raw() as usize as *mut pl::VkImage_T,
            aspect: vk::ImageAspectFlags::COLOR.as_raw(),
            width: std::os::raw::c_int::try_from(width).unwrap_or(0),
            height: std::os::raw::c_int::try_from(height).unwrap_or(0),
            // Zero, not one: libplacebo spells "2D" as a missing depth.
            depth: 0,
            format: vk_format(format),
            usage: usage.as_raw(),
            ..Default::default()
        };
        // SAFETY: the image lives on this GPU's device and matches the description.
        let texture = unsafe { pl::pl_vulkan_wrap(self.gpu, &params) };
        eros::ensure!(!texture.is_null(), "libplacebo refused to wrap the image");
        Ok(texture)
    }

    /// Destroys a texture from [`Placebo::wrap`] (or `pl_tex_create`).
    pub fn destroy_texture(&self, texture: &mut pl::pl_tex) {
        // SAFETY: the texture came from this GPU and is destroyed once.
        unsafe { pl::pl_tex_destroy(self.gpu, texture) };
    }

    /// Hands a wrapped image back to libplacebo, saying what layout it is in and
    /// what to wait for before it is used: nothing when `semaphore` is null.
    ///
    /// Wrapped images start held by their owner; every `pl_tex` call before a
    /// release is undefined behavior.
    pub fn release(
        &self,
        texture: pl::pl_tex,
        layout: pl::VkImageLayout,
        semaphore: pl::pl_vulkan_sem,
    ) {
        let params = pl::pl_vulkan_release_params {
            tex: texture,
            layout,
            qf: u32::MAX,
            semaphore,
        };
        // SAFETY: the texture is held by us and the layout describes the image.
        unsafe { pl::pl_vulkan_release_ex(self.gpu, &params) };
    }

    /// Takes a wrapped image back, transitioning it to `layout` on the way.
    pub fn hold(
        &self,
        texture: pl::pl_tex,
        layout: pl::VkImageLayout,
        semaphore: pl::pl_vulkan_sem,
    ) -> bool {
        let params = pl::pl_vulkan_hold_params {
            tex: texture,
            layout,
            qf: u32::MAX,
            semaphore,
            ..Default::default()
        };
        // SAFETY: libplacebo owns the texture and finishes with it before the
        // semaphore fires.
        unsafe { pl::pl_vulkan_hold_ex(self.gpu, &params) }
    }

    /// Takes a wrapped image back for another API to read: released to the
    /// external queue family in the general layout, once `semaphore` reaches
    /// `value`.
    #[cfg(windows)]
    pub fn hold_external(&self, texture: pl::pl_tex, semaphore: vk::Semaphore, value: u64) -> bool {
        let params = pl::pl_vulkan_hold_params {
            tex: texture,
            layout: pl::VkImageLayout::VK_IMAGE_LAYOUT_GENERAL,
            qf: vk::QUEUE_FAMILY_EXTERNAL,
            semaphore: pl::pl_vulkan_sem {
                sem: semaphore.as_raw() as usize as *mut pl::VkSemaphore_T,
                value,
            },
            ..Default::default()
        };
        // SAFETY: libplacebo owns the texture and signals the live timeline
        // semaphore when it is done with it.
        let held = unsafe { pl::pl_vulkan_hold_ex(self.gpu, &params) };
        // The other API waits on the GPU, so the work must have been submitted.
        // SAFETY: the GPU is live.
        unsafe { pl::pl_gpu_flush(self.gpu) };
        held
    }

    /// Makes the next work wgpu submits wait until `semaphore` reaches `value`,
    /// which libplacebo signals once it is done with a held texture.
    pub fn stage_wait(&self, gpu: &Gpu, semaphore: pl::VkSemaphore, value: u64) {
        // Both share one queue, so the signal has to be submitted before the
        // wait is.
        // SAFETY: the GPU is live.
        unsafe { pl::pl_gpu_flush(self.gpu) };
        with_queue(gpu, |queue| {
            let semaphore = vk_semaphore(semaphore);
            // At most one: a frame can end without wgpu submitting anything.
            queue.remove_wait_semaphore(semaphore);
            queue.add_wait_semaphore(semaphore, Some(value), vk::PipelineStageFlags::ALL_COMMANDS);
        });
    }

    /// Signals `semaphore` with `value` once the work wgpu has submitted so far is
    /// done.
    pub fn signal_after(gpu: &Gpu, semaphore: pl::VkSemaphore, value: u64) {
        with_queue(gpu, |queue| {
            queue.add_signal_semaphore(vk_semaphore(semaphore), Some(value));
        });
        // ZGUI may not have submitted anything after the last signal.
        gpu.queue().submit([]);
    }

    /// A timeline semaphore for the wrap/hold handovers.
    pub fn create_semaphore(&self) -> pl::VkSemaphore {
        let params = pl::pl_vulkan_sem_params {
            type_: pl::VkSemaphoreType::VK_SEMAPHORE_TYPE_TIMELINE,
            initial_value: 0,
            ..Default::default()
        };
        // SAFETY: the GPU is live; the returned handle is destroyed with
        // [`Placebo::destroy_semaphore`].
        unsafe { pl::pl_vulkan_sem_create(self.gpu, &params) }
    }

    /// Destroys a semaphore from [`Placebo::create_semaphore`], taking back a
    /// wait [`Placebo::stage_wait`] left behind.
    pub fn destroy_semaphore(&self, gpu: &Gpu, semaphore: &mut pl::VkSemaphore) {
        with_queue(gpu, |queue| {
            queue.remove_wait_semaphore(vk_semaphore(*semaphore));
        });
        self.finish();
        // SAFETY: the semaphore came from this GPU and is destroyed once.
        unsafe { pl::pl_vulkan_sem_destroy(self.gpu, semaphore) };
    }

    /// Wraps a wgpu texture that was created `Bgra8Unorm` with
    /// `RENDER_ATTACHMENT | TEXTURE_BINDING`, which is what ZGUI draws into.
    pub fn wrap_wgpu(&self, texture: &wgpu::Texture) -> eros::Result<pl::pl_tex> {
        eros::ensure!(
            texture.format() == wgpu::TextureFormat::Bgra8Unorm,
            "the interface texture is not Bgra8Unorm"
        );
        // SAFETY: `as_hal` only asks that the texture outlives the borrow.
        let hal = unsafe { texture.as_hal::<wgpu::hal::api::Vulkan>() }
            .context("the interface texture is not Vulkan")?;
        // SAFETY: the texture is alive and owned by the caller, who keeps it
        // until the returned texture is destroyed.
        let image = unsafe { hal.raw_handle() };
        let size = texture.size();
        self.wrap(
            image,
            size.width,
            size.height,
            vk::Format::B8G8R8A8_UNORM,
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST,
        )
    }

    /// Draws the target's overlays, and nothing else.
    ///
    /// `skip_target_clearing` matters for compositing over what is already in
    /// the target: this pass clears it unconditionally otherwise (measured:
    /// only the UI survived, every video tile black).
    pub fn render_overlays(&self, target: &pl::pl_frame, skip_target_clearing: bool) -> bool {
        let params = pl::pl_render_params {
            skip_target_clearing,
            ..Default::default()
        };
        // SAFETY: the target describes live textures on this GPU, and the
        // params hold no pointers.
        unsafe { pl::pl_render_image(self.renderer, ptr::null(), target, &params) }
    }

    /// Makes the whole target black, for pictures that then only draw their own
    /// part of it.
    pub fn clear(&self, target: &pl::pl_frame) {
        let black = [0.0f32, 0.0, 0.0, 1.0];
        // SAFETY: the target describes live textures on this GPU, and the
        // color is the four values the call reads.
        unsafe { pl::pl_frame_clear_rgba(self.gpu, target, black.as_ptr()) };
    }

    /// Blocks until every submission on the GPU has completed.
    pub fn finish(&self) {
        // SAFETY: the GPU is live for the borrow.
        unsafe { pl::pl_gpu_finish(self.gpu) };
    }

    /// Waits until no pending GPU work uses `tex`, or until `deadline`. Returns
    /// whether it is free. Unlike `finish` (a full device drain), this waits only
    /// for this texture's last use, so VAAPI decode submissions queued meanwhile
    /// are not stalled behind every present.
    pub fn wait_texture(&self, tex: pl::pl_tex, deadline: Instant) -> bool {
        if tex.is_null() {
            return true;
        }
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let nanos = u64::try_from(left.as_nanos()).unwrap_or(u64::MAX);
            // It may return early with the texture still in use.
            // SAFETY: `tex` is a live texture on this GPU.
            if !unsafe { pl::pl_tex_poll(self.gpu, tex, nanos) } {
                return true;
            }
            if left.is_zero() {
                return false;
            }
        }
    }
}

/// A libplacebo renderer that draws streams.
///
/// It keeps its shaders, its scalers' tables and its intermediate textures from
/// frame to frame, some 30 MB at 1440p. Streams that need the same ones share it.
struct Filter {
    raw: pl::pl_renderer,
    /// What it draws. `None` until it has drawn, and for an HDR stream, whose
    /// measured peak it keeps too.
    job: RefCell<Option<Job>>,
    /// The GPU it is on, which has to outlive it.
    _placebo: Rc<Placebo>,
}

/// Everything a [`Filter`] keeps things for.
#[derive(Clone)]
struct Job {
    preset: Arc<Preset>,
    /// The size of the source and of the picture made from it.
    sizes: [[i32; 2]; 2],
    formats: [pl::pl_fmt; 2],
    colors: [pl::pl_color_space; 2],
}

impl Job {
    fn same(&self, other: &Self) -> bool {
        let same = |index: usize| {
            // SAFETY: both are live color spaces.
            unsafe { pl::pl_color_space_equal(&self.colors[index], &other.colors[index]) }
        };
        Arc::ptr_eq(&self.preset, &other.preset)
            && self.sizes == other.sizes
            && self.formats == other.formats
            && same(0)
            && same(1)
    }
}

impl Filter {
    fn new(placebo: &Rc<Placebo>) -> eros::Result<Rc<Self>> {
        // SAFETY: the log and GPU are live.
        let raw = unsafe { pl::pl_renderer_create(placebo.log, placebo.gpu) };
        eros::ensure!(!raw.is_null(), "libplacebo refused to create a renderer");
        let filter = Rc::new(Self {
            raw,
            job: RefCell::default(),
            _placebo: Rc::clone(placebo),
        });
        let mut filters = placebo.filters.borrow_mut();
        filters.retain(|filter| filter.strong_count() > 0);
        filters.push(Rc::downgrade(&filter));
        drop(filters);
        Ok(filter)
    }

    fn draws(&self, job: &Job) -> bool {
        self.job.borrow().as_ref().is_some_and(|own| own.same(job))
    }
}

impl Drop for Filter {
    fn drop(&mut self) {
        // SAFETY: created in `new` and destroyed once, before its GPU.
        unsafe { pl::pl_renderer_destroy(&raw mut self.raw) };
    }
}

/// What draws one stream, from frame to frame.
///
/// The window is put together again for every change in the interface, and most
/// of those bring no new frame. The finished picture is therefore kept, and
/// copied until something it was made from changes.
pub struct PictureRenderer {
    filter: Rc<Filter>,
    /// The finished picture, as large as its place in the window. Null until
    /// there is one.
    kept: pl::pl_tex,
    /// What `kept` was made from, while it holds a whole picture.
    made_from: Option<Ingredients>,
    /// The place the last picture had.
    last_place: Option<Place>,
    /// The GPU it is on, which has to outlive it.
    placebo: Rc<Placebo>,
}

/// One decoded frame to draw. No two frames of a stream have the same `serial`.
pub struct Picture<'a> {
    pub frame: &'a pl::pl_frame,
    pub serial: u64,
}

/// How a picture got into the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drawn {
    /// Scaled and tone mapped now.
    Filtered,
    /// Copied from the last time.
    Reused,
    Failed,
}

/// Everything a finished picture depends on.
struct Ingredients {
    serial: u64,
    preset: Arc<Preset>,
    format: pl::pl_fmt,
    color: pl::pl_color_space,
    white: Option<f32>,
}

impl Ingredients {
    fn same(&self, other: &Self) -> bool {
        self.serial == other.serial
            && Arc::ptr_eq(&self.preset, &other.preset)
            && self.format == other.format
            && self.white == other.white
            // SAFETY: both are live color spaces.
            && unsafe { pl::pl_color_space_equal(&self.color, &other.color) }
    }
}

/// The pixels a picture covers, and its exact edges measured from the first of
/// them. libplacebo rounds the edges and moves the source by what it rounded
/// off, so a picture drawn at the origin with these edges is the same one.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
    width: i32,
    height: i32,
    edges: [f32; 4],
}

impl Place {
    /// The place of `crop` in a target of this size, and its first pixel.
    /// `None` when it covers no pixel.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "window sizes are well inside f32's exact integer range"
    )]
    fn of(crop: &pl::pl_rect2df, width: i32, height: i32) -> Option<(Self, (i32, i32))> {
        // As libplacebo rounds them.
        let round = |edge: f32, limit: i32| edge.clamp(0.0, limit as f32).round() as i32;
        let (x0, x1) = (round(crop.x0, width), round(crop.x1, width));
        let (y0, y1) = (round(crop.y0, height), round(crop.y1, height));
        let (left, top) = (x0 as f32, y0 as f32);
        let place = Self {
            width: x1 - x0,
            height: y1 - y0,
            edges: [crop.x0 - left, crop.y0 - top, crop.x1 - left, crop.y1 - top],
        };
        (place.width > 0 && place.height > 0).then_some((place, (x0, y0)))
    }
}

impl PictureRenderer {
    pub fn new(placebo: &Rc<Placebo>) -> eros::Result<Self> {
        Ok(Self {
            filter: Filter::new(placebo)?,
            kept: ptr::null(),
            made_from: None,
            last_place: None,
            placebo: Rc::clone(placebo),
        })
    }

    /// Puts a picture into the target's crop with a preset, filtering it only
    /// when the last one cannot be used again.
    ///
    /// `white` is how bright the interface's white is on an HDR target, in
    /// nits, and `None` on an SDR one. Nothing outside the crop is touched.
    pub fn present(
        &mut self,
        picture: &Picture<'_>,
        target: &pl::pl_frame,
        loaded: &LoadedPreset,
        white: Option<f32>,
    ) -> Drawn {
        let window = target.planes[0].texture;
        // SAFETY: the target describes a live texture.
        let window_params = unsafe { (*window).params };
        let place = Place::of(&target.crop, window_params.w, window_params.h);
        let shape = place.map(|(place, _)| place);
        // While the tile changes size, a kept picture would never be used, and
        // its texture would be made anew for every step.
        let settled = self.last_place == shape;
        self.last_place = shape;
        let copyable = window_params.blit_dst && !target.planes[0].flipped;
        let Some((place, origin)) = place.filter(|_| settled && copyable) else {
            self.forget_picture();
            return self.filter(picture.frame, target, loaded, white);
        };
        let wanted = Ingredients {
            serial: picture.serial,
            preset: Arc::clone(&loaded.preset),
            format: window_params.format,
            color: target.color,
            white,
        };
        if self
            .made_from
            .as_ref()
            .is_some_and(|made| made.same(&wanted))
        {
            self.copy_kept(window, place, origin);
            return Drawn::Reused;
        }
        self.share(picture.frame, &wanted, place);
        self.made_from = None;
        let params = pl::pl_tex_params {
            w: place.width,
            h: place.height,
            format: window_params.format,
            renderable: true,
            // Some of libplacebo's last steps are compute shaders where the
            // target allows it.
            storable: window_params.storable,
            blit_src: true,
            // libplacebo clears a target it is told to clear with a blit.
            blit_dst: true,
            ..Default::default()
        };
        // SAFETY: the texture is ours, null or live, and the format is the
        // target's own.
        if !unsafe { pl::pl_tex_recreate(self.placebo.gpu, &raw mut self.kept, &params) } {
            return self.filter(picture.frame, target, loaded, white);
        }
        let mut own = *target;
        own.planes[0].texture = self.kept;
        let [x0, y0, x1, y1] = place.edges;
        own.crop = pl::pl_rect2df { x0, y0, x1, y1 };
        let drawn = self.filter(picture.frame, &own, loaded, white);
        if drawn == Drawn::Filtered {
            self.made_from = Some(wanted);
            self.copy_kept(window, place, origin);
        }
        drawn
    }

    /// Moves to the filter that draws pictures like this one already, or away
    /// from one that other streams use for something else.
    fn share(&mut self, image: &pl::pl_frame, wanted: &Ingredients, place: Place) {
        // SAFETY: a mapped frame's first plane is a live texture.
        let source = unsafe { (*image.planes[0].texture).params };
        let job = (!is_hdr(image.color.transfer)).then(|| Job {
            preset: Arc::clone(&wanted.preset),
            sizes: [[source.w, source.h], [place.width, place.height]],
            formats: [source.format, wanted.format],
            colors: [image.color, wanted.color],
        });
        if let Some(job) = &job {
            if self.filter.draws(job) {
                return;
            }
            let like = self.placebo.filters.borrow().iter().find_map(|filter| {
                let filter = filter.upgrade()?;
                filter.draws(job).then_some(filter)
            });
            if let Some(filter) = like {
                self.filter = filter;
                return;
            }
        }
        if Rc::strong_count(&self.filter) > 1 {
            match Filter::new(&self.placebo) {
                Ok(filter) => self.filter = filter,
                // The shared one draws it too, only slower.
                Err(error) => {
                    tracing::warn!(target: "ui", "two streams keep sharing a renderer: {error}");
                    return;
                }
            }
        }
        *self.filter.job.borrow_mut() = job;
    }

    /// Copies the kept picture to its place in `into`.
    fn copy_kept(&self, into: pl::pl_tex, place: Place, (x, y): (i32, i32)) {
        let area = |x: i32, y: i32| pl::pl_rect3d {
            x0: x,
            y0: y,
            z0: 0,
            x1: x + place.width,
            y1: y + place.height,
            z1: 1,
        };
        let params = pl::pl_tex_blit_params {
            src: self.kept,
            dst: into,
            src_rc: area(0, 0),
            dst_rc: area(x, y),
            sample_mode: pl::pl_tex_sample_mode::PL_TEX_SAMPLE_NEAREST,
        };
        // SAFETY: both textures are live, of one format, made for blitting, and
        // hold their rectangle.
        unsafe { pl::pl_tex_blit(self.placebo.gpu, &params) };
    }

    /// Frees the kept picture, for a stream that is not on screen or changes
    /// size.
    pub fn forget_picture(&mut self) {
        self.made_from = None;
        if !self.kept.is_null() {
            self.placebo.destroy_texture(&mut self.kept);
        }
    }

    /// Filters a picture into the target's crop, and leaves the rest of the
    /// target as it is.
    fn filter(
        &self,
        image: &pl::pl_frame,
        target: &pl::pl_frame,
        loaded: &LoadedPreset,
        white: Option<f32>,
    ) -> Drawn {
        let (mut image, mut target) = (*image, *target);
        // SDR says nothing about how bright its white is. On an HDR display it
        // is as bright as the interface beside it, unless the preset says.
        if let Some(white) = white
            && !is_hdr(image.color.transfer)
        {
            image.color.hdr.max_luma = loaded.preset.reference_white.unwrap_or(white);
        }
        if let Some(peak) = loaded.preset.target_peak
            && (white.is_some() || !loaded.preset.needs_hdr())
        {
            target.color.hdr.max_luma = peak;
        }
        let mut params = loaded.preset.options.params();
        params.hooks = loaded.hooks.as_ptr();
        params.num_hooks = std::os::raw::c_int::try_from(loaded.hooks.len()).unwrap_or(0);
        params.skip_target_clearing = true;
        // SAFETY: both frames describe live textures on this renderer's GPU,
        // and `loaded` keeps every pointer in the params alive for the call.
        if unsafe { pl::pl_render_image(self.filter.raw, &image, &target, &params) } {
            Drawn::Filtered
        } else {
            Drawn::Failed
        }
    }

    /// What libplacebo gave up on while drawing with `loaded`. It leaves the
    /// step out from then on, so the picture itself does not say.
    pub fn problems(&self, loaded: &LoadedPreset) -> Vec<String> {
        // SAFETY: the renderer is live.
        let errors = unsafe { pl::pl_renderer_get_errors(self.filter.raw) };
        if errors.errors == pl::pl_render_error::PL_RENDER_ERR_NONE {
            return Vec::new();
        }
        let count = usize::try_from(errors.num_disabled_hooks).unwrap_or(0);
        let disabled = if errors.disabled_hooks.is_null() {
            &[]
        } else {
            // SAFETY: the renderer owns `count` signatures until it draws again.
            unsafe { std::slice::from_raw_parts(errors.disabled_hooks, count) }
        };
        let mut problems: Vec<String> = loaded
            .names
            .iter()
            .filter(|(signature, _)| disabled.contains(signature))
            .map(|(_, name)| format!("{name} failed and is off, the log says why"))
            .collect();
        if problems.is_empty() {
            problems.push("this GPU cannot do all of it, the log says why".to_owned());
        }
        problems
    }

    /// Tries again what failed with the preset there was before: libplacebo
    /// turns a step off for good once it fails.
    pub fn forget_errors(&self) {
        // SAFETY: the renderer is live, and null means every error.
        unsafe { pl::pl_renderer_reset_errors(self.filter.raw, ptr::null()) };
    }
}

impl Drop for PictureRenderer {
    fn drop(&mut self) {
        self.forget_picture();
    }
}

/// A preset ready to draw with: its user shaders are loaded on this GPU.
pub struct LoadedPreset {
    pub preset: Arc<Preset>,
    hooks: Vec<*const pl::pl_hook>,
    /// Each hook's signature and its file's name.
    names: Vec<(u64, String)>,
    /// The GPU the shaders are on, which has to outlive them.
    _placebo: Rc<Placebo>,
}

impl LoadedPreset {
    /// Also returns what is wrong with the shaders. One that does not load is
    /// left out.
    pub fn new(placebo: &Rc<Placebo>, preset: Arc<Preset>) -> (Self, Vec<String>) {
        let mut hooks = Vec::new();
        let mut names = Vec::new();
        let mut problems = Vec::new();
        for shader in &preset.shaders {
            let name = shader.path.file_name().unwrap_or_default();
            let name = name.to_string_lossy();
            // SAFETY: the text is a live slice of the length given.
            let hook = unsafe {
                pl::pl_mpv_user_shader_parse(
                    placebo.gpu,
                    shader.text.as_ptr().cast(),
                    shader.text.len(),
                )
            };
            if hook.is_null() {
                problems.push(format!("{name} is not a shader this GPU can run"));
                continue;
            }
            hooks.push(hook);
            // SAFETY: just loaded, and not null.
            names.push((unsafe { (*hook).signature }, name.to_string()));
            for (parameter, value) in &shader.parameters {
                if let Err(problem) = set_parameter(hook, parameter, *value) {
                    problems.push(format!("{name}: {problem}"));
                }
            }
        }
        let loaded = Self {
            preset,
            hooks,
            names,
            _placebo: Rc::clone(placebo),
        };
        (loaded, problems)
    }
}

impl Drop for LoadedPreset {
    fn drop(&mut self) {
        for hook in &mut self.hooks {
            // SAFETY: loaded in `new` and destroyed once, before its GPU.
            // libplacebo keeps their textures until the GPU is done with them.
            unsafe { pl::pl_mpv_user_shader_destroy(hook) };
        }
    }
}

/// Whether a transfer function is an HDR one, which carries absolute
/// brightness or a peak of its own.
const fn is_hdr(transfer: pl::pl_color_transfer) -> bool {
    matches!(
        transfer,
        pl::pl_color_transfer::PL_COLOR_TRC_PQ | pl::pl_color_transfer::PL_COLOR_TRC_HLG
    )
}

/// Sets one of a user shader's parameters (`glsl-shader-opts`).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the value is held to the range the shader declares, in its type"
)]
fn set_parameter(hook: *const pl::pl_hook, name: &str, value: f32) -> Result<(), String> {
    // SAFETY: the hook is live and not in use by a renderer yet.
    let hook = unsafe { &*hook };
    let count = usize::try_from(hook.num_parameters).unwrap_or(0);
    if count == 0 {
        return Err(format!("it has no parameter called {name}"));
    }
    // SAFETY: libplacebo describes `count` parameters here.
    let parameters = unsafe { std::slice::from_raw_parts(hook.parameters, count) };
    let parameter = parameters
        .iter()
        .find(|parameter| {
            // SAFETY: every parameter has a nul-terminated name.
            unsafe { CStr::from_ptr(parameter.name) }.to_bytes() == name.as_bytes()
        })
        .ok_or_else(|| format!("it has no parameter called {name}"))?;
    // SAFETY: the type says which member of each union is in use, and `data`
    // is the live value the shader reads.
    let accepted = unsafe {
        match parameter.type_ {
            pl::pl_var_type::PL_VAR_FLOAT => {
                let accepted = (parameter.minimum.f..=parameter.maximum.f).contains(&value);
                if accepted {
                    (*parameter.data).f = value;
                }
                accepted
            }
            pl::pl_var_type::PL_VAR_SINT => {
                let accepted =
                    (parameter.minimum.i as f32..=parameter.maximum.i as f32).contains(&value);
                if accepted {
                    (*parameter.data).i = value as i32;
                }
                accepted
            }
            pl::pl_var_type::PL_VAR_UINT => {
                let accepted =
                    (parameter.minimum.u as f32..=parameter.maximum.u as f32).contains(&value);
                if accepted {
                    (*parameter.data).u = value as u32;
                }
                accepted
            }
            _ => false,
        }
    };
    if accepted {
        Ok(())
    } else {
        Err(format!("{name} does not take the value {value}"))
    }
}

/// libplacebo's render options, by its own names for them.
///
/// Needs no GPU, so a preset file is checked where it is read.
pub struct Options(pl::pl_options);

// SAFETY: plain memory of ours, which libplacebo ties to no thread.
unsafe impl Send for Options {}
// SAFETY: only `set` writes to it, and takes it exclusively. (`get` does too, and
// is for tests, which keep their options to one thread.)
unsafe impl Sync for Options {}

impl Options {
    /// Everything off.
    pub fn new() -> Self {
        // SAFETY: a null log is allowed and means none: the caller reports what
        // is refused, in words that fit the file it came from.
        Self(unsafe { pl::pl_options_alloc(ptr::null()) })
    }

    /// Sets one option, and returns whether libplacebo knows it and accepts
    /// the value.
    pub fn set(&mut self, key: &str, value: &str) -> bool {
        let (Ok(key), Ok(value)) = (CString::new(key), CString::new(value)) else {
            return false;
        };
        // SAFETY: the options are live and both strings outlive the call.
        unsafe { pl::pl_options_set_str(self.0, key.as_ptr(), value.as_ptr()) }
    }

    /// What one option is set to, as text.
    #[cfg(test)]
    pub fn get(&self, key: &str) -> Option<String> {
        let key = CString::new(key).ok()?;
        // SAFETY: the options are live, and the answer is read before anything
        // else touches them.
        unsafe {
            let data = pl::pl_options_get(self.0, key.as_ptr());
            (!data.is_null()).then(|| CStr::from_ptr((*data).text).to_string_lossy().into_owned())
        }
    }

    /// The parameters to render with. They point into these options.
    pub fn params(&self) -> pl::pl_render_params {
        // SAFETY: the options are live.
        unsafe { (*self.0).params }
    }
}

impl Drop for Options {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` and freed once.
        unsafe { pl::pl_options_free(&raw mut self.0) };
    }
}

/// How much compiled shaders may take on disk before the oldest go.
const SHADER_CACHE_BYTES: u64 = 32 * 1024 * 1024;

/// The folder compiled shaders are kept in, ending in a separator, which is how
/// libplacebo wants it. `None` leaves them in memory: a first use compiles.
fn shader_cache_folder() -> Option<CString> {
    let folder = dirs::cache_dir()?
        .join(crate::service::APP_ID)
        .join("shaders");
    std::fs::create_dir_all(&folder)
        .and_then(|()| prune(&folder, SHADER_CACHE_BYTES))
        .inspect_err(|error| {
            tracing::warn!(target: "ui", "compiled shaders are not kept: {error}");
        })
        .ok()?;
    let mut folder = folder.into_os_string().into_string().ok()?;
    folder.push(std::path::MAIN_SEPARATOR);
    CString::new(folder).ok()
}

/// Deletes the oldest files in `folder` until the rest fit in `limit` bytes.
fn prune(folder: &Path, limit: u64) -> std::io::Result<()> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_file() {
            files.push((metadata.modified()?, metadata.len(), entry.path()));
        }
    }
    files.sort_by_key(|(modified, ..)| std::cmp::Reverse(*modified));
    let mut total = 0;
    for (_, size, path) in files {
        total += size;
        if total > limit {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Passes libplacebo's messages on to the log, which is where a user shader's
/// compile errors end up.
unsafe extern "C" fn log_message(
    _: *mut std::ffi::c_void,
    level: pl::pl_log_level,
    message: *const c_char,
) {
    // SAFETY: libplacebo passes a string that lives for the call.
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    match level {
        pl::pl_log_level::PL_LOG_FATAL | pl::pl_log_level::PL_LOG_ERR => {
            tracing::error!(target: "libplacebo", "{message}");
        }
        pl::pl_log_level::PL_LOG_WARN => tracing::warn!(target: "libplacebo", "{message}"),
        _ => tracing::info!(target: "libplacebo", "{message}"),
    }
}

/// The shader cache, reading and writing `folder` when there is one.
fn create_cache(log: pl::pl_log, folder: Option<&CStr>) -> pl::pl_cache {
    let mut params = pl::pl_cache_params {
        log,
        max_total_size: usize::try_from(SHADER_CACHE_BYTES).unwrap_or(0),
        ..Default::default()
    };
    if let Some(folder) = folder {
        params.set = Some(pl::pl_cache_set_file);
        params.get = Some(pl::pl_cache_get_file);
        params.priv_ = folder.as_ptr().cast_mut().cast();
    }
    // SAFETY: the parameters are copied, and `Placebo` keeps the folder's name
    // for as long as the cache.
    unsafe { pl::pl_cache_create(&params) }
}

/// Runs `use_queue` on the hal queue behind `gpu`.
fn with_queue(gpu: &Gpu, use_queue: impl FnOnce(&wgpu::hal::vulkan::Queue)) {
    // SAFETY: `as_hal` only asks that the queue is not destroyed while borrowed.
    let queue = unsafe { gpu.queue().as_hal::<wgpu::hal::api::Vulkan>() };
    if let Some(queue) = queue {
        use_queue(&queue);
    }
}

fn vk_semaphore(semaphore: pl::VkSemaphore) -> vk::Semaphore {
    vk::Semaphore::from_raw(semaphore as usize as u64)
}

/// Converts an ash Vulkan format into libplacebo's spelling of the same enum.
///
/// bindgen emits `VkFormat` as a Rust enum; both sides carry the same
/// discriminant, and `layout_tests` is off, so the conversion is by value.
fn vk_format(format: vk::Format) -> pl::VkFormat {
    // SAFETY: `ash::vk::Format` is the same Vulkan enum; every value used here
    // is a valid `VkFormat` variant.
    unsafe { std::mem::transmute::<i32, pl::VkFormat>(format.as_raw() as i32) }
}

impl Drop for Placebo {
    fn drop(&mut self) {
        // SAFETY: each pointer came from the matching constructor and is
        // destroyed once; dependents are destroyed before their dependencies.
        unsafe {
            pl::pl_renderer_destroy(&raw mut self.renderer);
            pl::pl_vulkan_destroy(&raw mut self.vulkan);
            pl::pl_cache_destroy(&raw mut self.cache);
            pl::pl_log_destroy(&raw mut self.log);
        }
    }
}

#[cfg(test)]
mod tests {
    use siphon_shared::settings::PresetRef;

    use super::*;
    use crate::presets::Library;

    const SOURCE: (i32, i32) = (64, 36);
    const TARGET: (i32, i32) = (160, 90);

    /// A renderable RGBA texture with 16-bit float samples, holding `texels`.
    fn texture(placebo: &Placebo, size: (i32, i32), texels: Option<&[f32]>) -> pl::pl_tex {
        // SAFETY: the GPU is live, and the texels fill the texture described.
        unsafe {
            let format = pl::pl_find_fmt(
                placebo.gpu,
                pl::pl_fmt_type::PL_FMT_FLOAT,
                4,
                16,
                32,
                pl::pl_fmt_caps::PL_FMT_CAP_RENDERABLE,
            );
            assert!(!format.is_null(), "no float format to render to");
            let params = pl::pl_tex_params {
                w: size.0,
                h: size.1,
                format,
                sampleable: true,
                renderable: true,
                host_readable: true,
                blit_dst: true,
                initial_data: texels.map_or(ptr::null(), |texels| texels.as_ptr().cast()),
                ..Default::default()
            };
            let texture = pl::pl_tex_create(placebo.gpu, &params);
            assert!(!texture.is_null());
            texture
        }
    }

    fn frame(texture: pl::pl_tex, color: pl::pl_color_space) -> pl::pl_frame {
        let mut frame = pl::pl_frame {
            num_planes: 1,
            repr: pl::pl_color_repr {
                sys: pl::pl_color_system::PL_COLOR_SYSTEM_RGB,
                levels: pl::pl_color_levels::PL_COLOR_LEVELS_FULL,
                ..Default::default()
            },
            color,
            ..Default::default()
        };
        frame.planes[0].texture = texture;
        frame.planes[0].components = 4;
        frame.planes[0].component_mapping = [0, 1, 2, 3];
        frame
    }

    fn color(
        primaries: pl::pl_color_primaries,
        transfer: pl::pl_color_transfer,
        peak: f32,
    ) -> pl::pl_color_space {
        pl::pl_color_space {
            primaries,
            transfer,
            hdr: pl::pl_hdr_metadata {
                max_luma: peak,
                ..Default::default()
            },
        }
    }

    const fn sdr() -> (pl::pl_color_primaries, pl::pl_color_transfer) {
        (
            pl::pl_color_primaries::PL_COLOR_PRIM_BT_709,
            pl::pl_color_transfer::PL_COLOR_TRC_SRGB,
        )
    }

    const fn pq() -> (pl::pl_color_primaries, pl::pl_color_transfer) {
        (
            pl::pl_color_primaries::PL_COLOR_PRIM_BT_2020,
            pl::pl_color_transfer::PL_COLOR_TRC_PQ,
        )
    }

    /// Draws a flat grey SDR picture, enlarged, with a preset, and returns the
    /// red of every pixel. An HDR target peaks at 1000 nits, with an interface
    /// whose white is 200.
    fn draw(
        placebo: &Rc<Placebo>,
        library: &Library,
        name: &str,
        level: f32,
        hdr: bool,
        failures: &[&str],
    ) -> Vec<f32> {
        let pixels = |size: (i32, i32)| usize::try_from(size.0 * size.1).expect("a size");
        let texels = [level, level, level, 1.0].repeat(pixels(SOURCE));
        let mut source = texture(placebo, SOURCE, Some(&texels));
        let mut drawn_into = texture(placebo, TARGET, None);
        let preset = library.get(&PresetRef::from(name.to_owned()));
        let (loaded, problems) = LoadedPreset::new(placebo, preset);
        assert_eq!(problems, Vec::<String>::new());
        let renderer = PictureRenderer::new(placebo).expect("a renderer");
        let (primaries, transfer) = sdr();
        let image = frame(source, color(primaries, transfer, 0.0));
        let ((primaries, transfer), peak) = if hdr { (pq(), 1000.0) } else { (sdr(), 0.0) };
        let target = frame(drawn_into, color(primaries, transfer, peak));
        assert_eq!(
            renderer.filter(&image, &target, &loaded, hdr.then_some(200.0)),
            Drawn::Filtered
        );
        assert_eq!(renderer.problems(&loaded), failures, "{name}");

        let read = read(placebo, drawn_into, TARGET);
        placebo.destroy_texture(&mut source);
        placebo.destroy_texture(&mut drawn_into);
        read.as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[0])
            .collect()
    }

    #[track_caller]
    fn flat(pixels: &[f32], level: f32, name: &str) {
        for pixel in pixels {
            assert!((pixel - level).abs() < 0.01, "{name}: {pixel}, not {level}");
        }
    }

    /// The presets on a real GPU: a flat picture keeps its level whatever
    /// scales it, a user shader and its parameter take effect, and SDR white
    /// lands where the interface or the preset puts it. Skips without a GPU.
    #[test]
    fn presets_draw_what_they_say() {
        let Ok((gpu, _)) = crate::gpu::create() else {
            eprintln!("skipped: no Vulkan device");
            return;
        };
        let placebo = Rc::new(Placebo::import(&gpu).expect("import into libplacebo"));
        let folder = std::env::temp_dir().join(format!("siphon-draw-{}", std::process::id()));
        let library = Library::open(folder.clone());
        let write = |name: &str, text: &str| {
            std::fs::write(folder.join(name), text).expect("write");
        };
        write(
            "presets/everything.conf",
            "profile=high-quality\n\
             scale=ewa_lanczos4sharpest\n\
             scale-antiring=0.5\n\
             cscale=spline36\n\
             dither=error-diffusion\n",
        );
        write(
            "shaders/level.glsl",
            "//!PARAM level\n\
             //!TYPE float\n\
             //!MINIMUM 0\n\
             //!MAXIMUM 1\n\
             0.25\n\
             \n\
             //!HOOK OUTPUT\n\
             //!BIND HOOKED\n\
             //!DESC a flat level\n\
             vec4 hook() { return vec4(vec3(level), 1.0); }\n",
        );
        write(
            "shaders/broken.glsl",
            "//!HOOK OUTPUT\n\
             //!BIND HOOKED\n\
             vec4 hook() { return missing; }\n",
        );
        write(
            "presets/broken.conf",
            "glsl-shader=~~/shaders/broken.glsl\n",
        );
        write("presets/shader.conf", "glsl-shader=~~/shaders/level.glsl\n");
        write(
            "presets/option.conf",
            "glsl-shader=~~/shaders/level.glsl\nglsl-shader-opts=level=0.75\n",
        );
        write(
            "presets/expand.conf",
            "tone-mapping=bt.2446a\n\
             inverse-tone-mapping=yes\n\
             target-peak=600\n\
             hdr-reference-white=320\n",
        );
        for name in ["fast", "default", "high-quality", "everything"] {
            flat(&draw(&placebo, &library, name, 0.5, false, &[]), 0.5, name);
        }
        flat(
            &draw(&placebo, &library, "shader", 0.5, false, &[]),
            0.25,
            "shader",
        );
        flat(
            &draw(&placebo, &library, "option", 0.5, false, &[]),
            0.75,
            "option",
        );
        // Loads, and fails to compile once it is drawn with.
        flat(
            &draw(
                &placebo,
                &library,
                "broken",
                0.5,
                false,
                &["broken.glsl failed and is off, the log says why"],
            ),
            0.5,
            "broken",
        );
        // An SDR target has no room for the preset's peak.
        flat(
            &draw(&placebo, &library, "expand", 0.5, false, &[]),
            0.5,
            "expand, in SDR",
        );
        // PQ for 200 nits, the interface's white, and for 600, the peak.
        flat(
            &draw(&placebo, &library, "default", 1.0, true, &[]),
            0.579,
            "white",
        );
        flat(
            &draw(&placebo, &library, "expand", 1.0, true, &[]),
            0.697,
            "expanded",
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// Reads a whole texture back.
    fn read(placebo: &Placebo, texture: pl::pl_tex, size: (i32, i32)) -> Vec<f32> {
        let mut read = vec![0.0f32; usize::try_from(size.0 * size.1 * 4).expect("a size")];
        let params = pl::pl_tex_transfer_params {
            tex: texture,
            ptr: read.as_mut_ptr().cast(),
            ..Default::default()
        };
        // SAFETY: the texture is live and `read` holds all of it.
        assert!(unsafe { pl::pl_tex_download(placebo.gpu, &params) });
        read
    }

    #[track_caller]
    fn same_pixels(kept: &[f32], drawn: &[f32]) {
        for (index, (kept, drawn)) in kept.iter().zip(drawn).enumerate() {
            assert!(
                (kept - drawn).abs() < 0.002,
                "pixel {}: {kept}, not {drawn}",
                index / 4
            );
        }
    }

    /// A kept picture is the one that would have been drawn, wherever the tile
    /// sits, and is given up for everything that changes it. Skips without a
    /// GPU.
    #[test]
    fn a_picture_is_filtered_once() {
        let Ok((gpu, _)) = crate::gpu::create() else {
            eprintln!("skipped: no Vulkan device");
            return;
        };
        let placebo = Rc::new(Placebo::import(&gpu).expect("import into libplacebo"));
        let folder = std::env::temp_dir().join(format!("siphon-keep-{}", std::process::id()));
        let library = Library::open(folder.clone());
        // Dithering and debanding's grain follow the position in the texture,
        // so only these would differ from a picture drawn in its place.
        for name in ["fast", "high-quality"] {
            std::fs::write(
                folder.join(format!("presets/plain-{name}.conf")),
                format!("profile={name}\ndither-depth=no\ndeband=no\n"),
            )
            .expect("write");
        }
        let load = |name: &str| {
            let preset = library.get(&PresetRef::from(name.to_owned()));
            LoadedPreset::new(&placebo, preset).0
        };
        let (fast, sharp) = (load("plain-fast"), load("plain-high-quality"));

        // A picture with detail in both directions.
        let texels: Vec<f32> = (0..SOURCE.0 * SOURCE.1)
            .flat_map(|index| {
                let (x, y) = (index % SOURCE.0, index / SOURCE.0);
                let level = |step: i32| if step % 5 < 2 { 0.8 } else { 0.2 };
                [level(x), level(y), level(x + y), 1.0]
            })
            .collect();
        let mut source = texture(&placebo, SOURCE, Some(&texels));
        let mut window = texture(&placebo, TARGET, None);
        let mut direct = texture(&placebo, TARGET, None);
        let (primaries, transfer) = sdr();
        let image = frame(source, color(primaries, transfer, 0.0));
        let target = |into, crop: [f32; 4], hdr: bool| {
            let ((primaries, transfer), peak) = if hdr { (pq(), 1000.0) } else { (sdr(), 0.0) };
            let mut target = frame(into, color(primaries, transfer, peak));
            let [x0, y0, x1, y1] = crop;
            target.crop = pl::pl_rect2df { x0, y0, x1, y1 };
            target
        };
        let mut renderer = PictureRenderer::new(&placebo).expect("a renderer");
        // Draws the window the way the app does, and next to it the picture
        // drawn straight into a window.
        let mut show = |serial, crop, preset: &LoadedPreset, white: Option<f32>| {
            let into = target(window, crop, white.is_some());
            placebo.clear(&into);
            let picture = Picture {
                frame: &image,
                serial,
            };
            let drawn = renderer.present(&picture, &into, preset, white);
            let expected = target(direct, crop, white.is_some());
            placebo.clear(&expected);
            let fresh = PictureRenderer::new(&placebo).expect("a renderer");
            assert_eq!(
                fresh.filter(&image, &expected, preset, white),
                Drawn::Filtered
            );
            same_pixels(
                &read(&placebo, window, TARGET),
                &read(&placebo, direct, TARGET),
            );
            drawn
        };

        // Between pixels, as a letterboxed tile usually is.
        let tile = [20.3, 9.6, 116.3, 63.6];
        assert_eq!(
            show(1, tile, &fast, None),
            Drawn::Filtered,
            "its size is new"
        );
        assert_eq!(
            show(1, tile, &fast, None),
            Drawn::Filtered,
            "nothing is kept yet"
        );
        assert_eq!(show(1, tile, &fast, None), Drawn::Reused);
        assert_eq!(show(2, tile, &fast, None), Drawn::Filtered, "a new frame");
        assert_eq!(show(2, tile, &fast, None), Drawn::Reused);
        assert_eq!(show(2, tile, &sharp, None), Drawn::Filtered, "a new preset");
        assert_eq!(show(2, tile, &sharp, None), Drawn::Reused);
        assert_eq!(
            show(2, tile, &sharp, Some(200.0)),
            Drawn::Filtered,
            "to HDR"
        );
        assert_eq!(show(2, tile, &sharp, Some(200.0)), Drawn::Reused);
        assert_eq!(
            show(2, tile, &sharp, Some(320.0)),
            Drawn::Filtered,
            "brighter"
        );
        assert_eq!(show(2, tile, &sharp, Some(320.0)), Drawn::Reused);

        // Partly outside of the window.
        let cut = [-12.4, 40.2, 83.6, 94.2];
        assert_eq!(show(2, cut, &fast, None), Drawn::Filtered);
        assert_eq!(show(2, cut, &fast, None), Drawn::Filtered);
        assert_eq!(show(2, cut, &fast, None), Drawn::Reused);
        // Wholly outside: nothing to draw, and nothing to fail.
        let gone = target(window, [170.0, 0.0, 266.0, 54.0], false);
        let picture = Picture {
            frame: &image,
            serial: 2,
        };
        renderer.present(&picture, &gone, &fast, None);
        assert!(renderer.kept.is_null());

        drop(renderer);
        for texture in [&mut source, &mut window, &mut direct] {
            placebo.destroy_texture(texture);
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// Two streams that look alike share a filter and keep their own pictures,
    /// until one of them gets another preset or an HDR frame. Skips without a
    /// GPU.
    #[test]
    fn streams_of_one_size_share_a_filter() {
        let Ok((gpu, _)) = crate::gpu::create() else {
            eprintln!("skipped: no Vulkan device");
            return;
        };
        let placebo = Rc::new(Placebo::import(&gpu).expect("import into libplacebo"));
        let folder = std::env::temp_dir().join(format!("siphon-share-{}", std::process::id()));
        let library = Library::open(folder.clone());
        let load = |name: &str| {
            let preset = library.get(&PresetRef::from(name.to_owned()));
            LoadedPreset::new(&placebo, preset).0
        };
        let (fast, sharp) = (load("fast"), load("high-quality"));
        let (primaries, transfer) = sdr();
        let pixels = usize::try_from(SOURCE.0 * SOURCE.1).expect("a size");
        let mut sources = [0.25, 0.75].map(|level| {
            let texels = [level, level, level, 1.0].repeat(pixels);
            texture(&placebo, SOURCE, Some(&texels))
        });
        let mut window = texture(&placebo, TARGET, None);
        let mut target = frame(window, color(primaries, transfer, 0.0));
        target.crop = pl::pl_rect2df {
            x1: 160.0,
            y1: 90.0,
            ..Default::default()
        };
        let mut streams = [(); 2].map(|()| PictureRenderer::new(&placebo).expect("a renderer"));
        let mut show = |stream: usize, serial, preset: &LoadedPreset, hdr: bool| {
            let (primaries, transfer) = if hdr { pq() } else { sdr() };
            let image = frame(sources[stream], color(primaries, transfer, 0.0));
            let picture = Picture {
                frame: &image,
                serial,
            };
            let drawn = streams[stream].present(&picture, &target, preset, None);
            assert_eq!(drawn, Drawn::Filtered);
            if !hdr {
                let level = [0.25, 0.75][stream];
                let read = read(&placebo, window, TARGET);
                let reds: Vec<f32> = read.as_chunks::<4>().0.iter().map(|it| it[0]).collect();
                flat(&reds, level, "a shared filter");
            }
            Rc::ptr_eq(&streams[0].filter, &streams[1].filter)
        };

        for stream in [0, 1] {
            assert!(!show(stream, 1, &fast, false), "their sizes are new");
        }
        show(0, 2, &fast, false);
        assert!(show(1, 2, &fast, false), "both draw the same way");
        assert!(show(0, 3, &fast, false));
        assert!(!show(0, 4, &sharp, false), "a new preset");
        assert!(!show(1, 3, &fast, false));
        assert!(show(1, 4, &sharp, false), "the other one follows");
        assert!(!show(1, 5, &sharp, true), "an HDR frame");
        assert!(show(1, 6, &sharp, false));

        drop(streams);
        assert!(
            placebo
                .filters
                .borrow()
                .iter()
                .all(|filter| filter.strong_count() == 0)
        );
        for texture in sources.iter_mut().chain([&mut window]) {
            placebo.destroy_texture(texture);
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A picture that moves by whole pixels is the same picture.
    #[test]
    fn a_place_is_measured_from_its_first_pixel() {
        let rect = |x0, y0, x1, y1| pl::pl_rect2df { x0, y0, x1, y1 };
        let (place, origin) =
            Place::of(&rect(20.25, 10.5, 40.25, 30.5), 100, 100).expect("a place");
        assert_eq!((place.width, place.height, origin), (20, 20, (20, 11)));
        let (moved, origin) =
            Place::of(&rect(23.25, 17.5, 43.25, 37.5), 100, 100).expect("a place");
        assert_eq!((moved, origin), (place, (23, 18)));
        assert_eq!(Place::of(&rect(100.0, 0.0, 120.0, 20.0), 100, 100), None);
    }
}
