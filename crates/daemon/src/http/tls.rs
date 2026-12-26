use std::sync::Arc;

use rustls::ClientConfig;
use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::ServerName;
use rustls::unbuffered::ConnectionState;
use rustls::unbuffered::EncodeError;
use rustls::unbuffered::EncryptError;

use crate::constants::READ_BUFFER;
use crate::constants::TLS_OUT_BUFFER as OUT_BUFFER;
use crate::constants::TLS_WRITE_CHUNK as WRITE_CHUNK;
use crate::http::error::Error;
use crate::http::transport::Carry;
use crate::http::transport::Socket;

/// TLS over completion IO, driven through `rustls::unbuffered`.
///
/// rustls hands decrypted payloads back as `&[u8]` owned by its own buffer, so one
/// copy out is unavoidable; everything else — ciphertext buffering, record framing,
/// handshake transitions — happens in caller-owned buffers and read sizes are ours.
pub struct TlsConn {
    conn: UnbufferedClientConnection,
    raw: Socket,
    /// Ciphertext not yet consumed by `process_tls_records`.
    ct: Vec<u8>,
    /// Scratch for encoded handshake records and encrypted application data.
    out: Vec<u8>,
    /// Decrypted bytes waiting to be served.
    plain: Carry,
    closed: bool,
    /// A TLS error was returned once. rustls has already queued its fatal
    /// alert and a second `process_tls_records` on the same connection trips
    /// its `sent_fatal_alert` assertion, so a dead connection answers every
    /// later call with `Closed` instead of touching the state machine again.
    failed: bool,
}

/// Deferred side effect of one state-machine step, handled once the borrow of the
/// connection has ended.
enum Action {
    None,
    Write(usize),
    Read,
    Eof,
}

