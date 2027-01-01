//! The lanes of the connections: opening, seeking and closing them, and changing a
//! lane's quality.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::Origin;
use siphon_shared::riffle::PlaybackPosition;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::ServerMessage;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamPlayback;
use siphon_shared::riffle::StreamStarted;
use siphon_shared::riffle::Update;
use tracing::info;
use tracing::warn;

use super::App;
use super::conns::Conns;
use super::jobs::JobDone;
use super::requests::Asker;
use crate::adapt::Action;
use crate::adapt::refit;
use crate::disk::library;
use crate::lane::Start;
use crate::media::lane::MediaSender;
use crate::media::lane::SwitchSource;
use crate::media::past::Past;
use crate::registry::LanePlace;
use crate::registry::Resolved;
use crate::registry::StreamRuntime;
use crate::riffle;
use crate::riffle::LaneRequest;
use crate::riffle::LaneWork;
use crate::vods;

/// What a lane request waited for, with the rest of what it asked.
pub enum LaneFound {
    /// The channel to open a lane on was resolved.
    Channel(StreamPlayback, Resolved),
    /// The past broadcast to play was opened, and where the lane begins in it.
    /// Or what to tell the user.
    Past(StreamPlayback, Result<(Rc<Past>, StreamStarted), String>),
    /// Where a lane that opens at a position begins.
    Open(StreamPlayback, Option<StreamStarted>),
    /// Where a seek begins.
    Seek(PlaybackPosition, Option<StreamStarted>),
    /// The past broadcast that plays, in another quality. Or what to tell the user.
    Quality(Result<Rc<Past>, String>),
}

/// What a lane's media comes from.
pub(super) enum LaneSource {
    Pipeline(Rc<StreamRuntime>),
    Past(Rc<Past>),
}

impl LaneSource {
    fn place(&self) -> LanePlace {
        match self {
            Self::Pipeline(runtime) => runtime.place(),
            Self::Past(past) => past.place(),
        }
    }

    /// Waits until there is something to seek in. A past broadcast is all there.
    async fn past_ready(&self, target_ms: u64) {
        if let Self::Pipeline(runtime) = self {
            runtime.past_ready(target_ms).await;
        }
    }

    async fn seek_point(&self, target_ms: u64) -> Option<StreamStarted> {
        match self {
            Self::Pipeline(runtime) => runtime.seek_point(target_ms).await,
            Self::Past(past) => past
                .seek_point(target_ms)
                .await
                .inspect_err(|error| warn!(%error, "daemon: cannot read the past broadcast"))
                .ok(),
        }
    }
}

/// Requests one lane may have waiting behind another. The UI sends an update
/// every few seconds, so this is minutes of them.
const LANE_WAITING_MAX: usize = 64;

/// How often the lanes' qualities are looked at, while one may change.
pub(super) const ADAPT_EVERY: Duration = Duration::from_secs(1);

/// How long a lane may wait for its other quality before that is given up. An
/// archive chunk plays for about ten seconds, and the next one is where a replay
/// changes.
const SWITCH_LIMIT: Duration = Duration::from_secs(30);

impl App {
    /// Answers a request for one lane, or puts it behind the one that is still
    /// being worked on.
    pub(super) fn lane_request(
        &mut self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        request: LaneRequest,
    ) -> Result<Option<Response>, RpcError> {
        if let Some(work) = conn.lane_work.get_mut(&key) {
            if work.waiting.len() == LANE_WAITING_MAX {
                return Err(RpcError::Failed(
                    "too many requests wait for this stream".to_owned(),
                ));
            }
            work.waiting.push_back((asker.request, request));
            return Ok(None);
        }
        match request {
            LaneRequest::Open(playback) => self.stream_open(conn, asker, key, playback),
            LaneRequest::Update(playback) => self.stream_update(conn, &key, playback).map(Some),
            LaneRequest::Seek(target) => self.stream_seek(conn, asker, key, target),
            LaneRequest::Quality(quality) => self.stream_quality(conn, asker, key, quality),
        }
    }

