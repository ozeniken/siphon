//! The admin connections: letting them in, pairing, and reading and writing their
//! frames.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Instant;

use futures_util::stream::FuturesUnordered;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::ServerMessage;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::quic;
use siphon_shared::riffle::quic::PairingWindow;
use siphon_shared::riffle::quic::Peers;
use siphon_shared::riffle::quic::SharedTrust;
use siphon_shared::riffle::quic::Trust;
use tracing::info;
use tracing::warn;

use super::App;
use super::Event;
use super::Op;
use super::jobs::JobDone;
use super::requests::Asker;
use crate::riffle;

pub(super) fn accept_op(queue: &kanal::AsyncReceiver<riffle::AdminStream>) -> Op {
    let queue = queue.clone();
    Box::pin(async move { Event::Conn(riffle::accept(&queue).await) })
}

fn read_op(conn: usize, (reader, buf): (riffle::AdminReader, Vec<u8>)) -> Op {
    Box::pin(async move { Event::Conn(riffle::read(conn, reader, buf).await) })
}

fn write_op(conn: usize, writer: riffle::AdminWriter, buf: Vec<u8>) -> Op {
    Box::pin(async move { Event::Conn(riffle::write(conn, writer, buf).await) })
}

/// The open admin connections, by an id that is never used twice: an operation
/// of a closed connection can still be in flight, and its result must not land
/// on a connection that came later.
pub(super) type Conns = BTreeMap<usize, riffle::Conn>;

/// What the loop keeps to serve the connections.
#[derive(Default)]
pub(super) struct Serving {
    /// The id the next connection gets. See [`Conns`].
    next_id: usize,
    /// One encoded frame reused for every connection.
    frame: Vec<u8>,
    /// Set when a pipe connection's media sender has queued frames. The loop is
    /// the only writer of a connection's out buffer, so this is what arms the
    /// next write instead of leaving a picture to arrive at the next tick.
    pub(super) media_wake: Rc<crate::media::lane::PipeSignal>,
}

/// Whether an accepted connection may still be served, and the record of when
/// its key was last seen.
///
/// The listener checked the key at the handshake, but the client decides how
/// long after that it opens its stream, and the key may be revoked by then.
async fn still_trusted(trust: &Trust, peer: &quic::Pin) -> bool {
    let mut peers = match Peers::load_async(trust.peers()).await {
        Ok(peers) => peers,
        Err(error) => {
            warn!(target: "rpc", %error, "quic: refusing a client, peers.json is unreadable");
            return false;
        }
    };
    if !peers.allows(peer) {
        return false;
    }
    if let Err(error) = peers.touch_async(peer).await {
        warn!(target: "rpc", %error, "quic: could not record when a peer last connected");
    }
    true
}

/// Writes a client's key to `peers.json` if an operator approved its code, and
/// closes the pairing window. See [`App::confirm_pairing`].
pub(super) async fn pair(
    trust: &Trust,
    shared: &SharedTrust,
    sas: &quic::Sas,
    spki: &quic::Pin,
    name: &str,
) -> bool {
    let Some(pairing) = PairingWindow::read_async(trust.pairing()).await else {
        warn!(target: "rpc", "quic: no pairing window is open");
        return false;
    };
    if !pairing.is_open() {
        warn!(target: "rpc", "quic: the pairing window has expired");
        return false;
    }
    if !pairing.approved(sas, spki) {
        warn!(target: "rpc", "quic: the pairing code was not approved by an operator");
        return false;
    }
    let mut peers = match Peers::load_async(trust.peers()).await {
        Ok(peers) => peers,
        Err(error) => {
            warn!(target: "rpc", %error, "quic: could not read peers.json to pair a client");
            return false;
        }
    };
    if let Err(error) = peers.add_async(name, spki).await {
        warn!(target: "rpc", %error, "quic: could not write peers.json");
        return false;
    }
    info!(target: "rpc", %name, %spki, "quic: paired a new client");
    // The window has done its job: nothing else may be admitted with an unknown
    // key.
    if let Err(error) = PairingWindow::close_async(trust.pairing()).await {
        warn!(target: "rpc", %error, "quic: could not close the pairing window");
    }
    // Publish both changes now rather than at the next refresh: the new key is
    // allowed from here on, and the closed window must stop admitting unknown
    // ones immediately.
    if let Err(error) = trust.refresh(shared).await {
        warn!(target: "rpc", %error, "quic: could not refresh the trust snapshot");
    }
    true
}

