//! What a live stream aired so far, to save a part of it.
//!
//! The newest half a minute is in memory, for the players. Older than that is in
//! the archive Twitch makes of the broadcast while it goes on, which also has what
//! an ad covered.

use std::io;
use std::ops::Range;
use std::rc::Rc;

use super::dvr::DvrTimeline;
use super::past::Past;
use super::past::Piece;
use crate::http::Client;
use crate::registry::read_to_end;
use crate::scheduler::LiveSegment;
use crate::spool::ConsumerWake;
use crate::spool::Reader;
use crate::spool::WakeSet;
use crate::vods::Chunks;

/// Two pieces this close to each other leave nothing out.
const SEAM_MS: u64 = 100;

/// A clip that would begin this much late is refused instead: not every stream
/// has an archive.
const GONE_MS: u64 = 2_000;

/// Where a piece comes from: which of the archive's chunks, or of the segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Archive(usize),
    Memory(usize),
}

pub struct Aired {
    /// Only the chunks that are needed: one is fetched ahead.
    chunks: Chunks,
    /// They stay in memory for as long as this does.
    segments: Vec<Reader>,
    /// How many inits the archive has. The one after them is the live one.
    archive_inits: usize,
    init: Option<Reader>,
    sources: Vec<Source>,
    wakes: Rc<WakeSet>,
}

/// Opens what `archive` and `window`, whose segments are whole, have in `span`.
pub fn open(
    client: Rc<Client>,
    wakes: Rc<WakeSet>,
    archive: &DvrTimeline,
    window: &[LiveSegment],
    init: Option<Reader>,
    span: Range<u64>,
) -> io::Result<Past> {
    let spans = |start: u64, end: u64| start..end;
    let archived: Vec<Range<u64>> = archive
        .segments
        .iter()
        .map(|chunk| spans(chunk.meta.start_ms.get(), chunk.meta.end_ms().get()))
        .collect();
    let live: Vec<Range<u64>> = window
        .iter()
        .map(|segment| spans(segment.meta.start_ms.get(), segment.meta.end_ms().get()))
        .collect();
    let mut needed = DvrTimeline {
        maps: archive.maps.clone(),
        ..DvrTimeline::default()
    };
    let (mut sources, mut pieces) = (Vec::new(), Vec::<Piece>::new());
    for source in choose(&archived, &live, &span) {
        let (span, init, discontinuity) = match source {
            Source::Archive(at) => {
                let chunk = &archive.segments[at];
                let map = chunk.map.as_ref();
                let init = map.and_then(|map| archive.maps.iter().position(|other| other == map));
                needed.segments.push(chunk.clone());
                sources.push(Source::Archive(needed.segments.len() - 1));
                (&archived[at], init, false)
            }
            Source::Memory(at) => {
                sources.push(source);
                let init = init.is_some().then_some(archive.maps.len());
                (&live[at], init, window[at].discontinuity)
            }
        };
        let missing_ms = pieces.last().map_or(0, |last| {
            last.missing_ms + span.start.saturating_sub(last.end_ms)
        });
        pieces.push(Piece {
            init,
            start_ms: span.start,
            end_ms: span.end,
            missing_ms,
            discontinuity,
        });
    }
    if let Some(first) = pieces.first()
        && first.start_ms > span.start + GONE_MS
    {
        let secs = first.start_ms.div_ceil(1_000);
        let (minutes, secs) = (secs / 60, secs % 60);
        return Err(io::Error::other(format!(
            "Twitch has nothing of this stream from before {}:{:02}:{secs:02}.",
            minutes / 60,
            minutes % 60
        )));
    }
    let segments: Option<Vec<Reader>> = window.iter().map(|segment| segment.data.open()).collect();
    let aired = Aired {
        chunks: Chunks::new(client, &needed),
        segments: segments.ok_or(io::ErrorKind::OutOfMemory)?,
        archive_inits: archive.maps.len(),
        init,
        sources,
        wakes,
    };
    Past::aired(aired, pieces)
}

