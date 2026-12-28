//! The QUIC carrier for the control plane: mutually authenticated, pinned by
//! both keys and paired with a typed code.
//!
//! The pipe is the local transport; this is the one for another machine. One
//! bidirectional stream per connection carries exactly the frames the pipe
//! carries, so the handshake, the snapshot and the intents do not know which
//! carrier they are on.
//!
//! The same connection also carries QUIC DATAGRAM frames ([`Datagrams`]), the
//! media lane's transport: the stream is the control plane and must not be
//! behind a video access unit, and datagrams are unreliable and unordered by
//! design. DATAGRAM is a transport parameter (`max_datagram_frame_size`), so
//! both endpoints set it in their [`TransportConfig`]; a peer that never
//! advertises it gets [`DatagramError::Unsupported`] rather than a silent
//! drop.
//!
//! There is no CA and no `WebPKI`. Each side makes one self-signed certificate
//! on first use and the pin is the SHA-256 of its `SubjectPublicKeyInfo` — the
//! key, not the certificate wrapper, so re-issuing the certificate does not
//! break the other side. The client refuses a daemon key it was not given, and
//! the daemon accepts only client keys in [`Peers`] (`peers.json`). A missing
//! pin is an error, never "connect anyway"; signature verification is still the
//! real TLS one, against the presented certificate.
//!
//! A key that is in nobody's file cannot connect at all, so the daemon has one
//! exception: while a [`PairingWindow`] window is open it also accepts a client that
//! is not in the allowlist. That connection is *provisional*: it may send one
//! `PairConfirm` carrying the short authentication string both sides derive
//! from the handshake ([`Session::sas`]), and the daemon adds the key to
//! `peers.json` if the strings match and the window was approved. The window is
//! a file because `siphon-daemon pair` is a second process: it opens the
//! window, the daemon publishes the attempt's code there, and the operator's
//! `y/n` is written back for the daemon to read.
//!
//! The files are read and written off the handshake path. rustls calls the
//! verifier synchronously, on the reactor thread, so it consults a
//! [`TrustSnapshot`] in memory and nothing else; the daemon's loop re-reads
//! `peers.json` and `pairing.json` with `compio::fs` and publishes a new
//! snapshot when they change.

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use compio::buf::BufResult;
use compio::buf::IoBuf;
use compio::buf::IoBufMut;
use compio::buf::bytes::Bytes;
use compio::io::AsyncRead;
use compio::io::AsyncWrite;
use compio::net::ToSocketAddrsAsync;
use compio_quic::Connection;
use compio_quic::Endpoint;
use compio_quic::Incoming;
use compio_quic::RecvStream;
use compio_quic::SendDatagramError;
use compio_quic::SendStream;
use compio_quic::TransportConfig;
use rustls::DistinguishedName;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::client::danger::ServerCertVerified;
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::pki_types::ServerName;
use rustls::pki_types::UnixTime;
use rustls::server::danger::ClientCertVerified;
use rustls::server::danger::ClientCertVerifier;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;
use tracing::info;
use tracing::warn;

/// The protocol both sides speak, and the only one offered.
pub const ALPN: &[u8] = b"riffle/1";

/// The SNI the client sends. Nothing is named: the pin decides, and a name
/// would only be another thing an operator has to get right.
const SERVER_NAME: &str = "siphon";

/// The certificate on disk. DER, not PEM: nothing here needs to read a PEM
/// wrapper, and the pin is over bytes either way.
const CERT_FILE: &str = "quic-cert.der";

/// The private key on disk, PKCS#8 DER, 0600 on Unix.
const KEY_FILE: &str = "quic-key.der";

/// The UI's own certificate and key. Separate names from the daemon's so a
/// build that keeps both directories in the same place cannot mix them up.
const CLIENT_CERT_FILE: &str = "quic-client-cert.der";
const CLIENT_KEY_FILE: &str = "quic-client-key.der";

/// The daemon's allowlist of client keys, beside its identity.
pub const PEERS_FILE: &str = "peers.json";

/// The pairing window, beside the identity: the one piece of pairing state
/// that has to cross a process boundary.
pub const PAIRING_FILE: &str = "pairing.json";

/// The TLS exporter label and context both sides call with. Any fixed pair
/// works; changing either is a protocol break, because the two codes would no
/// longer be equal.
const SAS_LABEL: &[u8] = b"EXPORTER-siphon-riffle";
const SAS_CONTEXT: &[u8] = b"riffle/1 pairing";

/// Crockford's base32: no `I`, `L`, `O` or `U`, so a code read aloud or typed
/// from a terminal cannot become a different code.
const SAS_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// How long a handshake may take before either side gives up.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a quiet connection sends a PING.
///
/// A control connection is quiet whenever nothing is live, and without this the
/// idle timeout below would end it, over and over. Both sides set it, so either
/// one alone keeps the connection up.
#[cfg(not(test))]
const KEEP_ALIVE: Duration = Duration::from_secs(10);
#[cfg(test)]
const KEEP_ALIVE: Duration = Duration::from_millis(250);

/// How long a connection may hear nothing before it counts as lost.
#[cfg(not(test))]
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const IDLE_TIMEOUT: Duration = Duration::from_secs(1);

/// What both endpoints advertise and buffer for DATAGRAM, in bytes.
///
/// quinn derives the transport parameter `max_datagram_frame_size` from this
/// number, capped at `u16::MAX` (RFC 9221), so both sides advertise 65535 and
/// the budget a datagram actually has is the path MTU, which
/// [`Datagrams::max_size`] reports. This is a *buffer*, not one frame: quinn
/// drops the oldest unread datagrams once this much is queued, which is the
/// right failure for a lane that is already lossy.
const DATAGRAM_RECEIVE_BUFFER: usize = 256 * 1024;

/// Datagrams that wait for the network inside quinn. The sender waits for room
/// ([`Datagrams::send_wait`]), so this bounds how old a datagram gets there: a
/// quarter of a second at 4 Mbit/s. Quinn's own megabyte is seconds of media on
/// a slow path, all of it ahead of the lower quality that is meant to help.
const DATAGRAM_SEND_BUFFER: usize = 128 * 1024;

/// The transport parameters both endpoints use.
///
/// DATAGRAM is negotiated here and not in the TLS config: it is a transport
/// parameter, and quinn advertises `max_datagram_frame_size` only when a
/// receive buffer is set. Setting it on both sides is what makes
/// [`Datagrams::max_size`] `Some` after the handshake.
fn transport_config() -> Arc<TransportConfig> {
    let mut transport = TransportConfig::default();
    transport.datagram_receive_buffer_size(Some(DATAGRAM_RECEIVE_BUFFER));
    transport.datagram_send_buffer_size(DATAGRAM_SEND_BUFFER);
    transport.keep_alive_interval(Some(KEEP_ALIVE));
    transport.max_idle_timeout(Some(
        IDLE_TIMEOUT
            .try_into()
            .expect("the idle timeout fits a QUIC varint"),
    ));
    Arc::new(transport)
}

/// A daemon's pinned identity: the certificate it presents and the key.
///
/// The same type is the client's identity; only the file names and the
/// certificate's common name differ, because the pin is the key and nothing
/// here reads a name.
pub struct Identity {
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    pin: Pin,
}

impl Identity {
    /// Loads the daemon's certificate and key, generating them on first use.
    ///
    /// The files are stable across restarts: a new key is a new pin, which
    /// every client would have to be told about. Only a directory with neither
    /// file gets a new key. Anything unreadable, corrupt or mismatched is an
    /// error — delete both files to start over, deliberately. A key whose
    /// certificate is missing keeps its pin and gets a new certificate, because
    /// the pin is the key and the certificate is only its wrapper.
    pub fn load_or_create(dir: &Path) -> Result<Self, Error> {
        Self::load_or_create_in(dir, CERT_FILE, KEY_FILE, SERVER_NAME)
    }

    /// Loads the client's certificate and key, generating them on first use.
    ///
    /// This is the key a daemon remembers in `peers.json`, so it must live
    /// somewhere stable and private: the UI's own app data directory, with the
    /// same protection as the daemon's. Regenerating it is a fresh pairing on
    /// every daemon this client talks to.
    pub fn load_or_create_client(dir: &Path) -> Result<Self, Error> {
        Self::load_or_create_in(dir, CLIENT_CERT_FILE, CLIENT_KEY_FILE, "siphon-ui")
    }

    fn load_or_create_in(
        dir: &Path,
        cert_file: &str,
        key_file: &str,
        common_name: &str,
    ) -> Result<Self, Error> {
        let cert_path = dir.join(cert_file);
        let key_path = dir.join(key_file);
        let key = match read_optional(&key_path)? {
            Some(key) => key,
            None if cert_path.try_exists()? => {
                return Err(Error::Identity(format!(
                    "{} is missing but its certificate is not; delete the certificate to start over with a new key",
                    key_path.display()
                )));
            }
            None => {
                let key = rcgen::KeyPair::generate()
                    .map_err(|error| Error::Identity(error.to_string()))?
                    .serialize_der();
                create_private(&key_path, &key)?
            }
        };
        let cert = if let Some(cert) = read_optional(&cert_path)? {
            cert
        } else {
            let cert = self_signed(&key, common_name)?;
            info!(
                target: "rpc",
                path = %cert_path.display(),
                "quic: issued a self-signed certificate"
            );
            create_private(&cert_path, &cert)?
        };
        let cert = CertificateDer::from(cert);
        let pin = pin_of(&cert)?;
        Ok(Self {
            cert,
            key: key.into(),
            pin,
        })
    }

