//! The life of one websocket: down until its next attempt, connecting, then
//! open. Hermes, Twitch IRC, the 7TV `EventAPI` and BTTV's live updates each
//! own one, with their protocol's own state in `S`.
//!
//! A server that is about to close a socket can name the one to go to instead.
//! That replacement connects beside the current socket, which serves until the
//! replacement is welcomed or the current one is lost.

use std::time::Duration;
use std::time::Instant;

use futures_util::FutureExt as _;

use crate::constants::SOCKET_CONNECT_TIMEOUT as CONNECT_TIMEOUT;
use crate::constants::SOCKET_STABLE_UP as STABLE_UP;
use crate::http::ws::WsStream;
use crate::utils::Generation;

/// Whom a link talks to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peer {
    Hermes,
    Irc,
    SevenTv,
    Bttv,
}

impl Peer {
    const fn name(self) -> &'static str {
        match self {
            Self::Hermes => "Hermes",
            Self::Irc => "Twitch chat",
            Self::SevenTv => "7TV EventAPI",
            Self::Bttv => "BTTV live updates",
        }
    }
}

/// How one protocol keeps its connection.
pub trait Session {
    const PEER: Peer;
    /// How long the server may take to welcome us. `None` when it never does,
    /// so that the socket is ready once it is open.
    const WELCOME: Option<Duration>;
    /// How to ask a quiet server for an answer. `None` when it speaks often
    /// enough by itself.
    const PING: Option<Ping> = None;

    /// The silence after which a ready socket counts as dead.
    fn patience(&self) -> Duration;

    /// Whether only messages count as a sign of life, not control frames.
    const MESSAGES_ONLY: bool = false;
}

#[derive(Clone, Copy)]
pub enum Ping {
    /// The websocket's own.
    Frame,
    Text(&'static str),
}

enum Phase<S> {
    Down {
        retry_at: Instant,
        attempt: u32,
    },
    Connecting {
        generation: Generation,
        since: Instant,
        attempt: u32,
    },
    Open(Box<Open<S>>),
}

enum Spare<S> {
    Connecting {
        generation: Generation,
        since: Instant,
    },
    /// Waiting for its welcome.
    Open(Box<Open<S>>),
}

/// Which of a link's sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Current,
    Spare,
}

/// One live socket.
pub struct Open<S> {
    pub socket: WsStream,
    pub welcomed: bool,
    /// The backoff attempt that produced this socket.
    pub attempt: u32,
    since: Instant,
    /// When the last ping of ours went out.
    pinged_at: Option<Instant>,
    messages: u32,
    /// When the last message arrived, or the socket opened.
    last_message: Instant,
    pub state: S,
}

impl<S: Session> Open<S> {
    /// Silence after which the peer is asked for an answer.
    const QUIET: Duration = Duration::from_secs(60);

    fn new(socket: WsStream, attempt: u32, state: S) -> Self {
        let now = Instant::now();
        Self {
            socket,
            welcomed: S::WELCOME.is_none(),
            attempt,
            since: now,
            pinged_at: None,
            messages: 0,
            last_message: now,
            state,
        }
    }

    /// The next message, or why there will be none.
    async fn next(&mut self) -> Result<String, &'static str> {
        match self.socket.next_text().await {
            Ok(Some(text)) => {
                self.messages = self.messages.saturating_add(1);
                self.last_message = Instant::now();
                Ok(text)
            }
            Ok(None) => Err("closed by the server"),
            Err(error) => {
                tracing::info!(target: "link", peer = S::PEER.name(), "reading failed: {error}");
                Err("reading failed")
            }
        }
    }

    const fn last_heard(&self) -> Instant {
        if S::MESSAGES_ONLY {
            self.last_message
        } else {
            self.socket.last_received()
        }
    }

    /// When the socket counts as dead, unless something arrives.
    fn dead_at(&self) -> Instant {
        match S::WELCOME {
            Some(limit) if !self.welcomed => self.since + limit,
            _ => self.last_heard() + self.state.patience(),
        }
    }

    /// When to ask for an answer, unless that is done.
    fn ping_at(&self) -> Option<Instant> {
        let heard = self.last_heard();
        let asked = self.pinged_at.is_some_and(|at| at > heard);
        (S::PING.is_some() && self.welcomed && !asked).then(|| heard + Self::QUIET)
    }

    /// The next moment the silence needs a look.
    fn check_at(&self) -> Instant {
        self.ping_at().unwrap_or_else(|| self.dead_at())
    }
}

