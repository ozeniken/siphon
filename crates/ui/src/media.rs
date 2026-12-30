//! The UI's receiving half of the media lane: objects back into access units.
//!
//! The daemon pushes one object per frame, and this module reassembles: the
//! header names the lane (`crates/shared/src/riffle/object.rs`), so it
//! demultiplexes by `(lane, class)` before reassembling by `obj_id` and
//! `frag_offset`. Fragments may arrive out of order, and two objects or two
//! lanes may interleave; the reassembly is per object, not per connection.
//!
//! # Two carriers, one assembler
//!
//! The bytes are the same either way. A QUIC DATAGRAM frame carries one object;
//! on the local pipe, one object is the payload of a class-1 frame on the
//! control stream. [`Source`] is the only place that difference exists, so the
//! reassembly, the deadlines and the counters are shared.
//!
//! # Whole objects only
//!
//! A missing fragment dooms the object: a truncated access unit is not a
//! cheaper picture, it is a broken bitstream. So an object is dropped whole —
//! and counted — as soon as a newer object on the same lane completes, or when
//! its deadline passes. Nothing partial ever reaches the sink.
//!
//! # Client-side counters
//!
//! Delivered and dropped counts live here, in the UI: they are what this machine
//! received. The daemon counts what it did not send per lane.
//!
//! [`run`] is the network task, and its sink is [`FeedSink`]: it copies each
//! unit into an owned [`Packet`] and hands it to the decoder on a channel, but
//! only once the lane's `StreamConfig` has arrived — on QUIC the control
//! stream and the datagrams can overtake each other, so units that beat
//! their config are held (bounded) and flushed behind it.

// The datagram handle and the receiver are `!Send` by design: compio runs the
// whole worker on one thread. This is the same deliberate exception `riffle`
// takes.
#![allow(clippy::future_not_send)]

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::Class;
use siphon_shared::riffle::Flags;
use siphon_shared::riffle::PipeMedia;
use siphon_shared::riffle::StreamConfig;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::object::Object;
use siphon_shared::riffle::object::TIMESTAMP_PREFIX;
use siphon_shared::riffle::quic::Datagrams;

use crate::riffle::UiEvent;

/// How long a fragment may wait for the rest of its object.
///
/// Live Twitch media is a couple of seconds behind the sender at most, and a
/// reordered datagram arrives within a path's worth of packets; half a second
/// is far past either, so an object still incomplete then is genuinely lost.
const REASSEMBLY_DEADLINE: Duration = Duration::from_millis(500);

/// How often the network task wakes to expire abandoned partials.
const TICK: Duration = Duration::from_millis(100);

/// How often the counters are pushed to the window.
const REPORT_INTERVAL: Duration = Duration::from_millis(250);

/// Buffers kept for reuse, so a stream does not allocate one per access unit.
const POOL_DEPTH: usize = 16;

fn slot(class: Class) -> usize {
    usize::from(class.as_u8())
}

/// One reassembled access unit, borrowed for the length of [`Sink::deliver`].
#[derive(Clone, Copy, Debug)]
pub struct AccessUnit<'a> {
    pub lane: u16,
    pub class: Class,
    /// Presentation time, from the object's 16-byte payload prefix, in the
    /// track's timescale.
    pub pts: i64,
    /// Decode time, from the same prefix.
    pub dts: i64,
    pub keyframe: bool,
    /// The access unit itself: the prefix has been stripped.
    pub bytes: &'a [u8],
}

/// Where completed access units go. Held only for the call, so the assembler
/// can take its reassembly buffer back when the sink returns.
pub trait Sink {
    fn deliver(&mut self, unit: AccessUnit<'_>);

    /// Units dropped after reassembly because the sink would not take them,
    /// by class. Zero for a sink that takes everything.
    fn feed_dropped(&self, _class: Class) -> u64 {
        0
    }
}

/// One access unit, owned: the copy [`FeedSink`] makes before handing a unit
/// to the decoder, because the unit only borrows the reassembler's buffer
/// for the length of the call.
#[cfg_attr(not(video_backend), allow(dead_code))]
#[derive(Debug)]
pub struct Packet {
    pub lane: u16,
    pub class: Class,
    pub pts: i64,
    pub dts: i64,
    pub keyframe: bool,
    pub bytes: Vec<u8>,
}

/// What the media task hands the decoder: a lane's configuration and its
/// packets, in the order the lane produced them. A second `Config` for a
/// lane (a discontinuity, a new init segment) means flush and reopen;
/// the packets that follow it belong to the new configuration.
#[cfg_attr(not(video_backend), allow(dead_code))]
#[derive(Debug)]
pub enum FeedMsg {
    /// A lane's configuration. `key` rides along because packets carry
    /// only the lane number: this message is where a consumer learns
    /// which lane belongs to which stream.
    Config {
        lane: u16,
        key: StreamKey,
        config: StreamConfig,
        /// The stream goes on in another quality: nothing is flushed, and the
        /// packets under this number take over from the old one's.
        seamless: bool,
    },
    Packet(Packet),
}

/// One lane's configuration, on its way to the media task.
pub struct LaneConfig {
    pub lane: u16,
    pub key: StreamKey,
    pub config: StreamConfig,
    /// See [`FeedMsg::Config`].
    pub seamless: bool,
}

/// How many packets may wait for a lane's config, and how many bytes: the
/// config normally lands inside the first segment, so this is a bound on a
/// lost control frame, not a buffer anyone plays from.
const PENDING_PACKETS: usize = 256;
const PENDING_BYTES: usize = 32 * 1024 * 1024;

/// How many packets may wait for one stream's player, and how many bytes. The
/// daemon's burst at lane open (about 10 s of media) has to fit whole; past
/// that the player has stalled.
const QUEUED_PACKETS: usize = 4096;
const QUEUED_BYTES: usize = 64 * 1024 * 1024;

/// One lane's feed state: the stream it carries, and what is held until its
/// config says so.
#[derive(Default)]
struct LaneFeed {
    /// The stream this lane belongs to, learned from its config: packets
    /// carry only the lane number, so this is the fan-out routing key.
    /// `None` until then.
    key: Option<StreamKey>,
    pending: VecDeque<Packet>,
    pending_bytes: usize,
}

impl LaneFeed {
    /// Whether one more packet fits under the pending bounds.
    fn has_room(&self, bytes: usize) -> bool {
        self.pending.len() < PENDING_PACKETS
            && self.pending_bytes.saturating_add(bytes) <= PENDING_BYTES
    }