    /// The SPKI SHA-256: what the other side pins.
    #[must_use]
    pub const fn pin(&self) -> &Pin {
        &self.pin
    }
}

/// A self-signed certificate for a PKCS#8 key.
fn self_signed(key: &[u8], common_name: &str) -> Result<Vec<u8>, Error> {
    let error = |error: rcgen::Error| Error::Identity(error.to_string());
    let key = rcgen::KeyPair::try_from(key).map_err(error)?;
    let cert = rcgen::CertificateParams::new(vec![common_name.to_owned()])
        .and_then(|params| params.self_signed(&key))
        .map_err(error)?;
    Ok(cert.der().to_vec())
}

/// One pinned SPKI SHA-256. The byte array is the type; hex is only its
/// written form (files, logs, the pairing screen), rendered by `Display`
/// and accepted (with an optional `sha256:` prefix) by `parse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pin([u8; 32]);

impl Pin {
    /// Parses a pin: exactly 32 bytes as 64 hex characters, with an
    /// optional `sha256:` prefix (the spelling a UI may write next to
    /// the key).
    pub fn parse(pin: &str) -> Result<Self, Error> {
        let pin = pin.trim();
        if pin.is_empty() {
            return Err(Error::PinMissing);
        }
        let hex = pin.strip_prefix("sha256:").unwrap_or(pin);
        let bytes = hex.as_bytes();
        if bytes.len() != 64 {
            return Err(Error::PinMalformed(pin.to_owned()));
        }
        let mut out = [0u8; 32];
        for (slot, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
            let pair =
                std::str::from_utf8(pair).map_err(|_| Error::PinMalformed(pin.to_owned()))?;
            *slot =
                u8::from_str_radix(pair, 16).map_err(|_| Error::PinMalformed(pin.to_owned()))?;
        }
        Ok(Self(out))
    }

    /// The raw SHA-256 bytes.
    #[must_use]
    pub const fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The first eight bytes as hex: the stable short id `peers.json`
    /// entries carry beside the full pin.
    #[must_use]
    pub fn short_hex(&self) -> String {
        lower_hex(&self.0[..8])
    }
}

impl std::fmt::Display for Pin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&lower_hex(&self.0))
    }
}

impl Serialize for Pin {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Pin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// The SPKI's SHA-256, from a certificate anybody presented.
fn pin_of(cert: &CertificateDer<'_>) -> Result<Pin, Error> {
    let parsed = rustls::server::ParsedCertificate::try_from(cert)?;
    Ok(Pin(sha256(parsed.subject_public_key_info().as_ref())))
}

/// SHA-256 of the SPKI. The hash comes from the TLS provider already in use,
/// so there is no second digest implementation to keep right.
fn sha256(bytes: &[u8]) -> [u8; 32] {
    let suite = rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .expect("the static suite is TLS 1.3");
    let digest = suite.common.hash_provider.hash(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Lowercase hex, the spelling a pin is written in.
fn lower_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Reads one file, or `None` when it is not there. Any other failure is an
/// error: a key that cannot be read right now is not a key that does not exist.
fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Creates one owner-only file and returns what it ends up holding.
///
/// The bytes go to a temporary name first, so a crash never leaves half a key,
/// and that file is owner-only from the moment it exists. It is then linked to
/// the real name, which fails when another process got there first: the daemon
/// and `siphon-daemon pair` can both be on their first run, and both must end
/// up with the same key.
///
/// On Windows the protection is the profile directory's ACL.
fn create_private(path: &Path, bytes: &[u8]) -> io::Result<Vec<u8>> {
    use std::io::Write as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    // Only a crashed process with this id could have left one behind.
    let _ = std::fs::remove_file(&temporary);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    let linked = std::fs::hard_link(&temporary, path);
    let _ = std::fs::remove_file(&temporary);
    match linked {
        Ok(()) => Ok(bytes.to_vec()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => std::fs::read(path),
        Err(error) => Err(error),
    }
}

/// Unix milliseconds, for the timestamps these files record.
#[must_use]
pub fn now_ms() -> u64 {
    u64::try_from(crate::time::now_ms()).unwrap_or_default()
}

/// One client the daemon accepts: an entry in `peers.json`.
///
/// The field names are the file's own, in snake case, because an operator
/// editing this file by hand is the supported revocation path — and the
/// supported way of adding a key whose owner is not around to pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    /// Stable within the file: the first 16 hex characters of `spki`, so an
    /// operator never has to invent one and a rewrite keeps it.
    pub id: String,
    /// What the client called itself when it paired. Display only.
    pub name: String,
    /// The SPKI SHA-256 as 64 lowercase hex characters.
    pub spki: Pin,
    /// Unix milliseconds.
    pub added_ms: u64,
    /// Unix milliseconds, refreshed at most once a minute per peer.
    pub last_seen_ms: u64,
}

/// The on-disk shape. `peers` is required: a misspelt key must be a parse
/// error, not a daemon that silently trusts nobody.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PeersFile {
    peers: Vec<Peer>,
}

/// The daemon's allowlist of client keys: `peers.json`.
///
/// Revocation is deleting an entry: the daemon's refresh picks that up within a
/// second, refuses the key from then on and closes any connection it still has.
/// The other direction (adding a key by hand) works the same way.
///
/// Every write is a read-modify-write of the whole file, so only the daemon's
/// loop makes them: two tasks doing it at once could undo a revocation or lose
/// a key that was just paired.
#[derive(Debug)]
pub struct Peers {
    path: PathBuf,
    peers: Vec<Peer>,
}

impl Peers {
    /// Reads the allowlist.
    ///
    /// A missing file is an empty allowlist, which is what a daemon that has
    /// never paired anybody has. A malformed one is an error: a silent empty
    /// list looks exactly like "everything was revoked" and would take an hour
    /// to diagnose, and a startup error names the file instead.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, Error> {
        let path = path.into();
        let file = crate::store::read::<PeersFile>(&path)?;
        Ok(Self::from_file(path, file))
    }

    /// [`Self::load`] with `compio::fs`: the way anything on the reactor reads
    /// this file.
    pub async fn load_async(path: impl Into<PathBuf>) -> Result<Self, Error> {
        let path = path.into();
        let file = crate::store::read_async::<PeersFile>(&path).await?;
        Ok(Self::from_file(path, file))
    }

    fn from_file(path: PathBuf, file: Option<PeersFile>) -> Self {
        // Pins parse (and validate) as they deserialize: a hand-written
        // `sha256:` prefix — the spelling `ui.json` stores — is accepted
        // and normalized on the next write, and an entry that could never
        // match fails the load rather than riding along.
        Self {
            path,
            peers: file.map_or_else(Vec::new, |file| file.peers),
        }
    }

    /// Every entry, in file order.
    #[must_use]
    pub fn entries(&self) -> &[Peer] {
        &self.peers
    }

    /// Whether one presented key is allowed to connect.
    #[must_use]
    pub fn allows(&self, spki: &Pin) -> bool {
        self.peers.iter().any(|peer| peer.spki == *spki)
    }

    /// Adds a key, or refreshes the name of one that is already allowed.
    pub fn add(&mut self, name: &str, spki: &Pin) -> Result<(), Error> {
        self.insert(name, spki);
        Self::write(&self.path, &self.peers)
    }

    /// [`Self::add`] with `compio::fs`.
    pub async fn add_async(&mut self, name: &str, spki: &Pin) -> Result<(), Error> {
        self.insert(name, spki);
        Self::write_async(&self.path, &self.peers).await
    }

    /// Adds one entry to this in-memory list without writing it.
    fn insert(&mut self, name: &str, spki: &Pin) {
        let now = now_ms();
        if let Some(index) = self.peers.iter().position(|peer| peer.spki == *spki) {
            let peer = &mut self.peers[index];
            name.clone_into(&mut peer.name);
            peer.last_seen_ms = now;
            return;
        }
        let id = spki.short_hex();
        self.peers.push(Peer {
            id,
            name: name.to_owned(),
            spki: *spki,
            added_ms: now,
            last_seen_ms: now,
        });
    }

    /// Records that one peer connected, at most once a minute.
    ///
    /// The throttle is what keeps a reconnect loop from rewriting the file on
    /// every retry: the field is "roughly when it last connected", not a log.
    pub async fn touch_async(&mut self, spki: &Pin) -> Result<(), Error> {
        if self.mark_seen(spki) {
            Self::write_async(&self.path, &self.peers).await?;
        }
        Ok(())
    }

    /// Whether `spki` was due a `last_seen_ms`, and stamps it when it was.
    fn mark_seen(&mut self, spki: &Pin) -> bool {
        const TOUCH_MS: u64 = 60_000;
        let now = now_ms();
        let Some(peer) = self.peers.iter_mut().find(|peer| peer.spki == *spki) else {
            return false;
        };
        if now.saturating_sub(peer.last_seen_ms) < TOUCH_MS {
            return false;
        }
        peer.last_seen_ms = now;
        true
    }

    fn write(path: &Path, peers: &[Peer]) -> Result<(), Error> {
        crate::store::write(
            path,
            &PeersFile {
                peers: peers.to_vec(),
            },
        )?;
        Ok(())
    }

    async fn write_async(path: &Path, peers: &[Peer]) -> Result<(), Error> {
        crate::store::write_async(
            path,
            &PeersFile {
                peers: peers.to_vec(),
            },
        )
        .await?;
        Ok(())
    }
}

/// The operator's answer for one pairing attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    /// No answer yet.
    #[default]
    Pending,
    /// The operator approved this attempt's code.
    Approved,
    /// The operator refused it.
    Denied,
}

