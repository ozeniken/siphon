//! Minimal RFC 6455 WebSocket client on top of the HTTP transport.
//!
//! Only what Hermes needs: one text stream, client-side masking, ping/pong,
//! fragmentation and the close handshake. No extensions, no compression and
//! no binary payloads; Hermes speaks JSON text frames.

use std::time::Instant;

use tracing::debug;

use crate::http::Error;
use crate::http::pool::PoolKey;
use crate::http::read_head;
use crate::http::tls_config;
use crate::http::transport::Conn;
use crate::sha1;
use crate::utils::base64_encode;

const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const READ_BUFFER: usize = 16 * 1024;
/// One message may not exceed this. Hermes notifications are a few KiB.
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// Bytes buffered while waiting for a frame header/payload.
const MAX_BUFFERED: usize = MAX_MESSAGE + 64;

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

/// One decoded frame, after fragmentation has been reassembled.
#[derive(Debug, PartialEq, Eq)]
enum Frame {
    Text(String),
    Ping(Vec<u8>),
    Pong,
    Close,
}

/// Reads the upgrade request on the server end and accepts it, for tests.
#[cfg(test)]
async fn accept_upgrade(stream: &mut compio::net::TcpStream) {
    use compio::io::AsyncRead;
    use compio::io::AsyncWriteExt as _;

    let mut request = Vec::new();
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let compio::buf::BufResult(read, chunk) = stream.read(vec![0u8; 1024]).await;
        let read = read.expect("read");
        assert!(read > 0, "client closed during the handshake");
        request.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&request);
    let key = text
        .lines()
        .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
        .expect("client key")
        .trim();
    let accept = accept_key(key);
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream
        .write_all(response.into_bytes())
        .await
        .0
        .expect("handshake");
}

/// A connected client against a loopback server, for tests outside this
/// module. The server end is returned so the caller keeps the connection open.
#[cfg(test)]
pub async fn test_loopback() -> (WsStream, compio::net::TcpStream) {
    let listener = compio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        accept_upgrade(&mut stream).await;
        stream
    };
    let url = format!("ws://{addr}/");
    let (client, server) = futures_util::join!(WsStream::connect(&url), server);
    (client.expect("connect"), server)
}

/// A connected WebSocket, read and written by one task.
///
/// Sending never waits: it queues a frame, and whoever polls [`Self::next_text`]
/// writes it out. A socket that cannot send fails its next read.
pub struct WsStream {
    /// Boxed to keep the socket states that hold a `WsStream` small.
    conn: Box<Conn>,
    /// Reused staging buffer for reads.
    read_buf: Vec<u8>,
    /// Bytes received but not yet consumed as whole frames.
    buffered: Vec<u8>,
    /// The fragmented text message under assembly, if one is.
    fragments: Option<Vec<u8>>,
    /// When the peer last sent anything, control frames included.
    last_received: Instant,
    /// Why a frame could not be queued, for the next read to return.
    failed: Option<Box<Error>>,
    closed: bool,
}

