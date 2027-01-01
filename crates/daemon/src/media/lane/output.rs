//! What a lane sends: its configuration on the control plane, and its access
//! units to the media sender.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use siphon_shared::riffle::ServerMessage;
use siphon_shared::riffle::StreamConfig;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::codec;
use tracing::warn;

use super::PipeSignal;
use super::Priority;
use super::Sink;
use super::or_stop;
use super::quality::NextLane;
use crate::lane::LaneHandle;
use crate::media::wire::AccessUnit;
use crate::media::wire::Packer;
use crate::media::wire::SegmentSource;
use crate::media::wire::Track;
use crate::riffle::Outbound;

/// Where a lane's codec configuration goes: the owning connection's outbound
/// buffer, as a control update, with the loop woken to write it.
///
/// This is the one place a producer speaks on the control plane, and it
/// speaks rarely — once per configuration. Encoding straight into `out`
/// (rather than posting to the loop) is what orders the config ahead of the
/// same segment's media frames on the pipe, whose sender appends to the same
/// buffer. On QUIC the bytes leave on the control stream the loop writes
/// from that buffer, while the objects ride datagrams, so the two can still
/// pass each other; the client holds a lane's access units until its config
/// arrives, which is what makes the reorder harmless.
pub struct ConfigSink {
    out: Outbound,
    wake: Rc<PipeSignal>,
    key: StreamKey,
    lane: u16,
    /// The next configuration continues the timeline of another lane's.
    seamless: Cell<bool>,
}

impl ConfigSink {
    /// A sink for `key`'s lane, stamping objects under the 16-bit form of
    /// `lane` — the same reduction the packer makes.
    pub fn new(out: Outbound, wake: Rc<PipeSignal>, key: StreamKey, lane: u64) -> Self {
        Self {
            out,
            wake,
            key,
            lane: u16::try_from(lane).unwrap_or(u16::MAX),
            seamless: Cell::new(false),
        }
    }

    /// The first configuration sent here takes over from the lane's last one,
    /// in another quality.
    #[must_use]
    pub fn seamless(self) -> Self {
        self.seamless.set(true);
        self
    }

    /// The timeline breaks before the new quality begins, so the client has to
    /// start over after all.
    fn interrupt(&self) {
        self.seamless.set(false);
    }

    /// Queues one configuration for the client and wakes the loop to write
    /// it. A failure to encode means the connection is dying, which the
    /// loop's own write path reports; there is nothing to retry.
    fn send(&self, config: &StreamConfig) {
        let message = ServerMessage::Update(Update::StreamConfig {
            key: self.key.clone(),
            lane: self.lane,
            config: config.clone(),
            seamless: self.seamless.take(),
        });
        if codec::encode(&message, &mut self.out.borrow_mut()).is_ok() {
            self.wake.wake();
        }
    }
}

/// What became of an access unit.
pub(super) enum Sent {
    Whole,
    Refused,
    /// The lane was stopped.
    Stopped,
}

pub(super) struct Output<S: Sink> {
    sink: Rc<S>,
    config: ConfigSink,
    /// The last configuration sent and the origin stamped into it, so a segment
    /// that changes neither sends nothing. The configuration here keeps origin 0.
    sent_config: Option<(StreamConfig, Option<i64>)>,
    /// The tracks the old quality had, until the new one's configuration is
    /// sent: it is sent once, whole.
    expected: Option<(bool, bool)>,
    packer: Packer,
    /// The lane's next object id, which outlives this producer: a client drops
    /// ids it has already passed, so a restart continues where this one ends.
    ids: Rc<Cell<u64>>,
    /// The packer's payload buffer, reused.
    scratch: Vec<u8>,
    /// One encoded datagram, reused and sized to the carrier's budget.
    datagram: Vec<u8>,
}

impl<S: Sink> Output<S> {
    pub fn new(sink: Rc<S>, lane: u64, ids: Rc<Cell<u64>>, config: ConfigSink) -> Self {
        let budget = sink.budget();
        Self {
            packer: packer(lane, &ids, budget),
            sink,
            config,
            sent_config: None,
            expected: None,
            ids,
            scratch: Vec::new(),
            datagram: vec![0; budget],
        }
    }

