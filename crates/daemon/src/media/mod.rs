//! The media pipeline: the transport stream demuxer, the codec configuration and
//! the DVR timeline.
//!
//! This module is only where the access units and their timings come from: the
//! elementary stream leaves through the Riffle transport (`notes/riffle.md`).
//!
//! [`ts`] and [`fmp4`] turn a segment into access units, [`wire`] packs an
//! access unit into the objects the lane ships, and [`lane`] is the lane: a
//! demuxer per lane, a datagram sender per connection.

pub use segment::BroadcastMs;
pub use segment::SegmentMeta;
pub use segment::WallMs;

pub mod aac;
pub mod aired;
pub mod codec;
pub mod dub;
pub mod dvr;
pub mod fmp4;
pub mod h264;
pub mod lane;
pub mod mp4;
pub mod part;
pub mod past;
mod sample;
mod segment;
pub mod ts;
pub mod wire;
