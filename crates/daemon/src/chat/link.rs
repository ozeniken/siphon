//! The life of one chat socket: down until its next attempt, connecting, then
//! open. Twitch IRC, the 7TV `EventAPI` and BTTV's live updates each own one,
//! with their protocol's own state in `T`.

use std::time::Duration;
use std::time::Instant;

use crate::constants::CHAT_CONNECT_TIMEOUT as CONNECT_TIMEOUT;
use crate::constants::HERMES_STABLE_UP as STABLE_UP;
use crate::http::ws::WsStream;
use crate::utils::Generation;

enum Phase<T> {
    Down { retry_at: Instant, attempt: u32 },
    Connecting { since: Instant, attempt: u32 },
    Open(Box<Open<T>>),
}

/// One live socket.
pub struct Open<T> {
    pub socket: WsStream,
    /// The backoff attempt that produced this socket.
    pub attempt: u32,
    pub since: Instant,
    /// When the last ping of ours went out.
    pinged_at: Option<Instant>,
    pub state: T,
}

impl<T> Open<T> {
    /// How long it then has before the connection counts as dead.
    const ANSWER_WAIT: Duration = Duration::from_secs(30);
    /// Silence after which the peer is asked for an answer.
    const QUIET: Duration = Duration::from_secs(60);

    fn quiet_at(&self) -> Instant {
        self.socket.last_received() + Self::QUIET
    }

    fn asked(&self) -> bool {
        self.pinged_at
            .is_some_and(|at| at > self.socket.last_received())
    }

    /// Whether the peer left a ping unanswered.
    pub fn dead(&self, now: Instant) -> bool {
        now >= self.quiet_at() + Self::ANSWER_WAIT
    }

    /// Whether to ping now, noting that it is done.
    pub fn take_ping(&mut self, now: Instant) -> bool {
        let due = !self.asked() && now >= self.quiet_at();
        if due {
            self.pinged_at = Some(now);
        }
        due
    }

    /// The next moment the silence needs a look: to ping, or to give up.
    pub fn check_at(&self) -> Instant {
        if self.asked() {
            self.quiet_at() + Self::ANSWER_WAIT
        } else {
            self.quiet_at()
        }
    }
}

pub struct Link<T> {
    phase: Phase<T>,
    /// Bumped per attempt, so a superseded one is told apart when it lands.
    epoch: Generation,
    longest_wait: Duration,
}

impl<T> Link<T> {
    pub fn new(longest_wait: Duration) -> Self {
        Self {
            phase: Phase::Down {
                retry_at: Instant::now(),
                attempt: 0,
            },
            epoch: Generation::default(),
            longest_wait,
        }
    }

    pub fn open(&self) -> Option<&Open<T>> {
        match &self.phase {
            Phase::Open(open) => Some(open),
            Phase::Down { .. } | Phase::Connecting { .. } => None,
        }
    }

    pub fn open_mut(&mut self) -> Option<&mut Open<T>> {
        match &mut self.phase {
            Phase::Open(open) => Some(open),
            Phase::Down { .. } | Phase::Connecting { .. } => None,
        }
    }

    pub fn socket_mut(&mut self) -> Option<&mut WsStream> {
        self.open_mut().map(|open| &mut open.socket)
    }

    /// When [`Self::begin`] next has something to do, while there is no socket.
    pub fn retry_at(&self) -> Option<Instant> {
        match &self.phase {
            Phase::Down { retry_at, .. } => Some(*retry_at),
            Phase::Connecting { since, .. } => Some(*since + CONNECT_TIMEOUT),
            Phase::Open(_) => None,
        }
    }

    /// Moves to connecting when an attempt is due. The caller connects and
    /// hands the outcome back to [`Self::land`] with this generation. An
    /// attempt that never came back is given up here, or it would block every
    /// later one.
    pub fn begin(&mut self, now: Instant) -> Option<Generation> {
        if let Phase::Connecting { since, .. } = self.phase
            && now >= since + CONNECT_TIMEOUT
        {
            tracing::info!(target: "chat", "a connect attempt never finished; trying again");
            self.back_off();
        }
        let Phase::Down { retry_at, attempt } = self.phase else {
            return None;
        };
        if now < retry_at {
            return None;
        }
        self.phase = Phase::Connecting {
            since: now,
            attempt,
        };
        Some(self.epoch.bump())
    }