/// What the owner of a link has to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing for now.
    Wait,
    /// Connect, and hand the outcome to [`Link::land`] with this generation.
    Connect(Generation),
    /// The socket went silent, and [`Link::lose`] has dropped it.
    Lost,
    /// The socket can be used.
    Ready,
}

/// What became of a connect attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum Landed {
    /// It is the current socket.
    Current,
    /// It waits for its welcome beside the current socket.
    Spare,
    Failed,
    /// Nobody waited for it any more.
    Stale,
}

pub struct Link<S> {
    phase: Phase<S>,
    spare: Option<Spare<S>>,
    /// Bumped per attempt, so a superseded one is told apart when it lands.
    epoch: Generation,
    longest_wait: Duration,
}

/// Connects a socket. The URL can hold a credential, so it is not logged.
pub async fn connect(peer: Peer, url: &str) -> Option<Box<WsStream>> {
    let peer = peer.name();
    tracing::info!(target: "link", peer, "connecting");
    WsStream::connect(url)
        .await
        .inspect_err(|error| tracing::info!(target: "link", peer, "connecting failed: {error}"))
        .ok()
        .map(Box::new)
}

impl<S: Session> Link<S> {
    pub fn new(longest_wait: Duration) -> Self {
        Self {
            phase: Phase::Down {
                retry_at: Instant::now(),
                attempt: 0,
            },
            spare: None,
            epoch: Generation::default(),
            longest_wait,
        }
    }

    pub fn open(&self) -> Option<&Open<S>> {
        match &self.phase {
            Phase::Open(open) => Some(open),
            Phase::Down { .. } | Phase::Connecting { .. } => None,
        }
    }

    pub fn open_mut(&mut self) -> Option<&mut Open<S>> {
        self.side_mut(Side::Current)
    }

    /// The live socket on one side.
    pub fn side_mut(&mut self, side: Side) -> Option<&mut Open<S>> {
        match (side, &mut self.phase, &mut self.spare) {
            (Side::Current, Phase::Open(open), _) | (Side::Spare, _, Some(Spare::Open(open))) => {
                Some(open)
            }
            _ => None,
        }
    }

    /// Whether the current socket can be used.
    pub fn welcomed(&self) -> bool {
        self.open().is_some_and(|open| open.welcomed)
    }

    pub const fn is_down(&self) -> bool {
        matches!(self.phase, Phase::Down { .. })
    }

    pub const fn is_connecting(&self) -> bool {
        matches!(self.phase, Phase::Connecting { .. })
    }

    const fn attempt(&self) -> u32 {
        match &self.phase {
            Phase::Down { attempt, .. } | Phase::Connecting { attempt, .. } => *attempt,
            Phase::Open(open) => open.attempt,
        }
    }

