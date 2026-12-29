//! H.264 Annex B splitting and parameter-set tracking.
//!
//! Ported from `mediacommon/pkg/codecs/h264` (MIT).

use siphon_shared::riffle::VideoCodec;
use siphon_shared::riffle::VideoConfig;

use crate::media::sample::TS_TIMESCALE;

const NAL_AUD: u8 = 9;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

/// The H.264 parameter sets as they arrive in the Annex B stream, and the
/// config they describe.
///
/// Only the newest of each kind counts: a stream that switches parameters and
/// back (an ad, an encoder restart) sends the earlier set again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct H264Params {
    sps: Vec<u8>,
    pps: Vec<u8>,
    config: Option<VideoConfig>,
}

impl H264Params {
    pub fn push(&mut self, nal: &[u8]) {
        let Some(&header) = nal.first() else {
            return;
        };
        let newest = match header & 0x1F {
            NAL_SPS => &mut self.sps,
            NAL_PPS => &mut self.pps,
            _ => return,
        };
        if newest != nal {
            newest.clear();
            newest.extend_from_slice(nal);
            self.config = self.build_config();
        }
    }

    /// The shared codec config implied by the newest parameter sets, or `None`
    /// while there is not yet one of each.
    #[must_use]
    pub const fn video_config(&self) -> Option<&VideoConfig> {
        self.config.as_ref()
    }

    /// `extradata` is the `avcC` record a decoder takes: version, the SPS's
    /// profile/compatibility/level, a four-byte NAL length, then the SPS and
    /// PPS with their lengths.
    fn build_config(&self) -> Option<VideoConfig> {
        let (sps, pps) = (&self.sps, &self.pps);
        if sps.len() < 4 || pps.is_empty() {
            return None;
        }
        let mut extradata = Vec::with_capacity(11 + sps.len() + pps.len());
        extradata.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xFF, 0xE1]);
        extradata.extend_from_slice(&u16::try_from(sps.len()).ok()?.to_be_bytes());
        extradata.extend_from_slice(sps);
        extradata.push(1);
        extradata.extend_from_slice(&u16::try_from(pps.len()).ok()?.to_be_bytes());
        extradata.extend_from_slice(pps);
        let (width, height) = sps_dimensions(sps);
        Some(VideoConfig {
            codec: VideoCodec::H264,
            extradata,
            timescale: TS_TIMESCALE,
            width,
            height,
            origin_ms: None,
        })
    }
}

