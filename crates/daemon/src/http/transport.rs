use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use compio::buf::BufResult;
use compio::io::AsyncRead;
use compio::io::AsyncWriteExt;
use compio::net::TcpStream;
use compio::net::ToSocketAddrsAsync;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use rustls::ClientConfig;

use crate::constants::CONNECT_STAGGER;
use crate::constants::CONNECT_TIMEOUT;
use crate::constants::IO_TIMEOUT;
use crate::constants::READ_BUFFER;
use crate::http::error::Error;
use crate::http::pool::PoolKey;
use crate::http::timeout;
use crate::http::tls::TlsConn;

/// Bytes already received and not yet handed to the caller.
#[derive(Default)]
pub struct Carry {
    pub(crate) data: Vec<u8>,
    pub(crate) off: usize,
}

impl Carry {
    pub fn serve(&mut self, dst: &mut [u8]) -> usize {
        let pending = self.pending();
        let take = pending.len().min(dst.len());
        dst[..take].copy_from_slice(&pending[..take]);
        self.consume(take);
        take
    }

    /// What is left to hand out.
    pub fn pending(&self) -> &[u8] {
        &self.data[self.off..]
    }

    /// Drops `len` pending bytes, and rewinds once nothing is left.
    pub fn consume(&mut self, len: usize) {
        self.off += len;
        if self.off == self.data.len() {
            self.data.clear();
            self.off = 0;
        }
    }
}

type SocketOp = Pin<Box<dyn Future<Output = BufResult<usize, Vec<u8>>>>>;

/// The raw TCP socket under both kinds of connection.
///
/// Its reads and writes are owned by the socket, not by the future that waits
/// for them. Dropping that future only stops the waiting: the next call picks
/// the same operation up again. The event loop drops a WebSocket read whenever
/// another branch wins, and a completion operation dropped in flight takes the
/// bytes it already received with it, which under TLS breaks the record stream.
pub struct Socket {
    stream: TcpStream,
    read: Option<SocketOp>,
    /// Reused staging buffer for the next read.
    read_buf: Vec<u8>,
    /// The write in flight, and when the peer has to have taken it.
    write: Option<(SocketOp, Instant)>,
    /// Bytes accepted by [`Self::queue`] that no write covers yet.
    queued: Vec<u8>,
    /// Per-read deadline. `None` waits indefinitely, which is what a WebSocket
    /// needs: its peer may legitimately stay silent for the whole keepalive
    /// interval. Writes always keep `IO_TIMEOUT`.
    read_timeout: Option<Duration>,
}

impl Socket {
    pub const fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            read: None,
            read_buf: Vec::new(),
            write: None,
            queued: Vec::new(),
            read_timeout: Some(IO_TIMEOUT),
        }
    }

    /// Appends the next bytes the peer sent to `out`. `Ok(0)` is EOF.
    pub async fn read(&mut self, out: &mut Vec<u8>) -> Result<usize, Error> {
        let read = self.read.get_or_insert_with(|| {
            let mut stream = self.stream.clone();
            let mut buf = std::mem::take(&mut self.read_buf);
            buf.clear();
            // A completion read learns its capacity from the buffer, and a fresh
            // `Vec` has none: reserve before handing it over.
            buf.reserve(READ_BUFFER);
            Box::pin(async move { stream.read(buf).await })
        });
        let BufResult(result, buf) = match self.read_timeout {
            Some(limit) => timeout(limit, read).await?,
            None => read.await,
        };
        self.read = None;
        self.read_buf = buf;
        let len = result?;
        out.extend_from_slice(&self.read_buf[..len]);
        Ok(len)
    }

    /// Accepts bytes for sending without waiting; [`Self::flush`] sends them.
    pub fn queue(&mut self, data: &[u8]) {
        self.queued.extend_from_slice(data);
    }

    /// Sends everything queued, first finishing a write an earlier call left.
    pub async fn flush(&mut self) -> Result<(), Error> {
        loop {
            if self.write.is_none() {
                if self.queued.is_empty() {
                    return Ok(());
                }
                let mut stream = self.stream.clone();
                let data = std::mem::take(&mut self.queued);
                let write = Box::pin(async move {
                    let len = data.len();
                    let BufResult(result, data) = stream.write_all(data).await;
                    BufResult(result.map(|()| len), data)
                });
                self.write = Some((write, Instant::now() + IO_TIMEOUT));
            }
            let Some((write, due)) = &mut self.write else {
                return Ok(());
            };
            // The daemon loop drops this future on every pass, so the limit
            // counts from when the write began and not from this call.
            let left = due.saturating_duration_since(Instant::now());
            let BufResult(result, _) = timeout(left, write).await?;
            self.write = None;
            result?;
        }
    }
}

pub struct TcpConn {
    socket: Socket,
    carry: Carry,
}

