//! Decoded frames on their way to the renderer, and which one is due.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use super::DecodedFrame as Frame;

/// Where a stream's clock stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    /// The media being heard, in the milliseconds of [`SlotFrame::pts_ms`].
    pub now_ms: f64,
    /// Media milliseconds per millisecond.
    pub speed: f64,
    /// How far the clock moves at once: the sound's is read off what the output
    /// took, and that takes whole buffers.
    pub step_ms: f64,
}

/// Reads a stream's clock. `None` before it has started.
type ReadClock = Box<dyn Fn() -> Option<Reading> + Send + Sync>;

/// A refresh of the display that a picture is wanted for.
#[derive(Clone, Copy, Debug)]
pub struct Refresh {
    /// When it shows.
    pub shown_at: Instant,
    pub interval: Duration,
}

/// Decoded frames waiting to be presented, oldest first: the decode thread puts
/// them in shortly before they are due, and for each refresh the renderer takes
/// the one that belongs there. The frame reference travels with the queue entry,
/// so the GPU map in the renderer never races the decoder.
pub struct VideoSlot {
    queue: Mutex<Queue>,
    clock: ReadClock,
    /// Frames the renderer mapped for presenting (see `Stats`).
    presented: AtomicU64,
    /// Frames passed over because a newer one was already due by more than
    /// [`LATE_MS`].
    late: AtomicU64,
}

struct Queue {
    frames: VecDeque<SlotFrame>,
    /// When the renderer last looked for a frame, or the first one was put since
    /// the queue was empty. `None` while it is empty.
    waiting_since: Option<Instant>,
    steady: Steady,
    cadence: Cadence,
}

/// Frames that wait longer than this are not being drawn: the stream is not on
/// screen. Only the newest is then kept, because every one holds video memory
/// (3 MB at 1080p), and the ones before it would be shown late, behind the sound.
const UNSEEN_AFTER: Duration = Duration::from_millis(250);

/// Most frames the queue holds before dropping the oldest. Every one pins a
/// decoder surface, so a backend sizes its pool to hold these, the player's
/// pending frames and the mapped one besides what it decodes with
/// (`HELD_FRAMES`).
pub const SLOT_BOUND: usize = 56;

/// How far behind the clock a frame that was never shown is counted as late, in
/// milliseconds. Closer ones are what a display slower than the stream passes over.
const LATE_MS: f64 = 40.0;

/// One frame in the slot, with the presentation time the player stamps on
/// it (broadcast milliseconds — see `player`).
pub struct SlotFrame {
    pub frame: Frame,
    pub pts_ms: i64,
    /// Shown at the next refresh whatever the clock says: where a seek went while
    /// the stream is paused.
    pub at_once: bool,
}

/// A stream's clock without its steps.
///
/// The sound's goes ahead by a buffer at a time, 10 ms and more, which would make
/// two frames due at one refresh and none at the next. This one runs on the
/// system's clock and is drawn towards that one slowly.
#[derive(Default)]
struct Steady {
    /// The media time at an instant.
    at: Option<(Instant, f64)>,
}

/// How long the steady clock takes to make up for most of an error.
const DRAWN_IN: f64 = 1.0;

/// How far it may be off besides one step of the real clock, in milliseconds,
/// before it is set to that. A stall or a seek goes past it at once.
const ASTRAY_MS: f64 = 20.0;

impl Steady {
    /// The media time at `now`.
    fn read(&mut self, reading: Reading, now: Instant) -> f64 {
        let media = self.at.map_or(reading.now_ms, |(at, media)| {
            let elapsed = now.saturating_duration_since(at).as_secs_f64();
            let media = (elapsed * 1000.0).mul_add(reading.speed, media);
            let error = reading.now_ms - media;
            if error.abs() > ASTRAY_MS.mul_add(reading.speed.max(1.0), reading.step_ms) {
                reading.now_ms
            } else {
                error.mul_add(1.0 - (-elapsed / DRAWN_IN).exp(), media)
            }
        });
        self.at = Some((now, media));
        media
    }
}

