//! Moving a running lane to another quality: the orders, and the new quality's
//! side of it until the lane has changed.

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;

use super::ConfigSink;
use super::LaneConsumer;
use super::SegmentStream;
use super::Vod;
use crate::lane::slot;
use crate::media::past::Past;
use crate::media::wire::Track;
use crate::spool::ConsumerWake;

/// After this many segments that a new quality had too late it is taken anyway:
/// it may always be later than the old one.
const MISSED_MAX: u32 = 3;

/// What the media of a new quality comes from.
pub enum SwitchSource {
    Pipeline(LaneConsumer),
    /// For a lane that plays a past broadcast.
    Past(Rc<Past>),
}

/// Moves a running lane to another quality of the same broadcast.
pub struct SwitchOrder {
    pub source: SwitchSource,
    /// The number the new quality's objects carry, and their ids.
    pub lane: u64,
    pub ids: Rc<Cell<u64>>,
    pub config: ConfigSink,
    /// Do not wait for the end of the current segment.
    pub urgent: bool,
}

/// How far a [`SwitchOrder`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SwitchState {
    /// There is none.
    #[default]
    Idle,
    /// The lane still plays the old quality.
    Waiting,
    /// The lane plays the new quality and has let go of the old pipeline.
    Done,
}

/// What a lane's owner and its producer share about a switch.
#[derive(Default)]
pub(super) struct Orders {
    pub order: RefCell<Option<SwitchOrder>>,
    pub state: Cell<SwitchState>,
}

/// What the objects of a new quality are sent as.
pub(super) struct NextLane {
    pub lane: u64,
    pub ids: Rc<Cell<u64>>,
    pub config: ConfigSink,
}

/// The new quality's side of a switch that is waiting for its moment.
pub(super) struct Incoming {
    pub stream: SegmentStream,
    pub wake: Rc<ConsumerWake>,
    pub vod: Option<Vod>,
    pub next: NextLane,
    pub urgent: bool,
    /// How many segments it had too late to go on with.
    pub missed: u32,
}

/// The lane's way to another quality.
pub(super) struct Quality {
    orders: Rc<Orders>,
    incoming: Option<Incoming>,
}

impl Quality {
    pub const fn new(orders: Rc<Orders>) -> Self {
        Self {
            orders,
            incoming: None,
        }
    }

    /// Whether there is nothing to do and nothing to let go of.
    pub fn is_settled(&self) -> bool {
        self.orders.state.get() == SwitchState::Idle && self.incoming.is_none()
    }

    /// Takes a new order, or drops one that was called off, and looks at what
    /// has arrived of the new quality. `None` when there is none.
    pub fn follow_orders(&mut self) -> Option<&mut Incoming> {
        if self.orders.state.get() != SwitchState::Waiting {
            if let Some(incoming) = self.incoming.take() {
                incoming.stream.close_registration();
            }
            return None;
        }
        if let Some(order) = self.orders.order.take()
            && let SwitchSource::Pipeline(consumer) = order.source
        {
            let stream = SegmentStream::register(consumer.slot, true, &consumer.reader_wake);
            // Without a stream the pipeline is gone, and the owner gives up on
            // it after a while.
            self.incoming = stream.map(|stream| Incoming {
                stream,
                wake: consumer.wake,
                vod: consumer.vod,
                next: NextLane {
                    lane: order.lane,
                    ids: order.ids,
                    config: order.config,
                },
                urgent: order.urgent,
                missed: 0,
            });
        }
        let incoming = self.incoming.as_mut()?;
        incoming.stream.pull();
        Some(incoming)
    }

    /// Whether the new quality can go on at `sequence`. Segments that are still
    /// downloading count when they can be fed `growing`.
    pub fn is_ready(&mut self, sequence: Option<u64>, growing: bool) -> bool {
        let Some(incoming) = self.follow_orders() else {
            return false;
        };
        let Some(sequence) = sequence else {
            return !incoming.stream.held.is_empty();
        };
        if incoming.urgent || incoming.missed > MISSED_MAX {
            return incoming.stream.reaches(sequence.saturating_sub(1), true);
        }
        incoming.stream.reaches(sequence, growing)
    }

    /// Whether the new quality's archive can go on at `cursor`.
    pub fn is_archive_ready(&mut self, cursor: u64) -> bool {
        let vod = self.follow_orders().and_then(|next| next.vod.as_mut());
        vod.is_some_and(|vod| {
            vod.follow();
            vod.live_start_ms()
                .is_some_and(|start| cursor >= start || vod.dvr.chunk_at(cursor).is_some())
        })
    }

    pub fn is_urgent(&self) -> bool {
        self.incoming
            .as_ref()
            .is_some_and(|incoming| incoming.urgent)
    }

    /// The new quality, for the lane to go on with.
    pub const fn take_incoming(&mut self) -> Option<Incoming> {
        self.incoming.take()
    }

    /// The new quality of a past broadcast, if one was asked for.
    pub fn take_past(&self) -> Option<(Rc<Past>, NextLane)> {
        let order = self.orders.order.take()?;
        let SwitchSource::Past(past) = order.source else {
            return None;
        };
        let next = NextLane {
            lane: order.lane,
            ids: order.ids,
            config: order.config,
        };
        Some((past, next))
    }

    /// Whether a past broadcast was asked to change. It does between two pieces
    /// only.
    pub fn awaits_past(&self) -> bool {
        let order = self.orders.order.borrow();
        order
            .as_ref()
            .is_some_and(|order| matches!(order.source, SwitchSource::Past(_)))
    }

    /// The lane has changed.
    pub fn done(&self) {
        self.orders.state.set(SwitchState::Done);
    }
}

/// Where the old quality of a lane ended, until the first segment of the new
/// one is sent.
#[derive(Clone, Copy)]
pub(super) struct Rejoin {
    /// Per track, the last position sent.
    pub sent_ms: [Option<u64>; 2],
    /// The video units of the segment being fed that are not needed: the ones
    /// before the last keyframe that precedes `sent_ms`.
    pub video_from: u64,
}

impl Rejoin {
    /// The video is decoded again from a keyframe, and audio units each stand
    /// on their own.
    pub fn skips(&self, track: Track, index: u64, media_ms: u64) -> bool {
        match track {
            Track::Video => index < self.video_from,
            Track::Audio => self.sent_ms[slot(track)].is_some_and(|sent| media_ms <= sent),
        }
    }
}