    /// Drops the oldest video packet, if one is held, and returns its bytes
    /// to the budget. Audio is never the one evicted for video's sake; the
    /// caller decides whether the newcomer is worth the eviction.
    fn evict_video(&mut self) -> bool {
        let Some(index) = self
            .pending
            .iter()
            .position(|packet| packet.class == Class::Video)
        else {
            return false;
        };
        let evicted = self
            .pending
            .remove(index)
            .expect("the position was just found");
        self.pending_bytes = self.pending_bytes.saturating_sub(evicted.bytes.len());
        true
    }
}

/// What waits for room in one stream's channel.
#[derive(Default)]
struct StreamQueue {
    messages: VecDeque<FeedMsg>,
    /// Packet bytes in `messages`.
    bytes: usize,
    /// Video was dropped: what follows is undecodable up to a keyframe.
    skipping: bool,
}

impl StreamQueue {
    /// Sends the queued messages while the stream's channel takes them. False
    /// when the queue should go: a stream without a player has nothing to wait
    /// for, since players register before their stream is opened, so these are
    /// a closed one's leftovers.
    fn drain(&mut self, sinks: &FeedSinks, key: &StreamKey) -> bool {
        let sender = sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned();
        let Some(tx) = sender else {
            return false;
        };
        while let Some(message) = self.messages.pop_front() {
            let bytes = match &message {
                FeedMsg::Packet(packet) => packet.bytes.len(),
                FeedMsg::Config { .. } => 0,
            };
            let mut message = Some(message);
            match tx.try_send(&mut message) {
                Ok(true) => self.bytes = self.bytes.saturating_sub(bytes),
                Ok(false) => {
                    self.messages.extend(message);
                    self.messages.rotate_right(1);
                    return true;
                }
                Err(_) => return false,
            }
        }
        true
    }
}

/// Wakes a decode thread that has nothing to do. One ring is remembered, so
/// that none is lost between looking for work and waiting.
#[derive(Debug, Default)]
pub struct Bell {
    rung: Mutex<bool>,
    waiting: Condvar,
}

impl Bell {
    pub fn ring(&self) {
        *self
            .rung
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.waiting.notify_one();
    }

    /// Waits for a ring, or returns at once when there was one since the last
    /// wait.
    #[cfg_attr(
        not(video_backend),
        allow(dead_code, reason = "only a player reads it")
    )]
    pub fn wait(&self) {
        let rung = self
            .rung
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *self
            .waiting
            .wait_while(rung, |rung| !*rung)
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
    }
}

/// A player's end of its feed. `bell` rings for every message, and when the feed
/// ends.
#[cfg_attr(
    not(video_backend),
    allow(dead_code, reason = "only a player reads it")
)]
pub struct Feed {
    pub messages: kanal::Receiver<FeedMsg>,
    pub bell: Arc<Bell>,
}

/// The media task's end of it.
#[derive(Debug)]
pub struct FeedSender {
    /// `None` only while it is dropped.
    messages: Option<kanal::Sender<FeedMsg>>,
    bell: Arc<Bell>,
}

impl FeedSender {
    /// Sends what is in `message` when there is room, and leaves it there when
    /// there is not. An error means that the player is gone.
    fn try_send(&self, message: &mut Option<FeedMsg>) -> Result<bool, kanal::SendError> {
        let Some(messages) = &self.messages else {
            return Ok(false);
        };
        let sent = messages.try_send_option(message)?;
        if sent {
            self.bell.ring();
        }
        Ok(sent)
    }
}

impl Drop for FeedSender {
    fn drop(&mut self) {
        // In this order, so that the player finds the feed ended when it wakes.
        self.messages = None;
        self.bell.ring();
    }
}

/// A feed that holds up to `cap` messages.
pub fn feed(cap: usize) -> (FeedSender, Feed) {
    let (sender, messages) = kanal::bounded(cap);
    let bell = Arc::<Bell>::default();
    let sender = FeedSender {
        messages: Some(sender),
        bell: Arc::clone(&bell),
    };
    (sender, Feed { messages, bell })
}

/// Per-stream feed senders, registered by the app as players start and
/// removed as they stop. One shared registry (not a receiver handed from
/// player to player) is what makes multi-player fan-out structural: a
/// player can only ever receive its own stream's messages, and a player
/// stopping cannot strand the next one's feed.
pub type FeedSinks = Arc<Mutex<HashMap<StreamKey, Arc<FeedSender>>>>;