    /// Adopts a finished attempt, or backs off when it failed. `None` as well
    /// when the attempt was superseded.
    pub fn land(
        &mut self,
        generation: Generation,
        socket: Option<Box<WsStream>>,
        state: T,
    ) -> Option<&Open<T>> {
        let Phase::Connecting { attempt, .. } = self.phase else {
            return None;
        };
        if self.epoch != generation {
            return None;
        }
        let Some(socket) = socket else {
            self.back_off();
            return None;
        };
        self.phase = Phase::Open(Box::new(Open {
            socket: *socket,
            attempt,
            since: Instant::now(),
            pinged_at: None,
            state,
        }));
        self.open()
    }

    fn back_off(&mut self) {
        let attempt = match &self.phase {
            // A connection that stayed up is not a flapping one, so its loss
            // starts from the floor again.
            Phase::Open(open) if open.since.elapsed() >= STABLE_UP => 1,
            Phase::Open(open) => open.attempt.saturating_add(1),
            Phase::Down { attempt, .. } | Phase::Connecting { attempt, .. } => {
                attempt.saturating_add(1)
            }
        };
        self.phase = Phase::Down {
            retry_at: Instant::now() + self.delay(attempt),
            attempt,
        };
    }

    fn delay(&self, attempt: u32) -> Duration {
        Duration::from_millis(500)
            .saturating_mul(1 << (attempt.clamp(1, 10) - 1))
            .min(self.longest_wait)
    }

    /// Closes the socket and waits before the next attempt.
    pub async fn drop_and_retry(&mut self) {
        if let Some(socket) = self.socket_mut() {
            let _ = socket.close(1000, "").await;
        }
        self.back_off();
    }

    /// Closes the socket or abandons the attempt. The next one is due as soon
    /// as the socket is wanted again.
    pub async fn shut(&mut self) {
        if let Some(socket) = self.socket_mut() {
            let _ = socket.close(1000, "").await;
        }
        self.phase = Phase::Down {
            retry_at: Instant::now(),
            attempt: 0,
        };
    }

    pub const fn is_down(&self) -> bool {
        matches!(self.phase, Phase::Down { .. })
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::*;

    #[test]
    fn failed_attempts_wait_longer_up_to_the_limit() {
        let mut link: Link<()> = Link::new(Duration::from_secs(15));
        let mut waits = Vec::new();
        for _ in 0..7 {
            let due = link.retry_at().expect("down");
            let generation = link.begin(due).expect("due");
            assert!(link.begin(due).is_none(), "one attempt at a time");
            let before = Instant::now();
            assert!(link.land(generation, None, ()).is_none());
            waits.push((link.retry_at().expect("down") - before).as_secs());
        }
        assert_eq!(waits, [0, 1, 2, 4, 8, 15, 15]);
    }

    #[test]
    fn a_superseded_attempt_changes_nothing() {
        let mut link: Link<()> = Link::new(Duration::from_secs(15));
        let old = link.begin(Instant::now()).expect("due");
        link.shut().now_or_never().expect("no socket to close");
        let new = link.begin(Instant::now()).expect("due again");
        link.land(old, None, ());
        assert!(!link.is_down(), "the new attempt still runs");
        link.land(new, None, ());
        assert!(link.is_down());
    }

    /// One lost attempt used to keep chat off until the daemon restarted.
    #[test]
    fn an_attempt_that_never_lands_is_given_up() {
        let mut link: Link<()> = Link::new(Duration::from_secs(15));
        let start = Instant::now();
        let lost = link.begin(start).expect("due");
        let limit = link.retry_at().expect("the attempt has a deadline");
        assert_eq!(limit, start + CONNECT_TIMEOUT);
        let early = limit.checked_sub(Duration::from_millis(1)).expect("later");
        assert!(link.begin(early).is_none(), "it still has time");
        // The wait after it runs on the real clock, so it is over by `limit`.
        let new = link.begin(limit).expect("the next attempt");
        link.land(lost, None, ());
        assert!(!link.is_down(), "the lost one no longer counts");
        link.land(new, None, ());
        assert!(link.is_down());
    }
}
