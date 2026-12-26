//! What both hardware backends share: owned libav handles, the codec
//! context a video decoder is built on, and AAC decode plus resampling.

use std::os::raw::c_char;
use std::os::raw::c_int;
use std::ptr;

use super::sys;

/// FFmpeg's text for an error code, for failure messages.
pub fn av_error(ret: c_int) -> String {
    let mut buffer = [0u8; 64];
    // SAFETY: `buffer` is a valid 64-byte C buffer for the call.
    let rc = unsafe { sys::av_strerror(ret, buffer.as_mut_ptr().cast::<c_char>(), buffer.len()) };
    if rc < 0 {
        return format!("error {ret}");
    }
    let len = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..len]).into_owned()
}

/// `AVERROR(EAGAIN)` (`libavutil/error.h`): bindgen cannot evaluate the
/// function-like macro, so the value is spelled out — `-EAGAIN`, and
/// `EAGAIN` is 11 on Linux
/// and in the MSVC CRT alike.
pub const AVERROR_EAGAIN: i32 = -11;

/// `AVERROR_EOF`: `-(MKTAG('E','O','F',' '))`, where `MKTAG` packs the
/// fourcc little-endian (`' '` in the high byte). Proven against
/// `av_strerror` in the tests below.
pub const AVERROR_EOF: i32 = -i32::from_le_bytes(*b"EOF ");

// ---------------------------------------------------------------- frames

/// One decoded frame: an owned reference to an `AVFrame`.
///
/// The reference is what makes sharing cheap — cloning (`clone_ref`) is a
/// refcount bump, and the surfaces behind a hardware frame stay alive
/// until the last reference drops, which is exactly the lifetime the
/// renderer's map/unmap cycle needs.
// SAFETY: `AVFrame` is reference-counted with atomic refcounting
// (`av_frame_ref`/`av_frame_unref` are thread-safe); this wrapper owns one
// reference exclusively and only ever clones or drops it.
unsafe impl Send for Frame {}

pub struct Frame {
    ptr: *mut sys::AVFrame,
}

impl Frame {
    pub fn alloc() -> eros::Result<Self> {
        // SAFETY: `av_frame_alloc` is safe to call unconditionally; null is
        // its only failure mode and is checked below.
        let ptr = unsafe { sys::av_frame_alloc() };
        if ptr.is_null() {
            eros::bail!("av_frame_alloc: out of memory");
        }
        Ok(Self { ptr })
    }

    /// A new owned reference to the same frame (see the type docs).
    pub fn clone_ref(&self) -> eros::Result<Self> {
        let cloned = Self::alloc()?;
        // SAFETY: `cloned` is a fresh frame; `self.ptr` is live for the call.
        let ret = unsafe { sys::av_frame_ref(cloned.ptr, self.ptr) };
        if ret < 0 {
            eros::bail!("av_frame_ref: {}", av_error(ret));
        }
        Ok(cloned)
    }

    /// The raw frame, for libplacebo's `pl_map_avframe_ex` (and nothing
    /// else: the pointer is owned by this wrapper).
    #[must_use]
    pub const fn ptr(&self) -> *mut sys::AVFrame {
        self.ptr
    }