    /// The next message of either socket, or why that socket is gone. Never
    /// comes while there is no socket. Dropping this loses nothing.
    pub async fn next(&mut self) -> (Side, Result<String, &'static str>) {
        async fn read<S: Session>(open: Option<&mut Open<S>>) -> Result<String, &'static str> {
            match open {
                Some(open) => open.next().await,
                None => std::future::pending().await,
            }
        }
        let current = match &mut self.phase {
            Phase::Open(open) => Some(&mut **open),
            Phase::Down { .. } | Phase::Connecting { .. } => None,
        };
        let spare = match &mut self.spare {
            Some(Spare::Open(open)) => Some(&mut **open),
            Some(Spare::Connecting { .. }) | None => None,
        };
        let current = read(current).fuse();
        let spare = read(spare).fuse();
        futures_util::pin_mut!(current, spare);
        futures_util::select_biased! {
            text = current => (Side::Current, text),
            text = spare => (Side::Spare, text),
        }
    }

    /// Queues a message on the current socket, if there is one.
    pub fn send(&mut self, text: &str) {
        self.send_on(Side::Current, text);
    }

    pub fn send_on(&mut self, side: Side, text: &str) {
        if let Some(open) = self.side_mut(side) {
            open.socket.send_text(text);
        }
    }

    /// Keeps the link going: tells when to connect, asks a quiet server for an
    /// answer, and drops a socket that is dead. An attempt that never came back
    /// is given up here, or it would block every later one.
    pub fn step(&mut self, wanted: bool, now: Instant) -> Step {
        if !wanted {
            if !self.is_down() || self.spare.is_some() {
                self.shut();
            }
            return Step::Wait;
        }
        let spare_ends = self.spare_ends();
        if spare_ends.is_some_and(|at| now >= at) {
            self.drop_spare("no welcome in time");
        }
        if let Phase::Connecting { since, .. } = self.phase
            && now >= since + CONNECT_TIMEOUT
        {
            tracing::info!(target: "link", peer = S::PEER.name(), "a connect attempt never finished; trying again");
            self.phase = self.waiting();
        }
        match &mut self.phase {
            Phase::Down { retry_at, attempt } if now >= *retry_at && self.spare.is_none() => {
                let generation = self.epoch.bump();
                self.phase = Phase::Connecting {
                    generation,
                    since: now,
                    attempt: *attempt,
                };
                Step::Connect(generation)
            }
            Phase::Down { .. } | Phase::Connecting { .. } => Step::Wait,
            Phase::Open(open) if now >= open.dead_at() => {
                let cause = if open.welcomed {
                    "silent for too long"
                } else {
                    "no welcome in time"
                };
                self.lose(cause);
                Step::Lost
            }
            Phase::Open(open) if !open.welcomed => Step::Wait,
            Phase::Open(open) => {
                if open.ping_at().is_some_and(|at| now >= at) {
                    open.pinged_at = Some(now);
                    match S::PING {
                        Some(Ping::Frame) => open.socket.ping(),
                        Some(Ping::Text(text)) => open.socket.send_text(text),
                        None => {}
                    }
                }
                Step::Ready
            }
        }
    }

    /// When [`Self::step`] next has something to do.
    pub fn deadline(&self) -> Option<Instant> {
        let current = match &self.phase {
            // A replacement on its way is the next attempt already.
            Phase::Down { retry_at, .. } => self.spare.is_none().then_some(*retry_at),
            Phase::Connecting { since, .. } => Some(*since + CONNECT_TIMEOUT),
            Phase::Open(open) => Some(open.check_at()),
        };
        current.into_iter().chain(self.spare_ends()).min()
    }

    /// When to give the replacement up.
    fn spare_ends(&self) -> Option<Instant> {
        match self.spare.as_ref()? {
            Spare::Connecting { since, .. } => Some(*since + CONNECT_TIMEOUT),
            Spare::Open(open) => Some(open.dead_at()),
        }
    }

    /// Makes the next attempt due now, if the link waits for one.
    pub fn retry_now(&mut self) {
        if let Phase::Down { retry_at, .. } = &mut self.phase {
            *retry_at = Instant::now();
        }
    }

    /// Starts a replacement for the current socket. The caller connects it and
    /// hands the outcome to [`Self::land`]. `None` when there is one already.
    pub fn begin_spare(&mut self) -> Option<Generation> {
        if self.spare.is_some() {
            return None;
        }
        let generation = self.epoch.bump();
        self.spare = Some(Spare::Connecting {
            generation,
            since: Instant::now(),
        });
        Some(generation)
    }

    pub fn drop_spare(&mut self, cause: &'static str) {
        if let Some(spare) = self.spare.take() {
            tracing::info!(target: "link", peer = S::PEER.name(), cause, "dropped the replacement");
            if let Spare::Open(open) = spare {
                open.socket.close();
            }
        }
    }

    /// Takes in a finished attempt, or backs off when it failed.
    pub fn land(
        &mut self,
        generation: Generation,
        socket: Option<Box<WsStream>>,
        state: S,
    ) -> Landed {
        let ours = |waiting: &Generation| *waiting == generation;
        if let Phase::Connecting {
            generation,
            attempt,
            ..
        } = &self.phase
            && ours(generation)
        {
            let Some(socket) = socket else {
                self.phase = self.waiting();
                return Landed::Failed;
            };
            self.phase = Phase::Open(Box::new(Open::new(*socket, *attempt, state)));
            return Landed::Current;
        }
        if let Some(Spare::Connecting { generation, .. }) = &self.spare
            && ours(generation)
        {
            self.spare = None;
            let Some(socket) = socket else {
                return Landed::Failed;
            };
            let open = Box::new(Open::new(*socket, self.attempt(), state));
            // The current socket went away meanwhile.
            if self.open().is_none() {
                self.phase = Phase::Open(open);
                return Landed::Current;
            }
            self.spare = Some(Spare::Open(open));
            return Landed::Spare;
        }
        Landed::Stale
    }

    /// Notes that a socket was welcomed. A replacement takes over, and the
    /// socket it replaced is returned to be closed.
    pub fn welcome(&mut self, side: Side) -> Option<WsStream> {
        let replaced = match (side, self.spare.take()) {
            (Side::Spare, Some(Spare::Open(mut open))) => {
                open.attempt = self.attempt();
                tracing::info!(target: "link", peer = S::PEER.name(), "the replacement took over");
                match std::mem::replace(&mut self.phase, Phase::Open(open)) {
                    Phase::Open(old) => Some(old.socket),
                    Phase::Down { .. } | Phase::Connecting { .. } => None,
                }
            }
            (_, spare) => {
                self.spare = spare;
                None
            }
        };
        if let Some(open) = self.open_mut() {
            open.welcomed = true;
        }
        replaced
    }

    /// The wait for the attempt after this phase.
    fn waiting(&self) -> Phase<S> {
        let attempt = match &self.phase {
            // A connection that stayed up is not a flapping one, so its loss
            // starts from the floor again.
            Phase::Open(open) if open.since.elapsed() >= STABLE_UP => 1,
            _ => self.attempt().saturating_add(1),
        };
        let wait = Duration::from_millis(500)
            .saturating_mul(1 << (attempt.clamp(1, 10) - 1))
            .min(self.longest_wait);
        Phase::Down {
            retry_at: Instant::now() + wait,
            attempt,
        }
    }

    fn change(&mut self, phase: Phase<S>) {
        if let Phase::Open(open) = std::mem::replace(&mut self.phase, phase) {
            open.socket.close();
        }
    }

    /// Drops the current socket. A connected replacement takes over, and
    /// otherwise the next attempt waits.
    pub fn lose(&mut self, cause: &'static str) {
        if let Some(open) = self.open() {
            let millis = |time: Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
            // Together these tell a socket that never spoke from one that went
            // quiet and one that died mid-conversation.
            tracing::info!(
                target: "link",
                peer = S::PEER.name(),
                cause,
                attempt = open.attempt,
                up_ms = millis(open.since.elapsed()),
                quiet_ms = millis(open.last_message.elapsed()),
                messages = open.messages,
                "disconnected"
            );
        }
        let next = match self.spare.take() {
            Some(Spare::Open(mut spare)) => {
                spare.attempt = self.attempt();
                Phase::Open(spare)
            }
            spare => {
                self.spare = spare;
                self.waiting()
            }
        };
        self.change(next);
    }

    /// Closes the socket or abandons the attempt. The next one is due as soon
    /// as the socket is wanted again.
    pub fn shut(&mut self) {
        self.drop_spare("not wanted any more");
        self.change(Phase::Down {
            retry_at: Instant::now(),
            attempt: 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Quiet;

    impl Session for Quiet {
        const PEER: Peer = Peer::Bttv;
        const PING: Option<Ping> = Some(Ping::Frame);
        const WELCOME: Option<Duration> = Some(Duration::from_secs(10));

        fn patience(&self) -> Duration {
            Duration::from_secs(90)
        }
    }

    fn link() -> Link<Quiet> {
        Link::new(Duration::from_secs(15))
    }

    fn begin(link: &mut Link<Quiet>, now: Instant) -> Option<Generation> {
        match link.step(true, now) {
            Step::Connect(generation) => Some(generation),
            _ => None,
        }
    }

    #[test]
    fn failed_attempts_wait_longer_up_to_the_limit() {
        let mut link = link();
        let mut waits = Vec::new();
        for _ in 0..7 {
            let due = link.deadline().expect("down");
            let generation = begin(&mut link, due).expect("due");
            assert_eq!(link.step(true, due), Step::Wait, "one attempt at a time");
            let before = Instant::now();
            assert_eq!(link.land(generation, None, Quiet), Landed::Failed);
            waits.push((link.deadline().expect("down") - before).as_secs());
        }
        assert_eq!(waits, [0, 1, 2, 4, 8, 15, 15]);
    }

    #[test]
    fn a_superseded_attempt_changes_nothing() {
        let mut link = link();
        let old = begin(&mut link, Instant::now()).expect("due");
        link.shut();
        let new = begin(&mut link, Instant::now()).expect("due again");
        assert_eq!(link.land(old, None, Quiet), Landed::Stale);
        assert!(link.is_connecting(), "the new attempt still runs");
        assert_eq!(link.land(new, None, Quiet), Landed::Failed);
        assert!(link.is_down());
    }

    /// One lost attempt used to keep chat off until the daemon restarted.
    #[test]
    fn an_attempt_that_never_lands_is_given_up() {
        let mut link = link();
        let start = Instant::now();
        let lost = begin(&mut link, start).expect("due");
        let limit = link.deadline().expect("the attempt has a deadline");
        assert_eq!(limit, start + CONNECT_TIMEOUT);
        let early = limit.checked_sub(Duration::from_millis(1)).expect("later");
        assert_eq!(link.step(true, early), Step::Wait, "it still has time");
        // The wait after it runs on the real clock, so it is over by `limit`.
        let new = begin(&mut link, limit).expect("the next attempt");
        assert_eq!(link.land(lost, None, Quiet), Landed::Stale);
        assert_eq!(link.land(new, None, Quiet), Landed::Failed);
    }

    #[cfg(not(miri))]
    mod sockets {
        use compio::net::TcpStream;

        use super::*;
        use crate::http::ws::test_loopback;

        async fn opened() -> (Link<Quiet>, TcpStream) {
            let mut link = link();
            let generation = begin(&mut link, Instant::now()).expect("due");
            let (socket, server) = test_loopback().await;
            let landed = link.land(generation, Some(Box::new(socket)), Quiet);
            assert_eq!(landed, Landed::Current);
            (link, server)
        }

        async fn spare(link: &mut Link<Quiet>) -> (Landed, TcpStream) {
            let generation = link.begin_spare().expect("no replacement yet");
            assert_eq!(link.begin_spare(), None, "one at a time");
            let (socket, server) = test_loopback().await;
            let landed = link.land(generation, Some(Box::new(socket)), Quiet);
            (landed, server)
        }

        #[compio::test]
        async fn a_socket_must_be_welcomed_and_then_answer() {
            let (mut link, _server) = opened().await;
            let limit = link.deadline().expect("a welcome is owed");
            let early = limit.checked_sub(Duration::from_millis(1)).expect("later");
            assert_eq!(link.step(true, early), Step::Wait);

            link.welcome(Side::Current);
            assert_eq!(link.step(true, limit), Step::Ready);
            let ping = link.deadline().expect("the silence is watched");
            assert_eq!(link.step(true, ping), Step::Ready);
            let dead = link.deadline().expect("an answer is owed");
            assert_eq!(dead - ping, Duration::from_secs(30));
            assert_eq!(link.step(true, dead), Step::Lost);
            assert!(link.is_down());
        }

        #[compio::test]
        async fn a_welcomed_replacement_takes_over() {
            let (mut link, _old) = opened().await;
            link.welcome(Side::Current);
            let (landed, _new) = spare(&mut link).await;
            assert_eq!(landed, Landed::Spare);
            assert!(
                link.side_mut(Side::Spare)
                    .is_some_and(|open| !open.welcomed)
            );

            assert!(
                link.welcome(Side::Spare).is_some(),
                "the old one is left over"
            );
            assert!(link.welcomed());
            assert!(link.side_mut(Side::Spare).is_none());
        }

        #[compio::test]
        async fn a_replacement_fills_in_for_a_lost_socket() {
            let (mut link, _old) = opened().await;
            let (_, _new) = spare(&mut link).await;
            link.lose("test");
            assert!(link.open().is_some(), "no gap");
            assert!(!link.welcomed(), "its welcome is still owed");

            // One that is still connecting is the next attempt.
            let generation = link.begin_spare().expect("none yet");
            link.lose("test");
            assert_eq!(link.step(true, Instant::now() + STABLE_UP / 2), Step::Wait);
            let (socket, _newer) = test_loopback().await;
            let landed = link.land(generation, Some(Box::new(socket)), Quiet);
            assert_eq!(landed, Landed::Current);
        }

        #[compio::test]
        async fn a_replacement_without_a_welcome_is_dropped() {
            let (mut link, _old) = opened().await;
            link.welcome(Side::Current);
            let (_, _new) = spare(&mut link).await;
            let limit = link.deadline().expect("the replacement's welcome");
            assert_eq!(link.step(true, limit), Step::Ready);
            assert!(link.side_mut(Side::Spare).is_none());
            assert!(link.welcomed(), "the current one goes on");
        }
    }
}