impl TcpConn {
    async fn read_into(&mut self, dst: &mut [u8]) -> Result<usize, Error> {
        if self.carry.pending().is_empty() && !dst.is_empty() {
            self.socket.read(&mut self.carry.data).await?;
        }
        Ok(self.carry.serve(dst))
    }
}

/// A pooled connection: plaintext TCP, or TLS driven by `rustls::unbuffered`.
pub enum Conn {
    Tcp(TcpConn),
    Tls(Box<TlsConn>),
}

impl Conn {
    /// # Errors
    ///
    /// Fails on DNS, TCP, or TLS handshake failure, or when the connect timeout
    /// expires.
    pub async fn connect(key: &PoolKey, config: &Arc<ClientConfig>) -> Result<Self, Error> {
        let addrs = timeout(
            CONNECT_TIMEOUT,
            (key.host.as_str(), key.port).to_socket_addrs_async(),
        )
        .await??;
        let stream = connect_any(addrs.collect()).await?;
        stream.set_nodelay(true)?;
        let socket = Socket::new(stream);

        if key.tls {
            Ok(Self::Tls(Box::new(
                TlsConn::connect(socket, Arc::clone(config), &key.host).await?,
            )))
        } else {
            Ok(Self::Tcp(TcpConn {
                socket,
                carry: Carry::default(),
            }))
        }
    }

    const fn socket_mut(&mut self) -> &mut Socket {
        match self {
            Self::Tcp(conn) => &mut conn.socket,
            Self::Tls(conn) => conn.socket_mut(),
        }
    }

    /// Changes the per-read deadline for later reads. The handshake and every
    /// HTTP request keep `IO_TIMEOUT`; only a long-lived WebSocket turns this
    /// off and lets the event loop enforce liveness from `last_message`.
    pub const fn set_read_timeout(&mut self, limit: Option<Duration>) {
        self.socket_mut().read_timeout = limit;
    }

    /// Read up to `dst.len()` bytes. `Ok(0)` is EOF.
    ///
    /// Dropping the future loses nothing the peer sent; the next call resumes it.
    pub async fn read_into(&mut self, dst: &mut [u8]) -> Result<usize, Error> {
        match self {
            Self::Tcp(conn) => conn.read_into(dst).await,
            Self::Tls(conn) => conn.read_into(dst).await,
        }
    }

    /// Accepts `data` for sending without waiting for the socket.
    pub fn queue(&mut self, data: &[u8]) -> Result<(), Error> {
        match self {
            Self::Tcp(conn) => {
                conn.socket.queue(data);
                Ok(())
            }
            Self::Tls(conn) => conn.queue(data),
        }
    }

    /// Sends everything queued. Dropping the future does not cancel the write;
    /// the next call finishes it.
    pub async fn flush(&mut self) -> Result<(), Error> {
        self.socket_mut().flush().await
    }

    pub async fn write_all(&mut self, data: &[u8]) -> Result<(), Error> {
        self.queue(data)?;
        self.flush().await
    }
}

/// Connects to whichever address answers first.
///
/// Each address gets its own `CONNECT_TIMEOUT`, and the next one starts when an
/// attempt fails or after `CONNECT_STAGGER`. One address that drops every packet,
/// typically IPv6 behind a broken route, then costs the stagger instead of the
/// whole budget.
async fn connect_any(addrs: Vec<SocketAddr>) -> Result<TcpStream, Error> {
    let mut addrs = addrs.into_iter();
    let mut attempts = FuturesUnordered::new();
    let mut failure = Error::Io(std::io::Error::from(std::io::ErrorKind::AddrNotAvailable));
    loop {
        if let Some(addr) = addrs.next() {
            attempts.push(timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)));
        }
        let finished = if addrs.len() == 0 {
            attempts.next().await
        } else {
            match timeout(CONNECT_STAGGER, attempts.next()).await {
                Ok(finished) => finished,
                Err(_) => continue,
            }
        };
        match finished {
            Some(Ok(Ok(stream))) => return Ok(stream),
            Some(Ok(Err(error))) => failure = error.into(),
            Some(Err(error)) => failure = error,
            None => return Err(failure),
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    /// A refused address does not stop the next one from being tried.
    #[test]
    fn a_dead_address_falls_through_to_the_next() {
        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let dead = std::net::TcpListener::bind("127.0.0.1:0")
                    .and_then(|listener| listener.local_addr())
                    .expect("a port nobody listens on");
                let live = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
                let live_addr = live.local_addr().expect("addr");
                let stream = connect_any(vec![dead, live_addr]).await.expect("connect");
                assert_eq!(stream.peer_addr().expect("peer"), live_addr);
                assert!(connect_any(vec![dead]).await.is_err());
                assert!(connect_any(Vec::new()).await.is_err());
            });
    }
}