/// The production sink: completed access units, copied into [`Packet`]s and
/// forwarded to the decoder — but per lane, only behind that lane's
/// configuration, and per stream to whichever player registered for it.
///
/// Completed units queue here first (per stream), and [`Self::try_drain`]
/// moves them on as the channel takes them, so a burst is not lost to a full
/// channel. The receiver never waits for a player: that would stop every other
/// stream, and on the pipe the control plane behind it. A player that stalls
/// until its queue is full loses the queue, and resumes at a keyframe.
pub struct FeedSink {
    sinks: FeedSinks,
    queues: HashMap<StreamKey, StreamQueue>,
    lanes: HashMap<u16, LaneFeed>,
    dropped_video: u64,
    dropped_audio: u64,
}

impl FeedSink {
    #[must_use]
    pub fn new(sinks: FeedSinks) -> Self {
        Self {
            sinks,
            queues: HashMap::new(),
            lanes: HashMap::new(),
            dropped_video: 0,
            dropped_audio: 0,
        }
    }

    fn note_dropped(&mut self, class: Class) {
        let count = if class == Class::Video {
            &mut self.dropped_video
        } else {
            &mut self.dropped_audio
        };
        *count = count.saturating_add(1);
    }

    /// Queues one packet for its stream's decoder, behind everything
    /// queued for that stream before it, and tries to flush.
    fn forward(&mut self, packet: Packet) {
        let Some(key) = self
            .lanes
            .get(&packet.lane)
            .and_then(|feed| feed.key.clone())
        else {
            return;
        };
        let queue = self.queues.entry(key.clone()).or_default();
        let mut dropped = Vec::new();
        if queue.messages.len() >= QUEUED_PACKETS
            || queue.bytes.saturating_add(packet.bytes.len()) > QUEUED_BYTES
        {
            queue.messages.retain(|message| match message {
                FeedMsg::Packet(packet) => {
                    dropped.push(packet.class);
                    false
                }
                FeedMsg::Config { .. } => true,
            });
            queue.bytes = 0;
            queue.skipping = true;
        }
        if packet.class == Class::Video && packet.keyframe {
            queue.skipping = false;
        }
        if packet.class == Class::Video && queue.skipping {
            dropped.push(packet.class);
        } else {
            queue.bytes = queue.bytes.saturating_add(packet.bytes.len());
            queue.messages.push_back(FeedMsg::Packet(packet));
        }
        for class in dropped {
            self.note_dropped(class);
        }
        self.try_drain_key(&key);
    }

    fn try_drain_key(&mut self, key: &StreamKey) {
        if let Some(queue) = self.queues.get_mut(key)
            && !queue.drain(&self.sinks, key)
        {
            self.queues.remove(key);
        }
    }

    /// Sends what every stream's channel has room for. Called by [`run`] on
    /// every pass.
    fn try_drain(&mut self) {
        self.queues
            .retain(|key, queue| queue.drain(&self.sinks, key));
    }

    /// A lane's configuration arrived: queue it, then everything held
    /// behind it, in order. Called by [`run`] as control updates arrive; a
    /// re-sent config (unchanged) forwards again, which is the flush cue.
    pub fn set_config(&mut self, config: LaneConfig) {
        let LaneConfig {
            lane,
            key,
            config,
            seamless,
        } = config;
        self.queues
            .entry(key.clone())
            .or_default()
            .messages
            .push_back(FeedMsg::Config {
                lane,
                key: key.clone(),
                config,
                seamless,
            });
        let pending = {
            let feed = self.lanes.entry(lane).or_default();
            feed.key = Some(key.clone());
            feed.pending_bytes = 0;
            std::mem::take(&mut feed.pending)
        };
        for packet in pending {
            self.forward(packet);
        }
        self.try_drain_key(&key);
    }
}

impl Sink for FeedSink {
    fn feed_dropped(&self, class: Class) -> u64 {
        if class == Class::Video {
            self.dropped_video
        } else {
            self.dropped_audio
        }
    }

    fn deliver(&mut self, unit: AccessUnit<'_>) {
        let packet = Packet {
            lane: unit.lane,
            class: unit.class,
            pts: unit.pts,
            dts: unit.dts,
            keyframe: unit.keyframe,
            bytes: unit.bytes.to_vec(),
        };
        if self
            .lanes
            .get(&packet.lane)
            .is_some_and(|feed| feed.key.is_some())
        {
            self.forward(packet);
            return;
        }
        // Behind the config: hold, evicting the oldest video packet for an
        // audio frame but never the other way round — a held keyframe is
        // worth more than the newest non-keyframe, and audio is short and
        // clock-bearing besides.
        let feed = self.lanes.entry(packet.lane).or_default();
        if !feed.has_room(packet.bytes.len()) {
            if packet.class != Class::Audio || !feed.evict_video() {
                self.note_dropped(packet.class);
                return;
            }
            self.dropped_video = self.dropped_video.saturating_add(1);
        }
        feed.pending_bytes = feed.pending_bytes.saturating_add(packet.bytes.len());
        feed.pending.push_back(packet);
    }
}

/// What the window shows of the receive side: units the receiver completed
/// but the feed to the decoder dropped, held past the bound awaiting a config
/// or a stalled player.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaView {
    pub dropped_feed_video: u64,
    pub dropped_feed_audio: u64,
}

/// Receive-side counters. Local to this client, by design: see the module docs.
#[derive(Debug, Default)]
pub struct MediaStats {
    /// Objects dropped incomplete, by class.
    dropped: [u64; 3],
}

impl MediaStats {
    #[must_use]
    pub fn dropped(&self, class: Class) -> u64 {
        self.dropped[slot(class)]
    }

    fn note_drop(&mut self, class: Class) {
        let count = &mut self.dropped[slot(class)];
        *count = count.saturating_add(1);
    }
}

/// One object's bytes and the ranges that have arrived.
///
/// The ranges are kept sorted and merged, so "complete" is one comparison
/// against `total_len` and a duplicate fragment changes nothing.
#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    ranges: Vec<(usize, usize)>,
}