/// What to take for `span`, in time order: what is in memory, and the archive for
/// what is not.
fn choose(archived: &[Range<u64>], live: &[Range<u64>], span: &Range<u64>) -> Vec<Source> {
    let shared =
        |a: &Range<u64>, b: &Range<u64>| a.end.min(b.end).saturating_sub(a.start.max(b.start));
    let wanted = |piece: &Range<u64>| shared(piece, span) > 0;
    let chunks: Vec<usize> = (0..archived.len())
        .filter(|&at| {
            let chunk = &archived[at];
            let needed = chunk.start.max(span.start)..chunk.end.min(span.end);
            let held: u64 = live.iter().map(|segment| shared(&needed, segment)).sum();
            wanted(chunk) && held + SEAM_MS < needed.end - needed.start
        })
        .collect();
    let segments = (0..live.len()).filter(|&at| {
        let segment = &live[at];
        let fetched: u64 = chunks
            .iter()
            .map(|&at| shared(&archived[at], segment))
            .sum();
        // A chunk ends where a segment does.
        wanted(segment) && fetched * 2 < segment.end - segment.start
    });
    let mut chosen: Vec<Source> = segments.map(Source::Memory).collect();
    chosen.extend(chunks.iter().copied().map(Source::Archive));
    chosen.sort_by_key(|source| match *source {
        Source::Archive(at) => archived[at].start,
        Source::Memory(at) => live[at].start,
    });
    chosen
}

impl Aired {
    pub async fn media(&self, piece: usize) -> io::Result<Vec<u8>> {
        match *self.sources.get(piece).ok_or(io::ErrorKind::NotFound)? {
            Source::Archive(at) => self.chunks.media(at).await,
            Source::Memory(at) => Ok(self.read(&self.segments[at]).await),
        }
    }

    pub async fn init(&self, init: usize) -> io::Result<Vec<u8>> {
        if init < self.archive_inits {
            return self.chunks.init(init).await;
        }
        let reader = self.init.as_ref().ok_or(io::ErrorKind::NotFound)?;
        Ok(self.read(reader).await)
    }

    async fn read(&self, reader: &Reader) -> Vec<u8> {
        // An init may still be arriving.
        let wake = ConsumerWake::new();
        self.wakes.register(&wake);
        let mut bytes = Vec::new();
        read_to_end(reader, &wake, &mut bytes).await;
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_archive_fills_in_what_is_not_in_memory() {
        use Source::Archive;
        use Source::Memory;

        let chunk = |at: u64| at * 10_000..(at + 1) * 10_000;
        let archived: Vec<_> = (0..5).map(chunk).collect();
        // An ad was in the way of 42 to 46.
        let live: Vec<_> = [34, 36, 38, 40, 46, 48, 50, 52]
            .map(|at| at * 1_000..(at + 2) * 1_000)
            .into();
        let chosen = |from, to| choose(&archived, &live, &(from..to));
        assert_eq!(chosen(50_500, 53_000), [Memory(6), Memory(7)]);
        assert_eq!(
            chosen(25_000, 51_000),
            [Archive(2), Archive(3), Archive(4), Memory(6)]
        );
        assert_eq!(chosen(37_000, 40_000), [Memory(1), Memory(2)], "enough");
        assert_eq!(choose(&[], &live, &(0..36_000)), [Memory(0)]);
        assert_eq!(chosen(60_000, 70_000), []);
    }

    #[test]
    fn a_clip_from_before_everything_there_is_is_refused() {
        let archive = DvrTimeline::parse(
            "https://twitch/",
            "#EXTM3U\n#EXT-X-TWITCH-ELAPSED-SECS:3700.000\n#EXTINF:10.000,\n0.ts\n",
        );
        let open = |span| {
            let client = Rc::new(Client::new());
            open(client, WakeSet::new(), &archive, &[], None, span)
        };
        let error = open(3_600_000..3_705_000).err().expect("refused");
        assert!(error.to_string().ends_with("before 1:01:40."), "{error}");
        assert_eq!(
            open(3_699_000..3_705_000).expect("a clip").pieces().len(),
            1
        );
    }
}