    /// Opens the past broadcast `key` names, or says what to tell the user.
    pub(super) fn open_past(
        &mut self,
        key: StreamKey,
    ) -> Result<impl Future<Output = Result<Past, String>> + 'static, RpcError> {
        let vod = match key.origin {
            Origin::Vod => Some(self.vod_channel(key.channel)?),
            Origin::Live | Origin::Recording => None,
        };
        let folders = self.recording_folders();
        let vods = Rc::clone(&self.vods);
        Ok(async move {
            let Some((login, auth)) = vod else {
                let opened = library::open(folders, key).await;
                return opened.map_err(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        "This recording's files are gone.".to_owned()
                    } else {
                        format!("Couldn't open this recording: {error}")
                    }
                });
            };
            let opened = vods.play(&key, &login, auth.as_ref()).await;
            opened.map_err(|error| vods::refusal(&error))
        })
    }

    /// Runs the network half of a lane request in its own task. The loop writes
    /// the pipe and answers every other request, so it must not wait for it.
    fn start_lane_work(
        &self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        claimed: bool,
        work: impl Future<Output = LaneFound> + 'static,
    ) {
        let jobs = self.jobs_tx.clone();
        let lane = key.clone();
        let task = compio::runtime::spawn(async move {
            let found = work.await;
            let _ = jobs.send(Box::new(JobDone::Lane {
                conn: asker.conn,
                request: asker.request,
                key: lane,
                found,
            }));
        });
        conn.lane_work.insert(
            key,
            LaneWork {
                request: asker.request,
                claimed,
                waiting: VecDeque::new(),
                _task: task,
            },
        );
    }

    /// Goes on with a lane request whose network half is done, then with what
    /// the client asked of the lane meanwhile. The lane may have been closed, or
    /// the client may be gone: then nobody waits for this.
    pub(super) fn complete_lane_work(
        &mut self,
        conns: &mut Conns,
        asker: Asker,
        key: &StreamKey,
        found: LaneFound,
    ) {
        let Some(conn) = conns.get_mut(&asker.conn) else {
            return;
        };
        if conn
            .lane_work
            .get(key)
            .is_none_or(|work| work.request != asker.request)
        {
            return;
        }
        let Some(LaneWork {
            claimed,
            mut waiting,
            ..
        }) = conn.lane_work.remove(key)
        else {
            return;
        };
        let mut request = asker.request;
        let mut answer = match found {
            LaneFound::Channel(playback, resolved) => self
                .registry
                .attach_resolved(key, resolved)
                .and_then(|_| self.open_attached(conn, asker, key.clone(), playback, true)),
            LaneFound::Past(playback, Ok((past, point))) => {
                conn.past.insert(key.clone(), past);
                self.finish_open(conn, key, playback, true, Some(point))
                    .map(|_| Some(Response::StreamStarted(point)))
            }
            LaneFound::Past(_, Err(error)) => Err(RpcError::Failed(error)),
            LaneFound::Open(playback, point) => self
                .finish_open(conn, key, playback, claimed, point)
                .map(Some),
            LaneFound::Seek(target, point) => self.finish_seek(conn, key, target, point).map(Some),
            LaneFound::Quality(past) => past
                .map(|past| {
                    self.change_past(conn, key, past);
                    Some(Response::Ack)
                })
                .map_err(RpcError::Failed),
        };
        loop {
            if let Some(result) = answer.transpose() {
                if !conn.push(&ServerMessage::Response {
                    id: request,
                    result,
                }) {
                    self.close_conn(conns, asker.conn);
                    return;
                }
            } else {
                // More work: the rest waits for that.
                if let Some(work) = conn.lane_work.get_mut(key) {
                    work.waiting = waiting;
                }
                return;
            }
            let Some((next, ask)) = waiting.pop_front() else {
                return;
            };
            request = next;
            let asker = Asker { request, ..asker };
            answer = self.lane_request(conn, asker, key.clone(), ask);
        }
    }

    /// Attaches a lane, or updates one already attached on this connection,
    /// and starts the task that feeds it.
    ///
    /// Re-opening is idempotent: the lane set is checked before `attach`,
    /// because the registry counts claims on a pipeline and knows nothing about
    /// lanes, so a second `attach` would be a second claim that no close would
    /// ever release.
    ///
    /// `PlaybackPosition::Live` starts at the next published segment: there is
    /// nothing to align, because that segment has not arrived yet. An absolute
    /// position is a seek with no reply, so it is GOP-aligned exactly like one —
    /// the lane starts at the keyframe at or before the target, in the segment
    /// that holds it, and its producer is (re)started there.
    ///
    /// A connection whose carrier cannot send media at all is a typed refusal
    /// *before* the pipeline is attached: a lane that attached and then fed
    /// nothing would look like a live stream that produces no picture. Only a
    /// QUIC peer without DATAGRAM is that; the pipe carries class-1 frames on
    /// the connection the control plane is already using.
    ///
    /// Asking Twitch about the channel and reading the archive for the keyframe
    /// both take the network, so each is a [`LaneWork`] of its own.
    fn stream_open(
        &mut self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        playback: StreamPlayback,
    ) -> Result<Option<Response>, RpcError> {
        if conn.media(Rc::clone(&self.serving.media_wake)).is_none() {
            return Err(quic_without_datagrams());
        }
        if conn.lanes.contains(&key) {
            return self.open_attached(conn, asker, key, playback, false);
        }
        if key.is_past() {
            let open = self.open_past(key.clone())?;
            self.start_lane_work(conn, asker, key, false, async move {
                let opened = async {
                    let past = open.await?;
                    let target_ms = match playback.position {
                        PlaybackPosition::Live => past.end_ms(),
                        PlaybackPosition::Absolute { pts_ms } => pts_ms,
                    };
                    let point = past.seek_point(target_ms).await;
                    let point = point.map_err(|error| format!("Couldn't play this: {error}"))?;
                    Ok((Rc::new(past), point))
                };
                LaneFound::Past(playback, Box::pin(opened).await)
            });
            return Ok(None);
        }
        if self.registry.attach(&key)?.is_some() {
            return self.open_attached(conn, asker, key, playback, true);
        }
        let Some(resolve) = self.registry.resolve_channel(key.channel) else {
            return Err(RpcError::NotFound);
        };
        self.start_lane_work(conn, asker, key, false, async move {
            LaneFound::Channel(playback, resolve.await)
        });
        Ok(None)
    }

    /// Opens a lane whose pipeline is claimed. `opened` says that this request
    /// claimed it, as opposed to one that opens the lane again.
    fn open_attached(
        &self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        playback: StreamPlayback,
        opened: bool,
    ) -> Result<Option<Response>, RpcError> {
        if let PlaybackPosition::Absolute { pts_ms } = playback.position
            && let Some(source) = self.lane_source(conn, &key)
        {
            self.start_lane_work(conn, asker, key, opened, async move {
                source.past_ready(pts_ms).await;
                LaneFound::Open(playback, source.seek_point(pts_ms).await)
            });
            return Ok(None);
        }
        self.finish_open(conn, &key, playback, opened, None)
            .map(Some)
    }

    /// What feeds `key`'s lane, or will: a past broadcast it has open, or else the
    /// pipeline.
    pub(super) fn lane_source(&self, conn: &riffle::Conn, key: &StreamKey) -> Option<LaneSource> {
        if let Some(past) = conn.past.get(key) {
            return Some(LaneSource::Past(Rc::clone(past)));
        }
        self.registry
            .runtime(&conn.lanes.source(key))
            .map(LaneSource::Pipeline)
    }

    fn lane_place(&self, conn: &riffle::Conn, key: &StreamKey) -> Option<LanePlace> {
        self.lane_source(conn, key).map(|source| source.place())
    }

    /// Places the lane and starts its producer, at `point` if there is one.
    fn finish_open(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        playback: StreamPlayback,
        opened: bool,
        point: Option<StreamStarted>,
    ) -> Result<Response, RpcError> {
        let now = Instant::now();
        let place = self.lane_place(conn, key);
        let current_ms = conn.lanes.handle(key).map(|handle| handle.playhead_ms(now));
        let buffer_ms = u64::from(
            playback
                .buffer_ms
                .clamp(crate::lane::MIN_BUFFER_MS, crate::lane::MAX_BUFFER_MS),
        );
        let target_ms = position_of(playback.position, place, current_ms, buffer_ms);
        let live_edge_ms = place.and_then(|place| place.position_ms);
        // The estimate starts where the daemon will actually serve, so a starved
        // check and the push rule agree with the first access unit.
        let position_ms = point.map_or(target_ms, |point| point.start_pts_ms);
        conn.lanes
            .open(key.clone(), playback, position_ms, live_edge_ms, now);
        if opened {
            if let Some(ladder) = self.registry.ladder(key) {
                conn.lanes.set_ladder(key, ladder);
            }
            if point.is_none() {
                self.begin_lower(conn, key);
            }
        }
        if let Some(point) = point {
            conn.lanes.begin_at(
                key,
                Start {
                    sequence: point.start_sequence,
                    pts_ms: point.start_pts_ms,
                },
                live_edge_ms,
                now,
            );
        }
        pace(conn, key, position_ms);
        // A fresh lane needs a producer; so does one re-opened at an absolute
        // position, because where it starts moved.
        if (opened || point.is_some())
            && let Err(error) = self.start_producer(conn, key)
        {
            self.release_lane(conn, key);
            return Err(error);
        }
        if !Self::push_lane(conn, key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::Ack)
    }

    /// Has a lane that was just opened begin in the quality it has a use for,
    /// before anything of a better one is fetched.
    fn begin_lower(&self, conn: &mut riffle::Conn, key: &StreamKey) {
        let Some(rung) = conn.lanes.needs_less(key) else {
            return;
        };
        let Some(id) = conn.lanes.rung_id(key, rung) else {
            return;
        };
        if let Some(lower) = self.registry.attach_rendition(key, id)
            && let Some(left) = conn.lanes.begin_lower(key, lower, rung)
        {
            self.registry.detach(&left);
        }
    }

    /// Starts, or restarts, what reads `key`'s pipeline for the lane.
    fn start_producer(&self, conn: &mut riffle::Conn, key: &StreamKey) -> Result<(), RpcError> {
        // The one that was changing the quality is replaced.
        self.stop_switch(conn, key);
        let Some(media) = conn.media(Rc::clone(&self.serving.media_wake)) else {
            return Err(quic_without_datagrams());
        };
        let Some(handle) = conn.lanes.handle(key) else {
            return Err(RpcError::NotFound);
        };
        let wake = Rc::clone(&self.serving.media_wake);
        if let Some(past) = conn.past.get(key).cloned() {
            conn.start_past(key.clone(), handle, past, Rc::new(media), wake);
            return Ok(());
        }
        let consumer = self
            .registry
            .runtime(&conn.lanes.source(key))
            .and_then(|runtime| runtime.lane_consumer());
        let started = consumer.is_some_and(|consumer| {
            conn.start_lane(key.clone(), handle, consumer, Rc::new(media), wake)
        });
        if started {
            Ok(())
        } else {
            Err(RpcError::Failed(
                "the stream stopped before it could be played".to_owned(),
            ))
        }
    }

    /// The periodic correction. A key this connection never opened is
    /// `NotFound`: an update states where a lane is, it does not attach one.
    fn stream_update(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        playback: StreamPlayback,
    ) -> Result<Response, RpcError> {
        if !conn.lanes.contains(key) {
            return Err(RpcError::NotFound);
        }
        let now = Instant::now();
        let place = self.lane_place(conn, key);
        let current_ms = conn.lanes.handle(key).map(|handle| handle.playhead_ms(now));
        let buffer_ms = u64::from(
            playback
                .buffer_ms
                .clamp(crate::lane::MIN_BUFFER_MS, crate::lane::MAX_BUFFER_MS),
        );
        // A live lane's estimate also trails the producer's own sent
        // frontier by one buffer: the window's edge can lag what the
        // producer already sent (segments dispatch to consumers before
        // the window publishes them), and anchoring to the lagging edge
        // balloons `ahead` and pauses the producer for the whole lag.
        // `position_of` already never moves the estimate backward, so
        // seeding `current` with the sent frontier keeps the estimate
        // glued to `sent - buffer` whenever the window lags behind it.
        let current_ms = match playback.position {
            PlaybackPosition::Live => {
                let sent_ms = conn.lanes.handle(key).map_or(0, |handle| handle.sent_ms());
                Some(
                    current_ms
                        .unwrap_or(0)
                        .max(sent_ms.saturating_sub(buffer_ms)),
                )
            }
            PlaybackPosition::Absolute { .. } => current_ms,
        };
        let position_ms = position_of(playback.position, place, current_ms, buffer_ms);
        let live_edge_ms = place.and_then(|place| place.position_ms);
        let (dropped_video, dropped_audio, sent_ms, ahead_ms) =
            conn.lanes.handle(key).map_or((0, 0, 0, 0), |handle| {
                (
                    handle.dropped_video(),
                    handle.dropped_audio(),
                    handle.sent_ms(),
                    handle.buffered_ahead_ms(now),
                )
            });
        tracing::debug!(
            target: "media",
            channel = key.channel,
            position_ms,
            live_edge_ms,
            dropped_video,
            dropped_audio,
            sent_ms,
            ahead_ms,
            media_failed = conn.media_failed(),
            "stream update"
        );
        conn.lanes
            .open(key.clone(), playback, position_ms, live_edge_ms, now);
        pace(conn, key, position_ms);
        if !Self::push_lane(conn, key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::Ack)
    }

    /// Closes a lane, stops its producer and releases its claim. Closing twice
    /// is an ack, not an error: the lane is simply not there any more.
    pub(super) fn stream_close(
        &self,
        conn: &mut riffle::Conn,
        key: StreamKey,
    ) -> Result<Response, RpcError> {
        // What was asked before the close has nothing left to happen to.
        if let Some(work) = conn.lane_work.remove(&key) {
            if work.claimed {
                self.registry.detach(&key);
            }
            let waiting = work.waiting.into_iter().map(|(request, _)| request);
            for id in std::iter::once(work.request).chain(waiting) {
                if !conn.push(&ServerMessage::Response {
                    id,
                    result: Ok(Response::Ack),
                }) {
                    return Err(RpcError::Disconnected);
                }
            }
        }
        if self.release_lane(conn, &key)
            && !conn.push(&ServerMessage::Update(Update::LaneRemove(key)))
        {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::Ack)
    }

    /// Answers where the daemon will start serving, and moves the lane there.
    ///
    /// The answer is a keyframe, not the target: the last video keyframe at or
    /// before the target in the retained window, plus the playlist sequence of
    /// the segment that holds it. The lane's estimate moves to that keyframe and
    /// its producer is restarted from that segment, so the first access unit the
    /// client receives is the one the answer named.
    ///
    /// A target older than the window is clamped forward to the window's oldest
    /// segment and reported as `trimmed`, because the daemon cannot serve what it
    /// no longer retains. A gap between the served start and the target is the
    /// client's to discard, exactly as on a forward seek.
    ///
    /// [`LaneState::Starved`]: siphon_shared::riffle::LaneState::Starved
    fn stream_seek(
        &self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        target: PlaybackPosition,
    ) -> Result<Option<Response>, RpcError> {
        if !conn.lanes.contains(&key) {
            return Err(RpcError::NotFound);
        }
        let Some(source) = self.lane_source(conn, &key) else {
            return Err(RpcError::Failed(
                "the stream stopped before the seek could be served".to_owned(),
            ));
        };
        // A seek to live means the edge itself, not a buffer behind it.
        let target_ms = position_of(target, Some(source.place()), None, 0);
        self.start_lane_work(conn, asker, key, false, async move {
            if matches!(target, PlaybackPosition::Absolute { .. }) {
                source.past_ready(target_ms).await;
            }
            LaneFound::Seek(target, source.seek_point(target_ms).await)
        });
        Ok(None)
    }

    /// Has a lane go on in `quality` from the next segment on. It plays what it has
    /// until then.
    fn stream_quality(
        &mut self,
        conn: &mut riffle::Conn,
        asker: Asker,
        key: StreamKey,
        quality: Option<QualityRef>,
    ) -> Result<Option<Response>, RpcError> {
        if !conn.lanes.contains(&key) {
            return Err(RpcError::NotFound);
        }
        if conn.past.contains_key(&key) {
            let wanted = StreamKey {
                quality,
                ..key.clone()
            };
            let open = self.open_past(wanted)?;
            self.start_lane_work(conn, asker, key, false, async move {
                LaneFound::Quality(Box::pin(open).await.map(Rc::new))
            });
            return Ok(None);
        }
        // One that is under way may be to another quality than this.
        self.stop_switch(conn, &key);
        let source = conn.lanes.source(&key);
        let Some(ladder) = self.registry.ladder_to(&source, quality.as_ref()) else {
            return Err(RpcError::Failed(
                "the stream is not offered in this quality".to_owned(),
            ));
        };
        conn.lanes.set_ladder(&key, ladder);
        self.adapt_at = Instant::now();
        Ok(Some(Response::Ack))
    }

    /// Has a lane go on with `past`, its past broadcast in another quality.
    fn change_past(&self, conn: &mut riffle::Conn, key: &StreamKey, past: Rc<Past>) {
        self.stop_switch(conn, key);
        // For a seek, which starts in the new quality at once.
        conn.past.insert(key.clone(), Rc::clone(&past));
        let wake = Rc::clone(&self.serving.media_wake);
        conn.switch_lane(key, SwitchSource::Past(past), wake, false);
    }

    /// Moves the lane to where its seek begins.
    fn finish_seek(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        target: PlaybackPosition,
        point: Option<StreamStarted>,
    ) -> Result<Response, RpcError> {
        let now = Instant::now();
        let place = self.lane_place(conn, key);
        // A pipeline that retains nothing yet has no keyframe to name. The
        // answer is where it will start, and it is a clamp: the target was not
        // honored as asked.
        let started = point.unwrap_or_else(|| StreamStarted {
            start_pts_ms: position_of(target, place, None, 0),
            start_sequence: place.and_then(|place| place.sequence).unwrap_or(0),
            trimmed: true,
        });
        let start = Start {
            sequence: started.start_sequence,
            pts_ms: started.start_pts_ms,
        };
        let live_edge_ms = place.and_then(|place| place.position_ms);
        if !conn.lanes.begin_at(key, start, live_edge_ms, now) {
            return Err(RpcError::NotFound);
        }
        pace(conn, key, start.pts_ms);
        self.start_producer(conn, key)?;
        if !Self::push_lane(conn, key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::StreamStarted(started))
    }

    /// Stops a lane and releases what it claims. `false` when it was not
    /// attached.
    pub(super) fn release_lane(&self, conn: &mut riffle::Conn, key: &StreamKey) -> bool {
        self.stop_switch(conn, key);
        let source = conn.lanes.source(key);
        if !conn.lanes.remove(key) {
            return false;
        }
        conn.stop_lane(key);
        if conn.past.remove(key).is_none() {
            self.registry.detach(&source);
        }
        true
    }

    /// Looks after the qualities of every connection's adaptive lanes: see
    /// [`crate::adapt`].
    pub(super) fn adapt(&self, conns: &mut Conns) {
        let now = Instant::now();
        for conn in conns.values_mut() {
            if !conn.lanes.adapts() {
                continue;
            }
            let moving: Vec<(StreamKey, Instant)> = conn
                .lanes
                .switching()
                .map(|(key, since)| (key.clone(), since))
                .collect();
            for (key, since) in moving {
                let late = now.saturating_duration_since(since) > SWITCH_LIMIT;
                if !self.finish_switch(conn, &key) && late {
                    warn!(
                        channel = key.channel,
                        "daemon: the other quality never came"
                    );
                    self.stop_switch(conn, &key);
                    conn.adapt.switch_failed(now);
                }
            }
            let switching = conn.lanes.switching().next().is_some();
            let loads = conn.lanes.loads(now);
            // The pipe has no link to measure: it is as fast as this machine.
            let actions = match conn.sender().and_then(MediaSender::link) {
                Some(link) => conn.adapt.tick(now, link, &loads, switching),
                None => refit(&loads),
            };
            for action in actions {
                match action {
                    Action::Switch { key, rung, urgent } => {
                        // One that is being placed is not disturbed, and the
                        // next pass asks again.
                        if !conn.lane_work.contains_key(&key)
                            && !self.start_switch(conn, &key, rung, urgent, now)
                        {
                            conn.adapt.switch_failed(now);
                        }
                        conn.lanes.forgive_debts(now);
                    }
                    Action::Probe { bytes } => {
                        if let Some(sender) = conn.sender() {
                            sender.probe(bytes);
                        }
                    }
                    Action::StopProbe => {
                        if let Some(sender) = conn.sender() {
                            sender.stop_probe();
                        }
                    }
                }
            }
        }
    }

    /// Has a lane go on with another rung of its ladder. It claims both
    /// pipelines until it has.
    fn start_switch(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        rung: usize,
        urgent: bool,
        now: Instant,
    ) -> bool {
        let Some(id) = conn.lanes.rung_id(key, rung) else {
            return false;
        };
        let source = conn.lanes.source(key);
        let Some(next) = self.registry.attach_rendition(&source, id) else {
            return false;
        };
        let consumer = self
            .registry
            .runtime(&next)
            .and_then(|runtime| runtime.lane_consumer());
        let started = consumer.is_some_and(|consumer| {
            let source = SwitchSource::Pipeline(consumer);
            conn.switch_lane(key, source, Rc::clone(&self.serving.media_wake), urgent)
        });
        if !started {
            self.registry.detach(&next);
            return false;
        }
        info!(
            channel = key.channel,
            quality = ?next.quality,
            urgent,
            "daemon: a lane changes its quality"
        );
        conn.lanes.switch_begins(key, next, rung, urgent, now);
        true
    }

    /// Lets go of the pipeline a lane has left. `false` when it is still on it,
    /// or was not leaving.
    fn finish_switch(&self, conn: &mut riffle::Conn, key: &StreamKey) -> bool {
        if !conn.take_switched(key) {
            return false;
        }
        if let Some(left) = conn.lanes.switch_done(key) {
            self.registry.detach(&left);
        }
        let place = self.registry.place(&conn.lanes.source(key));
        // A connection that is full is closed by its next message.
        Self::push_lane(conn, key, Instant::now(), place);
        true
    }

    /// Leaves a lane on the pipeline that feeds it, if it was changing to
    /// another.
    fn stop_switch(&self, conn: &mut riffle::Conn, key: &StreamKey) {
        if self.finish_switch(conn, key) {
            return;
        }
        conn.cancel_switch(key);
        if let Some(next) = conn.lanes.switch_ends(key) {
            self.registry.detach(&next);
        }
    }

    /// Writes one lane row straight to the owning connection's queue.
    ///
    /// The update bus broadcasts the same encoded bytes to every client, so a
    /// lane update must never be published there: it would leak this
    /// connection's lanes into every other UI. Everything the bus carries is
    /// daemon-wide and identical for every connection; a lane is neither.
    fn push_lane(
        conn: &riffle::Conn,
        key: &StreamKey,
        now: Instant,
        place: Option<LanePlace>,
    ) -> bool {
        let window_start_ms = place.and_then(|place| place.window_start_ms);
        let Some(view) = conn.lanes.view(key, now, window_start_ms) else {
            return true;
        };
        conn.push(&ServerMessage::Update(Update::Lane(view)))
    }
}