impl Buffer {
    fn insert(&mut self, start: usize, payload: &[u8]) {
        let end = start.saturating_add(payload.len());
        if let Some(dst) = self.bytes.get_mut(start..end) {
            dst.copy_from_slice(payload);
        }
        self.cover(start, end);
    }

    /// Adds one half-open range, then merges everything it touches.
    fn cover(&mut self, start: usize, end: usize) {
        let at = self.ranges.partition_point(|&(from, _)| from < start);
        self.ranges.insert(at, (start, end));
        let mut index = 0;
        while index + 1 < self.ranges.len() {
            let (_, left_end) = self.ranges[index];
            let (right_start, right_end) = self.ranges[index + 1];
            if right_start <= left_end {
                self.ranges[index].1 = left_end.max(right_end);
                self.ranges.remove(index + 1);
            } else {
                index += 1;
            }
        }
    }

    fn covered(&self) -> u64 {
        self.ranges.iter().fold(0u64, |sum, &(start, end)| {
            sum.saturating_add(u64::try_from(end.saturating_sub(start)).unwrap_or(0))
        })
    }
}

/// Buffers returned after a delivery or a drop, so a steady stream allocates
/// nothing per access unit once the pool has warmed up.
#[derive(Default)]
struct Pool {
    buffers: Vec<Buffer>,
}

impl Pool {
    fn take(&mut self, total_len: u32) -> Buffer {
        let mut buffer = self.buffers.pop().unwrap_or_default();
        buffer.bytes.clear();
        buffer
            .bytes
            .resize(usize::try_from(total_len).unwrap_or(0), 0);
        buffer.ranges.clear();
        buffer
    }

    fn give(&mut self, mut buffer: Buffer) {
        buffer.bytes.clear();
        buffer.ranges.clear();
        if self.buffers.len() < POOL_DEPTH {
            self.buffers.push(buffer);
        }
    }
}

/// One object being reassembled.
struct Partial {
    obj_id: u64,
    class: Class,
    keyframe: bool,
    total_len: u32,
    last_seen: Instant,
    buffer: Buffer,
}

impl Partial {
    fn is_complete(&self) -> bool {
        self.buffer.covered() == u64::from(self.total_len)
    }
}

/// The per-lane reassembly state: each class's highest completed object
/// id, and one pending list per class so `(lane, class)` is the
/// demultiplex key. The high-water mark is per class, not per lane:
/// object ids are lane-global, but completion order across classes is
/// not — the sender drains audio ahead of (low-priority, behind-edge)
/// video, so a completed audio object must not doom video objects whose
/// fragments are still in flight.
struct LaneState {
    last_completed: [Option<u64>; 4],
    pending: [Vec<Partial>; 4],
}

impl Default for LaneState {
    fn default() -> Self {
        Self {
            last_completed: [None; 4],
            pending: std::array::from_fn(|_| Vec::new()),
        }
    }
}

/// Turns the connection's datagrams back into whole access units.
pub struct MediaReceiver<S: Sink> {
    sink: S,
    lanes: HashMap<u16, LaneState>,
    pool: Pool,
    stats: MediaStats,
}

impl<S: Sink> MediaReceiver<S> {
    #[must_use]
    pub fn new(sink: S) -> Self {
        Self {
            sink,
            lanes: HashMap::new(),
            pool: Pool::default(),
            stats: MediaStats::default(),
        }
    }

    #[must_use]
    pub fn view(&self) -> MediaView {
        MediaView {
            dropped_feed_video: self.sink.feed_dropped(Class::Video),
            dropped_feed_audio: self.sink.feed_dropped(Class::Audio),
        }
    }

    /// The sink, for the task that owns the receiver to configure it (a
    /// lane's config arriving out of band of the object stream).
    pub const fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Feeds one object in its datagram form: a QUIC datagram, or the payload
    /// of a class-1 frame on the pipe. A whole object is delivered to the sink
    /// if this fragment completed one; otherwise nothing happens but
    /// bookkeeping.
    pub fn push(&mut self, datagram: &[u8], now: Instant) {
        // A live stream delivers often enough that this is the only expiry
        // needed; the network task's tick covers an idle connection.
        self.expire(now);
        let Ok(object) = Object::decode_datagram(datagram) else {
            return;
        };
        // Filler: that it was sent is all there is to it.
        if object.class == Class::Probe {
            return;
        }
        let Ok(start) = usize::try_from(object.frag_offset) else {
            return;
        };

        let Self {
            sink,
            lanes,
            pool,
            stats,
        } = self;
        let lane = lanes.entry(object.lane).or_default();
        // A completed object is its class's high-water mark. Anything at
        // or below it is either a duplicate of what was delivered or an
        // object whose moment has passed. (Per class, not per lane: a
        // completed audio object must not doom in-flight video objects —
        // see `LaneState`.)
        if lane.last_completed[slot(object.class)].is_some_and(|last| object.obj_id <= last) {
            return;
        }

        let pending = &mut lane.pending[slot(object.class)];
        let index = pending
            .iter()
            .position(|partial| partial.obj_id == object.obj_id)
            .unwrap_or_else(|| {
                pending.push(Partial {
                    obj_id: object.obj_id,
                    class: object.class,
                    keyframe: object.flags.contains(Flags::KEYFRAME),
                    total_len: object.total_len,
                    last_seen: now,
                    buffer: pool.take(object.total_len),
                });
                pending.len() - 1
            });
        let partial = &mut pending[index];
        // A fragment that disagrees with the object it claims to belong to is
        // not recoverable: drop the object whole rather than splice it.
        if partial.total_len != object.total_len {
            let partial = pending.swap_remove(index);
            stats.note_drop(partial.class);
            pool.give(partial.buffer);
            return;
        }
        partial.last_seen = now;
        partial.buffer.insert(start, object.payload);
        if !partial.is_complete() {
            return;
        }

        let partial = pending.swap_remove(index);
        lane.last_completed[slot(object.class)] = Some(object.obj_id);
        // Every older object of this class is now doomed: the newer object
        // took its place in the timeline. Other classes keep their
        // partials — their object ids interleave with this class's, so
        // cross-class doom would drop in-flight video whenever audio
        // completes first.
        {
            let older = &mut lane.pending[slot(object.class)];
            let mut at = 0;
            while at < older.len() {
                if older[at].obj_id < object.obj_id {
                    let dropped = older.swap_remove(at);
                    stats.note_drop(dropped.class);
                    pool.give(dropped.buffer);
                } else {
                    at += 1;
                }
            }
        }

        let Some((pts, dts)) = timestamps(&partial.buffer.bytes) else {
            stats.note_drop(partial.class);
            pool.give(partial.buffer);
            return;
        };
        sink.deliver(AccessUnit {
            lane: object.lane,
            class: partial.class,
            pts,
            dts,
            keyframe: partial.keyframe,
            bytes: &partial.buffer.bytes[TIMESTAMP_PREFIX..],
        });
        pool.give(partial.buffer);
    }

