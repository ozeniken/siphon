//! Decoding access units into frames the renderer can present.
//!
//! One backend per platform, picked by `#[cfg]` like `chain`, not a trait
//! object: only one is ever linked (`notes/video-decode.md`). Linux decodes
//! H.264/H.265 in hardware through VA-API (`linux`) and Windows through D3D12
//! Video (`d3d12`), with libavcodec doing the bitstream orchestration. Each
//! backend has a `Mapper` that hands its frames to libplacebo. There is no
//! software fallback by design — a codec the GPU
//! cannot decode means no video, and the player says why.
//!
//! Above the backend: the player (`player`), which paces frames from the
//! packet feed in `media` to the audio it plays.

pub mod align;
#[cfg(all(video_backend, target_os = "windows"))]
mod d3d12;
#[cfg(video_backend)]
mod ffmpeg;
#[cfg(video_backend)]
mod lanes;
#[cfg(all(video_backend, target_os = "linux"))]
mod linux;
#[cfg(video_backend)]
mod output;
#[cfg(video_backend)]
mod player;
#[cfg(video_backend)]
mod slot;
#[cfg(video_backend)]
mod sys;
#[cfg_attr(not(video_backend), allow(dead_code))]
mod tap;
#[cfg(video_backend)]
mod tempo;
#[cfg(video_backend)]
pub use backend::HwDevice;
#[cfg(video_backend)]
pub use backend::Mapper;
#[cfg(all(video_backend, target_os = "windows"))]
use d3d12 as backend;
#[cfg(all(video_backend, target_os = "windows"))]
pub use d3d12::Picture as DecodedFrame;
#[cfg(all(video_backend, target_os = "linux"))]
use linux as backend;
#[cfg(all(video_backend, target_os = "linux"))]
pub use linux::Frame as DecodedFrame;
#[cfg(video_backend)]
pub use output::list as sound_outputs;
#[cfg(video_backend)]
pub use player::Player;
#[cfg(video_backend)]
pub use player::join_closed;
#[cfg(video_backend)]
use siphon_shared::settings::SoundOutput;
#[cfg(video_backend)]
pub use slot::VideoSlot;
#[cfg(not(video_backend))]
pub use stub::HwDevice;
#[cfg(not(video_backend))]
pub use stub::Player;
#[cfg(not(video_backend))]
pub use stub::VideoSlot;
#[cfg(not(video_backend))]
pub use stub::join_closed;
#[cfg(not(video_backend))]
pub use stub::sound_outputs;
pub use tap::AudioTap;
pub use tap::CAPTURE_RATE;

/// Commands from the UI thread to a lane's decode thread.
#[cfg(video_backend)]
#[allow(variant_size_differences)]
pub enum PlayerCmd {
    /// A seek went to the daemon: flush, and hold the feed for its answer.
    SeekSent,
    /// Restart from a daemon `StreamStarted` position: flush both
    /// decoders, discard buffered audio, and discard decoded frames
    /// before `target_ms` (broadcast milliseconds — the user's seek
    /// target, which the daemon's GOP-aligned start precedes).
    /// `start_pts_ms` is where the daemon actually started (the GOP
    /// keyframe, from its `StreamStarted` reply); the first frame after
    /// the seek anchors the broadcast offset against it.
    Seek { target_ms: u64, start_pts_ms: u64 },
    /// Sets the playback tempo (catch-up). 1.0 is normal speed; WSOLA
    /// stretches audio without shifting pitch while video is paced off
    /// the same accelerated clock.
    SetSpeed(f32),
    /// Plays on this device from now on; `None` is the system's default.
    SetOutput(Option<SoundOutput>),
    /// The output stream with this number failed, or the system's default is
    /// another device now.
    OutputLost(u32),
    /// Stops where playback is, sound and picture, or goes on from there.
    Pause(bool),
    /// Decodes the picture on this device, or closes it with `None`.
    SetPicture(Option<std::sync::Arc<HwDevice>>),
}