/// The position a lane is at from what it reported.
///
/// `Live` is the pipeline's edge at that moment: the client cannot name a
/// number it does not have, so the daemon resolves it. When the pipeline
/// has no place yet — nothing published, or parked with its window
/// dropped while this lane's producer is paused — `Live` keeps the
/// lane's current estimate instead of zeroing it: zero would strand the
/// producer Paused against a playhead that then takes the whole
/// broadcast to catch up. (A producer anchoring at its first access unit
/// is what establishes the estimate a cold open starts from.)
fn position_of(
    position: PlaybackPosition,
    place: Option<LanePlace>,
    current_ms: Option<u64>,
    buffer_ms: u64,
) -> u64 {
    match position {
        // A live client consumes from the tail of its buffer, not at the
        // edge: anchoring at the edge itself makes every heartbeat jump
        // the playhead to the newest segment end, past access units the
        // producer has not sent yet — which then read as superseded and
        // drop whole (measured: 540 video AUs at the first heartbeat).
        // Anchoring one buffer behind the edge keeps the estimate
        // continuous while the push rule still forwards on arrival.
        PlaybackPosition::Live => {
            let current_ms = current_ms.unwrap_or(0);
            let edge_ms = place.and_then(|place| place.position_ms);
            edge_ms.map_or(current_ms, |edge_ms| {
                edge_ms
                    .saturating_sub(buffer_ms)
                    // Never move the estimate backward: the window's edge can
                    // lag what the producer already sent (segments dispatch
                    // to consumers before the window publishes them), and a
                    // backward re-anchor balloons `ahead` and pauses the
                    // producer for the whole regression (measured: 20 s).
                    .max(current_ms)
            })
        }
        PlaybackPosition::Absolute { pts_ms } => pts_ms,
    }
}

