//! VA-API hardware decode on Linux (see `super`).
//!
//! `FFmpeg` decodes into `AV_PIX_FMT_VAAPI` surfaces on the render node, and
//! libplacebo imports those itself (`pl_map_avframe_ex` derives dmabuf
//! textures per plane), so a decoded frame is the `AVFrame` reference.

use std::ffi::CString;
use std::path::Path;
use std::ptr;

use libplacebo_sys as pl;

use super::ffmpeg::Decoder;
pub use super::ffmpeg::Frame;
use super::ffmpeg::av_error;
use super::ffmpeg::pick_format;
use super::player::DEFER_BOUND;
use super::slot::SLOT_BOUND;
use super::sys;
use crate::placebo::Placebo;

/// The remedy when VA-API cannot open or cannot decode, appended to the
/// failure: on the dev box this is the whole diagnosis (Fedora's free
/// `libva-intel-media-driver` has no H.264 profile at all).
const VAAPI_HINT: &str = "on Fedora, install intel-media-driver from RPM Fusion (the free libva-intel-media-driver cannot decode H.264)";

/// A VA-API device context, opened on a render node and shared by every
/// decoder this window runs: codec contexts take their own reference to
/// it, so it outlives all of them by construction.
pub struct HwDevice {
    // `AVBufferRef*` from `av_hwdevice_ctx_create`; unref'd on drop.
    ctx: *mut sys::AVBufferRef,
}

// SAFETY: `AVBufferRef` is a reference-counted handle whose ref/unref are
// atomic (`av_buffer_ref`/`av_buffer_unref`). After creation this wrapper
// only clones and drops references, never mutates the device, so sharing
// it between decoder threads cannot race.
unsafe impl Send for HwDevice {}
// SAFETY: the same atomic-refcount reasoning as `Send` above — sharing
// `&HwDevice` across threads only ever clones references.
unsafe impl Sync for HwDevice {}

impl HwDevice {
    /// Opens the default render node (`/dev/dri/renderD128`, or
    /// `$SIPHON_VAAPI_DEVICE`).
    ///
    /// # Errors
    ///
    /// The driver refused the device — with the remedy appended, because
    /// "cannot open" alone sends the reader to strace (see `VAAPI_HINT`).
    pub fn open() -> eros::Result<Self> {
        let device = render_node()?;
        let path = CString::new(device.as_str())
            .map_err(|_| eros::error!("VA-API device path contains a NUL: {device}"))?;
        let mut ctx: *mut sys::AVBufferRef = ptr::null_mut();
        // SAFETY: `path` is a valid C string for the call; `ctx` is a valid
        // out-pointer. On failure FFmpeg leaves it null.
        let ret = unsafe {
            sys::av_hwdevice_ctx_create(
                &mut ctx,
                sys::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                path.as_ptr(),
                ptr::null_mut(),
                0,
            )
        };
        if ret < 0 || ctx.is_null() {
            eros::bail!(
                "cannot open VA-API device {device}: {} — {VAAPI_HINT}",
                av_error(ret)
            );
        }
        Ok(Self { ctx })
    }

    /// A new reference to the device context, for assigning to a codec
    /// context's `hw_device_ctx` (which takes its own reference and frees
    /// it). Null only on allocation failure inside FFmpeg.
    #[must_use]
    pub fn ctx_ref(&self) -> *mut sys::AVBufferRef {
        // SAFETY: `self.ctx` is a live `AVBufferRef` for as long as `&self`
        // lives, which covers the call.
        unsafe { sys::av_buffer_ref(self.ctx) }
    }
}

impl Drop for HwDevice {
    fn drop(&mut self) {
        // SAFETY: `self.ctx` came from `av_hwdevice_ctx_create` and is
        // unref'd exactly once, here.
        unsafe { sys::av_buffer_unref(&mut self.ctx) };
    }
}

/// The render node to open: the environment's choice, else the first
/// `/dev/dri/renderD*` the kernel published.
fn render_node() -> eros::Result<String> {
    if let Some(device) = std::env::var_os("SIPHON_VAAPI_DEVICE")
        && !device.is_empty()
    {
        return Ok(device.to_string_lossy().into_owned());
    }
    for index in 128..136 {
        let candidate = format!("/dev/dri/renderD{index}");
        if Path::new(&candidate).exists() {
            return Ok(candidate);
        }
    }
    eros::bail!("no /dev/dri/renderD* render node found — {VAAPI_HINT}")
}

/// Decoded frames that can be held outside the decoder at once: in the slot,
/// pending in the player, and mapped by the renderer.
const HELD_FRAMES: i32 = (SLOT_BOUND + DEFER_BOUND + 1) as i32;