impl WsStream {
    /// Opens `ws://` or `wss://` and performs the upgrade handshake.
    pub async fn connect(url: &str) -> Result<Self, Error> {
        let (key, path) = parse_url(url)?;
        let host = key.host.clone();
        let authority = if key.port == default_port(key.tls) {
            host.clone()
        } else {
            format!("{host}:{}", key.port)
        };

        let mut conn = Conn::connect(&key, &tls_config()).await?;

        let nonce: [u8; 16] = rand::random();
        let client_key = base64_encode(&nonce);
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {client_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        conn.write_all(request.as_bytes()).await?;

        let head = read_head(&mut conn).await?;
        if head.status != http::StatusCode::SWITCHING_PROTOCOLS {
            return Err(Error::Protocol("websocket upgrade refused"));
        }
        if !header_is(&head.headers, "upgrade", "websocket")
            || !header_contains(&head.headers, "connection", "upgrade")
        {
            return Err(Error::Protocol("websocket upgrade headers missing"));
        }
        let accept = head
            .headers
            .get("sec-websocket-accept")
            .and_then(|value| value.to_str().ok());
        if accept != Some(accept_key(&client_key).as_str()) {
            return Err(Error::Protocol("websocket accept key mismatch"));
        }

        // Hermes is idle between keepalives (every `keepaliveSec`, 15 s real
        // Twitch), so a per-read deadline of the same size races the peer and
        // turns a healthy socket into a reconnect. Liveness is the event loop's
        // job: it drops the socket after `last_message` misses two keepalives.
        conn.set_read_timeout(None);

        Ok(Self {
            conn: Box::new(conn),
            read_buf: vec![0; READ_BUFFER],
            buffered: head.leftover,
            fragments: None,
            last_received: Instant::now(),
            failed: None,
            closed: false,
        })
    }

    /// Writes out what is queued, then reads the next text message. Control
    /// frames are handled here: pings are answered, a close frame ends the
    /// stream with `None`.
    ///
    /// The event loop drops this future whenever another branch wins. Nothing is
    /// lost: the connection keeps its read and its writes in flight, a frame is
    /// consumed only once it is whole, and a reply is queued before the first
    /// await after that.
    pub async fn next_text(&mut self) -> Result<Option<String>, Error> {
        loop {
            if let Some(error) = self.failed.take() {
                return Err(*error);
            }
            let flushed = self.conn.flush().await;
            if self.closed {
                return Ok(None);
            }
            flushed?;
            match self.parse_frame()? {
                Some(Frame::Text(text)) => return Ok(Some(text)),
                Some(Frame::Ping(payload)) => self.queue(OP_PONG, &payload)?,
                Some(Frame::Pong) => {}
                Some(Frame::Close) => {
                    self.closed = true;
                    // Best effort: the peer is already gone either way.
                    let _ = self.queue(OP_CLOSE, &1000u16.to_be_bytes());
                }
                None => self.fill().await?,
            }
        }
    }

    /// When the peer last sent anything at all, pings and pongs included.
    pub const fn last_received(&self) -> Instant {
        self.last_received
    }

    /// Asks the peer for a pong, so a live but quiet one breaks its silence.
    pub fn ping(&mut self) {
        self.send(OP_PING, &[]);
    }

    /// Sends one text message.
    pub fn send_text(&mut self, text: &str) {
        self.send(OP_TEXT, text.as_bytes());
    }

    /// Says goodbye and drops the socket, in a task of its own. Best effort: the
    /// peer may already be gone.
    pub fn close(mut self) {
        if self.queue(OP_CLOSE, &1000u16.to_be_bytes()).is_err() {
            return;
        }
        compio::runtime::spawn(async move {
            let _ = self.conn.flush().await;
        })
        .detach();
    }

    fn send(&mut self, opcode: u8, payload: &[u8]) {
        if let Err(error) = self.queue(opcode, payload) {
            self.failed.get_or_insert_with(|| Box::new(error));
        }
    }

    /// Waits until everything queued is written, for tests that look at the
    /// peer's end.
    #[cfg(test)]
    pub async fn flush(&mut self) {
        self.conn.flush().await.expect("flush");
    }

    fn queue(&mut self, opcode: u8, payload: &[u8]) -> Result<(), Error> {
        let frame = encode_client_frame(opcode, payload, rand::random::<[u8; 4]>());
        self.conn.queue(&frame)
    }

    /// Makes one more transport read available in `buffered`.
    async fn fill(&mut self) -> Result<(), Error> {
        let read = self.conn.read_into(&mut self.read_buf).await?;
        if read == 0 {
            return Err(Error::Closed);
        }
        self.last_received = Instant::now();
        self.buffered.extend_from_slice(&self.read_buf[..read]);
        if self.buffered.len() > MAX_BUFFERED {
            return Err(Error::Protocol("websocket frame too large"));
        }
        Ok(())
    }

    /// Parses one whole frame out of `buffered`, or returns `None` when more
    /// bytes are needed. Nothing is consumed until the complete frame is
    /// present, so a canceled read leaves the parser exactly where it was.
    fn parse_frame(&mut self) -> Result<Option<Frame>, Error> {
        loop {
            if self.buffered.len() < 2 {
                return Ok(None);
            }
            let first = self.buffered[0];
            let second = self.buffered[1];
            let fin = first & 0x80 != 0;
            if first & 0x70 != 0 {
                return Err(Error::Protocol("websocket reserved bits set"));
            }
            let opcode = first & 0x0F;
            if second & 0x80 != 0 {
                return Err(Error::Protocol("masked server frame"));
            }
            let mut header_len: usize = 2;
            let mut length = u64::from(second & 0x7F);
            if length == 126 {
                if self.buffered.len() < 4 {
                    return Ok(None);
                }
                length = u64::from(u16::from_be_bytes([self.buffered[2], self.buffered[3]]));
                header_len = 4;
            } else if length == 127 {
                if self.buffered.len() < 10 {
                    return Ok(None);
                }
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&self.buffered[2..10]);
                length = u64::from_be_bytes(bytes);
                header_len = 10;
            }
            let length = usize::try_from(length)
                .map_err(|_| Error::Protocol("websocket frame too large"))?;
            if length > MAX_MESSAGE {
                return Err(Error::Protocol("websocket frame too large"));
            }
            let is_control = opcode >= OP_CLOSE;
            if is_control && (!fin || length > 125) {
                return Err(Error::Protocol("invalid websocket control frame"));
            }
            if self.buffered.len() < header_len + length {
                return Ok(None);
            }
            // Whole frame is buffered: consume it now, with no await in between.
            self.buffered.drain(..header_len);
            let payload: Vec<u8> = self.buffered.drain(..length).collect();

            match opcode {
                OP_BINARY => return Err(Error::Protocol("unexpected binary websocket frame")),
                OP_TEXT if self.fragments.is_some() => {
                    return Err(Error::Protocol("interleaved websocket fragments"));
                }
                OP_TEXT if fin => return text_frame(payload).map(Some),
                OP_TEXT => self.fragments = Some(payload),
                OP_CONTINUATION => {
                    let Some(mut message) = self.fragments.take() else {
                        return Err(Error::Protocol("unexpected websocket continuation"));
                    };
                    if message.len() + payload.len() > MAX_MESSAGE {
                        return Err(Error::Protocol("websocket message too large"));
                    }
                    message.extend_from_slice(&payload);
                    if fin {
                        return text_frame(message).map(Some);
                    }
                    self.fragments = Some(message);
                }
                OP_CLOSE => {
                    let code = payload.first_chunk().map(|code| u16::from_be_bytes(*code));
                    let reason = String::from_utf8_lossy(payload.get(2..).unwrap_or_default());
                    debug!(?code, %reason, "websocket closed by the peer");
                    return Ok(Some(Frame::Close));
                }
                OP_PING => return Ok(Some(Frame::Ping(payload))),
                OP_PONG => return Ok(Some(Frame::Pong)),
                _ => return Err(Error::Protocol("unknown websocket opcode")),
            }
        }
    }
}