    /// What follows is another quality, under a lane number of its own.
    pub fn change_quality(&mut self, next: NextLane) {
        self.expected = self
            .sent_config
            .take()
            .map(|(config, _)| (config.video.is_some(), config.audio.is_some()));
        self.config = next.config;
        self.packer = packer(next.lane, &next.ids, self.sink.budget());
        self.ids = next.ids;
    }

    /// The timeline breaks here: see [`ConfigSink::interrupt`].
    pub fn interrupt(&self) {
        self.config.interrupt();
    }

    /// Sends the configuration ahead of the access units that need it, and
    /// sizes the packer to the carrier.
    ///
    /// The origin is the producer's anchor offset, the sound's where there is no
    /// picture, so the client can report consumed positions in broadcast ms. The
    /// client keeps its decoders when only the origin changes. `whole` says that
    /// the segment has nothing more to tell.
    pub fn announce(&mut self, source: &SegmentSource, origin_ms: Option<i64>, whole: bool) {
        // The configuration this segment proved, sent before its access
        // units are offered. A source that knows neither track yet (the
        // first TS segment before its parameter sets) sends nothing, and
        // the units it still offers are held by the client until the
        // segment that completes the config.
        let (video, audio) = source.configs();
        let origin_ms =
            origin_ms.or_else(|| self.sent_config.as_ref().and_then(|(_, origin)| *origin));
        let unchanged = self.sent_config.as_ref().is_some_and(|(sent, origin)| {
            sent.video.as_ref() == video && sent.audio.as_ref() == audio && *origin == origin_ms
        });
        let waits = !whole
            && self.expected.is_some_and(|(had_video, had_audio)| {
                (had_video && video.is_none()) || (had_audio && audio.is_none())
            });
        if (video.is_some() || audio.is_some()) && !unchanged && !waits {
            self.expected = None;
            let mut config = StreamConfig {
                video: video.cloned(),
                audio: audio.cloned(),
            };
            self.sent_config = Some((config.clone(), origin_ms));
            config.set_origin_ms(origin_ms);
            self.config.send(&config);
        }
        // The carrier's budget is per path and moves with PMTU discovery, so it
        // is read here rather than once for the life of the connection. The
        // datagram buffer follows it.
        let budget = self.sink.budget();
        self.packer.set_datagram_budget(budget);
        if self.datagram.len() < budget {
            self.datagram.resize(budget, 0);
        }
    }

    /// Packs and offers one access unit.
    pub async fn send(
        &mut self,
        unit: AccessUnit<'_>,
        priority: Priority,
        handle: &LaneHandle,
        stop: &kanal::AsyncReceiver<()>,
    ) -> Sent {
        self.packer.set_next_id(self.ids.get());
        let packed = self.packer.pack(unit, &mut self.scratch);
        self.ids.set(self.packer.next_id());
        let fragments = match packed {
            Ok(fragments) => fragments,
            Err(error) => {
                warn!(%error, "media: access unit refused");
                return Sent::Refused;
            }
        };
        for fragment in fragments {
            let Ok(written) = fragment.encode_datagram(&mut self.datagram) else {
                warn!("media: fragment does not encode");
                continue;
            };
            // Audio is sent twice rather than retransmitted: +16 KB/s buys
            // near-zero loss without a round trip, and a round trip is the
            // only thing that could make it late (`notes/riffle.md`,
            // "Audio"). The copy is identical, so a receiver that gets both
            // sees one object twice and one that loses either is whole.
            let copies = if unit.track == Track::Audio { 2 } else { 1 };
            for _ in 0..copies {
                handle.wait_begins(Instant::now());
                let offer = self.sink.offer(priority, &self.datagram[..written]);
                // A seek may have placed the lane anew while this waited, and
                // the counters below are the next producer's by then.
                if or_stop(stop, offer).await.is_none() {
                    return Sent::Stopped;
                }
                handle.wait_ends(Instant::now());
            }
        }
        Sent::Whole
    }
}

/// The header's lane field is 16 bits; ids stay disjoint on the full `u64`, so a
/// lane past 65535 would share a tag but never an id.
fn packer(lane: u64, ids: &Cell<u64>, budget: usize) -> Packer {
    let lane = u16::try_from(lane).unwrap_or(u16::MAX);
    Packer::for_lane(lane, ids.get(), budget)
}