/// The one attempt a pairing window is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingAttempt {
    /// The code the daemon derived for this handshake, as `XXX-XXX`.
    pub sas: Sas,
    /// The client's key, waiting to be added.
    pub spki: Pin,
    pub at_ms: u64,
    /// The operator's answer for this attempt. It lives with the attempt so an
    /// answer can never outlive the code it answered.
    #[serde(default)]
    pub decision: Decision,
}

impl PairingAttempt {
    /// Whether this is the attempt one client made. The code alone does not
    /// name it: see [`Sas`] for what a client can do to its own code.
    #[must_use]
    pub fn is_for(&self, sas: &Sas, spki: &Pin) -> bool {
        self.sas == *sas && self.spki == *spki
    }
}

/// A pairing window: open until `expires_ms`, for one attempt, or closed.
///
/// This is a file rather than daemon state because the two halves are two
/// processes. `siphon-daemon pair` creates it, the daemon's refresh reads it
/// into the verifier's snapshot so an unknown key is admitted while it is open,
/// the daemon writes the attempt's code into it, and `pair` writes the
/// operator's answer back. The window is the only thing that lets an unknown key
/// get as far as a provisional connection, so an expired window is the same as
/// no window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum PairingWindow {
    /// Unix milliseconds in `expires_ms`; open while it is in the future.
    Open {
        expires_ms: u64,
        /// The attempt the daemon saw, once one has connected.
        attempt: Option<PairingAttempt>,
    },
    /// Closed by the operator or the daemon. The record of the attempt is kept.
    Closed {
        expires_ms: u64,
        attempt: Option<PairingAttempt>,
    },
}

impl PairingWindow {
    #[must_use]
    pub const fn expires_ms(&self) -> u64 {
        match self {
            Self::Open { expires_ms, .. } | Self::Closed { expires_ms, .. } => *expires_ms,
        }
    }

    #[must_use]
    pub const fn attempt(&self) -> Option<&PairingAttempt> {
        match self {
            Self::Open { attempt, .. } | Self::Closed { attempt, .. } => attempt.as_ref(),
        }
    }

    const fn attempt_mut(&mut self) -> Option<&mut PairingAttempt> {
        match self {
            Self::Open { attempt, .. } => attempt.as_mut(),
            Self::Closed { .. } => None,
        }
    }

    /// Opens a fresh window, replacing any previous one.
    pub fn open(path: impl Into<PathBuf>, window: Duration) -> Result<Self, Error> {
        let path = path.into();
        let expires_ms = now_ms().saturating_add(u64::try_from(window.as_millis()).unwrap_or(0));
        let pairing = Self::Open {
            expires_ms,
            attempt: None,
        };
        pairing.save(&path)?;
        Ok(pairing)
    }

    /// Reads the window. A malformed or absent file is no window at all: this
    /// is ephemeral state, and failing closed is the only safe default.
    #[must_use]
    pub fn read(path: &Path) -> Option<Self> {
        crate::store::read(path).ok().flatten()
    }

    /// [`Self::read`] with `compio::fs`, for the reactor. Same rule: anything
    /// unreadable is no window.
    pub async fn read_async(path: &Path) -> Option<Self> {
        crate::store::read_async(path).await.ok().flatten()
    }

    /// Records one attempt's code, replacing an earlier attempt that nobody has
    /// answered yet.
    ///
    /// "One attempt at a time" is the file's own shape, so `siphon-daemon pair`
    /// has to notice a replacement and ask again. An answered attempt is not
    /// replaced: the client it was given to is about to use it.
    pub async fn record_attempt_async(path: &Path, sas: &Sas, spki: &Pin) -> Result<Self, Error> {
        let Some(mut pairing) = Self::read_async(path).await else {
            return Err(Error::Pairing("no pairing window is open".to_owned()));
        };
        pairing.set_attempt(*sas, spki)?;
        pairing.save_async(path).await?;
        Ok(pairing)
    }

    fn set_attempt(&mut self, sas: Sas, spki: &Pin) -> Result<(), Error> {
        let Self::Open { attempt, .. } = self else {
            return Err(Error::Pairing("the pairing window is closed".to_owned()));
        };
        if attempt
            .as_ref()
            .is_some_and(|attempt| attempt.decision != Decision::Pending)
        {
            return Err(Error::Pairing(
                "the pairing window already has its answer".to_owned(),
            ));
        }
        *attempt = Some(PairingAttempt {
            sas,
            spki: *spki,
            at_ms: now_ms(),
            decision: Decision::Pending,
        });
        Ok(())
    }

    /// Records the operator's answer for one attempt: this code from this key.
    ///
    /// `false` means the attempt on file is a different one by now, so nothing
    /// was answered and the operator has to be asked again.
    pub fn decide(path: &Path, asked: &PairingAttempt, approve: bool) -> Result<bool, Error> {
        let Some(mut pairing) = Self::read(path) else {
            return Err(Error::Pairing("no pairing window is open".to_owned()));
        };
        if !pairing.is_open() {
            return Err(Error::Pairing("the pairing window has expired".to_owned()));
        }
        let Some(attempt) = pairing.attempt_mut() else {
            return Err(Error::Pairing("no pairing attempt to answer".to_owned()));
        };
        if !attempt.is_for(&asked.sas, &asked.spki) {
            return Ok(false);
        }
        attempt.decision = if approve {
            Decision::Approved
        } else {
            Decision::Denied
        };
        pairing.save(path)?;
        Ok(true)
    }

    fn close_now(&mut self) {
        let expires_ms = now_ms();
        let attempt = self.attempt().cloned();
        *self = Self::Closed {
            expires_ms,
            attempt,
        };
    }

    /// Ends the window now, keeping the record of what happened in it.
    pub fn close(path: &Path) -> Result<(), Error> {
        if let Some(mut pairing) = Self::read(path) {
            pairing.close_now();
            pairing.save(path)?;
        }
        Ok(())
    }

    /// [`Self::close`] with `compio::fs`.
    pub async fn close_async(path: &Path) -> Result<(), Error> {
        if let Some(mut pairing) = Self::read_async(path).await {
            pairing.close_now();
            pairing.save_async(path).await?;
        }
        Ok(())
    }

    /// Whether the window still admits an unknown key.
    #[must_use]
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Open { expires_ms, .. } if *expires_ms > now_ms())
    }

    /// Whether the operator approved exactly this code from exactly this key,
    /// while the window is still open. An expired window approves nothing.
    #[must_use]
    pub fn approved(&self, sas: &Sas, spki: &Pin) -> bool {
        self.is_open()
            && self.attempt().is_some_and(|attempt| {
                attempt.decision == Decision::Approved && attempt.is_for(sas, spki)
            })
    }

    fn save(&self, path: &Path) -> Result<(), Error> {
        crate::store::write(path, self)?;
        Ok(())
    }

    async fn save_async(&self, path: &Path) -> Result<(), Error> {
        crate::store::write_async(path, self).await?;
        Ok(())
    }
}

/// Where one daemon's client trust lives **on disk**: its allowlist and its
/// pairing window.
///
/// Both processes (`daemon` and `pair`) build this from the same state
/// directory, which is the whole of how they share it. The QUIC verifier never
/// sees these paths, only the [`SharedTrust`] the daemon publishes from them.
#[derive(Debug, Clone)]
pub struct Trust {
    peers: PathBuf,
    pairing: PathBuf,
}

impl Trust {
    #[must_use]
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let dir = state_dir.as_ref();
        Self {
            peers: dir.join(PEERS_FILE),
            pairing: dir.join(PAIRING_FILE),
        }
    }

    #[must_use]
    pub fn peers(&self) -> &Path {
        &self.peers
    }

    #[must_use]
    pub fn pairing(&self) -> &Path {
        &self.pairing
    }

    /// Both files as one snapshot, read synchronously.
    ///
    /// This is for startup and `siphon-daemon pair`, neither of which is on the
    /// reactor. A malformed `peers.json` is an error here, which is what makes
    /// it a startup error; the reactor uses [`Self::refresh`].
    pub fn snapshot(&self) -> Result<TrustSnapshot, Error> {
        let peers = Peers::load(&self.peers)?;
        Ok(TrustSnapshot::new(
            peers.entries(),
            PairingWindow::read(&self.pairing).as_ref(),
        ))
    }

    /// Re-reads both files with `compio::fs` and publishes the result into
    /// `shared`, returning whether it changed.
    ///
    /// A malformed `peers.json` is an error and leaves the previous snapshot in
    /// place: somebody halfway through editing the file must not silently
    /// revoke every client. The startup check is where it is fatal.
    pub async fn refresh(&self, shared: &SharedTrust) -> Result<bool, Error> {
        let peers = Peers::load_async(&self.peers).await?;
        let window = PairingWindow::read_async(&self.pairing).await;
        Ok(shared.replace(TrustSnapshot::new(peers.entries(), window.as_ref())))
    }
}

/// The trust state as the verifier sees it: the allowed keys and whether a
/// pairing window is open, as of the last refresh.
///
/// A snapshot is comparable, so a refresh that parsed the same files into the
/// same value is a no-op rather than a wake-up for nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustSnapshot {
    /// Every allowed client key.
    peers: Vec<Pin>,
    /// When the pairing window closes, in Unix milliseconds, if one was open
    /// and unanswered at the last refresh.
    pairing_open_until_ms: Option<u64>,
}