fn text_frame(payload: Vec<u8>) -> Result<Frame, Error> {
    String::from_utf8(payload)
        .map(Frame::Text)
        .map_err(|_| Error::Protocol("invalid utf-8 in websocket text"))
}

/// The `Sec-WebSocket-Accept` value a server owes for `client_key`.
fn accept_key(client_key: &str) -> String {
    base64_encode(&sha1::digest(&[client_key.as_bytes(), GUID].concat()))
}

const fn default_port(tls: bool) -> u16 {
    if tls { 443 } else { 80 }
}

fn header_is(headers: &http::HeaderMap, name: &str, expected: &str) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case(expected))
}

fn header_contains(headers: &http::HeaderMap, name: &str, needle: &str) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case(needle))
        })
}

/// Splits `ws[s]://host[:port]/path` into a connection key and request path.
fn parse_url(url: &str) -> Result<(PoolKey, String), Error> {
    let (tls, rest) = if let Some(rest) = url.strip_prefix("wss://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("ws://") {
        (false, rest)
    } else {
        return Err(Error::Scheme(url.to_owned()));
    };
    let (authority, path) = rest.split_once('/').map_or((rest, "/"), |(authority, _)| {
        (authority, &rest[authority.len()..])
    });
    if authority.is_empty() {
        return Err(Error::Url(url.to_owned()));
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, suffix)) = rest.split_once(']') else {
            return Err(Error::Url(url.to_owned()));
        };
        let port = suffix
            .strip_prefix(':')
            .map(str::parse::<u16>)
            .transpose()
            .map_err(|_| Error::Url(url.to_owned()))?
            .unwrap_or_else(|| default_port(tls));
        (host.to_owned(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (
            host.to_owned(),
            port.parse::<u16>()
                .map_err(|_| Error::Url(url.to_owned()))?,
        )
    } else {
        (authority.to_owned(), default_port(tls))
    };
    Ok((PoolKey { tls, host, port }, path.to_owned()))
}

