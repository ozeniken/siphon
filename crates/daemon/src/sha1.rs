//! SHA-1, where Twitch and the WebSocket handshake demand it: the DVR object
//! name and `Sec-WebSocket-Accept`. Neither is a security boundary.

use aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY;

/// Raw 20-byte SHA-1 digest of `input`.
pub fn digest(input: &[u8]) -> [u8; 20] {
    let mut out = [0; 20];
    out.copy_from_slice(aws_lc_rs::digest::digest(&SHA1_FOR_LEGACY_USE_ONLY, input).as_ref());
    out
}