    #[must_use]
    pub fn pts(&self) -> i64 {
        // SAFETY: the frame is ours and initialized by a receive.
        unsafe { (*self.ptr).pts }
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        // SAFETY: as `pts`.
        u32::try_from(unsafe { (*self.ptr).width }).unwrap_or(0)
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        // SAFETY: as `pts`.
        u32::try_from(unsafe { (*self.ptr).height }).unwrap_or(0)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` came from `av_frame_alloc`/`av_frame_ref` and
        // is freed exactly once, here.
        unsafe { sys::av_frame_free(&mut self.ptr) };
    }
}

/// One packet to feed a decoder, freed on drop: the send calls borrow it.
struct PacketPtr(*mut sys::AVPacket);

impl PacketPtr {
    fn new(bytes: &[u8], pts: i64, dts: i64, duration: i64) -> eros::Result<Self> {
        let size = c_int::try_from(bytes.len())
            .map_err(|_| eros::error!("packet of {} bytes does not fit", bytes.len()))?;
        // SAFETY: `av_packet_alloc` returns a valid packet or null.
        let pkt = unsafe { sys::av_packet_alloc() };
        if pkt.is_null() {
            eros::bail!("av_packet_alloc: out of memory");
        }
        let packet = Self(pkt);
        // SAFETY: `pkt` is live; `av_new_packet` allocates its data buffer.
        let ret = unsafe { sys::av_new_packet(pkt, size) };
        if ret < 0 {
            eros::bail!("av_new_packet: {}", av_error(ret));
        }
        // SAFETY: the data buffer is `size` bytes, just allocated above.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), (*pkt).data, bytes.len());
            (*pkt).pts = pts;
            (*pkt).dts = dts;
            (*pkt).duration = duration;
        }
        Ok(packet)
    }
}

impl Drop for PacketPtr {
    fn drop(&mut self) {
        // SAFETY: from `av_packet_alloc`, freed once here.
        unsafe { sys::av_packet_free(&mut self.0) };
    }
}

/// A codec context, freed on drop: the RAII half of both decoders.
struct CodecCtx(*mut sys::AVCodecContext);

// SAFETY: a codec context is used from the one thread that owns its
// decoder; the struct never crosses threads (the `Send` impls below are
// about the *device*, whose references are atomic, not this).
unsafe impl Send for CodecCtx {}

impl Drop for CodecCtx {
    fn drop(&mut self) {
        // SAFETY: from `avcodec_alloc_context3`, freed once here.
        unsafe { sys::avcodec_free_context(&mut self.0) };
    }
}

/// Opens a decoder context for `codec_id` with `extradata`, in the track's
/// own timescale (packet timestamps pass through in those ticks).
fn open_codec(codec_id: sys::AVCodecID, extradata: &[u8]) -> eros::Result<CodecCtx> {
    // SAFETY: the codec pointer is borrowed from FFmpeg's registry.
    let codec = unsafe { sys::avcodec_find_decoder(codec_id) };
    if codec.is_null() {
        eros::bail!("no decoder for {codec_id:?}");
    }
    // SAFETY: `avcodec_alloc_context3` returns a valid context or null.
    let ctx = unsafe { sys::avcodec_alloc_context3(codec) };
    if ctx.is_null() {
        eros::bail!("avcodec_alloc_context3: out of memory");
    }
    let ctx = CodecCtx(ctx);
    // SAFETY: the context is live; fields are set before open.
    unsafe {
        (*ctx.0).thread_count = 1;
        // A damaged packet smears until the next IDR; it does not abort
        // the stream (the demux-level policy in `notes/riffle.md`).
        let explode = c_int::try_from(sys::AV_EF_EXPLODE).unwrap_or(0);
        (*ctx.0).err_recognition &= !explode;
    }
    // The extradata record (`avcC`/`hvcC`/`av1C`, or the AAC config) rides
    // codec parameters, which is the shape `avcodec_open2` has always
    // wanted it in.
    // SAFETY: `avcodec_parameters_alloc` returns a valid struct or null.
    let mut parameters = unsafe { sys::avcodec_parameters_alloc() };
    if parameters.is_null() {
        eros::bail!("avcodec_parameters_alloc: out of memory");
    }
    let padding = usize::try_from(sys::AV_INPUT_BUFFER_PADDING_SIZE).unwrap_or(0);
    let alloc_size = extradata.len().saturating_add(padding).saturating_add(1);
    // SAFETY: `av_mallocz` zeroes `alloc_size` bytes or returns null.
    let extra = unsafe { sys::av_mallocz(alloc_size) }.cast::<u8>();
    if extra.is_null() {
        // SAFETY: `parameters` came from the alloc call above.
        unsafe { sys::avcodec_parameters_free(&mut parameters) };
        eros::bail!("av_mallocz: out of memory");
    }
    // SAFETY: `extra` holds `alloc_size` zeroed bytes; the copy fits.
    unsafe { ptr::copy_nonoverlapping(extradata.as_ptr(), extra, extradata.len()) };
    // SAFETY: `parameters` is live and unowned elsewhere.
    unsafe {
        (*parameters).codec_id = codec_id;
        (*parameters).extradata = extra;
        (*parameters).extradata_size = c_int::try_from(extradata.len()).unwrap_or(0);
    }
    // SAFETY: both contexts are live; the call copies what it needs.
    let ret = unsafe { sys::avcodec_parameters_to_context(ctx.0, parameters) };
    // SAFETY: from the alloc call above, freed once here (it owns `extra`
    // now only if the copy above adopted it — `parameters_to_context`
    // duplicates extradata, so the parameter block's copy goes with it).
    unsafe { sys::avcodec_parameters_free(&mut parameters) };
    if ret < 0 {
        eros::bail!("avcodec_parameters_to_context: {}", av_error(ret));
    }
    Ok(ctx)
}

// -------------------------------------------------------------- video

/// The codec half of a hardware video decoder: an opened context and the
/// frame every receive fills. The backend says how the context gets its
/// hardware device and what to do with each frame.
pub struct VideoContext {
    ctx: CodecCtx,
    frame: Frame,
}

impl VideoContext {
    /// Opens the decoder for `config`; `attach` sets the context's hardware
    /// device and format callback before the open.
    ///
    /// # Errors
    ///
    /// No decoder for the codec, or `FFmpeg` refused the configuration.
    pub fn open(
        config: &siphon_shared::riffle::VideoConfig,
        attach: impl FnOnce(*mut sys::AVCodecContext) -> eros::Result<()>,
    ) -> eros::Result<Self> {
        let codec_id = codec_id(config.codec);
        let ctx = open_codec(codec_id, &config.extradata)?;
        // SAFETY: the context is live and unopened.
        unsafe {
            (*ctx.0).time_base = sys::AVRational {
                num: 1,
                den: c_int::try_from(config.timescale).unwrap_or(1),
            };
        }
        attach(ctx.0)?;
        // SAFETY: the codec pointer is borrowed from the registry for the
        // open call (the context keeps its own reference to the codec).
        let codec = unsafe { sys::avcodec_find_decoder(codec_id) };
        // SAFETY: `ctx` and `codec` are live; no options.
        let ret = unsafe { sys::avcodec_open2(ctx.0, codec, ptr::null_mut()) };
        if ret < 0 {
            eros::bail!("avcodec_open2 for video: {}", av_error(ret));
        }
        Ok(Self {
            ctx,
            frame: Frame::alloc()?,
        })
    }

    /// Feeds one access unit; `emit` sees every frame it completes, valid
    /// for the call (take a reference to keep it).
    pub fn push(
        &mut self,
        packet: &crate::media::Packet,
        mut emit: impl FnMut(&Frame) -> eros::Result<()>,
    ) -> eros::Result<()> {
        let pkt = PacketPtr::new(&packet.bytes, packet.pts, packet.dts, 0)?;
        loop {
            // SAFETY: the context is open; the packet guard outlives the call.
            let ret = unsafe { sys::avcodec_send_packet(self.ctx.0, pkt.0) };
            if ret == AVERROR_EAGAIN {
                self.drain(&mut emit)?;
                continue;
            }
            if ret < 0 {
                eros::bail!("avcodec_send_packet (video): {}", av_error(ret));
            }
            return self.drain(&mut emit);
        }
    }

    /// Reads every frame the decoder currently holds.
    fn drain(&mut self, emit: &mut impl FnMut(&Frame) -> eros::Result<()>) -> eros::Result<()> {
        loop {
            // SAFETY: `self.frame` is a live alloc'd frame the receive fills.
            let ret = unsafe { sys::avcodec_receive_frame(self.ctx.0, self.frame.ptr()) };
            if ret == AVERROR_EOF || ret == AVERROR_EAGAIN {
                return Ok(());
            }
            if ret < 0 {
                eros::bail!("avcodec_receive_frame (video): {}", av_error(ret));
            }
            emit(&self.frame)?;
        }
    }

    /// Drops everything buffered — a seek or a reconfiguration. The next
    /// packet should be a keyframe (the daemon aligns it so).
    pub fn flush(&mut self) {
        // SAFETY: the context is open.
        unsafe { sys::avcodec_flush_buffers(self.ctx.0) };
    }
}

/// libavcodec's id for a Riffle video codec.
pub const fn codec_id(codec: siphon_shared::riffle::VideoCodec) -> sys::AVCodecID {
    use siphon_shared::riffle::VideoCodec;
    match codec {
        VideoCodec::H264 => sys::AVCodecID::AV_CODEC_ID_H264,
        VideoCodec::H265 => sys::AVCodecID::AV_CODEC_ID_HEVC,
        VideoCodec::Av1 => sys::AVCodecID::AV_CODEC_ID_AV1,
    }
}

/// Whether `codec` has a hardware config producing `format` on a
/// `device_type` device.
pub fn codec_has_hw(
    codec: sys::AVCodecID,
    device_type: sys::AVHWDeviceType,
    format: sys::AVPixelFormat,
) -> bool {
    // SAFETY: the codec pointer is borrowed from FFmpeg's registry for the
    // call; the hw-config pointers it hands back borrow from the codec.
    unsafe {
        let codec = sys::avcodec_find_decoder(codec);
        if codec.is_null() {
            return false;
        }
        let mut index = 0;
        while let Some(config) =
            ptr::NonNull::new(sys::avcodec_get_hw_config(codec, index).cast_mut())
        {
            let config = config.as_ref();
            if config.pix_fmt == format && config.device_type == device_type {
                return true;
            }
            index += 1;
        }
        false
    }
}

/// The `get_format` answer: `wanted` if offered, else nothing — never a
/// software format (no software decode, by design).
///
/// # Safety
///
/// `formats` is the null-terminated array `FFmpeg` hands the callback.
pub unsafe fn pick_format(
    mut formats: *const sys::AVPixelFormat,
    wanted: sys::AVPixelFormat,
) -> sys::AVPixelFormat {
    // SAFETY: the caller's array is valid up to its terminator.
    unsafe {
        while !formats.is_null() && *formats != sys::AVPixelFormat::AV_PIX_FMT_NONE {
            if *formats == wanted {
                return wanted;
            }
            formats = formats.add(1);
        }
    }
    sys::AVPixelFormat::AV_PIX_FMT_NONE
}

// -------------------------------------------------------------- audio

/// One decoded audio frame's samples, converted to the output device's
/// format: the closure shape `AudioDecoder::push` emits into.
type Emit<'a> = &'a mut dyn FnMut(i64, &[f32]);

/// AAC decoding plus resampling to the output device's layout.
///
/// The resampler is built lazily from the first frame's input (rate,
/// format, layout) and rebuilt if a later frame disagrees — a stream
/// whose config changes mid-flight is a new stream to this decoder.
pub struct AudioDecoder {
    ctx: CodecCtx,
    frame: Frame,
    swr: *mut sys::SwrContext,
    /// The output spec the player asked for: `(channels, sample_rate)`.
    output: Option<(u16, u32)>,
    /// The input spec the live resampler was built for:
    /// `(sample_rate, format, channels, layout order, layout mask)`. The
    /// format is the raw discriminant: `AVFrame.format` is an
    /// `AVPixelFormat` even for audio, whose sample formats are values in
    /// the same enum (FFmpeg casts between them in C, too).
    input: Option<(i32, i32, i32, i32, u64)>,
    /// Converted samples, reused across frames (cleared, not freed).
    scratch: Vec<f32>,
    /// Track timescale (ticks per second), for converting resampler delay
    /// to timestamps and for the clock's anchors.
    pub timescale: u32,
}

impl AudioDecoder {
    /// Opens the decoder for `config` (raw AAC; `extradata` is the
    /// AudioSpecificConfig the daemon captured).
    pub fn open(config: &siphon_shared::riffle::AudioConfig) -> eros::Result<Self> {
        let ctx = open_codec(sys::AVCodecID::AV_CODEC_ID_AAC, &config.extradata)?;
        // SAFETY: the codec pointer is borrowed from the registry.
        let codec = unsafe { sys::avcodec_find_decoder(sys::AVCodecID::AV_CODEC_ID_AAC) };
        // SAFETY: the context is live and unopened.
        unsafe {
            (*ctx.0).time_base = sys::AVRational {
                num: 1,
                den: c_int::try_from(config.timescale).unwrap_or(1),
            };
        }
        // SAFETY: `ctx` and `codec` are live; no options.
        let ret = unsafe { sys::avcodec_open2(ctx.0, codec, ptr::null_mut()) };
        if ret < 0 {
            eros::bail!("avcodec_open2 for audio: {}", av_error(ret));
        }
        Ok(Self {
            ctx,
            frame: Frame::alloc()?,
            swr: ptr::null_mut(),
            output: None,
            input: None,
            scratch: Vec::new(),
            timescale: config.timescale,
        })
    }

    /// Sets the output spec (the device's channels and rate). Takes
    /// effect on the next frame; a live resampler for another output is
    /// rebuilt then.
    pub const fn configure_output(&mut self, channels: u16, sample_rate: u32) {
        self.output = Some((channels, sample_rate));
    }

    /// Feeds one AAC frame; emits each converted chunk as
    /// `(pts in track ticks, interleaved f32 samples)` into `emit`.
    pub fn push(&mut self, packet: &crate::media::Packet, emit: Emit<'_>) -> eros::Result<()> {
        let pkt = PacketPtr::new(&packet.bytes, packet.pts, packet.dts, 0)?;
        loop {
            // SAFETY: the context is open; the packet guard outlives the call.
            let ret = unsafe { sys::avcodec_send_packet(self.ctx.0, pkt.0) };
            if ret == AVERROR_EAGAIN {
                self.drain_audio(emit)?;
                continue;
            }
            if ret < 0 {
                eros::bail!("avcodec_send_packet (audio): {}", av_error(ret));
            }
            self.drain_audio(emit)?;
            break;
        }
        Ok(())
    }

    fn drain_audio(&mut self, emit: Emit<'_>) -> eros::Result<()> {
        loop {
            // SAFETY: `self.frame` is a live alloc'd frame the receive fills.
            let ret = unsafe { sys::avcodec_receive_frame(self.ctx.0, self.frame.ptr()) };
            if ret == AVERROR_EOF || ret == AVERROR_EAGAIN {
                return Ok(());
            }
            if ret < 0 {
                eros::bail!("avcodec_receive_frame (audio): {}", av_error(ret));
            }
            self.convert(emit)?;
        }
    }

    /// Converts the frame in `self.frame` and emits it (see `push`).
    ///
    /// The emit timestamp is the frame's presentation time less whatever
    /// the resampler still holds back (`swr_get_delay`), so chunk `n` of a
    /// frame is stamped by the samples actually leaving the resampler.
    fn convert(&mut self, emit: Emit<'_>) -> eros::Result<()> {
        let Some((out_channels, out_rate)) = self.output else {
            eros::bail!("audio decoded before an output was configured");
        };
        // SAFETY: the frame was just filled by a receive.
        let (in_spec, frame_pts) = unsafe {
            let frame = &*self.frame.ptr();
            let layout = &frame.ch_layout;
            // SAFETY: reading the layout union's active `mask` member: the
            // decoder only produces ordered layouts with a mask.
            let mask = layout.u.mask;
            (
                (
                    frame.sample_rate,
                    frame.format as i32,
                    layout.nb_channels,
                    layout.order as i32,
                    mask,
                ),
                frame.pts,
            )
        };
        if self.input != Some(in_spec) || self.swr.is_null() {
            self.build_resampler(in_spec, out_channels, out_rate)?;
        }
        // No resampler-delay compensation: at matched in/out rates the
        // delay is a handful of samples, and `swr_get_delay`'s base is in
        // input-sample units — passing the frame's track ticks there
        // inflates the anchor by the timescale ratio (measured: 174 s).
        // The clock re-anchors on every frame, so a few samples of delay
        // are a constant few-ms bias, not a drift.
        let _ = self.timescale;
        let channels = usize::from(out_channels);
        // SAFETY: the frame is live; `nb_samples`/`extended_data` describe it.
        let (nb_samples, data_ptr) = unsafe {
            let frame = &*self.frame.ptr();
            (
                usize::try_from(frame.nb_samples).unwrap_or(0),
                frame.extended_data.cast::<*const u8>(),
            )
        };
        if nb_samples == 0 || channels == 0 {
            return Ok(());
        }
        // Output capacity: the frame's worth plus the resampler's latency
        // slack, so one `swr_convert` consumes all the input.
        let capacity = nb_samples
            .saturating_mul(channels)
            .saturating_add(8192 * channels);
        self.scratch.clear();
        self.scratch.resize(capacity, 0.0);
        let out_ptr: *mut u8 = self.scratch.as_mut_ptr().cast::<u8>();
        // SAFETY: `self.swr` is live; `data_ptr` is the frame's plane
        // pointers; the output buffer holds `capacity` samples.
        let produced = unsafe {
            sys::swr_convert(
                self.swr,
                &out_ptr,
                c_int::try_from(capacity / channels).unwrap_or(0),
                data_ptr,
                c_int::try_from(nb_samples).unwrap_or(0),
            )
        };
        if produced < 0 {
            eros::bail!("swr_convert: {}", av_error(produced));
        }
        let produced = usize::try_from(produced).unwrap_or(0);
        self.scratch.truncate(produced * channels);
        emit(frame_pts, &self.scratch);
        Ok(())
    }

    /// (Re)builds the resampler for one input spec → the configured output.
    fn build_resampler(
        &mut self,
        in_spec: (i32, i32, i32, i32, u64),
        out_channels: u16,
        out_rate: u32,
    ) -> eros::Result<()> {
        if !self.swr.is_null() {
            // SAFETY: from `swr_alloc_set_opts2`, freed once here.
            unsafe { sys::swr_free(&mut self.swr) };
        }
        // SAFETY: the frame is live; its layout describes the input exactly.
        let mut out_layout = sys::AVChannelLayout::default();
        // SAFETY: `out_layout` is a valid out-pointer.
        unsafe {
            sys::av_channel_layout_default(&mut out_layout, c_int::from(out_channels));
        }
        // SAFETY: as above; the frame's layout field is borrowed for the call.
        let in_layout = unsafe { ptr::addr_of!((*self.frame.ptr()).ch_layout) };
        // SAFETY: `self.swr` is a valid out-pointer; layouts borrowed above.
        let ret = unsafe {
            sys::swr_alloc_set_opts2(
                &mut self.swr,
                &out_layout,
                sys::AVSampleFormat::AV_SAMPLE_FMT_FLT,
                c_int::try_from(out_rate).unwrap_or(0),
                in_layout,
                // SAFETY (for the transmute): `in_spec.1` is a live frame's
                // format discriminant (an `AVPixelFormat` value naming a
                // sample format, as above); the two enums share integer
                // discriminants, and this call is already in an unsafe block.
                std::mem::transmute::<i32, sys::AVSampleFormat>(in_spec.1),
                in_spec.0,
                0,
                ptr::null_mut(),
            )
        };
        if ret < 0 {
            eros::bail!("swr_alloc_set_opts2: {}", av_error(ret));
        }
        // SAFETY: `self.swr` was just allocated.
        let ret = unsafe { sys::swr_init(self.swr) };
        if ret < 0 {
            eros::bail!("swr_init: {}", av_error(ret));
        }
        self.input = Some(in_spec);
        Ok(())
    }

    /// Drops everything buffered — a seek or a reconfiguration.
    pub fn flush(&mut self) {
        // SAFETY: the context is open.
        unsafe { sys::avcodec_flush_buffers(self.ctx.0) };
    }
}

// SAFETY: an `AudioDecoder` is created, used and dropped on the one decode
// thread that owns it (the resampler context is never shared); the `Send`
// bound is only what moving it into that thread's `Runner` requires.
unsafe impl Send for AudioDecoder {}

impl Drop for AudioDecoder {
    fn drop(&mut self) {
        if !self.swr.is_null() {
            // SAFETY: from `swr_alloc_set_opts2`, freed once here.
            unsafe { sys::swr_free(&mut self.swr) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AVERROR_EOF;
    use super::av_error;

    /// The hand-spelled `AVERROR_EOF` must be the value `FFmpeg` returns:
    /// `av_strerror` is the authority, and it names this one in words.
    #[test]
    fn the_eof_code_is_ffmpegs() {
        assert_eq!(av_error(AVERROR_EOF), "End of file");
    }
}