    /// Drops every partial whose deadline has passed, counting each object
    /// once. Called on every datagram and by the network task's tick.
    pub fn expire(&mut self, now: Instant) {
        let Self {
            lanes, pool, stats, ..
        } = self;
        for lane in lanes.values_mut() {
            for pending in &mut lane.pending {
                let mut at = 0;
                while at < pending.len() {
                    if now.saturating_duration_since(pending[at].last_seen) >= REASSEMBLY_DEADLINE {
                        let dropped = pending.swap_remove(at);
                        stats.note_drop(dropped.class);
                        pool.give(dropped.buffer);
                    } else {
                        at += 1;
                    }
                }
            }
        }
    }
}

/// `pts` then `dts`, both big-endian `i64`. `None` when the object is shorter
/// than the prefix, which only a corrupt media object can be.
fn timestamps(payload: &[u8]) -> Option<(i64, i64)> {
    let pts = payload.get(..8)?;
    let dts = payload.get(8..TIMESTAMP_PREFIX)?;
    Some((
        i64::from_be_bytes(pts.try_into().ok()?),
        i64::from_be_bytes(dts.try_into().ok()?),
    ))
}

/// Where media objects arrive from.
///
/// The two carriers hand over the same bytes, one object in the datagram form.
/// The pipe also carries the lanes' configs in line; on QUIC those come over the
/// control stream, through [`run`]'s `configs`.
pub enum Source {
    /// The datagram channel of a QUIC connection.
    Datagrams(Datagrams),
    /// Class-1 frames on the local pipe, taken off the control stream.
    Frames(kanal::AsyncReceiver<PipeMedia>),
}

/// What a carrier hands over: an object in its datagram form, or on the pipe
/// also a lane's config, in order with its objects.
enum Arrival {
    Datagram(compio::buf::bytes::Bytes),
    Pipe(PipeMedia),
}

/// The next object, or `None` once the connection has closed.
///
/// Dropping this before it completes can lose a frame that the channel had
/// already handed over.
async fn arrive(source: &Source) -> Option<Arrival> {
    match source {
        Source::Datagrams(datagrams) => datagrams.recv().await.map(Arrival::Datagram),
        Source::Frames(frames) => frames.recv().await.ok().map(Arrival::Pipe),
    }
}