impl TlsConn {
    pub async fn connect(
        raw: Socket,
        config: Arc<ClientConfig>,
        host: &str,
    ) -> Result<Self, Error> {
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| Error::Protocol("invalid server name"))?;
        let conn = UnbufferedClientConnection::new(config, name)?;
        let mut this = Self {
            conn,
            raw,
            ct: Vec::with_capacity(READ_BUFFER),
            out: vec![0; OUT_BUFFER],
            plain: Carry::default(),
            closed: false,
            failed: false,
        };
        this.handshake().await?;
        Ok(this)
    }

    async fn handshake(&mut self) -> Result<(), Error> {
        loop {
            let action;
            let discard;

            let mut done = false;
            {
                let status = self.conn.process_tls_records(&mut self.ct);
                discard = status.discard;
                action = match status.state {
                    Err(error) => {
                        self.failed = true;
                        return Err(error.into());
                    }
                    // Not an early return: the discard drain below must run
                    // first. The step that reaches WriteTraffic reports the
                    // CCS+Finished bytes it consumed, and leaving them in
                    // `ct` makes the next process_tls_records decrypt them a
                    // second time (TLS 1.2 servers report a nonzero discard
                    // here; TLS 1.3's is 0, which hid this).
                    Ok(ConnectionState::WriteTraffic(_)) => {
                        done = true;
                        Action::None
                    }
                    Ok(ConnectionState::EncodeTlsData(mut encode)) => {
                        Action::Write(encode.encode(&mut self.out).map_err(encode_error)?)
                    }
                    Ok(ConnectionState::TransmitTlsData(transmit)) => {
                        // The record was written when it was encoded.
                        transmit.done();
                        Action::None
                    }
                    Ok(ConnectionState::BlockedHandshake) => Action::Read,
                    Ok(_) => Action::None,
                };
            }

            if discard > 0 {
                self.ct.drain(..discard);
            }
            if done {
                return Ok(());
            }

            match action {
                Action::Write(len) => self.send_raw(len).await?,
                Action::Read => {
                    if self.raw.read(&mut self.ct).await? == 0 {
                        return Err(Error::Closed);
                    }
                }
                Action::None => {}
                Action::Eof => return Err(Error::Closed),
            }
        }
    }

    /// Sends the first `len` bytes of `out`. They are queued before the first
    /// await, so a dropped future cannot lose or split a record.
    async fn send_raw(&mut self, len: usize) -> Result<(), Error> {
        self.raw.queue(&self.out[..len]);
        self.raw.flush().await
    }

    pub const fn socket_mut(&mut self) -> &mut Socket {
        &mut self.raw
    }

    /// Runs one state-machine step for a read. Returns `false` once the peer has
    /// ended the stream.
    async fn pump(&mut self) -> Result<bool, Error> {
        let mut discard;
        let mut action = Action::None;

        {
            let status = self.conn.process_tls_records(&mut self.ct);
            discard = status.discard;
            match status.state {
                Err(error) => {
                    self.failed = true;
                    return Err(error.into());
                }
                Ok(ConnectionState::ReadTraffic(mut traffic)) => {
                    while let Some(record) = traffic.next_record() {
                        let record = record?;
                        self.plain.data.extend_from_slice(record.payload);
                        discard += record.discard;
                    }
                }
                Ok(ConnectionState::EncodeTlsData(mut encode)) => {
                    action = Action::Write(encode.encode(&mut self.out).map_err(encode_error)?);
                }
                Ok(ConnectionState::TransmitTlsData(transmit)) => transmit.done(),
                Ok(ConnectionState::WriteTraffic(_) | ConnectionState::BlockedHandshake) => {
                    action = Action::Read;
                }
                Ok(ConnectionState::PeerClosed | ConnectionState::Closed) => {
                    action = Action::Eof;
                }
                Ok(_) => {}
            }
        }

        if discard > 0 {
            self.ct.drain(..discard);
        }

        match action {
            Action::Eof => self.closed = true,
            Action::Write(len) => self.send_raw(len).await?,
            Action::Read => self.closed = self.raw.read(&mut self.ct).await? == 0,
            Action::None => {}
        }
        Ok(!self.closed)
    }

    pub async fn read_into(&mut self, dst: &mut [u8]) -> Result<usize, Error> {
        if self.failed {
            return Err(Error::Closed);
        }
        loop {
            let served = self.plain.serve(dst);
            if served > 0 || dst.is_empty() {
                return Ok(served);
            }
            if self.closed || !self.pump().await? {
                return Ok(0);
            }
        }
    }

    /// Encrypts all of `data` into the socket's queue. Nothing here waits, so the
    /// records are either all committed or the connection has failed.
    pub fn queue(&mut self, mut data: &[u8]) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Closed);
        }
        while !data.is_empty() {
            let mut discard;
            let mut wrote = 0;
            let mut pending = None;

            {
                let status = self.conn.process_tls_records(&mut self.ct);
                discard = status.discard;
                match status.state {
                    Err(error) => {
                        self.failed = true;
                        return Err(error.into());
                    }
                    Ok(ConnectionState::EncodeTlsData(mut encode)) => {
                        pending = Some(encode.encode(&mut self.out).map_err(encode_error)?);
                    }
                    Ok(ConnectionState::TransmitTlsData(transmit)) => transmit.done(),
                    Ok(ConnectionState::WriteTraffic(mut traffic)) => {
                        let take = data.len().min(WRITE_CHUNK);
                        let written = traffic
                            .encrypt(&data[..take], &mut self.out)
                            .map_err(encrypt_error)?;
                        pending = Some(written);
                        wrote = take;
                    }
                    Ok(ConnectionState::ReadTraffic(mut traffic)) => {
                        while let Some(record) = traffic.next_record() {
                            let record = record?;
                            self.plain.data.extend_from_slice(record.payload);
                            // The ciphertext of every decrypted record must leave
                            // `ct` here too. Pings and subscribe responses arrive
                            // while the client is writing, and leaving their bytes
                            // in `ct` makes the next read decrypt them again into
                            // garbage.
                            discard += record.discard;
                        }
                    }
                    Ok(ConnectionState::BlockedHandshake) => {
                        return Err(Error::Protocol("still handshaking"));
                    }
                    Ok(ConnectionState::PeerClosed | ConnectionState::Closed) => {
                        return Err(Error::Closed);
                    }
                    Ok(_) => {}
                }
            }

            if discard > 0 {
                self.ct.drain(..discard);
            }
            if let Some(len) = pending {
                self.raw.queue(&self.out[..len]);
            }
            data = &data[wrote..];
        }
        Ok(())
    }
}

