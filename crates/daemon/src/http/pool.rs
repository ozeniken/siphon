use std::collections::VecDeque;
use std::time::Instant;

use crate::constants::POOL_IDLE_AGE;
use crate::constants::POOL_MAX_IDLE;
use crate::constants::POOL_MAX_IDLE_PER_HOST;
use crate::http::transport::Conn;

/// Key a connection is pooled under. TLS and plaintext to the same host must never
/// share a socket.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PoolKey {
    pub tls: bool,
    pub host: String,
    pub port: u16,
}

struct Idle {
    key: PoolKey,
    conn: Conn,
    since: Instant,
}

/// Idle keep-alive connections.
///
/// Sized from the transport probe: a live prefetch owns one connection for its
/// whole body (~2 s), 2 covers the overlap with catch-up, and the manifest origin
/// gets its own key so it never competes with segment sockets.
#[derive(Default)]
pub struct Pool {
    idle: VecDeque<Idle>,
}

impl Pool {
    /// Take the most recently returned idle connection for `key`.
    pub fn take(&mut self, key: &PoolKey) -> Option<Conn> {
        self.prune();
        let position = self.idle.iter().rposition(|idle| &idle.key == key)?;
        self.idle.remove(position).map(|idle| idle.conn)
    }

    /// Return a connection to the pool. Callers must only do this for a body that
    /// ended cleanly on a connection the server did not ask to close.
    ///
    /// A full host, then a full pool, gives up its oldest connection: that is the
    /// one the server is closest to closing, and `take` would reach it last.
    pub fn put(&mut self, key: PoolKey, conn: Conn) {
        self.prune();
        if self.idle.iter().filter(|idle| idle.key == key).count() >= POOL_MAX_IDLE_PER_HOST
            && let Some(oldest) = self.idle.iter().position(|idle| idle.key == key)
        {
            self.idle.remove(oldest);
        }
        if self.idle.len() >= POOL_MAX_IDLE {
            self.idle.pop_front();
        }
        self.idle.push_back(Idle {
            key,
            conn,
            since: Instant::now(),
        });
    }

    fn prune(&mut self) {
        let now = Instant::now();
        self.idle
            .retain(|idle| now.duration_since(idle.since) < POOL_IDLE_AGE);
    }
}
