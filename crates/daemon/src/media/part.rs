//! Cuts a part out of a past broadcast, as an MP4 file that is made while it is
//! read.
//!
//! A picture can only be shown from a keyframe on, so the file's media begins at
//! the one before the part. The file says where the part itself begins, and
//! players start there. What is missing in the broadcast is left out: the file
//! goes on with what follows.

use std::io;

use siphon_shared::riffle::AudioConfig;
use siphon_shared::riffle::VideoConfig;

use crate::media::mp4::Muxer;
use crate::media::mp4::TICKS;
use crate::media::past::Past;
use crate::media::past::Piece;
use crate::media::wire::AccessUnit;
use crate::media::wire::Container;
use crate::media::wire::SegmentSource;
use crate::media::wire::Track;

/// What is missing for less than this is the playlists' rounding.
const SEAM_MS: u64 = 500;

/// A part that is being cut.
pub struct Part {
    past: Past,
    /// The piece that is read next.
    at: usize,
    init: Option<usize>,
    cutter: Option<Box<Cutter>>,
    /// Bytes of the file that were made and not yet taken, from `taken` on.
    made: Vec<u8>,
    taken: usize,
}

impl Part {
    /// The part of `past` between two moments, in broadcast milliseconds.
    pub fn new(past: Past, from_ms: u64, to_ms: u64) -> io::Result<Self> {
        let at = past.piece_at(from_ms);
        let piece = past.pieces()[at];
        if to_ms <= piece.start_ms {
            return Err(io::ErrorKind::NotFound.into());
        }
        let from = ticks(from_ms.max(piece.start_ms) - piece.missing_ms);
        // The end can be in a hole as well.
        let to = ticks(past.paced_ms(to_ms));
        if to <= from {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Self {
            past,
            at,
            init: None,
            cutter: Some(Box::new(Cutter::new(from, to))),
            made: Vec::new(),
            taken: 0,
        })
    }

    /// The next bytes of the file, at most `most`. None are left when it is empty.
    pub async fn read(&mut self, most: usize) -> io::Result<Vec<u8>> {
        while self.taken == self.made.len() && self.cutter.is_some() {
            self.cut().await?;
        }
        let end = self.made.len().min(self.taken + most);
        let bytes = self.made[self.taken..end].to_vec();
        self.taken = end;
        Ok(bytes)
    }

    /// Where in the broadcast the file is, in milliseconds.
    pub fn position_ms(&self) -> u64 {
        let next = self.past.pieces().get(self.at);
        next.map_or_else(|| self.past.end_ms(), |piece| piece.start_ms)
    }

    /// Cuts one more piece, or ends the file.
    async fn cut(&mut self) -> io::Result<()> {
        let Some(mut cutter) = self.cutter.take() else {
            return Ok(());
        };
        let next = self.past.pieces().get(self.at).copied();
        let next = next.filter(|piece| !cutter.is_past(piece));
        let media = match next {
            Some(piece) => {
                let init = match piece.init.filter(|init| self.init != Some(*init)) {
                    Some(init) => Some(self.past.read_init(init).await?),
                    None => None,
                };
                self.init = piece.init;
                Some((piece, init, self.past.read_media(self.at).await?))
            }
            None => None,
        };
        let ended = media.is_none();
        self.at += usize::from(!ended);
        // A piece is up to ten seconds of video, which takes a while to go through.
        let cut = compio::runtime::spawn_blocking(move || {
            let result = match media {
                Some((piece, init, media)) => {
                    cutter.add(&piece, init, &media);
                    Ok(())
                }
                None => cutter.finish(),
            };
            (cutter, result)
        });
        let (mut cutter, result) = cut
            .await
            .map_err(|_| io::Error::other("cutting the part failed"))?;
        result?;
        self.made = cutter.muxer.take();
        self.taken = 0;
        self.cutter = (!ended).then_some(cutter);
        Ok(())
    }
}

/// Milliseconds as ticks.
fn ticks(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX / TICKS) * (TICKS / 1000)
}