/// Reads objects from either carrier until the connection closes, then reports
/// the final counters. Runs on the RPC worker's compio thread, never the frame
/// loop.
///
/// `configs` is where the connection loop posts each QUIC lane's `StreamConfig`
/// as the control stream delivers it: it can arrive after the first
/// datagrams of the lane it configures, and the sink holds those packets
/// until it lands. `feed` is where completed, configured packets go to the
/// decoder.
pub async fn run(
    source: Source,
    events: kanal::Sender<UiEvent>,
    feed: FeedSinks,
    configs: kanal::Receiver<LaneConfig>,
) {
    let mut receiver = MediaReceiver::new(FeedSink::new(feed));
    let mut last_report = Instant::now();
    let mut lost = [0; 2];
    // Kept across ticks: see `arrive`.
    let mut next = std::pin::pin!(arrive(&source));
    loop {
        let arrival = compio::time::timeout(TICK, next.as_mut()).await;
        // Checked every pass, not only on idle: a config that lands a
        // segment behind its packets is the normal QUIC case, and the tick
        // alone would hold a whole segment for up to 100 ms. Before the
        // object, so a restarted lane's config stays ahead of its packets.
        while let Ok(Some(config)) = configs.try_recv() {
            receiver.sink_mut().set_config(config);
        }
        match arrival {
            Ok(Some(arrival)) => {
                next.set(arrive(&source));
                match arrival {
                    Arrival::Datagram(datagram) => receiver.push(&datagram, Instant::now()),
                    Arrival::Pipe(PipeMedia::Object(frame)) => {
                        receiver.push(frame.payload(), Instant::now());
                    }
                    Arrival::Pipe(PipeMedia::Config {
                        lane,
                        key,
                        config,
                        seamless,
                    }) => {
                        receiver.sink_mut().set_config(LaneConfig {
                            lane,
                            key,
                            config,
                            seamless,
                        });
                    }
                }
            }
            Ok(None) => break,
            Err(_) => receiver.expire(Instant::now()),
        }
        receiver.sink_mut().try_drain();
        let now = Instant::now();
        if now.saturating_duration_since(last_report) >= REPORT_INTERVAL {
            last_report = now;
            let _ = events.try_send(UiEvent::Media(receiver.view()));
            let dropped = [Class::Video, Class::Audio].map(|class| receiver.stats.dropped(class));
            if dropped != lost {
                lost = dropped;
                let [video, audio] = dropped;
                tracing::debug!(target: "media", video, audio, "objects lost in transit so far");
            }
        }
    }
    let _ = events.try_send(UiEvent::Media(receiver.view()));
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::object::DATAGRAM_HEADER;

    use super::*;

    /// One delivered unit, copied so a test can look at it after the sink call.
    #[derive(Debug, PartialEq, Eq)]
    struct Delivered {
        lane: u16,
        class: Class,
        pts: i64,
        dts: i64,
        keyframe: bool,
        bytes: Vec<u8>,
    }

    #[derive(Default)]
    struct Collected {
        units: Vec<Delivered>,
    }

    impl Sink for Collected {
        fn deliver(&mut self, unit: AccessUnit<'_>) {
            self.units.push(Delivered {
                lane: unit.lane,
                class: unit.class,
                pts: unit.pts,
                dts: unit.dts,
                keyframe: unit.keyframe,
                bytes: unit.bytes.to_vec(),
            });
        }
    }

    fn receiver() -> MediaReceiver<Collected> {
        MediaReceiver::new(Collected::default())
    }

    /// The prefixed payload cut into no more than `chunk` bytes, encoded as the
    /// datagrams one object becomes.
    fn fragments(
        lane: u16,
        class: Class,
        obj_id: u64,
        (pts, dts): (i64, i64),
        keyframe: bool,
        data: &[u8],
        chunk: usize,
    ) -> Vec<Vec<u8>> {
        let mut payload = Vec::with_capacity(TIMESTAMP_PREFIX + data.len());
        payload.extend_from_slice(&pts.to_be_bytes());
        payload.extend_from_slice(&dts.to_be_bytes());
        payload.extend_from_slice(data);
        let total_len = u32::try_from(payload.len()).expect("a test object fits");
        let mut datagrams = Vec::new();
        let mut offset = 0;
        while offset < payload.len() {
            let end = (offset + chunk).min(payload.len());
            let start = u32::try_from(offset).unwrap();
            let flags = if keyframe {
                Flags::KEYFRAME
            } else {
                Flags::NONE
            };
            let object = Object {
                class,
                lane,
                flags,
                obj_id,
                total_len,
                frag_offset: start,
                payload: &payload[offset..end],
            };
            let mut datagram = vec![0u8; DATAGRAM_HEADER + (end - offset)];
            let written = object
                .encode_datagram(&mut datagram)
                .expect("a test datagram encodes");
            datagram.truncate(written);
            datagrams.push(datagram);
            offset = end;
        }
        datagrams
    }

    #[test]
    fn fragments_in_order_deliver_one_access_unit() {
        let now = Instant::now();
        let data = vec![0xAB; 250];
        let mut receiver = receiver();
        for datagram in fragments(4, Class::Video, 9, (90_001, 89_999), true, &data, 100) {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1);
        let unit = &receiver.sink.units[0];
        assert_eq!(unit.lane, 4);
        assert_eq!(unit.class, Class::Video);
        assert!(unit.keyframe);
        assert_eq!(unit.bytes, data);
    }

    #[test]
    fn fragments_out_of_order_deliver_one_access_unit() {
        let now = Instant::now();
        let data = vec![0xCD; 250];
        let mut datagrams = fragments(4, Class::Video, 9, (1, 2), false, &data, 100);
        datagrams.reverse();
        let mut receiver = receiver();
        for datagram in datagrams {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1);
        assert_eq!(receiver.sink.units[0].bytes, data);
    }

    #[test]
    fn interleaved_lanes_and_objects_reassemble_separately() {
        let now = Instant::now();
        let video = vec![0x11; 250];
        let audio = vec![0x22; 40];
        let video_fragments = fragments(1, Class::Video, 3, (10, 10), true, &video, 100);
        let audio_fragments = fragments(2, Class::Audio, 40, (20, 20), false, &audio, 30);
        let mut interleaved = Vec::new();
        let mut video_fragments = video_fragments.into_iter();
        let mut audio_fragments = audio_fragments.into_iter();
        loop {
            let video = video_fragments.next();
            let audio = audio_fragments.next();
            if video.is_none() && audio.is_none() {
                break;
            }
            interleaved.extend(video);
            interleaved.extend(audio);
        }

        let mut receiver = receiver();
        for datagram in interleaved {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 2);
        let video_unit = receiver
            .sink
            .units
            .iter()
            .find(|unit| unit.class == Class::Video)
            .expect("the video object arrived");
        let audio_unit = receiver
            .sink
            .units
            .iter()
            .find(|unit| unit.class == Class::Audio)
            .expect("the audio object arrived");
        assert_eq!(video_unit.lane, 1);
        assert_eq!(video_unit.bytes, video);
        assert_eq!(audio_unit.lane, 2);
        assert_eq!(audio_unit.bytes, audio);
    }

    #[test]
    fn a_missing_fragment_drops_the_whole_access_unit() {
        let now = Instant::now();
        let mut broken = fragments(1, Class::Video, 10, (1, 1), false, &[0x33; 250], 100);
        // Lose the middle fragment: the object can never complete.
        broken.remove(1);
        let newer = fragments(1, Class::Video, 11, (2, 2), false, &[0x44; 40], 100);

        let mut receiver = receiver();
        for datagram in broken {
            receiver.push(&datagram, now);
        }
        for datagram in newer {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1, "only the complete object");
        assert_eq!(receiver.sink.units[0].bytes, vec![0x44; 40]);
        assert_eq!(
            receiver.stats.dropped(Class::Video),
            1,
            "the partial object is counted once"
        );
    }

    #[test]
    fn a_stale_object_id_is_discarded() {
        let now = Instant::now();
        let mut receiver = receiver();
        for datagram in fragments(1, Class::Video, 5, (1, 1), false, &[0x55; 40], 100) {
            receiver.push(&datagram, now);
        }
        // An older id arrives late; it is not a loss, it is simply behind.
        for datagram in fragments(1, Class::Video, 4, (0, 0), false, &[0x66; 40], 100) {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1);
        assert_eq!(receiver.sink.units[0].bytes, vec![0x55; 40]);
        assert_eq!(receiver.stats.dropped(Class::Video), 0);
    }

    #[test]
    fn a_duplicate_completes_once() {
        let now = Instant::now();
        let mut datagrams = fragments(1, Class::Audio, 7, (1, 1), false, &[0x77; 250], 100);
        let duplicate = datagrams[0].clone();
        datagrams.insert(1, duplicate);
        let mut receiver = receiver();
        for datagram in datagrams {
            receiver.push(&datagram, now);
        }
        // Audio is sent twice by design: a second copy of the whole object is
        // also stale by the high-water mark.
        for datagram in fragments(1, Class::Audio, 7, (1, 1), false, &[0x77; 250], 100) {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1);
    }

    #[test]
    fn the_timestamp_prefix_round_trips() {
        let now = Instant::now();
        let data = vec![0x88; 40];
        let mut receiver = receiver();
        for datagram in fragments(6, Class::Audio, 1, (-90_123, -90_456), false, &data, 100) {
            receiver.push(&datagram, now);
        }
        let unit = &receiver.sink.units[0];
        assert_eq!(unit.pts, -90_123);
        assert_eq!(unit.dts, -90_456);
        assert_eq!(unit.bytes, data, "the prefix is not part of the bytes");
    }

    /// The pipe delivers one object per class-1 frame on the control stream.
    /// Framed and read back the way the worker does it, the assembler must
    /// produce exactly the unit the datagram path produces — same bytes, same
    /// times, same keyframe bit.
    #[test]
    fn a_pipe_frame_delivers_the_same_access_unit_as_a_datagram() {
        use siphon_shared::riffle::codec::FrameClass;
        use siphon_shared::riffle::codec::FrameDecoder;
        use siphon_shared::riffle::codec::encode_media;

        let now = Instant::now();
        let data = vec![0x4C; 250];
        let datagrams = fragments(3, Class::Video, 12, (90_000, 89_998), true, &data, 100);

        let mut from_datagrams = receiver();
        for datagram in &datagrams {
            from_datagrams.push(datagram, now);
        }

        // What the daemon writes: each object framed, class byte included.
        let mut wire = Vec::new();
        for datagram in &datagrams {
            encode_media(datagram, &mut wire).expect("a media frame encodes");
        }
        let mut decoder = FrameDecoder::new();
        decoder.push(&wire);
        let mut from_pipe = receiver();
        while let Some(frame) = decoder.next_frame().expect("a whole frame") {
            assert_eq!(frame.class(), FrameClass::Media);
            from_pipe.push(frame.payload(), now);
        }

        assert_eq!(from_pipe.sink.units.len(), 1);
        assert_eq!(from_pipe.sink.units, from_datagrams.sink.units);
    }

    #[test]
    fn an_abandoned_partial_expires() {
        let now = Instant::now();
        let mut datagrams = fragments(1, Class::Video, 2, (1, 1), false, &[0x99; 250], 100);
        datagrams.pop();
        let mut receiver = receiver();
        for datagram in datagrams {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 0);
        receiver.expire(now + REASSEMBLY_DEADLINE);
        assert_eq!(receiver.stats.dropped(Class::Video), 1);
        assert_eq!(receiver.sink.units.len(), 0, "no partial is delivered");
    }

    fn lane_config(lane: u16, key: StreamKey) -> LaneConfig {
        LaneConfig {
            lane,
            key,
            config: test_config(),
            seamless: false,
        }
    }

    fn test_config() -> StreamConfig {
        use siphon_shared::riffle::VideoCodec;
        use siphon_shared::riffle::VideoConfig;

        StreamConfig {
            video: Some(VideoConfig {
                codec: VideoCodec::H264,
                extradata: vec![1, 2, 3],
                timescale: 90_000,
                width: 1920,
                height: 1080,
                origin_ms: None,
            }),
            audio: None,
        }
    }

    /// A receiver feeding `channel`'s player, with a capacity a test can fill.
    fn feed_receiver(
        channel: u64,
        cap: usize,
    ) -> (MediaReceiver<FeedSink>, kanal::Receiver<FeedMsg>) {
        let (tx, feed) = feed(cap);
        let sinks = HashMap::from([(StreamKey::new(channel, None), Arc::new(tx))]);
        let sink = FeedSink::new(Arc::new(Mutex::new(sinks)));
        (MediaReceiver::new(sink), feed.messages)
    }

    fn next_feed(rx: &kanal::Receiver<FeedMsg>) -> Option<FeedMsg> {
        rx.try_recv().expect("the feed channel is open")
    }

    #[test]
    fn packets_wait_for_the_config_then_flush_behind_it_in_order() {
        let now = Instant::now();
        let (mut receiver, rx) = feed_receiver(4, 8);
        for datagram in fragments(4, Class::Video, 9, (90_001, 89_999), true, &[0xAB; 40], 100) {
            receiver.push(&datagram, now);
        }
        assert!(
            next_feed(&rx).is_none(),
            "nothing reaches the decoder unconfigured"
        );

        receiver
            .sink_mut()
            .set_config(lane_config(4, StreamKey::new(4, None)));
        match next_feed(&rx) {
            Some(FeedMsg::Config { lane, config, .. }) => {
                assert_eq!(lane, 4);
                assert_eq!(config.video.expect("configured").width, 1920);
            }
            other => panic!("the config comes first, got {other:?}"),
        }
        match next_feed(&rx) {
            Some(FeedMsg::Packet(packet)) => {
                assert_eq!(packet.lane, 4);
                assert_eq!(packet.pts, 90_001);
                assert!(packet.keyframe);
                assert_eq!(packet.bytes, vec![0xAB; 40]);
            }
            other => panic!("then the held packet, got {other:?}"),
        }
        assert!(next_feed(&rx).is_none());
    }

    #[test]
    fn a_configured_lane_forwards_immediately_while_another_still_waits() {
        let now = Instant::now();
        let (mut receiver, rx) = feed_receiver(1, 8);
        receiver
            .sink_mut()
            .set_config(lane_config(1, StreamKey::new(1, None)));
        for datagram in fragments(2, Class::Video, 1, (5, 5), true, &[0x01; 10], 100) {
            receiver.push(&datagram, now);
        }
        for datagram in fragments(1, Class::Audio, 1, (6, 6), false, &[0x02; 10], 100) {
            receiver.push(&datagram, now);
        }
        match next_feed(&rx) {
            Some(FeedMsg::Config { lane: 1, .. }) => {}
            other => panic!("lane 1's config, got {other:?}"),
        }
        match next_feed(&rx) {
            Some(FeedMsg::Packet(packet)) => {
                assert_eq!(packet.lane, 1, "the configured lane forwards at once");
                assert_eq!(packet.class, Class::Audio);
            }
            other => panic!("lane 1's packet, got {other:?}"),
        }
        assert!(
            next_feed(&rx).is_none(),
            "lane 2 is still held for its config"
        );
        assert_eq!(receiver.view(), MediaView::default());
    }

    #[test]
    fn a_full_feed_queues_instead_of_dropping() {
        let now = Instant::now();
        let (mut receiver, rx) = feed_receiver(1, 1);
        receiver
            .sink_mut()
            .set_config(lane_config(1, StreamKey::new(1, None)));
        for datagram in fragments(1, Class::Video, 1, (7, 7), true, &[0x03; 10], 100) {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.view(), MediaView::default());
        // The config took the one slot; freeing it lets the packet through.
        assert!(matches!(next_feed(&rx), Some(FeedMsg::Config { .. })));
        receiver.sink_mut().try_drain();
        assert!(matches!(
            next_feed(&rx),
            Some(FeedMsg::Packet(packet)) if packet.pts == 7
        ));
    }

    fn unit(class: Class, pts: i64, keyframe: bool) -> AccessUnit<'static> {
        AccessUnit {
            lane: 1,
            class,
            pts,
            dts: pts,
            keyframe,
            bytes: &[0x03; 10],
        }
    }

    #[test]
    fn a_stalled_player_resumes_at_a_keyframe() {
        let (mut receiver, rx) = feed_receiver(1, 1);
        let sink = receiver.sink_mut();
        // The config takes the channel's one slot.
        sink.set_config(lane_config(1, StreamKey::new(1, None)));
        for pts in 0..=QUEUED_PACKETS as i64 {
            sink.deliver(unit(Class::Video, pts, false));
        }
        sink.deliver(unit(Class::Audio, 1, false));
        sink.deliver(unit(Class::Video, 2, true));
        sink.deliver(unit(Class::Video, 3, false));
        let mut played = Vec::new();
        while let Some(message) = next_feed(&rx) {
            if let FeedMsg::Packet(packet) = message {
                played.push(packet.pts);
            }
            sink.try_drain();
        }
        assert_eq!(played, [1, 2, 3]);
        assert_eq!(sink.dropped_video, QUEUED_PACKETS as u64 + 1);
        assert_eq!(sink.dropped_audio, 0);
    }

    #[test]
    fn a_closed_players_queue_is_not_played_by_the_next() {
        let (mut receiver, rx) = feed_receiver(1, 1);
        let key = StreamKey::new(1, None);
        let sink = receiver.sink_mut();
        sink.set_config(lane_config(1, key.clone()));
        sink.deliver(unit(Class::Video, 1, true));
        drop(rx);
        sink.try_drain();
        let (tx, next) = feed(8);
        let sinks = Arc::clone(&sink.sinks);
        sinks.lock().expect("unpoisoned").insert(key, Arc::new(tx));
        sink.try_drain();
        assert!(next_feed(&next.messages).is_none());
    }

    #[test]
    fn a_waiting_player_wakes_for_a_message_and_for_the_end() {
        let (sender, feed) = feed(4);
        let player = std::thread::spawn(move || {
            let mut heard = 0;
            loop {
                match feed.messages.try_recv() {
                    Ok(Some(_)) => heard += 1,
                    Ok(None) => feed.bell.wait(),
                    Err(_) => return heard,
                }
            }
        });
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(5));
            let packet = Packet {
                lane: 1,
                class: Class::Audio,
                pts: 0,
                dts: 0,
                keyframe: true,
                bytes: Vec::new(),
            };
            assert!(matches!(
                sender.try_send(&mut Some(FeedMsg::Packet(packet))),
                Ok(true)
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
        drop(sender);
        assert_eq!(player.join().expect("the player ends"), 3);
    }
}