impl TrustSnapshot {
    fn new(peers: &[Peer], window: Option<&PairingWindow>) -> Self {
        Self {
            peers: peers.iter().map(|peer| peer.spki).collect(),
            pairing_open_until_ms: window
                .filter(|window| {
                    window.is_open()
                        && window
                            .attempt()
                            .is_none_or(|attempt| attempt.decision == Decision::Pending)
                })
                .map(PairingWindow::expires_ms),
        }
    }

    /// Whether the allowlist names this key.
    #[must_use]
    pub fn allows(&self, spki: &Pin) -> bool {
        self.peers.iter().any(|peer| peer == spki)
    }

    /// When the pairing window closes, if it is still open.
    ///
    /// The snapshot cannot be re-read from inside the verifier, so expiry is
    /// decided here, against the clock, rather than being baked in at refresh
    /// time: a window that ran out between two refreshes is closed.
    #[must_use]
    pub fn pairing_open_until_ms(&self) -> Option<u64> {
        self.pairing_open_until_ms.filter(|until| *until > now_ms())
    }

    /// Whether an unknown key would be admitted for one pairing attempt.
    #[must_use]
    pub fn pairing_open(&self) -> bool {
        self.pairing_open_until_ms().is_some()
    }
}

/// The live [`TrustSnapshot`] the QUIC verifier consults.
///
/// rustls calls the verifier synchronously, on the reactor thread, so it must
/// not read a file: it takes this lock, compares and returns. The daemon's loop
/// re-reads the files once a second ([`Trust::refresh`]) and publishes a new
/// snapshot when their parsed value changed.
///
/// The mutex is rustls' `Send + Sync` requirement. Everything here runs on the
/// one compio thread, and the lock is never held across an `.await`.
#[derive(Debug, Clone, Default)]
pub struct SharedTrust(Arc<Mutex<TrustSnapshot>>);

impl SharedTrust {
    #[must_use]
    pub fn new(snapshot: TrustSnapshot) -> Self {
        Self(Arc::new(Mutex::new(snapshot)))
    }

    /// Whether the allowlist names this key as of the last refresh.
    #[must_use]
    pub fn allows(&self, spki: &Pin) -> bool {
        self.judge(spki) == Verdict::Allowed
    }

    /// What the snapshot says about one presented key.
    fn judge(&self, spki: &Pin) -> Verdict {
        // A poisoned lock means something else panicked, and every panic is
        // fatal here, so there is no healthy state to recover to: fail closed.
        let Ok(snapshot) = self.0.lock() else {
            return Verdict::Refused;
        };
        if snapshot.allows(spki) {
            Verdict::Allowed
        } else if snapshot.pairing_open() {
            Verdict::Pairing
        } else {
            Verdict::Refused
        }
    }

    /// Publishes a new snapshot, returning whether it differs from the old one.
    fn replace(&self, snapshot: TrustSnapshot) -> bool {
        let Ok(mut slot) = self.0.lock() else {
            return false;
        };
        if *slot == snapshot {
            return false;
        }
        *slot = snapshot;
        true
    }
}

/// What one snapshot says about a presented key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The key is in the allowlist.
    Allowed,
    /// Not in the allowlist, but a pairing window is open.
    Pairing,
    /// Neither: the handshake is refused.
    Refused,
}

/// The short authentication string for one handshake: six base32 characters (30
/// bits), written `XXX-XXX`.
///
/// The seed is the TLS exporter (`export_keying_material`), which covers the
/// handshake up to the server's Finished: both key shares and the daemon's
/// certificate. A man in the middle terminates TLS on each leg, so the two legs
/// have different seeds and the two screens show different codes. A code made
/// from the two public keys alone would be the same on both legs.
///
/// The exporter does not cover the client's certificate, so both pins are mixed
/// in. That leaves one thing the code does not prove on its own: a client knows
/// its seed before it sends its certificate, so it could try keys until it hits
/// a code it has already seen. An answer is therefore for a code *and* a key
/// ([`PairingAttempt::is_for`]), and `siphon-daemon pair` asks again when the
/// key behind a code changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sas(u32);

impl Sas {
    /// Derives the code for one handshake from its exporter seed and both pins.
    #[must_use]
    pub fn derive(seed: &[u8], server_spki: &Pin, client_spki: &Pin) -> Self {
        let mut material = Vec::with_capacity(seed.len() + 64);
        material.extend_from_slice(seed);
        material.extend_from_slice(server_spki.bytes());
        material.extend_from_slice(client_spki.bytes());
        let digest = sha256(&material);
        let packed = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        Self(packed & 0x3fff_ffff)
    }

    /// Parses a code a person typed: case, the hyphen and stray spaces
    /// are not part of the comparison.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut value = 0u32;
        let mut count = 0u32;
        for character in text.chars() {
            if character == '-' || character.is_whitespace() {
                continue;
            }
            if count >= 6 {
                return None;
            }
            let upper = character.to_ascii_uppercase();
            let byte = u8::try_from(upper).ok()?;
            let slot = SAS_ALPHABET
                .iter()
                .position(|&candidate| candidate == byte)?;
            value |= u32::try_from(slot).unwrap_or_default() << (25 - count * 5);
            count += 1;
        }
        (count == 6).then_some(Self(value))
    }
}

impl std::fmt::Display for Sas {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for index in 0..6u32 {
            if index == 3 {
                formatter.write_str("-")?;
            }
            let shift = 25 - index * 5;
            let slot = usize::try_from((self.0 >> shift) & 0x1f).unwrap_or(0);
            formatter.write_str(std::str::from_utf8(&[SAS_ALPHABET[slot]]).unwrap_or("?"))?;
        }
        Ok(())
    }
}

impl Serialize for Sas {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Sas {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom("not a valid pairing code"))
    }
}

/// The code for this connection, from whichever side is asking.
///
/// Both sides call the same exporter with the same label, so they get the same
/// seed; the pin order is fixed (daemon first) so the two arguments agree.
fn session_sas(connection: &Connection, local_pin: &Pin, peer_pin: &Pin) -> Result<Sas, Error> {
    let mut seed = [0u8; 32];
    connection
        .export_keying_material(&mut seed, SAS_LABEL, SAS_CONTEXT)
        .map_err(|_| Error::NoExporter)?;
    let (server_pin, client_pin) = if connection.side().is_server() {
        (local_pin, peer_pin)
    } else {
        (peer_pin, local_pin)
    };
    Ok(Sas::derive(&seed, server_pin, client_pin))
}

/// The peer's SPKI pin, from the certificate chain the handshake exchanged.
fn peer_pin(connection: &Connection) -> Result<Pin, Error> {
    let chain = connection.peer_identity().ok_or(Error::NoPeerCertificate)?;
    let cert = chain.first().ok_or(Error::NoPeerCertificate)?;
    pin_of(cert)
}

/// Accepts a client certificate only if the snapshot allows its SPKI, or while
/// the snapshot says a pairing window is open.
///
/// The window's exception is the only way a key ever gets into `peers.json`:
/// without it the daemon could never accept a client it does not already know,
/// so pairing would be impossible rather than merely closed.
///
/// It reads [`SharedTrust`] and nothing else, which says why.
#[derive(Debug)]
struct Allowlisted {
    trust: SharedTrust,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for Allowlisted {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // There is no CA to name: the pin is the key, not an issuer.
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let presented =
            pin_of(end_entity).map_err(|error| rustls::Error::General(error.to_string()))?;
        match self.trust.judge(&presented) {
            Verdict::Allowed => Ok(ClientCertVerified::assertion()),
            Verdict::Pairing => {
                // The listener decides whether this connection is provisional;
                // the verifier only lets it through so the typed code can be
                // exchanged.
                info!(target: "rpc", pin = %presented, "quic: unknown client admitted by the pairing window");
                Ok(ClientCertVerified::assertion())
            }
            Verdict::Refused => {
                warn!(target: "rpc", pin = %presented, "quic: refused a client that is not in peers.json");
                Err(rustls::Error::General(format!(
                    "siphon: {presented} is not a paired client"
                )))
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// The QUIC server configuration: TLS 1.3, our certificate, a client
/// certificate the snapshot must allow, ALPN `riffle/1`, no 0-RTT.
fn server_config(
    identity: &Identity,
    trust: SharedTrust,
) -> Result<compio_quic::ServerConfig, Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = Arc::new(Allowlisted {
        trust,
        algorithms: provider.signature_verification_algorithms,
    });
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(Error::Tls)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![identity.cert.clone()],
            PrivateKeyDer::Pkcs8(identity.key.clone_key()),
        )
        .map_err(Error::Tls)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;
    // No resumption and no 0-RTT, for the same reason the client refuses
    // them: a resumed handshake never presents the certificate.
    tls.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    tls.send_tls13_tickets = 0;
    let crypto = compio_quic::crypto::rustls::QuicServerConfig::try_from(tls)
        .map_err(|error| Error::Config(error.to_string()))?;
    let mut config = compio_quic::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(transport_config());
    Ok(config)
}

/// The key a refused daemon presented.
///
/// rustls reports a certificate refusal as a TLS alert, not as the value the
/// verifier returned, so the typed answer is kept beside the handshake and
/// read when it fails. The lock is rustls' `Send + Sync` requirement, not a
/// shared reactor resource: everything here runs on the one compio thread.
#[derive(Debug, Default)]
struct Refusal(Mutex<Option<Pin>>);

impl Refusal {
    fn record(&self, presented: Pin) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(presented);
        }
    }

    fn take(&self) -> Option<Pin> {
        self.0.lock().ok().and_then(|mut slot| slot.take())
    }
}