/// A time of `unit` as ticks.
fn unit_ticks(unit: &AccessUnit<'_>, time: i64) -> i64 {
    let ticks = i128::from(time) * i128::from(TICKS) / i128::from(unit.timescale.max(1));
    i64::try_from(ticks).unwrap_or_default()
}

/// Turns pieces into the file. Its times are the broadcast's in ticks, on a clock
/// that stands still where media is missing.
struct Cutter {
    muxer: Muxer,
    from: i64,
    to: i64,
    init: Option<Vec<u8>>,
    source: Option<SegmentSource>,
    /// From the media's own clock to the file's. The picture and the sound share
    /// it.
    offset: Option<i64>,
    missing_ms: Option<u64>,
    /// Where the file's media begins, once that is known.
    begin: Option<i64>,
    has_video: bool,
    video: Option<VideoConfig>,
    audio: Option<AudioConfig>,
}

impl Cutter {
    fn new(from: i64, to: i64) -> Self {
        Self {
            muxer: Muxer::default(),
            from,
            to,
            init: None,
            source: None,
            offset: None,
            missing_ms: None,
            begin: None,
            has_video: false,
            video: None,
            audio: None,
        }
    }

    /// Whether `piece` comes after the part.
    fn is_past(&self, piece: &Piece) -> bool {
        ticks(piece.start_ms - piece.missing_ms) >= self.to
    }

    fn add(&mut self, piece: &Piece, init: Option<Vec<u8>>, media: &[u8]) {
        if init.is_some() {
            self.init = init;
            self.source = None;
        }
        let container = Container::detect(media);
        let known = self.source.take();
        let known = known.filter(|source| Some(source.container()) == container);
        let gap = self
            .missing_ms
            .is_some_and(|before| piece.missing_ms - before > SEAM_MS);
        self.missing_ms = Some(piece.missing_ms);
        if known.is_none() || piece.discontinuity || gap {
            self.offset = None;
        }
        let fed = match known {
            Some(mut source) => source.feed(media).map(|()| source),
            None => SegmentSource::open(media, self.init.as_deref()),
        };
        let source = match fed {
            Ok(source) => source,
            // The rest may still be readable, as when it is played.
            Err(error) => {
                tracing::warn!(%error, "part: left out a segment that cannot be read");
                return;
            }
        };
        self.configure(&source);
        self.units(&source, ticks(piece.start_ms - piece.missing_ms));
        self.source = Some(source);
    }

    fn configure(&mut self, source: &SegmentSource) {
        let (video, audio) = source.configs();
        if let Some(video) = video
            && self.video.as_ref() != Some(video)
        {
            self.muxer.set_video(video);
            self.video = Some(video.clone());
        }
        if let Some(audio) = audio
            && self.audio.as_ref() != Some(audio)
        {
            self.muxer.set_audio(audio);
            self.audio = Some(audio.clone());
        }
    }

    fn units(&mut self, source: &SegmentSource, start: i64) {
        let has_video = source.access_units().any(|unit| unit.track == Track::Video);
        self.has_video |= has_video;
        // The unit that is at the segment's start, as when it is played: see
        // `SegmentSource::seek_keyframe`.
        let first = source.access_units().find(|unit| {
            unit.track == Track::Video || source.container() == Container::Ts || !has_video
        });
        let Some(first) = first else {
            return;
        };
        let here = start - unit_ticks(&first, first.pts);
        // The clock goes on from one piece to the next. Where it did not, it
        // starts over without a word: an archive's need not be the live one's.
        let offset = self
            .offset
            .filter(|offset| (offset - here).abs() < TICKS)
            .unwrap_or(here);
        self.offset = Some(offset);
        let shown = |unit: &AccessUnit<'_>| unit_ticks(unit, unit.pts) + offset;
        if self.begin.is_none() {
            let starts = source.access_units().filter(|unit| match unit.track {
                Track::Video => unit.keyframe,
                Track::Audio => !self.has_video,
            });
            let mut starts = starts.map(|unit| shown(&unit));
            let first = starts.next();
            self.begin = starts.take_while(|at| *at <= self.from).last().or(first);
        }
        let Some(begin) = self.begin else {
            return;
        };
        for unit in source.access_units() {
            let pts = shown(&unit);
            let dts = pts - unit_ticks(&unit, unit.pts - unit.dts);
            // Pictures before the keyframe need what came before it. At the end it
            // goes by when they are decoded: one that is shown later may be
            // needed for one that is shown earlier.
            if pts < begin || dts >= self.to {
                continue;
            }
            match unit.track {
                Track::Video => self.muxer.video(unit.data, pts, dts, unit.keyframe),
                Track::Audio => self.muxer.audio(unit.data, pts),
            }
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        let from = self.begin.map_or(self.from, |begin| self.from.max(begin));
        if self.muxer.finish(from, self.to) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "nothing of this part can be read",
            ))
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::disk::library;
    use crate::disk::library::tests::key;
    use crate::disk::library::tests::playable;
    use crate::disk::tests::TempDir;
    use crate::testing::run;