/// Paces a lane that plays a past broadcast from `position_ms`, on the clock
/// that the broadcast has for that.
fn pace(conn: &riffle::Conn, key: &StreamKey, position_ms: u64) {
    if let Some(past) = conn.past.get(key)
        && let Some(handle) = conn.lanes.handle(key)
    {
        handle.pace_from(past.paced_ms(position_ms));
    }
}

/// The refusal a QUIC connection that never negotiated DATAGRAM gets.
fn quic_without_datagrams() -> RpcError {
    RpcError::NoMediaCarrier("this connection did not negotiate QUIC DATAGRAM".to_owned())
}

#[cfg(all(test, not(miri)))]
mod tests {
    #[cfg(unix)]
    use std::num::NonZeroU64;

    #[cfg(unix)]
    use futures_util::stream::FuturesUnordered;

    use super::*;
    #[cfg(unix)]
    use crate::app::tests::app;

    /// A `Live` report against a pipeline with no place yet (parked, its
    /// window dropped) keeps the lane's current estimate instead of
    /// zeroing it — zero strands the producer Paused (see `position_of`).
    #[test]
    fn a_live_report_without_a_place_keeps_the_current_estimate() {
        let place = |position_ms: u64| {
            Some(LanePlace {
                position_ms: Some(position_ms),
                ..LanePlace::default()
            })
        };
        assert_eq!(
            position_of(
                PlaybackPosition::Live,
                Some(LanePlace::default()),
                Some(131_461),
                0
            ),
            131_461
        );
        // A live report anchors one buffer behind the edge, so a heartbeat
        // re-anchor cannot jump the playhead past unsent access units.
        assert_eq!(
            position_of(
                PlaybackPosition::Live,
                place(200_000),
                Some(131_461),
                10_000
            ),
            190_000
        );
        assert_eq!(
            position_of(PlaybackPosition::Live, place(200_000), Some(131_461), 0),
            200_000
        );
        // A lagging window edge never pulls the estimate backward.
        assert_eq!(
            position_of(
                PlaybackPosition::Live,
                place(200_000),
                Some(195_000),
                10_000
            ),
            195_000
        );
        assert_eq!(
            position_of(PlaybackPosition::Live, None, Some(131_461), 0),
            131_461
        );
        assert_eq!(position_of(PlaybackPosition::Live, None, None, 0), 0);
        assert_eq!(
            position_of(
                PlaybackPosition::Absolute { pts_ms: 42 },
                place(0),
                Some(131_461),
                999
            ),
            42
        );
    }

