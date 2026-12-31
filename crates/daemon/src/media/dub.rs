//! Puts the sound of one segment into another.
//!
//! Twitch takes the sound out of archive chunks with music it may not play. The
//! same chunk in another quality can still have its sound (`unmute.rs`). All
//! qualities share their clocks and the format of their sound, so it only has to
//! move. The result is one segment like any other: whoever plays or records it
//! knows nothing of this.

use siphon_shared::riffle::AudioConfig;

use crate::media::fmp4;
use crate::media::fmp4::Boxes;
use crate::media::fmp4::Init;
use crate::media::fmp4::IsoBox;
use crate::media::fmp4::Tfhd;
use crate::media::sample::SampleStore;
use crate::media::ts;
use crate::media::ts::TS_PACKET;
use crate::media::ts::TsDemuxer;
use crate::media::wire::Container;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the two segments are in different containers")]
    Container,
    #[error("a segment has no sound")]
    NoSound,
    /// A decoder set up for the one could not play the other.
    #[error("the sound is in another format")]
    Format,
    #[error("the fMP4 data does not lie where its own fragment says")]
    Layout,
    #[error(transparent)]
    Fmp4(#[from] fmp4::Error),
}

/// A segment and, for fMP4, its init segment.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub segment: &'a [u8],
    pub init: Option<&'a [u8]>,
}

/// `muted` with the sound of `sound` in the place of its own.
pub fn dub(muted: Source<'_>, sound: Source<'_>) -> Result<Vec<u8>, Error> {
    let container = Container::detect(muted.segment);
    if container != Container::detect(sound.segment) {
        return Err(Error::Container);
    }
    match (container, muted.init, sound.init) {
        (Some(Container::Ts), ..) => dub_ts(muted.segment, sound.segment),
        (Some(Container::Fmp4), Some(muted_init), Some(sound_init)) => {
            dub_fmp4(muted.segment, muted_init, sound.segment, sound_init)
        }
        _ => Err(Error::Container),
    }
}

/// Replaces the packets of the sound's PID, each PES packet where one of the same
/// time was.
fn dub_ts(muted: &[u8], sound: &[u8]) -> Result<Vec<u8>, Error> {
    let (own_pid, own_config) = ts_sound(muted)?;
    let (pid, config) = ts_sound(sound)?;
    if own_config != config {
        return Err(Error::Format);
    }
    let packets = sound.as_chunks::<TS_PACKET>().0;
    let mut packets = packets
        .iter()
        .filter(|packet| ts::packet_pid(*packet) == pid)
        .peekable();
    let mut out = Vec::with_capacity(muted.len() + sound.len());
    let [high, low] = own_pid.to_be_bytes();
    let push = |out: &mut Vec<u8>, packet: &[u8; TS_PACKET]| {
        let mut packet = *packet;
        packet[1] = (packet[1] & 0xE0) | high;
        packet[2] = low;
        out.extend_from_slice(&packet);
    };
    for packet in muted.as_chunks::<TS_PACKET>().0 {
        if ts::packet_pid(packet) != own_pid {
            out.extend_from_slice(packet);
            continue;
        }
        if !ts::starts_unit(packet) {
            continue;
        }
        let Some(now) = ts::packet_pts(packet) else {
            continue;
        };
        // The clock can wrap inside a segment.
        let later = |packet: &[u8; TS_PACKET]| {
            ts::starts_unit(packet)
                && ts::packet_pts(packet).is_some_and(|pts| {
                    (1..ts::PTS_WRAP / 2).contains(&(pts - now).rem_euclid(ts::PTS_WRAP))
                })
        };
        while let Some(packet) = packets.next_if(|packet| !later(packet)) {
            push(&mut out, packet);
        }
    }
    for packet in packets {
        push(&mut out, packet);
    }
    Ok(out)
}

/// The PID and the format of an MPEG-TS segment's sound.
fn ts_sound(segment: &[u8]) -> Result<(u16, AudioConfig), Error> {
    let mut demuxer = TsDemuxer::new();
    let mut store = SampleStore::new();
    demuxer.feed(segment, &mut store);
    demuxer.finish_segment(&mut store);
    let config = demuxer.configs().1.cloned();
    demuxer.audio_pid().zip(config).ok_or(Error::NoSound)
}