impl App {
    pub(super) fn handle_conn(
        &mut self,
        event: riffle::ConnEvent,
        conns: &mut Conns,
        ops: &FuturesUnordered<Op>,
    ) {
        match event {
            riffle::ConnEvent::Accepted(Ok(stream)) => {
                ops.push(accept_op(&self.accept));
                if let (Some(peer), Some(trust)) = (stream.peer, self.trust_state.trust.clone()) {
                    self.trust_state.files.spawn(&self.jobs_tx, async move {
                        let trusted = still_trusted(&trust, &peer).await;
                        JobDone::PeerChecked(Box::new(stream), trusted)
                    });
                } else {
                    self.admit(stream, conns, ops);
                }
            }
            // The listener is gone; do not re-arm into a spin.
            riffle::ConnEvent::Accepted(Err(_)) => {}
            riffle::ConnEvent::Read {
                conn: id,
                result,
                mut buf,
                reader,
            } => {
                match result {
                    Ok(0) | Err(_) => {
                        self.close_conn(conns, id);
                        return;
                    }
                    Ok(read) => {
                        let Some(conn) = conns.get_mut(&id) else {
                            return;
                        };
                        if !conn.is_rejected() {
                            conn.decoder.push(&buf[..read]);
                        }
                        // The read half and its buffer are back for the next
                        // read.
                        buf.clear();
                        conn.read_buf = buf;
                        conn.reader = Some(reader);
                    }
                }
                self.serve_conn(id, conns, ops);
            }
            riffle::ConnEvent::Write {
                conn: id,
                result,
                mut buf,
                writer,
            } => {
                let Some(conn) = conns.get_mut(&id) else {
                    return;
                };
                conn.writer = riffle::Writer::Idle(writer);
                if result.is_err() {
                    self.close_conn(conns, id);
                    return;
                }
                // `write_all` hands the buffer back untouched. It is the
                // *spare*, never `out`: bytes queued while the write was in
                // flight are still there and must not be replaced.
                buf.clear();
                conn.spare = buf;
                // Requests may have waited for this write to make room.
                self.serve_conn(id, conns, ops);
            }
        }
    }

    /// Starts serving a connection.
    pub(super) fn admit(
        &mut self,
        stream: riffle::AdminStream,
        conns: &mut Conns,
        ops: &FuturesUnordered<Op>,
    ) {
        let mut conn = riffle::Conn::new(stream);
        let id = self.serving.next_id;
        self.serving.next_id += 1;
        if let Some(read) = conn.take_reader() {
            ops.push(read_op(id, read));
        }
        conns.insert(id, conn);
    }

    /// Answers what one connection has sent, then arms its next read.
    fn serve_conn(&mut self, id: usize, conns: &mut Conns, ops: &FuturesUnordered<Op>) {
        self.handle_frames(id, conns);
        if let Some(read) = conns.get_mut(&id).and_then(riffle::Conn::take_reader) {
            ops.push(read_op(id, read));
        }
    }

    /// Drops one connection and releases every pipeline its lanes claimed.
    ///
    /// Lanes are per connection, so a UI that goes away must not leave a
    /// watch-only runtime running: the claim is the only thing keeping it up.
    pub(super) fn close_conn(&mut self, conns: &mut Conns, id: usize) {
        let Some(mut conn) = conns.remove(&id) else {
            return;
        };
        conn.hang_up();
        // The connection's desired chat rooms go with it.
        self.chat_conn_closed(id);
        self.visits_closed(id);
        // The pair of `rpc: client connected`: without it a log cannot say
        // whether a UI that stopped updating went away or was dropped here.
        info!("rpc: client disconnected");
        // Collect first: stopping a producer mutates the connection while the
        // lane set is borrowed.
        let keys: Vec<StreamKey> = conn.lanes.iter().cloned().collect();
        for key in &keys {
            self.release_lane(&mut conn, key);
        }
        for (key, work) in conn.lane_work.drain() {
            if work.claimed {
                self.registry.detach(&key);
            }
        }
    }