    /// A connection nobody reads, whose answers stay in its out buffer.
    #[cfg(unix)]
    fn conn() -> riffle::Conn {
        let (server, _client) = std::os::unix::net::UnixStream::pair().expect("pair");
        let server = compio::net::UnixStream::from_std(server).expect("socket");
        riffle::Conn::new(riffle::AdminStream::pipe(server))
    }

    /// What was answered so far, and to which request.
    #[cfg(unix)]
    fn answers(conn: &riffle::Conn) -> Vec<(u64, Result<Response, RpcError>)> {
        let mut decoder = siphon_shared::riffle::FrameDecoder::new();
        decoder.push(&conn.out.borrow());
        let mut answers = Vec::new();
        while let Some(frame) = decoder.next_frame().expect("whole frames") {
            if let Ok(ServerMessage::Response { id, result }) =
                siphon_shared::riffle::codec::decode(frame.payload())
            {
                answers.push((id, result));
            }
        }
        answers
    }

    #[cfg(unix)]
    fn go_live(app: &App) {
        app.registry.seed_channel(
            "sunnys",
            7,
            false,
            vec![crate::variant::debug_variant("mock")],
            NonZeroU64::MIN,
        );
    }

    #[cfg(unix)]
    const LIVE: StreamPlayback = StreamPlayback {
        position: PlaybackPosition::Live,
        rate: 1.0,
        buffer_ms: 1_000,
        adaptive: false,
        height: None,
        less: 0,
        transcodes: false,
        focused: false,
    };