/// Puts each fragment of `sound` before the fragment of `muted` whose own sound
/// has the same time, and hides that one from readers. No byte moves within a
/// fragment, so the offsets in it stay right.
fn dub_fmp4(
    muted: &[u8],
    muted_init: &[u8],
    sound: &[u8],
    sound_init: &[u8],
) -> Result<Vec<u8>, Error> {
    let muted_init = Init::parse(muted_init)?;
    let sound_init = Init::parse(sound_init)?;
    let own = muted_init.audio().ok_or(Error::NoSound)?;
    let other = sound_init.audio().ok_or(Error::NoSound)?;
    if own.audio() != other.audio() {
        return Err(Error::Format);
    }

    let mut fragments = sound_fragments(sound, other.id, own.id)?
        .into_iter()
        .peekable();
    if fragments.peek().is_none() {
        return Err(Error::NoSound);
    }
    let mut out = Vec::with_capacity(muted.len() + sound.len());
    for iso in Boxes::new(muted, 0) {
        let iso = iso?;
        let mut bytes = bytes_of(&iso, muted).to_vec();
        if iso.kind == *b"moof" {
            for traf in trafs(&iso) {
                let traf = traf?;
                let (id, _) = track_of(&traf)?;
                if id != own.id {
                    continue;
                }
                let now = time_of(&traf)?;
                while let Some((_, fragment)) = fragments.next_if(|(time, _)| *time <= now) {
                    out.extend_from_slice(&fragment);
                }
                hide(&mut bytes, &iso, &traf);
            }
        }
        out.extend_from_slice(&bytes);
    }
    for (_, fragment) in fragments {
        out.extend_from_slice(&fragment);
    }
    Ok(out)
}

/// The fragments of a segment that have sound, each with its time and with
/// nothing but the sound to be read. Track `id` becomes `new_id`.
fn sound_fragments(segment: &[u8], id: u32, new_id: u32) -> Result<Vec<(i64, Vec<u8>)>, Error> {
    let mut fragments: Vec<(i64, Vec<u8>)> = Vec::new();
    // Whether the data that comes next belongs to the last of them.
    let mut wanted = false;
    for iso in Boxes::new(segment, 0) {
        let iso = iso?;
        match &iso.kind {
            b"moof" => {
                wanted = false;
                let mut bytes = bytes_of(&iso, segment).to_vec();
                for traf in trafs(&iso) {
                    let traf = traf?;
                    let (track, id_at) = track_of(&traf)?;
                    if track == id {
                        let id_at = id_at - iso.start;
                        bytes[id_at..id_at + 4].copy_from_slice(&new_id.to_be_bytes());
                        fragments.push((time_of(&traf)?, Vec::new()));
                        wanted = true;
                    } else {
                        hide(&mut bytes, &iso, &traf);
                    }
                }
                if wanted && let Some((_, fragment)) = fragments.last_mut() {
                    *fragment = bytes;
                }
            }
            b"mdat" if wanted => {
                if let Some((_, fragment)) = fragments.last_mut() {
                    fragment.extend_from_slice(bytes_of(&iso, segment));
                }
            }
            _ => {}
        }
    }
    Ok(fragments)
}

fn bytes_of<'a>(iso: &IsoBox<'_>, segment: &'a [u8]) -> &'a [u8] {
    &segment[iso.start..iso.start + iso.header + iso.body.len()]
}

fn trafs<'a>(moof: &IsoBox<'a>) -> impl Iterator<Item = Result<IsoBox<'a>, fmp4::Error>> {
    moof.children()
        .filter(|child| child.as_ref().map_or(true, |child| child.kind == *b"traf"))
}

/// The track a `traf` is of, and where in the segment that is written. An error if
/// the data is not found from the start of the fragment: it is about to move.
fn track_of(traf: &IsoBox<'_>) -> Result<(u32, usize), Error> {
    let tfhd = fmp4::child(traf, *b"tfhd")?.ok_or(Error::Layout)?;
    let header = Tfhd::parse(tfhd.body)?;
    if header.base_data_offset.is_some() || !header.default_base_is_moof {
        return Err(Error::Layout);
    }
    // After the version and the flags.
    Ok((header.track_id, tfhd.start + tfhd.header + 4))
}

fn time_of(traf: &IsoBox<'_>) -> Result<i64, Error> {
    let tfdt = fmp4::child(traf, *b"tfdt")?.ok_or(Error::Layout)?;
    Ok(fmp4::parse_tfdt(tfdt.body)?)
}