    /// Decodes and answers every complete frame already buffered.
    ///
    /// Stops early when the client has too many answers waiting; the write that
    /// makes room picks it up again.
    fn handle_frames(&mut self, id: usize, conns: &mut Conns) {
        let mut close = false;
        loop {
            let Some(conn) = conns.get_mut(&id) else {
                return;
            };
            if conn.is_rejected() || !conn.has_room() {
                break;
            }
            let frame = match conn.decoder.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(_) => {
                    close = true;
                    break;
                }
            };
            // Media is the daemon's direction. A client that sends a class-1
            // frame is not speaking this protocol, and the frame is not a
            // message to guess at.
            if frame.class() != siphon_shared::riffle::FrameClass::Control {
                warn!(target: "rpc", class = %frame.class(), "rpc: a client sent a media frame");
                close = true;
                break;
            }
            match siphon_shared::riffle::codec::decode::<siphon_shared::riffle::ClientMessage>(
                frame.payload(),
            ) {
                // Sent instead of `Hello`, and only on a provisional connection.
                Ok(siphon_shared::riffle::ClientMessage::PairConfirm { sas, name }) => {
                    if !self.confirm_pairing(id, conn, sas, name) {
                        close = true;
                        break;
                    }
                }
                // A provisional connection may send that one message and
                // nothing else; the daemon serves it no state until the code
                // matches.
                Ok(_) if conn.provisional().is_some() => {
                    warn!(target: "rpc", "quic: a provisional connection sent something else");
                    close = true;
                    break;
                }
                Ok(siphon_shared::riffle::ClientMessage::Hello {
                    magic,
                    protocol,
                    app_version,
                }) => {
                    if magic != siphon_shared::riffle::MAGIC
                        || protocol != siphon_shared::riffle::PROTOCOL_VERSION
                    {
                        let reason = format!(
                            "protocol {protocol} (backend speaks {})",
                            siphon_shared::riffle::PROTOCOL_VERSION
                        );
                        warn!(%app_version, %reason, "rpc: turned a client away");
                        close = !conn.reject(reason);
                        break;
                    }
                    info!(%app_version, "rpc: client connected");
                    if !self.welcome(conn) {
                        close = true;
                        break;
                    }
                }
                Ok(siphon_shared::riffle::ClientMessage::Request { .. }) if !conn.is_ready() => {
                    warn!(target: "rpc", "rpc: a client sent a request before its hello");
                    close = true;
                    break;
                }
                Ok(siphon_shared::riffle::ClientMessage::Request {
                    id: request_id,
                    request,
                }) => {
                    // The request handler owns the connection it arrived on:
                    // lanes are per connection, and a lane update must be
                    // written to that connection's queue rather than broadcast.
                    let asker = Asker {
                        conn: id,
                        request: request_id,
                    };
                    let answer = self.handle_request(request, conn, asker);
                    // Answered when the work it waits for is done.
                    let Some(result) = answer.transpose() else {
                        continue;
                    };
                    if !conn.push(&ServerMessage::Response {
                        id: request_id,
                        result,
                    }) {
                        close = true;
                        break;
                    }
                }
                Err(_) => {
                    close = true;
                    break;
                }
            }
        }
        if close {
            self.close_conn(conns, id);
        }
    }

    /// Queues the welcome and the snapshot, after which the connection is
    /// served. `false` closes it.
    fn welcome(&self, conn: &mut riffle::Conn) -> bool {
        let snapshot = self.snapshot(&conn.lanes);
        let queued = conn.push(&ServerMessage::Welcome {
            protocol: siphon_shared::riffle::PROTOCOL_VERSION,
            server_version: siphon_shared::build::version_with_commit(),
        }) && conn.push(&ServerMessage::Snapshot(Box::new(snapshot)));
        if queued {
            conn.mark_ready();
        }
        queued
    }

    /// Looks at one `PairConfirm`; [`Self::complete_pairing`] answers it. `false`
    /// closes the connection.
    ///
    /// Three things must hold: the connection is provisional, the code repeats
    /// the one the daemon derived for this handshake, and the operator approved
    /// that code with `siphon-daemon pair`. The code is what rules out a man in
    /// the middle; the approval is what rules out a client the operator never
    /// looked at. Only then is the key written to `peers.json`, and the
    /// connection becomes an ordinary one.
    ///
    /// The files are read and written in a job, so the client has to wait: until
    /// it is answered it may send nothing else.
    fn confirm_pairing(
        &mut self,
        id: usize,
        conn: &mut riffle::Conn,
        sas: quic::Sas,
        name: String,
    ) -> bool {
        let Some(provisional) = conn.provisional() else {
            warn!(target: "rpc", "rpc: PairConfirm on a connection that was not pairing");
            return false;
        };
        if sas != provisional.sas {
            warn!(target: "rpc", "quic: the pairing code did not match");
            return false;
        }
        if conn.confirming {
            warn!(target: "rpc", "quic: a client sent its pairing code twice");
            return false;
        }
        let Some(trust) = self.trust_state.trust.clone() else {
            warn!(target: "rpc", "quic: pairing is not configured on this daemon");
            return false;
        };
        let spki = provisional.spki;
        conn.confirming = true;
        let shared = self.trust_state.shared.clone();
        self.trust_state.files.spawn(&self.jobs_tx, async move {
            let paired = pair(&trust, &shared, &sas, &spki, &name).await;
            JobDone::Paired(id, paired.then_some(spki))
        });
        true
    }

    /// Serves the client whose pairing was just written down, or drops the one
    /// that was refused.
    pub(super) fn complete_pairing(
        &self,
        conns: &mut Conns,
        id: usize,
        paired: Option<quic::Pin>,
    ) -> bool {
        let Some(conn) = conns.get_mut(&id) else {
            return true;
        };
        let Some(spki) = paired else {
            return false;
        };
        conn.confirming = false;
        conn.clear_provisional();
        conn.peer = Some(spki);
        self.welcome(conn)
    }

    /// Drops connections whose time ran out: a pairing attempt whose window has
    /// ended, or a rejected client that did not hang up.
    pub(super) fn expire_conns(&mut self, conns: &mut Conns) {
        let now = Instant::now();
        let expired: Vec<usize> = conns
            .iter()
            .filter(|(_, conn)| conn.expires_in(now).is_some_and(|left| left.is_zero()))
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            info!(target: "rpc", "rpc: a connection never finished its handshake");
            self.close_conn(conns, id);
        }
    }

    /// Drops the connections of clients that are no longer in `peers.json`.
    pub(super) fn drop_revoked(&mut self, conns: &mut Conns) {
        let revoked: Vec<usize> = conns
            .iter()
            .filter(|(_, conn)| {
                conn.peer
                    .is_some_and(|peer| !self.trust_state.shared.allows(&peer))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in revoked {
            info!(target: "rpc", "quic: a connected client was revoked");
            self.close_conn(conns, id);
        }
    }

    /// Encodes each queued update once and hands the bytes to every connection.
    pub(super) fn flush_bus(&mut self, conns: &mut Conns, ops: &FuturesUnordered<Op>) {
        let mut overflowed: Vec<usize> = Vec::new();
        for broadcast in self.bus.take_pending() {
            self.serving.frame.clear();
            if siphon_shared::riffle::codec::encode(
                &ServerMessage::Update(broadcast.update),
                &mut self.serving.frame,
            )
            .is_err()
            {
                continue;
            }
            for conn in conns.values_mut() {
                if conn.is_ready() {
                    conn.out.borrow_mut().extend_from_slice(&self.serving.frame);
                }
            }
        }
        for (&id, conn) in conns.iter_mut() {
            let out_len = conn.out.borrow().len();
            if out_len > riffle::MAX_OUT {
                // Closed after this loop: `close_conn` needs all of `conns`, and
                // this loop holds one connection at a time.
                overflowed.push(id);
                continue;
            }
            if out_len > 0
                && let Some(writer) = conn.take_writer()
            {
                std::mem::swap(&mut *conn.out.borrow_mut(), &mut conn.spare);
                let buf = std::mem::take(&mut conn.spare);
                // The out buffer is empty again, so a pipe lane that stopped for
                // room may fill it. The write below carries what was there.
                conn.resume_media();
                ops.push(write_op(id, writer, buf));
            }
        }
        for id in overflowed {
            self.close_conn(conns, id);
        }
    }

    /// Sends what a request waited for, unless its client is gone.
    pub(super) fn answer(
        &mut self,
        conns: &mut Conns,
        asker: Asker,
        result: Result<Response, RpcError>,
    ) {
        let answer = ServerMessage::Response {
            id: asker.request,
            result,
        };
        if conns
            .get_mut(&asker.conn)
            .is_some_and(|conn| !conn.push(&answer))
        {
            self.close_conn(conns, asker.conn);
        }
    }

    /// Re-reads `peers.json` and `pairing.json` into the verifier's snapshot.
    ///
    /// The verifier cannot read a file — rustls calls it synchronously on this
    /// thread — so this tick is what makes the files live: an operator's edit to
    /// `peers.json` takes effect within a second, and revoking a device no
    /// longer needs a restart. `compio::fs`, never `std::fs`: this is the
    /// reactor.
    ///
    /// A file that does not parse keeps the previous snapshot. An edit in
    /// progress must not revoke every client, and a malformed allowlist is
    /// already an error at startup, where the operator is looking.
    pub(crate) fn refresh_trust(&mut self) {
        // The tick can be much faster than a second (a live connection's
        // keepalive and telemetry deadlines are shorter), so the snapshot has
        // its own due time rather than being re-read on every deadline.
        let due = |at: &mut Instant| Instant::now() >= *at;
        let Some(trust) = self.trust_state.trust.clone() else {
            return;
        };
        // The end of the read sets the next one.
        if self.trust_state.refresh_at.take_if(due).is_none() {
            return;
        }
        let shared = self.trust_state.shared.clone();
        self.trust_state.files.spawn(&self.jobs_tx, async move {
            JobDone::TrustRefreshed(trust.refresh(&shared).await)
        });
    }
}
