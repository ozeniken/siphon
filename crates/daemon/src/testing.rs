//! Helpers shared by the unit tests.

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;

/// Runs one future to its end on a runtime of its own.
#[cfg(not(miri))]
pub fn run<F: Future>(future: F) -> F::Output {
    compio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(future)
}

/// A recorded segment under `captures/`. The fixtures are gitignored, so a test
/// skips in a checkout without them.
pub fn fixture(relative: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../captures")
        .join(relative);
    path.exists().then_some(path)
}

/// Builds small MPEG-TS segments, so a test needs no `captures/`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub mod ts {
    use crate::media::ts::PID_PAT;
    use crate::media::ts::STREAM_TYPE_AAC;
    use crate::media::ts::STREAM_TYPE_H264;
    use crate::media::ts::TS_PACKET;
    use crate::media::ts::TS_SYNC;

    /// `frames` pictures 100 ms apart from `start_ms` on the container's clock,
    /// the first one an IDR. There is no sound.
    pub fn segment(start_ms: i64, frames: i64) -> Vec<u8> {
        let mut out = packet(PID_PAT, true, &pat_section());
        out.extend(packet(0x1000, true, &pmt_section()));
        for frame in 0..frames {
            let mut unit = vec![0, 0, 0, 1, 0x09, 0xF0];
            if frame == 0 {
                unit.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC]);
                unit.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C]);
            }
            let slice = if frame == 0 { 0x65 } else { 0x41 };
            unit.extend_from_slice(&[0, 0, 0, 1, slice, 1, 2]);
            let pts = (start_ms + frame * 100) * 90;
            out.extend(packet(0x101, true, &video_pes(pts, &unit)));
        }
        out
    }

    pub fn packet(pid: u16, payload_unit_start: bool, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0xFFu8; TS_PACKET];
        packet[0] = TS_SYNC;
        packet[1] = (if payload_unit_start { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
        packet[2] = pid as u8;
        packet[3] = 0x10; // payload only
        packet[4..4 + payload.len()].copy_from_slice(payload);
        packet
    }

    pub fn pat_section() -> Vec<u8> {
        let mut section = vec![0u8; 17];
        section[0] = 0; // pointer field
        section[1] = 0x00; // table_id
        section[2] = 0xB0; // section_syntax_indicator + length high
        section[3] = 0x0D; // 13 bytes after the length field
        section[9] = 0x00;
        section[10] = 0x01; // program 1
        section[11] = 0xF0;
        section[12] = 0x00; // PMT PID 0x1000
        section
    }

    pub fn pmt_section() -> Vec<u8> {
        let mut section = vec![0u8; 27];
        section[0] = 0; // pointer field
        section[1] = 0x02; // table_id
        section[2] = 0xB0;
        section[3] = 0x17; // 23 bytes after the length field
        section[4] = 0x00;
        section[5] = 0x01; // program number
        section[9] = 0xE0;
        section[10] = 0x00; // PCR PID
        section[11] = 0xF0;
        section[12] = 0x00; // program info length
        section[13] = STREAM_TYPE_H264;
        section[14] = 0xE1;
        section[15] = 0x01; // video PID 0x101
        section[16] = 0xF0;
        section[17] = 0x00;
        section[18] = STREAM_TYPE_AAC;
        section[19] = 0xE1;
        section[20] = 0x00; // audio PID 0x100
        section[21] = 0xF0;
        section[22] = 0x00;
        section
    }

    fn encode_pts(pts: i64) -> [u8; 5] {
        [
            0x21 | ((pts >> 29) as u8 & 0x0E),
            (pts >> 22) as u8,
            ((pts >> 14) as u8 & 0xFE) | 0x01,
            (pts >> 7) as u8,
            ((pts << 1) as u8 & 0xFE) | 0x01,
        ]
    }

    pub fn video_pes(pts: i64, payload: &[u8]) -> Vec<u8> {
        let mut pes = vec![0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5];
        // The declared length must cover the three flag/header bytes, the PTS
        // and the payload, so the padded TS packet is trimmed back to the PES.
        let declared = 3 + 5 + payload.len();
        pes[4] = (declared >> 8) as u8;
        pes[5] = declared as u8;
        pes.extend_from_slice(&encode_pts(pts));
        pes.extend_from_slice(payload);
        pes
    }
}
