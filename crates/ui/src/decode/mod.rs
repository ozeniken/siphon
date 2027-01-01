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
mod clock;
#[cfg(target_os = "windows")]
mod d3d12;
mod ffmpeg;
mod lanes;
#[cfg(target_os = "linux")]
mod linux;
mod output;
mod player;
mod seek;
mod shared;
mod slot;
mod sound;
mod sys;
mod tap;
mod tape;
mod tempo;
pub use backend::HwDevice;
pub use backend::Mapper;
#[cfg(target_os = "windows")]
use d3d12 as backend;
#[cfg(target_os = "windows")]
pub use d3d12::Picture as DecodedFrame;
#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "linux")]
pub use linux::Frame as DecodedFrame;
pub use output::list as sound_outputs;
pub use player::Player;
pub use player::join_closed;
use siphon_shared::settings::SoundOutput;
pub use slot::Refresh;
pub use slot::VideoSlot;
pub use tap::AudioTap;
pub use tap::CAPTURE_RATE;

/// Commands from the UI thread to a lane's decode thread.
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
    /// The daemon refused the seek: plays what arrives.
    SeekRefused,
    /// Goes to this broadcast millisecond in what the player still has.
    SeekHere(u64),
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