    /// The whole file with the part of the made-up recording: three segments of
    /// ten pictures in a second, at 5, 6 and 17 seconds.
    fn part(from_ms: u64, to_ms: u64) -> io::Result<Vec<u8>> {
        let temp = TempDir::new();
        playable(&temp.path().join("42/source"));
        run(async {
            let folders = vec![temp.path().to_owned()];
            let recording = library::open(folders, key(42, "source")).await?;
            let mut part = Part::new(recording, from_ms, to_ms)?;
            let mut file = Vec::new();
            loop {
                // Small enough to need several reads for one piece.
                let bytes = part.read(100).await?;
                if bytes.is_empty() {
                    return Ok(file);
                }
                file.extend(bytes);
            }
        })
    }

    /// The body of the first box called `kind`, wherever it is.
    fn body(file: &[u8], kind: [u8; 4]) -> &[u8] {
        let at = memchr::memmem::rfind(file, &kind).expect("the box");
        let len = u32::from_be_bytes(file[at - 4..at].try_into().expect("a length"));
        &file[at + 4..at - 4 + len as usize]
    }

    fn word(bytes: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(bytes[at * 4..][..4].try_into().expect("a word"))
    }

    #[test]
    fn a_part_begins_and_ends_where_it_was_cut() {
        let file = part(5_300, 6_500).expect("a part");
        let sizes = body(&file, *b"stsz");
        // All of the first segment, because its keyframe is at its start, and half
        // of the second.
        assert_eq!(word(sizes, 2), 15);
        let edits = body(&file, *b"elst");
        assert_eq!(word(edits, 1), 1);
        assert_eq!(word(edits, 2), 1_200, "milliseconds shown");
        assert_eq!(word(edits, 3), 300 * 90, "from here");
        let keyframes = body(&file, *b"stss");
        assert_eq!((word(keyframes, 2), word(keyframes, 3)), (1, 11));
        // The media is where the table says: a picture begins with its delimiter,
        // which is two bytes.
        let chunk = body(&file, *b"co64");
        let at = word(chunk, 3) as usize;
        assert_eq!(&file[at..at + 4], [0, 0, 0, 2]);
        assert_eq!(&file[at - 4..at], b"mdat");
    }

    #[test]
    fn what_is_missing_takes_no_time() {
        let file = part(6_000, 17_500).expect("a part");
        assert_eq!(word(body(&file, *b"stsz"), 2), 15);
        assert_eq!(word(body(&file, *b"elst"), 2), 1_500);
        let times = body(&file, *b"stts");
        assert_eq!((word(times, 1), word(times, 3)), (1, 9_000), "one pace");
        // It can also begin or end in the hole.
        let file = part(9_000, 17_300).expect("a part");
        assert_eq!(word(body(&file, *b"elst"), 2), 300);
        let file = part(6_500, 9_000).expect("a part");
        assert_eq!(word(body(&file, *b"elst"), 2), 500);
    }

    #[test]
    fn a_part_without_media_is_refused() {
        for (from_ms, to_ms) in [(0, 4_000), (6_000, 6_000), (6_500, 6_000), (9_000, 12_000)] {
            assert!(part(from_ms, to_ms).is_err(), "{from_ms} to {to_ms}");
        }
    }
}