/// The picture size an SPS declares, `(width, height)` after cropping —
/// or `(0, 0)` when it does not parse. A truncated or exotic SPS must not
/// fail the config: the decoder derives the size from the SPS itself at
/// open, so the fallback is a display hint lost, not a picture lost.
fn sps_dimensions(sps: &[u8]) -> (u32, u32) {
    // RBSP: emulation-prevention bytes (`00 00 03` → `00 00`) removed.
    let mut rbsp: Vec<u8> = Vec::with_capacity(sps.len());
    let mut zeros = 0u32;
    for &byte in sps {
        if zeros >= 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    let mut bits = BitReader {
        bytes: &rbsp,
        pos: 0,
    };
    let parse = |bits: &mut BitReader<'_>| -> Option<(u32, u32)> {
        bits.bits(8)?; // NAL header
        let profile = bits.bits(8)?;
        bits.bits(8)?; // constraint flags
        bits.bits(8)?; // level_idc
        bits.ue()?; // sps_id
        let mut chroma = 1u32;
        if matches!(
            profile,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            chroma = bits.ue()?;
            if chroma == 3 {
                bits.bits(1)?;
            }
            bits.ue()?; // bit_depth_luma_minus8
            bits.ue()?; // bit_depth_chroma_minus8
            bits.bits(1)?; // qpprime_y_zero_transform_bypass_flag
            if bits.bits(1)? == 1 {
                // seq_scaling_matrix_present: walk the lists to skip them.
                let count = if chroma == 3 { 12 } else { 8 };
                for index in 0..count {
                    if bits.bits(1)? == 1 {
                        skip_scaling_list(bits, if index < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }
        bits.ue()?; // log2_max_frame_num_minus4
        match bits.ue()? {
            0 => {
                bits.ue()?;
            }
            1 => {
                bits.bits(1)?;
                bits.se()?;
                bits.se()?;
                for _ in 0..bits.ue()? {
                    bits.se()?;
                }
            }
            _ => {}
        }
        bits.ue()?; // max_num_ref_frames
        bits.bits(1)?; // gaps_in_frame_num_value_allowed_flag
        let width_mbs = u64::from(bits.ue()?) + 1;
        let height_map = u64::from(bits.ue()?) + 1;
        let frame_mbs_only = bits.bits(1)?;
        if frame_mbs_only == 0 {
            bits.bits(1)?; // mb_adaptive_frame_field_flag
        }
        bits.bits(1)?; // direct_8x8_inference_flag
        let (crop_left, crop_right, crop_top, crop_bottom) = if bits.bits(1)? == 1 {
            (bits.ue()?, bits.ue()?, bits.ue()?, bits.ue()?)
        } else {
            (0, 0, 0, 0)
        };
        let (sub_width, sub_height) = match chroma {
            2 => (2u64, 1u64),
            3 => (1, 1),
            _ => (2, 2),
        };
        let width = width_mbs
            .saturating_mul(16)
            .saturating_sub((u64::from(crop_left) + u64::from(crop_right)) * sub_width);
        let lines = if frame_mbs_only == 1 { 1 } else { 2 };
        let height = (lines * height_map * 16)
            .saturating_sub((u64::from(crop_top) + u64::from(crop_bottom)) * sub_height * lines);
        Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?))
    };
    parse(&mut bits).unwrap_or((0, 0))
}

/// `seq_scaling_list` skipping (ITU-T H.264 §7.3.2.1.1.1): delta-scale
/// Exp-Golomb values whose count depends on the running scale, so the
/// walk itself is the parse.
fn skip_scaling_list(bits: &mut BitReader<'_>, size: u32) -> Option<()> {
    let (mut last_scale, mut next_scale) = (8i32, 8i32);
    for _ in 0..size {
        if next_scale != 0 {
            let delta = bits.se()?;
            next_scale = last_scale.wrapping_add(delta).rem_euclid(256);
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
}

/// MSB-first bit reader with Exp-Golomb decoding, over one NAL's RBSP.
struct BitReader<'a> {
    bytes: &'a [u8],
    /// Bit position from the start.
    pos: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Option<u32> {
        self.bits(1)
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = *self.bytes.get(self.pos / 8)?;
            let shift = 7 - (self.pos % 8);
            value = (value << 1) | u32::from((byte >> shift) & 1);
            self.pos += 1;
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let suffix = if zeros == 0 { 0 } else { self.bits(zeros)? };
        Some((1u32 << zeros) - 1 + suffix)
    }

    fn se(&mut self) -> Option<i32> {
        let code = i32::try_from(self.ue()?).ok()?;
        Some(if code % 2 == 0 {
            -(code / 2)
        } else {
            code / 2 + 1
        })
    }
}

/// Split an Annex B byte stream into NAL unit ranges, appending to `out`.
///
/// Mirrors mediaconvert's `AnnexB.Unmarshal`: an initial start code is required,
/// a single zero byte preceding a `00 00 01` delimiter is treated as part of a
/// four-byte start code, and everything else (including trailing
/// `cabac_zero_word` padding) stays in the NAL.
///
/// The ranges index the caller's buffer instead of copying each NAL out of it:
/// one access unit is ~13 NAL units, and copying them cost one more pass over
/// the whole elementary stream (plus an allocation per NAL).
///
/// Returns whether anything was appended.
pub fn split_annex_b(buf: &[u8], out: &mut Vec<(usize, usize)>) -> bool {
    let start = out.len();
    let mut pos = if buf.len() >= 4 && buf[0..4] == [0, 0, 0, 1] {
        4
    } else if buf.len() >= 3 && buf[0..3] == [0, 0, 1] {
        3
    } else {
        return false;
    };

    if buf.len() == pos {
        return false;
    }

    while pos < buf.len() {
        match find_start_code(buf, pos) {
            None => {
                out.push((pos, buf.len()));
                break;
            }
            Some(index) => {
                let end = if index > pos && buf[index - 1] == 0 {
                    index - 1
                } else {
                    index
                };
                if end > pos {
                    out.push((pos, end));
                }
                pos = index + 3;
            }
        }
    }

    out.len() > start
}

/// Offset of the next `00 00 01` start code at or after `from`.
///
/// Every NAL boundary of the elementary stream is found by this scan, and H.264
/// slice data is dense with `00 00 03` emulation-prevention pairs, so a
/// byte-at-a-time search is the hottest loop in the demuxer. `memmem` searches
/// the three-byte delimiter with SIMD instead.
pub fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    let tail = data.get(from..)?;
    memchr::memmem::find(tail, &[0, 0, 1]).map(|offset| from + offset)
}

/// Whether this NAL unit is an access unit delimiter.
#[must_use]
pub fn is_aud(nal: &[u8]) -> bool {
    nal.first().is_some_and(|header| header & 0x1F == NAL_AUD)
}

/// Whether an access unit (its NAL units) starts with an IDR picture.
#[must_use]
pub fn is_keyframe(au: &[u8], nals: &[(usize, usize)]) -> bool {
    nals.iter()
        .any(|&(start, _)| au.get(start).is_some_and(|header| header & 0x1F == NAL_IDR))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units<'a>(au: &'a [u8], nals: &[(usize, usize)]) -> Vec<&'a [u8]> {
        nals.iter().map(|&(start, end)| &au[start..end]).collect()
    }

    #[test]
    fn splits_start_codes_like_mediaconvert() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4, 5, 0,
        ];
        let mut nals = Vec::new();
        assert!(split_annex_b(&data, &mut nals));
        assert_eq!(nals.len(), 3);
        assert_eq!(units(&data, &nals)[0], [0x67, 1, 2]);
        assert_eq!(units(&data, &nals)[1], [0x68, 3]);
        // The final NAL keeps its trailing zero: it can be cabac_zero_word.
        assert_eq!(units(&data, &nals)[2], [0x65, 4, 5, 0]);
    }

    #[test]
    fn requires_an_initial_start_code() {
        let mut nals = Vec::new();
        assert!(!split_annex_b(&[0x67, 1, 2], &mut nals));
        assert!(!split_annex_b(&[0, 0, 1], &mut nals));
        assert_eq!(nals.len(), 0);
    }

    #[test]
    fn detects_the_access_unit_delimiter() {
        let au = [0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x65, 1];
        let mut nals = Vec::new();
        assert!(split_annex_b(&au, &mut nals));
        assert_eq!(nals.len(), 2);
        assert!(is_aud(&au[nals[0].0..]));
        assert!(!is_aud(&au[nals[1].0..]));
        // Dropping the delimiter is a range bump, not a copy.
        assert_eq!(units(&au, &nals[1..]), vec![&[0x65, 1][..]]);
    }

    /// A truncated or empty SPS yields no dimensions rather than a
    /// panic or a wrong size: the decoder still opens from the SPS.
    #[test]
    fn a_short_sps_has_no_dimensions() {
        assert_eq!(sps_dimensions(&[]), (0, 0));
        assert_eq!(sps_dimensions(&[0x67]), (0, 0));
        assert_eq!(sps_dimensions(&[0x67, 0x64, 0x00, 0x1f, 0xac]), (0, 0));
    }

    #[test]
    fn tracks_sps_and_pps() {
        let mut config = H264Params::default();
        config.push(&[0x67, 0x64, 0x00, 0x2A, 0xAC]);
        config.push(&[0x68, 0xEE, 0x3C]);
        let video = config.video_config().expect("both parameter sets");
        assert_eq!(
            video.extradata,
            [
                1, 0x64, 0x00, 0x2A, 0xFF, 0xE1, 0x00, 0x05, 0x67, 0x64, 0x00, 0x2A, 0xAC, 1, 0x00,
                0x03, 0x68, 0xEE, 0x3C
            ]
        );
    }

    #[test]
    fn detects_idr() {
        let key = [0x67, 1, 0x65, 2];
        let delta = [0x41, 2];
        assert!(is_keyframe(&key, &[(0, 2), (2, 4)]));
        assert!(!is_keyframe(&delta, &[(0, 2)]));
    }

    /// An ad brings its own parameter sets, and afterward the stream sends its
    /// first ones again.
    #[test]
    fn the_newest_parameter_sets_win_even_when_seen_before() {
        let (first, second) = ([0x67, 0x64, 0x00, 0x2A], [0x67, 0x64, 0x00, 0x1F]);
        let mut params = H264Params::default();
        params.push(&[0x68, 0xEE]);
        assert!(params.video_config().is_none(), "no SPS yet");
        for sps in [first, second, first] {
            params.push(&sps);
            let config = params.video_config().expect("both parameter sets");
            assert_eq!(config.extradata[1..4], sps[1..4]);
        }
    }

    /// Exp-Golomb values reach 2^32 - 2, and a hostile SPS can put one anywhere.
    #[test]
    fn huge_exp_golomb_values_do_not_overflow() {
        // A run of `ue(2^32 - 2)`: 31 zeros, a one, and 31 ones.
        let huge = [0x00, 0x00, 0x00, 0x01, 0xFF, 0xFF, 0xFF, 0xFE];
        let mut bits = BitReader {
            bytes: &huge,
            pos: 0,
        };
        assert_eq!(bits.ue(), Some(u32::MAX - 1));

        // `se(2^31 - 1)` is the code whose half rounds up past `i32`.
        let code = [0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00];
        let mut bits = BitReader {
            bytes: &code,
            pos: 0,
        };
        assert_eq!(bits.se(), Some(1 << 30));
    }
}