    /// Asking Twitch about a channel does not hold the loop. What the client
    /// asks of the lane meanwhile is answered after the lane is open, in order.
    #[cfg(unix)]
    #[test]
    fn requests_for_a_lane_wait_until_its_channel_is_resolved() {
        crate::testing::run(async {
            let mut app = app();
            let key = StreamKey::new(7, None);
            let mut conns = Conns::new();
            conns.insert(1, conn());
            app.registry.seed_unresolved("sunnys", 7);

            for (request, ask) in [
                (10, LaneRequest::Open(LIVE)),
                (11, LaneRequest::Update(LIVE)),
            ] {
                let conn = conns.get_mut(&1).expect("connected");
                let asker = Asker { conn: 1, request };
                let answer = app.lane_request(conn, asker, key.clone(), ask);
                assert!(matches!(answer, Ok(None)), "answered later");
            }

            go_live(&app);
            let found = || LaneFound::Channel(LIVE, app.registry.seeded(7));
            let (stale, found) = (found(), found());
            for (request, found) in [(9, stale), (10, found)] {
                assert_eq!(answers(&conns[&1]).len(), 0, "another request's answer");
                let done = JobDone::Lane {
                    conn: 1,
                    request,
                    key: key.clone(),
                    found,
                };
                app.handle_job(done, &mut conns, &FuturesUnordered::new());
            }
            assert!(conns[&1].lanes.contains(&key));
            assert_eq!(
                answers(&conns[&1])
                    .iter()
                    .map(|(id, result)| (*id, result.is_ok()))
                    .collect::<Vec<_>>(),
                [(10, true), (11, true)]
            );

            app.close_conn(&mut conns, 1);
            assert_eq!(app.registry.views().len(), 0, "one claim, released");
        });
    }