/// Hardware video decoding (VA-API) for one lane's configuration.
pub struct VideoDecoder {
    context: Decoder,
    /// Track timescale (ticks per second), for the packet timestamps.
    pub timescale: u32,
}

impl VideoDecoder {
    /// Opens the decoder for `config` on `device`.
    ///
    /// # Errors
    ///
    /// No decoder for the codec, or `FFmpeg` refused the configuration —
    /// with `av_strerror`'s text in the message.
    pub fn open(
        config: &siphon_shared::riffle::VideoConfig,
        device: &HwDevice,
    ) -> eros::Result<Self> {
        let context = Decoder::video(config, |ctx| {
            let device_ref = device.ctx_ref();
            if device_ref.is_null() {
                eros::bail!("av_buffer_ref for the VA-API device: out of memory");
            }
            // SAFETY: `ctx` is live and unopened; the device reference is
            // adopted by the context (freed with it), and `get_format` asks
            // FFmpeg to only ever hand back VA-API surfaces.
            unsafe {
                (*ctx).hw_device_ctx = device_ref;
                (*ctx).get_format = Some(pick_vaapi_format);
                // FFmpeg sizes the surface pool for the decode picture buffer.
                // The frames the player and renderer hold come on top: an
                // exhausted pool stalls the decoder until one is unmapped.
                (*ctx).extra_hw_frames = HELD_FRAMES;
            }
            Ok(())
        })?;
        Ok(Self {
            context,
            timescale: config.timescale,
        })
    }

    /// See [`Decoder::skip_unreferenced`].
    pub fn skip_unreferenced(&mut self, skip: bool) {
        self.context.skip_unreferenced(skip);
    }

    /// Feeds one access unit; returns every frame it completes (owned
    /// references, safe to hand across threads).
    pub fn push(&mut self, packet: &crate::media::Packet) -> eros::Result<Vec<Frame>> {
        let mut frames = Vec::new();
        self.context.push(packet, |frame| {
            frames.push(frame.clone_ref()?);
            Ok(())
        })?;
        Ok(frames)
    }

    /// The last frames, which wait for later packets otherwise.
    pub fn finish(&mut self) -> eros::Result<Vec<Frame>> {
        let mut frames = Vec::new();
        self.context.finish(|frame| {
            frames.push(frame.clone_ref()?);
            Ok(())
        })?;
        Ok(frames)
    }

    pub fn flush(&mut self) {
        self.context.flush();
    }
}

/// `get_format` callback: accept VA-API surfaces only.
unsafe extern "C" fn pick_vaapi_format(
    _ctx: *mut sys::AVCodecContext,
    formats: *const sys::AVPixelFormat,
) -> sys::AVPixelFormat {
    // SAFETY: `FFmpeg` hands a null-terminated array valid for the call.
    unsafe { pick_format(formats, sys::AVPixelFormat::AV_PIX_FMT_VAAPI) }
}

/// Turns decoded frames into libplacebo frames for the renderer.
pub struct Mapper;

#[allow(
    clippy::missing_const_for_fn,
    clippy::needless_pass_by_ref_mut,
    clippy::unused_self,
    reason = "the signatures are the D3D12 mapper's, which keeps imports"
)]
impl Mapper {
    pub const fn new() -> Self {
        Self
    }

    /// libplacebo derives a dmabuf texture per plane from the frame's
    /// DRM-format-modifier surface itself (see `notes/video-decode.md`).
    pub fn map(&mut self, placebo: &Placebo, frame: &Frame) -> eros::Result<pl::pl_frame> {
        let mut out = pl::pl_frame::default();
        let params = pl::libav::pl_avframe_params {
            frame: frame.ptr().cast::<std::ffi::c_void>(),
            // Hardware frames create their textures from the surface; the
            // reusable slots are for software frames.
            tex: ptr::null_mut(),
            map_dovi: false,
            map_dovi_force: false,
        };
        // SAFETY: `frame` is alive for the call (the slot clone is held by
        // the caller); `out` is a valid target frame.
        let ok = unsafe { pl::libav::pl_map_avframe_ex(placebo.gpu(), &mut out, &params) };
        eros::ensure!(
            ok,
            "libplacebo refused the decoded frame (its surface tiling may be unsupported)"
        );
        Ok(out)
    }

    /// Releases a mapped frame whose last GPU use has finished.
    pub fn unmap(&mut self, placebo: &Placebo, mapped: &mut pl::pl_frame) {
        // SAFETY: `mapped` came from `map` on this GPU and is unmapped once.
        unsafe { pl::libav::pl_unmap_avframe(placebo.gpu(), mapped) };
    }

    /// Releases what closed decoders left behind: nothing here.
    pub fn trim(&mut self, _placebo: &Placebo) {}

    /// Releases whatever the mapper holds, at renderer teardown.
    pub fn destroy(&mut self, _placebo: &Placebo) {}
}