/// Which refresh a frame belongs to: the nearest one.
///
/// Where a frame falls right between two, the least unevenness of the clocks
/// would send it now to one and now to the other. So the line between them moves
/// away from a frame that comes close, and stays there. A stream that is a little
/// faster or slower than the display then passes over or repeats one frame every
/// few seconds, and not several around each such moment.
#[derive(Default)]
struct Cadence {
    /// How far the line is from the middle, in milliseconds.
    moved: f64,
}

impl Cadence {
    /// How many of the frames are due. `ahead` is how long after the refresh each
    /// is meant for, in milliseconds, in order.
    fn due(&mut self, ahead: &[f64], interval_ms: f64) -> usize {
        let line = interval_ms / 2.0 + self.moved;
        let due = ahead.partition_point(|ahead| *ahead <= line);
        // Encoders stamp frames in whole milliseconds, so half of one is
        // unevenness too. Rates like 60 on 144 Hz have a frame every fifth of an
        // interval, and the line has to fit between two.
        let near = (interval_ms / 20.0).max(0.6).min(interval_ms / 12.0);
        let last = due.checked_sub(1).and_then(|index| ahead.get(index));
        if let Some(last) = last.filter(|last| line - **last < near) {
            self.moved += near - (line - last);
        } else if let Some(next) = ahead.get(due).filter(|next| **next - line < near) {
            self.moved -= near - (next - line);
        }
        if self.moved.abs() > interval_ms / 2.0 {
            self.moved = 0.0;
        }
        due
    }
}

impl VideoSlot {
    /// A slot whose frames are due by what `clock` reads.
    #[must_use]
    pub fn new(clock: impl Fn() -> Option<Reading> + Send + Sync + 'static) -> Self {
        Self {
            queue: Mutex::new(Queue::new()),
            clock: Box::new(clock),
            presented: AtomicU64::new(0),
            late: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one frame mapped for presenting (the renderer, after a
    /// successful map).
    pub fn note_presented(&self) {
        self.presented.fetch_add(1, Ordering::Relaxed);
    }

    /// Frames mapped for presenting so far.
    #[must_use]
    pub fn presented_count(&self) -> u64 {
        self.presented.load(Ordering::Relaxed)
    }

    /// Frames that were never shown because they came too late.
    #[must_use]
    pub fn late_count(&self) -> u64 {
        self.late.load(Ordering::Relaxed)
    }

    /// Queues one decoded frame for presenting, dropping the oldest queued
    /// frame past the bound, and all of them when nobody draws this stream.
    pub fn put(&self, frame: SlotFrame) {
        self.lock().put(frame, Instant::now());
    }

    /// Returns a frame whose map failed to the front, for a retry at the next
    /// refresh.
    pub fn put_front(&self, frame: SlotFrame) {
        let mut queue = self.lock();
        queue.frames.push_front(frame);
        queue.waiting_since.get_or_insert_with(Instant::now);
    }

    /// Drops every queued frame (a seek, a close).
    pub fn clear(&self) {
        *self.lock() = Queue::new();
    }

    /// How many frames wait to be shown. None while nobody draws this stream: the
    /// next [`Self::put`] drops them, and has to come for the stream to go on.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.lock().waiting(Instant::now())
    }

    /// Takes the frame that belongs to `refresh`, and drops the ones before it.
    /// `None` when what is on screen is still the right one.
    pub fn take(&self, refresh: Refresh) -> Option<SlotFrame> {
        let reading = (self.clock)();
        let (frame, late) = self.lock().take(reading, refresh, Instant::now());
        self.late.fetch_add(late, Ordering::Relaxed);
        frame
    }
}

impl Queue {
    fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            waiting_since: None,
            steady: Steady::default(),
            cadence: Cadence::default(),
        }
    }

    /// Whether nobody draws this stream, see [`UNSEEN_AFTER`].
    fn is_unseen(&self, now: Instant) -> bool {
        self.waiting_since
            .is_some_and(|since| now.duration_since(since) > UNSEEN_AFTER)
    }

    fn waiting(&self, now: Instant) -> usize {
        if self.is_unseen(now) {
            0
        } else {
            self.frames.len()
        }
    }

    fn put(&mut self, frame: SlotFrame, now: Instant) {
        if self.is_unseen(now) {
            self.frames.clear();
        }
        self.waiting_since.get_or_insert(now);
        self.frames.push_back(frame);
        while self.frames.len() > SLOT_BOUND {
            self.frames.pop_front();
        }
    }