    /// A lane that is closed while it opens is never opened, and every request
    /// gets its answer.
    #[cfg(unix)]
    #[test]
    fn closing_a_lane_ends_its_open() {
        crate::testing::run(async {
            let mut app = app();
            let key = StreamKey::new(7, None);
            let mut conns = Conns::new();
            conns.insert(1, conn());
            go_live(&app);

            let conn = conns.get_mut(&1).expect("connected");
            let playback = StreamPlayback {
                position: PlaybackPosition::Absolute { pts_ms: 5_000 },
                ..LIVE
            };
            let asker = |request| Asker { conn: 1, request };
            let open = LaneRequest::Open(playback);
            let answer = app.lane_request(conn, asker(10), key.clone(), open);
            assert!(matches!(answer, Ok(None)), "the archive is read first");
            let update = LaneRequest::Update(LIVE);
            let answer = app.lane_request(conn, asker(11), key.clone(), update);
            assert!(matches!(answer, Ok(None)));
            assert_eq!(app.registry.views().len(), 1, "claimed meanwhile");

            app.stream_close(conn, key.clone()).expect("closed");
            let answered: Vec<u64> = answers(conn).iter().map(|(id, _)| *id).collect();
            assert_eq!(answered, [10, 11]);
            assert_eq!(app.registry.views().len(), 0, "the claim is released");

            // The task's answer was already on its way.
            let done = JobDone::Lane {
                conn: 1,
                request: 10,
                key: key.clone(),
                found: LaneFound::Open(playback, None),
            };
            app.handle_job(done, &mut conns, &FuturesUnordered::new());
            assert!(!conns[&1].lanes.contains(&key));
            assert_eq!(answers(&conns[&1]).len(), 2);
        });
    }

    /// The claim of a lane that is still opening goes with its connection.
    #[cfg(unix)]
    #[test]
    fn a_client_that_leaves_during_an_open_releases_the_stream() {
        crate::testing::run(async {
            let mut app = app();
            let mut conns = Conns::new();
            conns.insert(1, conn());
            go_live(&app);
            let conn = conns.get_mut(&1).expect("connected");
            let playback = StreamPlayback {
                position: PlaybackPosition::Absolute { pts_ms: 5_000 },
                ..LIVE
            };
            let asker = Asker {
                conn: 1,
                request: 10,
            };
            let open = LaneRequest::Open(playback);
            let answer = app.lane_request(conn, asker, StreamKey::new(7, None), open);
            assert!(matches!(answer, Ok(None)));

            app.close_conn(&mut conns, 1);
            assert_eq!(app.registry.views().len(), 0);
        });
    }
}