/// Accepts one certificate only if its SPKI hashes to the pin.
#[derive(Debug)]
struct Pinned {
    pin: Pin,
    algorithms: WebPkiSupportedAlgorithms,
    refusal: Arc<Refusal>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let presented =
            pin_of(end_entity).map_err(|error| rustls::Error::General(error.to_string()))?;
        if presented != self.pin {
            self.refusal.record(presented);
            return Err(rustls::Error::General(format!(
                "siphon: the pinned key is {}, the daemon presented {presented}",
                self.pin
            )));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn client_config(
    pin: Pin,
    identity: &Identity,
) -> Result<(compio_quic::ClientConfig, Arc<Refusal>), Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let refusal = Arc::new(Refusal::default());
    let verifier = Arc::new(Pinned {
        pin,
        algorithms: provider.signature_verification_algorithms,
        refusal: Arc::clone(&refusal),
    });
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(Error::Tls)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(
            vec![identity.cert.clone()],
            PrivateKeyDer::Pkcs8(identity.key.clone_key()),
        )
        .map_err(Error::Tls)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    // No resumption and no 0-RTT: both would skip the certificate on exactly
    // the reconnects the pin exists to check.
    tls.enable_early_data = false;
    tls.resumption = rustls::client::Resumption::disabled();
    let crypto = compio_quic::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|error| Error::Config(error.to_string()))?;
    let mut config = compio_quic::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport_config());
    Ok((config, refusal))
}

/// A server endpoint bound to one of `network.listen`.
pub struct Listener {
    endpoint: Endpoint,
}

impl Listener {
    /// Binds one address and is ready to accept.
    ///
    /// `trust` is the live snapshot, not the files: a window opened after the
    /// listener started admits one pairing attempt as soon as the daemon's next
    /// refresh publishes it, and no handshake ever waits on a disk read.
    pub async fn bind(
        addr: impl ToSocketAddrsAsync,
        identity: &Identity,
        trust: SharedTrust,
    ) -> Result<Self, Error> {
        let config = server_config(identity, trust)?;
        let endpoint = Endpoint::server(addr, config).await?;
        Ok(Self { endpoint })
    }

    /// The address the OS actually bound (the port is ephemeral in tests).
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// The next handshake that reached us. `None` means the endpoint closed.
    pub async fn incoming(&self) -> Option<Incoming> {
        self.endpoint.wait_incoming().await
    }
}

/// Why one datagram was not queued.
///
/// Datagrams are unreliable, so `Ok` from [`Datagrams::send_wait`] means "queued",
/// never "delivered"; these are the three ways the connection refuses one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DatagramError {
    /// The payload is over the budget [`Datagrams::max_size`] reports right now.
    #[error("the datagram is {len} bytes, this connection carries at most {max}")]
    TooLarge { len: usize, max: usize },
    /// DATAGRAM was not negotiated: the peer did not advertise
    /// `max_datagram_frame_size`, or local support is off. Never a silent drop.
    #[error("the connection does not carry datagrams")]
    Unsupported,
    /// The connection is gone, so nothing can be queued any more.
    #[error("the connection is closed")]
    Closed,
}

/// The datagram half of one connection: the media lane's carrier.
///
/// A cloneable handle over the connection the control stream rides on. quinn's
/// `send_datagram` and `recv_datagram` both take `&self` and own the connection
/// internally, so there is no `Rc<RefCell<..>>` here and no borrow to hold
/// across an `.await`: a clone of [`Connection`] is all the ownership the
/// channel needs. Sharing the connection is the point — media datagrams and
/// control frames are multiplexed by QUIC, so a full video access unit cannot
/// delay a `Request`.
#[derive(Debug, Clone)]
pub struct Datagrams {
    connection: Connection,
}

impl Datagrams {
    /// Queues one application datagram, waiting for buffer space instead of
    /// discarding older queued datagrams to make room. A whole segment is far
    /// larger than the send buffer, so getting a burst through needs the wait.
    ///
    /// `payload` is copied: quinn frees a datagram only once it has transmitted
    /// it, so it cannot borrow the caller's buffer. Use [`Self::max_size`] to
    /// size a fragment before this is called; the check here is the last word.
    pub async fn send_wait(&self, payload: &[u8]) -> Result<(), DatagramError> {
        self.connection
            .send_datagram_wait(Bytes::copy_from_slice(payload))
            .await
            .map_err(|error| match error {
                SendDatagramError::TooLarge => DatagramError::TooLarge {
                    len: payload.len(),
                    max: self.connection.max_datagram_size().unwrap_or(0),
                },
                SendDatagramError::UnsupportedByPeer | SendDatagramError::Disabled => {
                    DatagramError::Unsupported
                }
                SendDatagramError::ConnectionLost(_) => DatagramError::Closed,
            })
    }

    /// The largest payload [`Self::send_wait`] accepts right now, or `None` when the
    /// peer did not advertise DATAGRAM.
    ///
    /// The number is already the application payload budget: quinn subtracts
    /// the DATAGRAM frame header and this path's QUIC and IP overhead from the
    /// smaller of the peer's `max_datagram_frame_size` and the current path
    /// MTU. It moves with path-MTU discovery, so read it when a fragment is
    /// sized rather than caching it for the life of the connection.
    #[must_use]
    pub fn max_size(&self) -> Option<usize> {
        self.connection.max_datagram_size()
    }

    /// Bytes that were queued and have not left yet.
    #[must_use]
    pub fn waiting(&self) -> usize {
        DATAGRAM_SEND_BUFFER.saturating_sub(self.connection.datagram_send_buffer_space())
    }

    /// The round trip now, and how many packets were lost so far.
    #[must_use]
    pub fn path(&self) -> (Duration, u64) {
        let path = self.connection.stats().path;
        (path.rtt, path.lost_packets)
    }

    /// The next datagram, or `None` once the connection is closed.
    ///
    /// Nothing is invented on a timeout and nothing is reordered: a lost
    /// datagram simply never appears here.
    pub async fn recv(&self) -> Option<Bytes> {
        self.connection.recv_datagram().await.ok()
    }

    /// Ends the whole connection, control stream included.
    ///
    /// Dropping the handles is not enough: a read in flight owns one of them,
    /// so the peer would not hear that it was dropped.
    pub fn close(&self) {
        self.connection.close(compio_quic::VarInt::from_u32(0), &[]);
    }
}

/// One established connection: the control stream plus what the handshake
/// proves about the peer.
///
/// The pin is the peer's key and the code is the pairing string for *this*
/// handshake. A normal connection only needs the pin (to look it up in the
/// allowlist); a provisional one sends the code back.
pub struct Session {
    datagrams: Datagrams,
    reader: Reader,
    writer: Writer,
    pin: Pin,
    sas: Sas,
}

impl Session {
    /// The peer's SPKI SHA-256.
    #[must_use]
    pub const fn pin(&self) -> &Pin {
        &self.pin
    }

    /// The code both sides derived. Compare it, then either send it back as a
    /// `PairConfirm` or ignore it.
    #[must_use]
    pub const fn sas(&self) -> &Sas {
        &self.sas
    }

    /// The two halves of the control stream, and the datagram channel of the
    /// connection they ride on.
    #[must_use]
    pub fn into_parts(self) -> (Reader, Writer, Datagrams) {
        (self.reader, self.writer, self.datagrams)
    }
}

/// A completed handshake whose control stream has not been taken yet.
///
/// Split from [`Session`] because the daemon has to decide what the connection
/// may be — and, for an unknown key, publish the pairing code — *before* it
/// waits for the first frame. A client that is pairing sends nothing until the
/// operator has compared the code, so waiting for the stream first would
/// deadlock the one thing pairing needs.
pub struct Handshake {
    connection: Connection,
    pin: Pin,
    sas: Sas,
}

impl Handshake {
    /// The peer's SPKI SHA-256.
    #[must_use]
    pub const fn pin(&self) -> &Pin {
        &self.pin
    }

    /// The code both sides derived for this handshake.
    #[must_use]
    pub const fn sas(&self) -> &Sas {
        &self.sas
    }

    /// Whether the peer opens its control stream within `wait`.
    ///
    /// A client that is pairing stays silent until a person has compared the
    /// code. One that speaks straight away does not know it is pairing.
    pub async fn speaks_within(&self, wait: Duration) -> bool {
        compio::time::timeout(wait, self.connection.accept_bi())
            .await
            .is_ok()
    }

    /// Waits for the control stream and takes both halves of it.
    ///
    /// quinn does not announce a bidirectional stream until it carries bytes,
    /// so this completes when the peer writes its first frame (`Hello`, or
    /// `PairConfirm` on a provisional connection).
    pub async fn stream(self) -> Result<Session, Error> {
        let (send, recv) = self
            .connection
            .accept_bi()
            .await
            .map_err(|error| Error::Stream(error.to_string()))?;
        Ok(Session {
            datagrams: Datagrams {
                connection: self.connection,
            },
            reader: Reader {
                _endpoint: None,
                recv,
            },
            writer: Writer { send },
            pin: self.pin,
            sas: self.sas,
        })
    }
}

/// Completes one incoming handshake: certificate, exporter, both pins.
///
/// One bidirectional stream is the control plane and the connection's datagram
/// channel is the media lane's; the [`Connection`] is kept in the [`Session`]
/// so both are reachable from one handle.
pub async fn accept(incoming: Incoming, identity: &Identity) -> Result<Handshake, Error> {
    let connection = compio::time::timeout(HANDSHAKE_TIMEOUT, incoming.into_future())
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|error| Error::Connect(error.to_string()))?;
    let pin = peer_pin(&connection)?;
    let sas = session_sas(&connection, identity.pin(), &pin)?;
    Ok(Handshake {
        connection,
        pin,
        sas,
    })
}