/// Turns a `traf` in the copy `bytes` of its `moof` into free space.
fn hide(bytes: &mut [u8], moof: &IsoBox<'_>, traf: &IsoBox<'_>) {
    let kind = traf.start - moof.start + 4;
    bytes[kind..kind + 4].copy_from_slice(b"free");
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::media::aac::adts_header;
    use crate::media::wire::SegmentSource;
    use crate::media::wire::Track;
    use crate::testing::ts as build;

    const fn whole(segment: &[u8]) -> Source<'_> {
        Source {
            segment,
            init: None,
        }
    }

    /// Three pictures 100 ms apart from `start_ms`, and a frame of `sound` 10 ms
    /// after each.
    pub fn segment(sound: u8, start_ms: i64, rate: u8) -> Vec<u8> {
        let pictures = build::segment(start_ms, 3);
        let (tables, pictures) = pictures.split_at(2 * TS_PACKET);
        let mut segment = tables.to_vec();
        for (picture, at) in pictures.as_chunks::<TS_PACKET>().0.iter().zip(0..) {
            segment.extend_from_slice(picture);
            let mut frame = adts_header(1, rate, 2, 8).to_vec();
            frame.push(sound);
            let pes = build::video_pes((start_ms + at * 100 + 10) * 90, &frame);
            segment.extend(build::packet(0x100, true, &pes));
        }
        segment
    }

    fn units(segment: &[u8]) -> Vec<(Track, u64, u8)> {
        let source = SegmentSource::open(segment, None).expect("demuxes");
        let units = source.access_units();
        units
            .map(|unit| (unit.track, unit.pts_ms(), unit.data[0]))
            .collect()
    }

    #[test]
    fn a_muted_segment_gets_the_sound_of_another() {
        let muted = segment(0, 5_000, 3);
        let sound = segment(7, 5_000, 3);
        let dubbed = dub(whole(&muted), whole(&sound)).expect("the same format");
        assert_eq!(dubbed.len(), muted.len());
        assert_eq!(units(&dubbed), units(&sound));
        assert_ne!(units(&dubbed), units(&muted));
    }

    /// The clock of a broadcast of 26.5 hours starts over inside a segment.
    #[test]
    fn the_sound_stays_in_place_where_the_clock_wraps() {
        let start_ms = ts::PTS_WRAP / 90 - 150;
        let muted = segment(0, start_ms, 3);
        let sound = segment(7, start_ms, 3);
        let dubbed = dub(whole(&muted), whole(&sound)).expect("the same format");
        assert_eq!(dubbed, sound);
    }

    #[test]
    fn sound_that_does_not_fit_is_refused() {
        let muted = segment(0, 0, 3);
        let other_rate = segment(7, 0, 4);
        let refused = |sound: &[u8]| dub(whole(&muted), whole(sound)).expect_err("refused");
        assert!(matches!(refused(&other_rate), Error::Format));
        assert!(matches!(refused(&build::segment(0, 3)), Error::NoSound));
        assert!(matches!(refused(b"nothing at all"), Error::Container));
    }

    /// A fragment of 4-byte samples: one per track, at `time`, holding `value`.
    fn fragment(tracks: &[u32], time: u32, value: u8) -> Vec<u8> {
        let count = u32::try_from(tracks.len()).expect("few");
        // `tfhd` 16, `tfdt` 16 and `trun` 28, in a `traf`.
        let moof_len = 8 + count * 68;
        let trafs: Vec<u8> = tracks
            .iter()
            .zip(0..)
            .flat_map(|(id, at)| {
                let tfhd = fmp4::tests::iso(*b"tfhd", &fmp4::tests::words(&[0x02_0000, *id]));
                let tfdt = fmp4::tests::iso(*b"tfdt", &fmp4::tests::words(&[0, time]));
                let data = moof_len + 8 + at * 4;
                let trun = fmp4::tests::words(&[0x301, 1, data, 1_000, 4]);
                let trun = fmp4::tests::iso(*b"trun", &trun);
                fmp4::tests::iso(*b"traf", &[tfhd, tfdt, trun].concat())
            })
            .collect();
        let mut out = fmp4::tests::iso(*b"moof", &trafs);
        out.extend(fmp4::tests::iso(*b"mdat", &vec![value; tracks.len() * 4]));
        out
    }

    #[test]
    fn fmp4_sound_goes_before_the_fragment_of_its_time() {
        let init = fmp4::tests::av1_and_aac();
        let id = Init::parse(&init)
            .expect("an init")
            .audio()
            .expect("sound")
            .id;
        let muted = [
            fmp4::tests::iso(*b"emsg", b"kept"),
            fragment(&[id], 1_000, 0),
            fragment(&[id], 2_000, 0),
        ]
        .concat();
        let sound = [
            fragment(&[id], 1_000, 7),
            fragment(&[id], 2_000, 8),
            fragment(&[id], 3_000, 9),
        ]
        .concat();
        let with_init = |segment| Source {
            segment,
            init: Some(&init),
        };
        let dubbed = dub(with_init(&muted), with_init(&sound)).expect("dubs");
        let source = SegmentSource::open(&dubbed, Some(&init)).expect("demuxes");
        let units = source.access_units();
        let units: Vec<(i64, u8)> = units.map(|unit| (unit.dts, unit.data[0])).collect();
        assert_eq!(units, [(1_000, 7), (2_000, 8), (3_000, 9)]);
        assert!(dub(with_init(&muted), whole(&sound)).is_err());
    }

    /// Sound taken from a quality with a picture leaves that picture unread, also
    /// where the tracks have other numbers.
    #[test]
    fn only_the_sound_of_a_fragment_is_taken() {
        let fragments = sound_fragments(&fragment(&[1, 2], 5, 3), 2, 9).expect("reads");
        let [(5, bytes)] = fragments.as_slice() else {
            panic!("one fragment");
        };
        let moof = Boxes::new(bytes, 0).next().expect("a box").expect("whole");
        let left: Vec<u32> = trafs(&moof)
            .map(|traf| track_of(&traf.expect("whole")).expect("a track").0)
            .collect();
        assert_eq!(left, [9]);
    }
}