/// Builds one masked client frame.
fn encode_client_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    let length = payload.len();
    if length < 126 {
        frame.push(0x80 | u8::try_from(length).expect("length < 126"));
    } else if let Ok(length) = u16::try_from(length) {
        frame.push(0x80 | 0x7E);
        frame.extend_from_slice(&length.to_be_bytes());
    } else {
        frame.push(0x80 | 0x7F);
        frame.extend_from_slice(&u64::try_from(length).expect("usize fits u64").to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4]),
    );
    frame
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::http::timeout;

    #[test]
    fn accept_key_matches_the_rfc_example() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn client_frames_are_masked_and_round_trip() {
        let frame = encode_client_frame(OP_TEXT, b"hello", [1, 2, 3, 4]);
        assert_eq!(frame[0], 0x81);
        assert_eq!(frame[1], 0x85);
        assert_eq!(&frame[2..6], &[1, 2, 3, 4]);
        let payload: Vec<u8> = frame[6..]
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ [1u8, 2, 3, 4][index % 4])
            .collect();
        assert_eq!(payload, b"hello");
    }

    fn server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(payload.len() + 10);
        frame.push(if fin { 0x80 } else { 0 } | opcode);
        let length = payload.len();
        if length < 126 {
            frame.push(u8::try_from(length).unwrap());
        } else {
            frame.push(126);
            frame.extend_from_slice(&u16::try_from(length).unwrap().to_be_bytes());
        }
        frame.extend_from_slice(payload);
        frame
    }

    /// Reads exactly `len` bytes into a fresh owned buffer.
    async fn read_vec(stream: &mut compio::net::TcpStream, len: usize) -> Vec<u8> {
        use compio::io::AsyncReadExt as _;
        let compio::buf::BufResult(result, buffer) = stream.read_exact(vec![0u8; len]).await;
        result.expect("read");
        buffer
    }

    /// Reads one masked client frame and returns `(opcode, payload)`.
    async fn read_client_frame(stream: &mut compio::net::TcpStream) -> (u8, Vec<u8>) {
        let header = read_vec(stream, 2).await;
        assert_ne!(header[1] & 0x80, 0, "client frames are masked");
        let length = usize::from(header[1] & 0x7F);
        assert!(length < 126, "short frames only");
        let mask = read_vec(stream, 4).await;
        let mut payload = read_vec(stream, length).await;
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        (header[0] & 0x0F, payload)
    }

    async fn write(stream: &mut compio::net::TcpStream, bytes: Vec<u8>) {
        use compio::io::AsyncWriteExt as _;
        stream.write_all(bytes).await.0.expect("write");
    }

    /// Runs `test` with a connected client and the server's end of its socket.
    fn with_loopback<F: Future>(test: impl FnOnce(WsStream, compio::net::TcpStream) -> F) {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (ws, server) = test_loopback().await;
            test(ws, server).await;
        });
    }

    #[test]
    fn reassembles_fragments_and_answers_control_frames() {
        with_loopback(async |mut ws, mut server| {
            for (fin, opcode, payload) in [
                (false, OP_TEXT, b"he".as_slice()),
                // A control frame between fragments is not part of the message.
                (true, OP_PING, b"p"),
                (true, OP_CONTINUATION, b"llo"),
                (true, OP_TEXT, b"world"),
                (true, OP_CLOSE, b"\x03\xE8bye"),
            ] {
                write(&mut server, server_frame(fin, opcode, payload)).await;
            }
            assert_eq!(ws.next_text().await.unwrap().as_deref(), Some("hello"));
            assert_eq!(ws.next_text().await.unwrap().as_deref(), Some("world"));
            assert_eq!(ws.next_text().await.unwrap(), None);

            assert_eq!(
                read_client_frame(&mut server).await,
                (OP_PONG, b"p".to_vec())
            );
            assert_eq!(read_client_frame(&mut server).await.0, OP_CLOSE);
        });
    }

    /// Every split of one frame across transport reads parses to the same
    /// message: the parser consumes nothing until the whole frame is buffered.
    #[test]
    fn every_frame_split_parses_to_the_same_message() {
        with_loopback(async |mut ws, _server| {
            let frame = server_frame(true, OP_TEXT, b"hello");
            for split in 0..=frame.len() {
                ws.buffered.clear();
                ws.buffered.extend_from_slice(&frame[..split]);
                if split < frame.len() {
                    assert!(ws.parse_frame().unwrap().is_none(), "split {split}");
                }
                ws.buffered.extend_from_slice(&frame[split..]);
                assert_eq!(
                    ws.parse_frame().unwrap(),
                    Some(Frame::Text("hello".to_owned())),
                    "split {split}"
                );
            }
        });
    }

    /// The two ways the fragment state can be entered out of order are errors,
    /// not silent reuse of the half-assembled message.
    #[test]
    fn out_of_order_fragments_are_rejected() {
        with_loopback(async |mut ws, mut server| {
            write(&mut server, server_frame(true, OP_CONTINUATION, b"x")).await;
            write(&mut server, server_frame(false, OP_TEXT, b"a")).await;
            write(&mut server, server_frame(false, OP_TEXT, b"b")).await;
            assert!(matches!(
                ws.next_text().await,
                Err(Error::Protocol("unexpected websocket continuation"))
            ));
            assert!(matches!(
                ws.next_text().await,
                Err(Error::Protocol("interleaved websocket fragments"))
            ));
        });
    }

    /// The event loop drops `next_text()` whenever any other branch wins, and
    /// may then write before it reads again. Neither may cost a byte: the frame
    /// here is cut in half by a dropped read, and its second half arrives while
    /// that read is still in flight and a write goes out.
    #[test]
    fn a_canceled_read_keeps_the_partial_frame() {
        with_loopback(async |mut ws, mut server| {
            let frame = server_frame(true, OP_TEXT, b"hello");
            write(&mut server, frame[..2].to_vec()).await;
            let first = timeout(Duration::from_millis(30), ws.next_text()).await;
            assert!(first.is_err(), "the read must still be pending");

            write(&mut server, frame[2..].to_vec()).await;
            compio::time::sleep(Duration::from_millis(30)).await;
            ws.send_text("mine");

            let text = timeout(Duration::from_secs(5), ws.next_text())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(text.as_deref(), Some("hello"));
            assert_eq!(
                read_client_frame(&mut server).await,
                (OP_TEXT, b"mine".to_vec())
            );
        });
    }

    /// Nothing waits on a send, not even when the peer reads nothing. The read
    /// that follows writes the frames, and closing writes them too.
    #[test]
    fn sends_queue_and_a_close_still_delivers_them() {
        with_loopback(async |mut ws, mut server| {
            ws.send_text("one");
            let next = timeout(Duration::from_millis(30), ws.next_text()).await;
            assert!(next.is_err(), "the peer said nothing");
            assert_eq!(
                read_client_frame(&mut server).await,
                (OP_TEXT, b"one".to_vec())
            );
            ws.send_text("two");
            ws.close();
            assert_eq!(
                read_client_frame(&mut server).await,
                (OP_TEXT, b"two".to_vec())
            );
            assert_eq!(read_client_frame(&mut server).await.0, OP_CLOSE);
        });
    }

    /// The reply to a consumed ping is owed even when the future that consumed
    /// it is dropped at its very first wait.
    #[test]
    fn a_canceled_pong_is_still_sent() {
        with_loopback(async |mut ws, mut server| {
            write(&mut server, server_frame(true, OP_PING, b"p")).await;
            ws.fill().await.unwrap();
            {
                let next = std::pin::pin!(ws.next_text());
                assert!(futures_util::poll!(next).is_pending());
            }
            let answer = async {
                assert_eq!(
                    read_client_frame(&mut server).await,
                    (OP_PONG, b"p".to_vec())
                );
                write(&mut server, server_frame(true, OP_TEXT, b"next")).await;
            };
            let (text, ()) = futures_util::join!(ws.next_text(), answer);
            assert_eq!(text.unwrap().as_deref(), Some("next"));
        });
    }

    #[test]
    fn urls_split_into_key_and_path() {
        let (key, path) = parse_url("wss://hermes.twitch.tv/v1?clientId=x").unwrap();
        assert!(key.tls);
        assert_eq!(key.host, "hermes.twitch.tv");
        assert_eq!(key.port, 443);
        assert_eq!(path, "/v1?clientId=x");

        let (key, path) = parse_url("ws://127.0.0.1:8000/").unwrap();
        assert!(!key.tls);
        assert_eq!(key.port, 8000);
        assert_eq!(path, "/");
    }

    /// Live Hermes: write a burst of subscriptions while responses and pings
    /// arrive, then keep reading. The TLS transport used to decrypt inbound
    /// records seen during a write without discarding their ciphertext, so the
    /// next read re-decrypted them into garbage and the WebSocket parser saw an
    /// opcode-0 continuation. The daemon's 15-channel subscribe burst hit this
    /// immediately. Ignored because it needs the network and ~30 s.
    #[test]
    #[ignore = "connects to hermes.twitch.tv and waits through two keepalives"]
    fn live_hermes_survives_a_subscribe_burst() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let mut ws = WsStream::connect(crate::constants::HERMES_URL)
                .await
                .expect("connect");
            let welcome = timeout(Duration::from_secs(10), ws.next_text())
                .await
                .expect("welcome timed out")
                .expect("welcome read failed")
                .expect("closed before the welcome");
            assert!(welcome.contains("\"type\":\"welcome\""), "{welcome}");
            // The daemon subscribes to every channel's two topics back to back.
            // Doing the same here forces inbound records to land between the
            // writes, which is where the old discard bug corrupted the stream.
            for index in 0..30 {
                let subscribe = sonic_rs::json!({
                    "type": "subscribe",
                    "id": format!("live-{index}"),
                    "subscribe": {
                        "id": format!("live-{index}"),
                        "type": "pubsub",
                        "pubsub": { "topic": format!("video-playback-by-id.{}", 12826 + index) },
                    },
                    "timestamp": "1970-01-01T00:00:00Z",
                });
                ws.send_text(&sonic_rs::to_string(&subscribe).expect("json"));
            }
            let deadline = Instant::now() + Duration::from_secs(40);
            let mut keepalives = 0;
            while keepalives < 2 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "no keepalive arrived in 40 s");
                let text = timeout(remaining, ws.next_text())
                    .await
                    .expect("read timed out")
                    .expect("read failed");
                let Some(text) = text else {
                    panic!("socket closed before two keepalives");
                };
                if text.contains("\"type\":\"keepalive\"") {
                    keepalives += 1;
                }
            }
        });
    }
}
