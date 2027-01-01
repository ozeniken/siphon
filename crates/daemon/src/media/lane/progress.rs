//! How far a lane is: what it has sent, and which live segment comes next.

use std::collections::VecDeque;

use super::VOD_SEAM_MS;
use crate::lane::slot;
use crate::media::wire::Track;
use crate::scheduler::LiveSegment;

/// Prefetches held for their turn; a playlist announces two at a time.
const AHEAD_MAX: usize = 4;

pub(super) struct Progress {
    /// Per track, the last `(segment sequence, index within the segment)`
    /// this producer sent or deliberately dropped. Replay dedup must key on
    /// demux order, not on the scalar-max pts the handle keeps for buffer
    /// accounting: video access units arrive in decode order, whose pts are
    /// non-monotonic (B-frames), so a pts frontier falsely skips every
    /// B-frame behind a later P-frame's pts.
    through: [Option<(u64, u64)>; 2],
    /// A supersede drop punched a hole in the video stream: hold
    /// every video access unit until the next keyframe, instead of
    /// shipping P/B frames whose references were dropped — the
    /// client decoder fails them with missing references and
    /// resyncs (measured on a lagging muted 1080p60 lane).
    pub video_gap: bool,
    /// The last live sequence fed whole: a prefetch is only taken in order.
    fed: Option<u64>,
    /// The last sequence fed as a prefetch, which its playlist entry repeats.
    prefetched: Option<u64>,
    /// Prefetches waiting for the segment before them to be fed.
    ahead: VecDeque<LiveSegment>,
    /// Live segments that end by here were already served from the VOD.
    vod_floor_ms: u64,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            through: [None; 2],
            video_gap: false,
            fed: None,
            prefetched: None,
            ahead: VecDeque::with_capacity(AHEAD_MAX),
            vod_floor_ms: 0,
        }
    }

    /// The segment the lane goes on with: the one after the last, or the one it
    /// has sent a part of.
    pub fn next_sequence(&self) -> Option<u64> {
        let sent = self.through.iter().flatten().map(|(seq, _)| *seq);
        match (sent.max(), self.fed) {
            (None, fed) => fed.map(|fed| fed + 1),
            (Some(sent), Some(fed)) if fed >= sent => Some(fed + 1),
            (Some(sent), _) => Some(sent),
        }
    }

    /// Whether a unit has gone already. `None` when this producer has not sent
    /// any of its track.
    pub fn has_passed(&self, track: Track, sequence: u64, index: u64) -> Option<bool> {
        self.through[slot(track)].map(|through| (sequence, index) <= through)
    }

    /// A unit was sent, or dropped for good.
    pub const fn pass(&mut self, track: Track, sequence: u64, index: u64) {
        self.through[slot(track)] = Some((sequence, index));
    }

    /// What was sent says nothing about what comes: units may go again.
    pub const fn forget_sent(&mut self) {
        self.through = [None; 2];
    }

    /// Whether a live segment has nothing for the lane, because the VOD or a
    /// prefetch had it.
    pub fn is_served(&self, sequence: u64, end_ms: u64) -> bool {
        end_ms <= self.vod_floor_ms.saturating_add(VOD_SEAM_MS)
            || self.prefetched.is_some_and(|fed| sequence <= fed)
    }

    /// Whether both tracks are past this segment.
    ///
    /// A pause/resume replay reaches back to the window's oldest segment, most of
    /// which this producer already sent. Demuxing those again is the dominant cost
    /// of a resume cycle (measured: ~70% duty cycle). The frontier segment itself
    /// is still demuxed (its tail is unsent), and [`Self::has_passed`] skips what
    /// already went.
    pub fn is_behind(&self, sequence: u64) -> bool {
        match self.through {
            [Some((video, _)), Some((audio, _))] => sequence < video.min(audio),
            _ => false,
        }
    }

    /// The end of what the VOD has served or could not serve.
    pub const fn vod_floor_ms(&self) -> u64 {
        self.vod_floor_ms
    }

    /// The VOD was played up to `floor_ms`. Chunk and live sequence numbers are
    /// unrelated.
    pub const fn leave_vod(&mut self, floor_ms: u64) {
        self.vod_floor_ms = floor_ms;
        self.forget_sent();
    }

    /// A listed segment was fed whole.
    pub const fn feed_through(&mut self, sequence: u64) {
        self.fed = Some(sequence);
    }

    /// A prefetch was fed whole.
    pub const fn prefetch_through(&mut self, sequence: u64) {
        self.fed = Some(sequence);
        self.prefetched = Some(sequence);
    }

    /// Keeps a prefetch until it is next in line.
    pub fn announce(&mut self, segment: LiveSegment) {
        if self.ahead.len() == AHEAD_MAX {
            self.ahead.pop_front();
        }
        self.ahead.push_back(segment);
    }

    pub fn announced(&self) -> impl Iterator<Item = &LiveSegment> {
        self.ahead.iter()
    }

    pub fn forget_announced(&mut self) {
        self.ahead.clear();
    }

    /// Drops the prefetches that the playlist has overtaken, and says which one
    /// would be next. `None` while no segment was fed whole.
    pub fn next_in_line(&mut self) -> Option<u64> {
        let next = self.fed? + 1;
        while self
            .ahead
            .pop_front_if(|segment| segment.meta.sequence < next)
            .is_some()
        {}
        Some(next)
    }

    /// The prefetch with this number, if it is the first. One behind a
    /// discontinuity waits for its playlist entry: only a whole segment can anchor
    /// the new clock.
    pub fn take_announced(&mut self, sequence: u64) -> Option<LiveSegment> {
        self.ahead
            .pop_front_if(|segment| segment.meta.sequence == sequence && !segment.discontinuity)
    }

    /// Drops the prefetch bookkeeping when the sequence stops being one run.
    pub fn forget_order(&mut self) {
        self.ahead.clear();
        self.fed = None;
        self.prefetched = None;
    }

    /// The lane goes on in another quality, whose sequence numbers are the same.
    /// `next` is the live segment it goes on with.
    pub fn change_quality(&mut self, next: Option<u64>) {
        if let Some(next) = next {
            self.fed = next.checked_sub(1);
        }
        self.ahead.clear();
        self.prefetched = None;
        self.forget_sent();
        self.video_gap = false;
    }
}