/// What a lane's decode thread has done, for the Watch tab (and for
/// telling "no drops" from "drops nobody counted").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Video frames decoded and handed to the slot.
    pub video_frames: u64,
    /// Slot frames the renderer actually mapped for presenting. Puts
    /// minus presented is frames the slot overwrote unseen (the frame
    /// loop is slower than the decode thread) — the drop no other
    /// counter sees.
    pub video_presented: u64,
    /// Video frames dropped as more than a second behind the audio clock.
    pub video_dropped_late: u64,
    /// Video frames discarded by a seek's precise target.
    pub video_dropped_seek: u64,
    /// Audio packets decoded.
    pub audio_packets: u64,
    /// Audio samples the ring would not take (the thread is behind).
    pub audio_samples_dropped: u64,
    /// Audio callback underruns (silence played, clock frozen).
    pub underruns: u64,
    /// Decoder reopens after an error.
    pub resyncs: u64,
}

#[cfg(not(video_backend))]
mod stub {
    //! No backend is linked on this build: the `video` feature is off, or the
    //! platform has none.

    use siphon_shared::settings::SoundOutput;

    use super::AudioTap;

    pub const fn sound_outputs() -> Vec<SoundOutput> {
        Vec::new()
    }

    /// The stub's device handle: unconstructible, because there is no
    /// device to open. Kept so callers are written once against the real
    /// signature.
    pub struct HwDevice;

    impl HwDevice {
        pub fn open() -> eros::Result<Self> {
            eros::bail!("video decoding is not available in this build")
        }
    }

    /// The stub's video slot: no frames, ever.
    pub struct VideoSlot;

    impl VideoSlot {
        #[must_use]
        pub const fn new() -> Self {
            Self
        }

        #[allow(clippy::unused_self)]
        pub const fn keep_newest(&self) {}

        #[must_use]
        #[allow(clippy::unused_self)]
        pub const fn is_waiting(&self) -> bool {
            false
        }
    }

    impl Default for VideoSlot {
        fn default() -> Self {
            Self::new()
        }
    }

    pub const fn join_closed() {}

    /// The stub's player: starting one is an error.
    pub struct Player {
        slot: std::sync::Arc<VideoSlot>,
    }

    #[allow(
        clippy::unused_self,
        clippy::missing_const_for_fn,
        clippy::unnecessary_wraps,
        clippy::needless_pass_by_ref_mut
    )]
    impl Player {
        pub fn start(
            _feed: crate::media::Feed,
            _key: siphon_shared::riffle::StreamKey,
            _device: std::sync::Arc<HwDevice>,
            _audible: bool,
            _output: Option<SoundOutput>,
        ) -> eros::Result<Self> {
            eros::bail!("video decoding is not available in this build")
        }

        #[must_use]
        pub const fn is_sound_only(&self) -> bool {
            false
        }

        #[must_use]
        pub const fn has_started(&self) -> bool {
            false
        }

        #[must_use]
        pub const fn newest_pts(&self) -> Option<u64> {
            None
        }

        pub const fn seek_sent(&self, _target_ms: Option<u64>) {}

        pub const fn seek(&self, _target_ms: u64, _start_pts_ms: u64) {}

        pub const fn set_audible(&self, _audible: bool) {}

        pub const fn set_speed(&self, _speed: f32) {}

        pub const fn set_paused(&self, _paused: bool) {}

        #[allow(clippy::needless_pass_by_value)]
        pub fn set_picture(&self, _device: Option<std::sync::Arc<HwDevice>>) {}

        pub fn set_output(&mut self, _output: Option<&SoundOutput>) {}

        pub const fn set_gain(&self, _gain: f32) {}

        pub const fn set_pan(&self, _pan: f32) {}

        #[must_use]
        pub fn tap(&self) -> std::sync::Arc<AudioTap> {
            std::sync::Arc::new(AudioTap::new(48_000))
        }

        #[must_use]
        pub const fn last_put_pts(&self) -> Option<u64> {
            None
        }

        pub fn close(&mut self) {}

        #[must_use]
        pub const fn is_finished(&self) -> bool {
            true
        }

        #[must_use]
        pub const fn position(&self) -> Option<i64> {
            None
        }

        #[must_use]
        pub fn error(&self) -> Option<String> {
            Some("video decoding is not available in this build".to_owned())
        }

        #[must_use]
        pub fn stats(&self) -> super::Stats {
            super::Stats::default()
        }

        pub fn slot(&self) -> &std::sync::Arc<VideoSlot> {
            &self.slot
        }
    }
}