#[allow(clippy::needless_pass_by_value)]
const fn encode_error(error: EncodeError) -> Error {
    Error::Protocol(match error {
        EncodeError::InsufficientSize(_) => "TLS record buffer too small",
        EncodeError::AlreadyEncoded => "TLS record encoded twice",
    })
}

#[allow(clippy::needless_pass_by_value)]
const fn encrypt_error(error: EncryptError) -> Error {
    Error::Protocol(match error {
        EncryptError::InsufficientSize(_) => "TLS encrypt buffer too small",
        EncryptError::EncryptExhausted => "TLS encrypter exhausted",
    })
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::io::Read as _;
    use std::io::Write as _;
    use std::time::Duration;

    use rustls::pki_types::PrivateKeyDer;

    use super::*;
    use crate::http::pool::PoolKey;
    use crate::http::timeout;
    use crate::http::transport::Conn;

    /// Talks to a rustls server over loopback in a way each version of the
    /// protocol once broke: TLS 1.2 ends its handshake with bytes the client must
    /// discard, and records that arrive around a write, or while a dropped read
    /// is in flight, must be decrypted exactly once.
    fn echo_around_writes(version: &'static rustls::SupportedProtocolVersion) {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("certificate");
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[version])
            .expect("version")
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(signing_key.serialize_der().into()),
            )
            .expect("server config");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der().clone()).expect("root");
        let client_config = Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[version])
                .expect("version")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );

        let listener = std::net::TcpListener::bind(("localhost", 0)).expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().expect("accept");
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("timeout");
            let connection = rustls::ServerConnection::new(Arc::new(server_config)).expect("tls");
            let mut stream = rustls::StreamOwned::new(connection, socket);
            stream.write_all(b"hello").expect("write");
            wait.recv().expect("client is gone");
            stream.write_all(b"while you read").expect("write");
            let mut request = [0u8; 4];
            for _ in 0..8 {
                stream.read_exact(&mut request).expect("read");
                assert_eq!(&request, b"ping");
                stream.write_all(b"pong").expect("write");
            }
        });

        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let key = PoolKey {
                    tls: true,
                    host: "localhost".to_owned(),
                    port,
                };
                let mut conn = Conn::connect(&key, &client_config).await.expect("connect");
                let mut buffer = [0u8; 64];
                let read = conn.read_into(&mut buffer).await.expect("read");
                assert_eq!(&buffer[..read], b"hello");

                let read = timeout(Duration::from_millis(30), conn.read_into(&mut buffer)).await;
                assert!(read.is_err(), "the read must still be pending");
                go.send(()).expect("server is gone");
                compio::time::sleep(Duration::from_millis(30)).await;
                for _ in 0..8 {
                    conn.write_all(b"ping").await.expect("write");
                }

                let expected = [b"while you read".as_slice(), &b"pong".repeat(8)].concat();
                let mut received = Vec::new();
                while received.len() < expected.len() {
                    let read = conn.read_into(&mut buffer).await.expect("read");
                    assert!(read > 0, "closed after {received:?}");
                    received.extend_from_slice(&buffer[..read]);
                }
                assert_eq!(received, expected);
            });
        server.join().expect("server");
    }

    #[test]
    fn tls12_keeps_every_record_around_writes() {
        echo_around_writes(&rustls::version::TLS12);
    }

    #[test]
    fn tls13_keeps_every_record_around_writes() {
        echo_around_writes(&rustls::version::TLS13);
    }
}