    /// Also returns how many of the frames before it were late.
    fn take(
        &mut self,
        reading: Option<Reading>,
        refresh: Refresh,
        now: Instant,
    ) -> (Option<SlotFrame>, u64) {
        let media = reading.map(|reading| (reading, self.steady.read(reading, now)));
        let ahead: Vec<f64> = match media {
            // A clock that stands still makes nothing due.
            Some((reading, media)) if reading.speed > 0.0 => {
                let wait = refresh.shown_at.saturating_duration_since(now);
                let shown = (wait.as_secs_f64() * 1000.0).mul_add(reading.speed, media);
                self.frames
                    .iter()
                    .map(|frame| (frame.pts_ms as f64 - shown) / reading.speed)
                    .collect()
            }
            Some((_, media)) => {
                let ahead = self.frames.iter();
                ahead.map(|frame| frame.pts_ms as f64 - media).collect()
            }
            None => vec![0.0; self.frames.len()],
        };
        let mut due = self
            .cadence
            .due(&ahead, refresh.interval.as_secs_f64() * 1000.0);
        if let Some(index) = self.frames.iter().rposition(|frame| frame.at_once) {
            due = due.max(index + 1);
        }
        let passed = due.saturating_sub(1);
        let late = ahead
            .iter()
            .take(passed)
            .filter(|ahead| **ahead < -LATE_MS)
            .count();
        self.frames.drain(..passed);
        let frame = (due > 0).then(|| self.frames.pop_front()).flatten();
        self.waiting_since = (!self.frames.is_empty()).then_some(now);
        (frame, late as u64)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn frame(pts_ms: i64) -> SlotFrame {
        SlotFrame {
            frame: Frame::alloc().expect("a frame"),
            pts_ms,
            at_once: false,
        }
    }

    const fn refresh(shown_at: Instant, hz: f64) -> Refresh {
        Refresh {
            shown_at,
            interval: Duration::from_nanos((1e9 / hz) as u64),
        }
    }

    const fn at(now_ms: f64) -> Reading {
        Reading {
            now_ms,
            speed: 1.0,
            step_ms: 10.0,
        }
    }

    fn queue_with(times: impl IntoIterator<Item = i64>) -> (Queue, Instant) {
        let (mut queue, now) = (Queue::new(), Instant::now());
        for pts_ms in times {
            queue.put(frame(pts_ms), now);
        }
        (queue, now)
    }

    fn drain(queue: &Queue) -> Vec<i64> {
        queue.frames.iter().map(|frame| frame.pts_ms).collect()
    }

    /// Plays 30 s and returns for how many refreshes each frame stayed up. The
    /// clock moves in steps of 10 ms, and the thread that looks wakes up to 2 ms
    /// late.
    fn play(fps: f64, hz: f64, speed: f64) -> Vec<u32> {
        let (mut queue, start) = (Queue::new(), Instant::now());
        let mut stays = Vec::new();
        let mut put = 0;
        for tick in 0..(30.0 * hz) as u32 {
            let vblank = f64::from(tick) * 1000.0 / hz;
            let now = vblank + f64::from(tick * 7 % 20) / 10.0;
            let media = now * speed;
            let decoded = 60.0f64.mul_add(speed, media);
            while (f64::from(put) * 1000.0 / fps - decoded).is_sign_negative() {
                let pts = (f64::from(put) * 1000.0 / fps).round();
                queue.put(
                    frame(pts as i64),
                    start + Duration::from_secs_f64(now / 1000.0),
                );
                put += 1;
            }
            let reading = Reading {
                now_ms: (now / 10.0).floor() * 10.0 * speed,
                speed,
                step_ms: 10.0 * speed,
            };
            let shown = start + Duration::from_secs_f64((vblank + 1000.0 / hz) / 1000.0);
            let now = start + Duration::from_secs_f64(now / 1000.0);
            let (frame, _) = queue.take(Some(reading), refresh(shown, hz), now);
            if frame.is_some() {
                stays.push(0);
            }
            if let Some(stay) = stays.last_mut() {
                *stay += 1;
            }
        }
        // The last one was cut off, and in the first second the clock settles.
        stays.pop();
        stays.split_off(hz.min(fps) as usize)
    }

    fn uneven(stays: &[u32], every: u32) -> usize {
        stays.iter().filter(|stay| **stay != every).count()
    }

    #[test]
    fn frames_stay_up_equally_long() {
        assert!(uneven(&play(60.0, 60.0, 1.0), 1) <= 1);
        assert!(uneven(&play(30.0, 60.0, 1.0), 2) <= 1);
        assert!(uneven(&play(120.0, 120.0, 1.0), 1) <= 1);
        assert!(uneven(&play(60.0, 120.0, 1.0), 2) <= 1);
        assert!(uneven(&play(60.0, 240.0, 1.0), 4) <= 1);
        // Every second frame of twice as many.
        assert!(uneven(&play(120.0, 60.0, 1.0), 1) <= 1);
        assert!(uneven(&play(60.0, 60.0, 2.0), 1) <= 1);
    }

    #[test]
    fn uneven_rates_alternate_and_do_no_worse() {
        // 60 on 144: two or three refreshes each.
        assert!(
            play(60.0, 144.0, 1.0)
                .iter()
                .all(|stay| matches!(stay, 2 | 3))
        );
        // 0.06 frames a second too many: two are passed over in 30 s.
        assert!(uneven(&play(60.0, 59.94, 1.0), 1) <= 4);
        assert!(uneven(&play(59.94, 60.0, 1.0), 1) <= 4);
    }

    #[test]
    fn a_stream_nobody_draws_keeps_only_its_newest_frame() {
        let (mut queue, start) = (Queue::new(), Instant::now());
        for index in 0..60 {
            queue.put(
                frame(index * 16),
                start + Duration::from_millis(16) * index as u32,
            );
            assert!(queue.frames.len() <= 17, "{} frames", queue.frames.len());
        }
        assert_eq!(drain(&queue), [59 * 16]);
    }

    /// The player stops decoding at a number of frames held, and only its next
    /// frame has the slot drop the ones that nobody draws.
    #[test]
    fn a_stream_nobody_draws_plays_on() {
        for fps in [30, 60, 120] {
            let (mut queue, start) = (Queue::new(), Instant::now());
            let mut pending = VecDeque::new();
            let (mut decoded, mut shown) = (0, 0);
            for clock in (0..5_000).step_by(4) {
                let now = start + Duration::from_millis(clock);
                let clock = clock as i64;
                while pending.len() + queue.waiting(now) < crate::decode::player::DEFER_BOUND {
                    pending.push_back(decoded * 1000 / fps);
                    decoded += 1;
                }
                while let Some(pts) = pending.pop_front_if(|pts| *pts <= clock + 50) {
                    queue.put(frame(pts), now);
                    shown = pts;
                }
                assert!(shown > clock - 200, "{fps} fps: {shown} at {clock}");
            }
        }
    }

    #[test]
    fn late_frames_make_way_for_the_one_that_is_due() {
        let (mut queue, now) = queue_with([0, 17, 33, 100, 117]);
        let (taken, late) = queue.take(Some(at(100.0)), refresh(now, 60.0), now);
        assert_eq!(taken.map(|frame| frame.pts_ms), Some(100));
        assert_eq!(late, 3);
        assert_eq!(drain(&queue), [117]);
        let (taken, _) = queue.take(Some(at(100.0)), refresh(now, 60.0), now);
        assert!(taken.is_none(), "not due yet");
    }

    #[test]
    fn the_newest_frame_is_shown_however_late_it_is() {
        let (mut queue, now) = queue_with([0, 17, 33]);
        let (taken, _) = queue.take(Some(at(5_000.0)), refresh(now, 60.0), now);
        assert_eq!(taken.map(|frame| frame.pts_ms), Some(33));
    }

    #[test]
    fn where_a_seek_went_shows_while_the_clock_stands() {
        let (mut queue, now) = queue_with([]);
        queue.put(
            SlotFrame {
                at_once: true,
                ..frame(90_000)
            },
            now,
        );
        let stopped = Some(Reading {
            now_ms: 100.0,
            speed: 0.0,
            step_ms: 0.0,
        });
        let (taken, _) = queue.take(stopped, refresh(now, 60.0), now);
        assert_eq!(taken.map(|frame| frame.pts_ms), Some(90_000));
    }
}