/// Opens the client side: resolve, handshake against the pin, one stream.
///
/// The returned [`Session`] carries both halves of the connection: the control
/// stream and the datagram channel.
///
/// `pin` is the daemon's SPKI SHA-256. It is a parameter here on purpose:
/// where a UI keeps it (`ui.json`'s `Connection::Remote`) is the pairing
/// screen's business. `identity` is this client's key, which the daemon
/// either has in `peers.json` or is about to add.
///
/// A name can resolve to several addresses, and the daemon may listen on only
/// one family, so each address is tried in turn with a share of the timeout. A
/// daemon that answers with the wrong key ends the search.
pub async fn connect(addr: &str, pin: &Pin, identity: &Identity) -> Result<Session, Error> {
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs_async().await?.collect();
    connect_any(&addrs, pin, identity, HANDSHAKE_TIMEOUT).await
}

async fn connect_any(
    addrs: &[SocketAddr],
    pin: &Pin,
    identity: &Identity,
    timeout: Duration,
) -> Result<Session, Error> {
    let deadline = Instant::now() + timeout;
    let mut failure = Error::Unresolved;
    for (index, remote) in addrs.iter().enumerate() {
        let left = u32::try_from(addrs.len() - index).unwrap_or(u32::MAX);
        let wait = deadline.saturating_duration_since(Instant::now()) / left;
        match connect_to(*remote, pin, identity, wait).await {
            Ok(session) => return Ok(session),
            Err(error @ Error::PinMismatch { .. }) => return Err(error),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

async fn connect_to(
    remote: SocketAddr,
    pin: &Pin,
    identity: &Identity,
    wait: Duration,
) -> Result<Session, Error> {
    let (config, refusal) = client_config(*pin, identity)?;
    let bind = if remote.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let endpoint = Endpoint::client(bind).await?;
    let connecting = endpoint
        .connect(remote, SERVER_NAME, Some(config))
        .map_err(|error| Error::Connect(error.to_string()))?;
    let connection = compio::time::timeout(wait, connecting)
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|error| {
            refusal.take().map_or_else(
                || Error::Connect(error.to_string()),
                |presented| Error::PinMismatch {
                    expected: *pin,
                    presented,
                },
            )
        })?;
    let peer = peer_pin(&connection)?;
    let sas = session_sas(&connection, identity.pin(), &peer)?;
    let (send, recv) = connection
        .open_bi()
        .map_err(|error| Error::Stream(error.to_string()))?;
    Ok(Session {
        datagrams: Datagrams { connection },
        reader: Reader {
            _endpoint: Some(endpoint),
            recv,
        },
        writer: Writer { send },
        pin: peer,
        sas,
    })
}

/// The read half of the control stream. Its own handle, so it can be armed
/// while a write is in flight.
pub struct Reader {
    /// Client-side only: the endpoint owns the UDP socket, so it must outlive
    /// the connection. A server's [`Listener`] already does that.
    _endpoint: Option<Endpoint>,
    recv: RecvStream,
}

impl AsyncRead for Reader {
    async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
        self.recv.read(buf).await
    }
}

/// The write half.
pub struct Writer {
    send: SendStream,
}

impl AsyncWrite for Writer {
    async fn write<B: IoBuf>(&mut self, buf: B) -> BufResult<usize, B> {
        self.send.write(buf).await
    }

    async fn flush(&mut self) -> io::Result<()> {
        self.send.flush().await
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        self.send.shutdown().await
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("tls: {0}")]
    Tls(#[from] rustls::Error),
    #[error("store: {0}")]
    Store(#[from] crate::store::StoreError),
    #[error("quic: {0}")]
    Config(String),
    #[error("identity: {0}")]
    Identity(String),
    #[error("pairing: {0}")]
    Pairing(String),
    #[error("the daemon presented {presented}, but the pinned key is {expected}")]
    PinMismatch { expected: Pin, presented: Pin },
    #[error("a pin is required to connect to a remote daemon")]
    PinMissing,
    #[error("the pin must be 64 hex characters, got {0:?}")]
    PinMalformed(String),
    #[error("the peer presented no certificate")]
    NoPeerCertificate,
    #[error("the connection exposed no TLS exporter")]
    NoExporter,
    #[error("connect: {0}")]
    Connect(String),
    #[error("the handshake timed out")]
    Timeout,
    #[error("the address did not resolve")]
    Unresolved,
    #[error("stream: {0}")]
    Stream(String),
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::path::PathBuf;

    use futures_util::future::join;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("siphon-quic-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// An allowlist with one key in it, at the path a daemon would read, and
    /// the snapshot a listener would consult.
    fn allow(dir: &Path, pin: &Pin) -> SharedTrust {
        let trust = Trust::new(dir);
        let mut peers = Peers::load(trust.peers()).expect("empty allowlist");
        peers.add("test client", pin).expect("add the client");
        SharedTrust::new(trust.snapshot().expect("snapshot"))
    }

    /// A verifier reading one snapshot, so a test can ask it directly instead
    /// of going through a handshake.
    fn verifier(trust: SharedTrust) -> Allowlisted {
        Allowlisted {
            trust,
            algorithms: rustls::crypto::aws_lc_rs::default_provider()
                .signature_verification_algorithms,
        }
    }

    /// Completes one incoming handshake and takes its control stream.
    async fn establish(incoming: Incoming, identity: &Identity) -> Result<Session, Error> {
        accept(incoming, identity).await?.stream().await
    }

    fn code(text: &str) -> Sas {
        Sas::parse(text).expect("code")
    }

    /// A pin made of one repeated byte, written as two hex characters.
    fn pin(byte: &str) -> Pin {
        Pin::parse(&byte.repeat(32)).expect("pin")
    }

    /// Both identities and a listener that allows the client's key.
    async fn endpoints(dir: &Path) -> (Identity, Identity, Listener, String) {
        let identity = Identity::load_or_create(dir).expect("identity");
        let client = Identity::load_or_create_client(&dir.join("ui")).expect("client");
        let trust = allow(dir, client.pin());
        let listener = Listener::bind("127.0.0.1:0", &identity, trust)
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr").to_string();
        (identity, client, listener, addr)
    }

    type Load = fn(&Path) -> Result<Identity, Error>;

    #[test]
    fn the_identity_is_stable_and_the_key_is_owner_only() {
        let dir = scratch("identity");
        let kinds: [(Load, &str); 2] = [
            (Identity::load_or_create, KEY_FILE),
            (Identity::load_or_create_client, CLIENT_KEY_FILE),
        ];
        let pins = kinds.map(|(load, key_file)| {
            let first = *load(&dir).expect("first identity").pin();
            assert_eq!(first, *load(&dir).expect("second identity").pin());
            let key = std::fs::metadata(dir.join(key_file)).expect("key metadata");
            assert!(key.is_file());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                let mode = key.permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "the QUIC key must not be group/world readable");
            }
            first
        });
        assert_ne!(
            pins[0], pins[1],
            "the daemon and the client must not share a key"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Half an identity is never replaced by a new key: every paired client
    /// would refuse the daemon, or the daemon every client.
    #[test]
    fn a_damaged_identity_keeps_its_key_or_is_an_error() {
        let dir = scratch("identity-damaged");
        let pin = *Identity::load_or_create(&dir).expect("identity").pin();
        let key = std::fs::read(dir.join(KEY_FILE)).expect("key");

        // The certificate is only a wrapper, so it is issued again.
        std::fs::remove_file(dir.join(CERT_FILE)).expect("remove");
        assert_eq!(
            *Identity::load_or_create(&dir).expect("re-issued").pin(),
            pin
        );

        // A path that exists and cannot be read as a file.
        std::fs::remove_file(dir.join(KEY_FILE)).expect("remove");
        std::fs::create_dir(dir.join(KEY_FILE)).expect("block the key");
        assert!(Identity::load_or_create(&dir).is_err());
        std::fs::remove_dir(dir.join(KEY_FILE)).expect("unblock the key");

        // The key is gone and the certificate says there was one.
        assert!(Identity::load_or_create(&dir).is_err());

        std::fs::write(dir.join(KEY_FILE), key).expect("restore");
        assert_eq!(
            *Identity::load_or_create(&dir).expect("restored").pin(),
            pin
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wrong_pin_is_refused_with_the_typed_error() {
        let dir = scratch("mismatch");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            // The client's key is allowed, so the refusal can only be the pin:
            // otherwise the server's client-certificate check would fail first
            // and the client would see a plain handshake error.
            let (identity, client_identity, listener, addr) = endpoints(&dir).await;
            let wrong = pin("00");
            // The server has to complete its side of the handshake, or the
            // client would time out before it ever sees the certificate.
            let accept = async {
                if let Some(incoming) = listener.incoming().await {
                    let _ = establish(incoming, &identity).await;
                }
            };
            let (client, ()) = join(connect(&addr, &wrong, &client_identity), accept).await;
            match client {
                Ok(_) => panic!("a wrong pin must not produce a stream"),
                Err(Error::PinMismatch {
                    expected,
                    presented,
                }) => {
                    assert_eq!(expected, wrong);
                    assert_eq!(presented, *identity.pin());
                }
                Err(other) => panic!("expected a pin mismatch, got {other}"),
            }
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_or_malformed_pin_never_reaches_the_network() {
        // Parsing is the gate now: `connect` only ever sees a `Pin`, so a
        // missing or malformed spelling fails here, before any network.
        assert!(matches!(Pin::parse(""), Err(Error::PinMissing)));
        assert!(matches!(
            Pin::parse("not-a-pin"),
            Err(Error::PinMalformed(_))
        ));
    }

    #[test]
    fn a_pinned_connection_carries_a_frame() {
        use crate::riffle::codec;
        use crate::riffle::protocol::ClientMessage;
        use crate::riffle::protocol::MAGIC;
        use crate::riffle::protocol::PROTOCOL_VERSION;

        let dir = scratch("frame");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let (identity, client_identity, listener, addr) = endpoints(&dir).await;
            // The `sha256:` spelling is what a UI may persist beside the key.
            let pin = Pin::parse(&format!("sha256:{}", identity.pin())).expect("pin");
            let hello = ClientMessage::Hello {
                magic: MAGIC,
                protocol: PROTOCOL_VERSION,
                app_version: "test".to_owned(),
            };
            // A bidirectional stream is not announced to the peer until it
            // carries bytes, so the client writes its first frame before the
            // server is expected to have a stream to accept.
            let client_fut = async {
                let mut session = connect(&addr, &pin, &client_identity)
                    .await
                    .expect("client");
                codec::write(&mut session.writer, &hello)
                    .await
                    .expect("write hello");
                session
            };
            let accept =
                async { establish(listener.incoming().await.expect("incoming"), &identity).await };
            let (mut client, server) = join(client_fut, accept).await;
            let mut server = server.expect("server");
            // Both sides of one handshake derive the same code, which is the
            // whole pairing proof.
            assert_eq!(client.sas(), server.sas());
            assert_eq!(server.pin(), client_identity.pin());
            assert_eq!(client.pin(), identity.pin());

            let mut reader = codec::FrameReader::new();
            let received: ClientMessage =
                reader.read(&mut server.reader).await.expect("read hello");
            assert!(matches!(
                received,
                ClientMessage::Hello { magic, protocol, .. }
                    if magic == MAGIC && protocol == PROTOCOL_VERSION
            ));

            let welcome = crate::riffle::protocol::ServerMessage::Welcome {
                protocol: PROTOCOL_VERSION,
                server_version: "test".to_owned(),
            };
            codec::write(&mut server.writer, &welcome)
                .await
                .expect("write welcome");
            let mut reader = codec::FrameReader::new();
            let received: crate::riffle::protocol::ServerMessage =
                reader.read(&mut client.reader).await.expect("read welcome");
            assert!(matches!(
                received,
                crate::riffle::protocol::ServerMessage::Welcome { .. }
            ));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// No allowlist entry and no window: the client certificate is refused
    /// during the handshake, so the daemon never gets a connection to serve.
    ///
    /// The assertion is on the server side because a QUIC client can finish its
    /// own half of the handshake before the server's verdict arrives; what is
    /// deterministic is that the server never completes it.
    #[test]
    fn an_unpaired_client_is_refused_by_the_handshake() {
        let dir = scratch("refused");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let identity = Identity::load_or_create(&dir).expect("identity");
            let client_identity = Identity::load_or_create_client(&dir.join("ui")).expect("client");
            // No allowlist entry and no window: an empty snapshot, which is
            // exactly what a daemon that has never paired anybody has.
            let trust = SharedTrust::default();
            let listener = Listener::bind("127.0.0.1:0", &identity, trust)
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("local addr").to_string();
            let accept = async {
                match listener.incoming().await {
                    Some(incoming) => establish(incoming, &identity).await.map(|_| ()),
                    None => Err(Error::Connect("the endpoint closed".to_owned())),
                }
            };
            let (client, server) =
                join(connect(&addr, identity.pin(), &client_identity), accept).await;
            assert!(
                server.is_err(),
                "an unpaired key must not complete its handshake"
            );
            drop(client);
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The code is a function of the exporter seed and both keys, which is what
    /// makes two MITM legs disagree.
    #[test]
    fn the_code_is_deterministic_and_bound_to_both_keys() {
        let seed = [7u8; 32];
        let daemon = Pin::parse(&"aa".repeat(32)).expect("pin");
        let client = Pin::parse(&"bb".repeat(32)).expect("pin");
        let first = Sas::derive(&seed, &daemon, &client);
        assert_eq!(first, Sas::derive(&seed, &daemon, &client));
        assert_eq!(first.to_string().len(), 7);
        assert_eq!(first.to_string().as_bytes()[3], b'-');
        assert!(
            first
                .to_string()
                .chars()
                .filter(|c| *c != '-')
                .all(|c| SAS_ALPHABET.contains(&u8::try_from(c).unwrap_or(0)))
        );

        // Either key, either order, and the seed itself: all four change it.
        assert_ne!(
            first,
            Sas::derive(&seed, &daemon, &Pin::parse(&"cc".repeat(32)).expect("pin"))
        );
        assert_ne!(
            first,
            Sas::derive(&seed, &Pin::parse(&"cc".repeat(32)).expect("pin"), &client)
        );
        assert_ne!(first, Sas::derive(&seed, &client, &daemon));
        assert_ne!(first, Sas::derive(&[8u8; 32], &daemon, &client));
    }

    /// The typed code is the daemon's, as a person reads it: case, the hyphen
    /// and stray spaces are not part of the comparison.
    #[test]
    fn a_typed_code_is_compared_without_its_formatting() {
        let derived = code("7K4Q-2M");
        for typed in ["7k4q-2m", " 7K4Q2M ", "7K4-Q2M"] {
            assert_eq!(Sas::parse(typed), Some(derived));
        }
        assert_ne!(code("7K4Q-2N"), derived);
        assert_eq!(Sas::parse(""), None);
        assert_eq!(Sas::parse("7K4Q-2"), None);
        assert_eq!(Sas::parse("7K4Q-2MM"), None);
    }

    #[test]
    fn the_allowlist_round_trips_and_revokes_by_deleting_an_entry() {
        let dir = scratch("peers");
        let trust = Trust::new(&dir);
        assert_eq!(
            Peers::load(trust.peers())
                .expect("a missing file is an empty allowlist")
                .entries(),
            []
        );

        let key = Pin::parse(&"ab".repeat(32)).expect("pin");
        Peers::load(trust.peers())
            .expect("empty")
            .add("laptop", &key)
            .expect("add");
        let peers = Peers::load(trust.peers()).expect("read back");
        assert!(peers.allows(&key));
        assert_eq!(peers.entries()[0].spki, key);
        assert_eq!(peers.entries()[0].id, key.to_string()[..16]);
        assert!(peers.entries()[0].added_ms > 0);
        assert!(!peers.allows(&Pin::parse(&"cd".repeat(32)).expect("pin")));
        // The file is the operator's, so it is the documented shape.
        let text = std::fs::read_to_string(trust.peers()).expect("read");
        assert!(text.contains("\"peers\""));
        assert!(text.contains("\"last_seen_ms\""));
        assert!(text.contains("\"added_ms\""));

        std::fs::write(trust.peers(), r#"{"peers":[]}"#).expect("revoke");
        assert!(!Peers::load(trust.peers()).expect("reload").allows(&key));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_malformed_allowlist_is_an_error_not_an_empty_list() {
        let dir = scratch("peers-broken");
        let trust = Trust::new(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        for broken in [
            r#"{"peer":[]}"#,
            r#"{"peers":[{"id":"a","name":"b","spki":"not-a-pin","added_ms":0,"last_seen_ms":0}]}"#,
            "not json",
        ] {
            std::fs::write(trust.peers(), broken).expect("write");
            assert!(
                Peers::load(trust.peers()).is_err(),
                "{broken} must be rejected"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An answer is for one code from one key, in a window that is still open.
    #[test]
    fn a_window_approves_only_the_attempt_it_was_asked_about() {
        let dir = scratch("window");
        let path = Trust::new(&dir).pairing().to_owned();
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let record = |sas: Sas, spki: Pin| {
                let path = path.clone();
                async move {
                    PairingWindow::record_attempt_async(&path, &sas, &spki)
                        .await
                        .map(|window| window.attempt().cloned().expect("the recorded attempt"))
                }
            };
            let read = || PairingWindow::read(&path).expect("read");
            let (first, second) = (code("ABC-123"), code("XYZ-789"));
            PairingWindow::open(&path, Duration::from_mins(1)).expect("open");

            // An unanswered attempt is replaced, and the answer meant for it is
            // not taken, not even when the new client has the same code.
            let asked = record(first, pin("ee")).await.expect("attempt");
            record(first, pin("ff")).await.expect("replacement");
            assert!(!PairingWindow::decide(&path, &asked, true).expect("decide"));
            assert!(!read().approved(&first, &pin("ee")));
            assert!(!read().approved(&first, &pin("ff")));

            let asked = record(second, pin("ee")).await.expect("attempt");
            assert!(PairingWindow::decide(&path, &asked, true).expect("decide"));
            assert!(read().approved(&second, &pin("ee")));
            assert!(!read().approved(&second, &pin("ff")), "another key");
            assert!(!read().approved(&first, &pin("ee")), "another code");

            // An answered attempt is not replaced.
            assert!(record(first, pin("ff")).await.is_err());
            assert!(read().approved(&second, &pin("ee")));

            // The same answer in a window whose time is up.
            let mut expired = read();
            let PairingWindow::Open { expires_ms, .. } = &mut expired else {
                panic!("the window is open");
            };
            *expires_ms = now_ms();
            assert!(!expired.is_open());
            assert!(!expired.approved(&second, &pin("ee")));

            PairingWindow::close(&path).expect("close");
            assert!(!read().is_open());
            assert!(!read().approved(&second, &pin("ee")));
            assert!(record(first, pin("ff")).await.is_err());
            assert!(PairingWindow::decide(&path, &asked, true).is_err());
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The snapshot is only republished when its value changed: the tick may
    /// re-read the same files any number of times.
    #[test]
    fn an_unchanged_snapshot_is_not_republished() {
        let snapshot = TrustSnapshot::new(&[], None);
        let shared = SharedTrust::new(snapshot.clone());
        assert!(!shared.replace(snapshot.clone()), "same value is a no-op");

        let mut changed = snapshot;
        changed.pairing_open_until_ms = Some(now_ms() + 1_000);
        assert!(shared.replace(changed.clone()), "a changed value publishes");
        assert!(!shared.replace(changed), "and only once");
    }

    /// The verifier answers from the snapshot and the snapshot follows the
    /// files: a refresh admits a key that was added and refuses one that was
    /// revoked, without a restart in between.
    #[test]
    fn a_refresh_changes_what_the_verifier_admits() {
        let dir = scratch("refresh");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let trust = Trust::new(&dir);
            let client = Identity::load_or_create_client(&dir.join("ui")).expect("client");
            let shared = SharedTrust::default();
            let allowed = |shared: &SharedTrust| {
                verifier(shared.clone())
                    .verify_client_cert(&client.cert, &[], UnixTime::now())
                    .is_ok()
            };
            assert!(!allowed(&shared), "an empty snapshot admits nobody");

            Peers::load(trust.peers())
                .expect("empty allowlist")
                .add("laptop", client.pin())
                .expect("add the client");
            assert!(
                trust.refresh(&shared).await.expect("refresh"),
                "the files changed"
            );
            assert!(allowed(&shared), "the refresh admitted the new peer");

            std::fs::write(trust.peers(), r#"{"peers":[]}"#).expect("revoke");
            assert!(
                trust.refresh(&shared).await.expect("refresh"),
                "the files changed"
            );
            assert!(!allowed(&shared), "the refresh revoked the peer");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A malformed `peers.json` is a refresh error that keeps the last good
    /// snapshot: an operator halfway through an edit must not revoke everybody.
    #[test]
    fn a_malformed_allowlist_keeps_the_last_good_snapshot() {
        let dir = scratch("refresh-broken");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let trust = Trust::new(&dir);
            let client = Identity::load_or_create_client(&dir.join("ui")).expect("client");
            Peers::load(trust.peers())
                .expect("empty allowlist")
                .add("laptop", client.pin())
                .expect("add the client");
            let shared = SharedTrust::default();
            assert!(trust.refresh(&shared).await.expect("refresh"));
            assert_eq!(shared.judge(client.pin()), Verdict::Allowed);

            std::fs::write(trust.peers(), "not json").expect("write a broken file");
            assert!(
                trust.refresh(&shared).await.is_err(),
                "a malformed allowlist is an error, not an empty one"
            );
            assert_eq!(
                shared.judge(client.pin()),
                Verdict::Allowed,
                "the previous snapshot survived the broken file"
            );
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The client half of one loopback connection, with a `Hello` written so the
    /// server's `accept_bi` completes; the server has to be driven alongside.
    async fn client_session(addr: &str, pin: &Pin, identity: &Identity) -> Session {
        use crate::riffle::codec;
        use crate::riffle::protocol::ClientMessage;
        use crate::riffle::protocol::MAGIC;
        use crate::riffle::protocol::PROTOCOL_VERSION;

        let mut session = connect(addr, pin, identity).await.expect("client");
        codec::write(
            &mut session.writer,
            &ClientMessage::Hello {
                magic: MAGIC,
                protocol: PROTOCOL_VERSION,
                app_version: "test".to_owned(),
            },
        )
        .await
        .expect("write hello");
        session
    }

    /// One loopback connection with both ends established.
    async fn pair(dir: &Path) -> (Session, Session) {
        let (identity, client_identity, listener, addr) = endpoints(dir).await;
        let client = client_session(&addr, identity.pin(), &client_identity);
        let accept = async {
            establish(listener.incoming().await.expect("incoming"), &identity)
                .await
                .expect("server")
        };
        join(client, accept).await
    }

    /// A datagram leaves one end and arrives at the other byte for byte, in both
    /// directions, and the budget each side reports is a plausible one.
    #[test]
    fn datagrams_cross_the_loopback_in_both_directions() {
        let dir = scratch("datagram");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let (client, server) = pair(&dir).await;
            // Both sides advertised DATAGRAM, so the budget is the path's
            // payload allowance: over a kilobyte on any usable MTU, under one
            // QUIC frame (RFC 9221 caps the transport parameter at u16).
            for budget in [client.datagrams.max_size(), server.datagrams.max_size()] {
                let budget = budget.expect("the peer advertised DATAGRAM");
                assert!(
                    (1024..=usize::from(u16::MAX)).contains(&budget),
                    "implausible datagram budget: {budget}"
                );
            }

            client
                .datagrams
                .send_wait(b"an access unit")
                .await
                .expect("client send");
            assert_eq!(
                server.datagrams.recv().await.as_deref(),
                Some(b"an access unit".as_slice())
            );
            server
                .datagrams
                .send_wait(b"and back")
                .await
                .expect("server send");
            assert_eq!(
                client.datagrams.recv().await.as_deref(),
                Some(b"and back".as_slice())
            );
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One byte over the advertised budget is a typed error rather than a panic,
    /// and the connection survives it.
    #[test]
    fn an_oversized_datagram_is_refused_and_the_connection_survives() {
        let dir = scratch("datagram-large");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let (client, server) = pair(&dir).await;
            let max = client.datagrams.max_size().expect("budget");
            let oversized = vec![0u8; max + 1];
            match client.datagrams.send_wait(&oversized).await {
                Err(DatagramError::TooLarge { len, max: reported }) => {
                    assert_eq!(len, max + 1);
                    assert_eq!(reported, max);
                }
                other => panic!("expected TooLarge, got {other:?}"),
            }
            client
                .datagrams
                .send_wait(b"still here")
                .await
                .expect("a small datagram still goes");
            assert_eq!(
                server.datagrams.recv().await.as_deref(),
                Some(b"still here".as_slice())
            );
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A peer that does not advertise DATAGRAM is `Unsupported`, not a silent
    /// drop: the transport parameter, not the TLS config, is what decides.
    #[test]
    fn a_peer_without_datagram_support_is_unsupported() {
        let dir = scratch("datagram-unsupported");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let identity = Identity::load_or_create(&dir).expect("identity");
            let client_identity = Identity::load_or_create_client(&dir.join("ui")).expect("client");
            let trust = allow(&dir, client_identity.pin());
            // The same server with DATAGRAM turned off: `None` advertises
            // nothing, so the client is never told it may send a datagram.
            let mut config = server_config(&identity, trust).expect("server config");
            let mut transport = TransportConfig::default();
            transport.datagram_receive_buffer_size(None);
            config.transport_config(Arc::new(transport));
            let endpoint = Endpoint::server("127.0.0.1:0", config).await.expect("bind");
            let addr = endpoint.local_addr().expect("local addr").to_string();
            let client = client_session(&addr, identity.pin(), &client_identity);
            let accept = async {
                establish(endpoint.wait_incoming().await.expect("incoming"), &identity)
                    .await
                    .expect("server")
            };
            let (client, _server) = join(client, accept).await;

            assert_eq!(
                client.datagrams.max_size(),
                None,
                "the peer advertised nothing"
            );
            match client.datagrams.send_wait(b"anyone there").await {
                Err(DatagramError::Unsupported) => {}
                other => panic!("expected Unsupported, got {other:?}"),
            }
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A connection with nothing to say outlives the idle timeout.
    #[test]
    fn a_quiet_connection_stays_up() {
        let dir = scratch("quiet");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let (client, server) = pair(&dir).await;
            compio::time::sleep(IDLE_TIMEOUT * 2).await;
            server
                .datagrams
                .send_wait(b"still here")
                .await
                .expect("the connection is up");
            assert_eq!(
                client.datagrams.recv().await.as_deref(),
                Some(b"still here".as_slice())
            );
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Closing reaches the peer even while a read of ours owns the stream.
    #[test]
    fn a_closed_connection_ends_the_peers_read() {
        let dir = scratch("closed");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let (mut client, server) = pair(&dir).await;
            let mut reader = server.reader;
            let armed = compio::runtime::spawn(async move {
                let _ = reader.read(Vec::with_capacity(4096)).await;
                reader.read(Vec::with_capacity(4096)).await.0
            });
            server.datagrams.close();
            let read =
                compio::time::timeout(IDLE_TIMEOUT / 2, client.reader.read(Vec::with_capacity(16)))
                    .await
                    .expect("the peer hears about it");
            assert!(!matches!(read.0, Ok(1..)));
            drop(armed);
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The daemon listens on IPv4 only and the name resolves to IPv6 first.
    #[test]
    fn every_resolved_address_is_tried() {
        let dir = scratch("addresses");
        let runtime = compio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let (identity, client_identity, listener, addr) = endpoints(&dir).await;
            let live: SocketAddr = addr.parse().expect("address");
            // Nothing answers here, so this one costs its share of the timeout.
            let dead = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
            let addrs = [dead.local_addr().expect("address"), live];
            let connecting = connect_any(
                &addrs,
                identity.pin(),
                &client_identity,
                Duration::from_secs(2),
            );
            let accepting = async {
                accept(listener.incoming().await.expect("incoming"), &identity)
                    .await
                    .expect("server")
            };
            let (client, _server) = join(connecting, accepting).await;
            assert_eq!(client.expect("client").pin(), identity.pin());
        });
        let _ = std::fs::remove_dir_all(dir);
    }
}
