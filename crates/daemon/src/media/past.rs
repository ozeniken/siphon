//! A past broadcast that is being played: a recording of Siphon's own, or what
//! Twitch kept of it. Or what a live one aired so far, for a part to be saved.
//!
//! Each is a list of pieces of media in time order. Only where the bytes of one
//! come from differs.

use std::cell::RefCell;
use std::io;

use siphon_shared::riffle::StreamStarted;

use crate::disk::library::Files;
use crate::media::aired::Aired;
use crate::media::wire::Container;
use crate::media::wire::SegmentSource;
use crate::registry::LanePlace;
use crate::vods::Chunks;

/// One segment or archive chunk of a past broadcast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    /// Which of the broadcast's init segments it needs.
    pub init: Option<usize>,
    /// Where it is in the broadcast.
    pub start_ms: u64,
    pub end_ms: u64,
    /// What is missing between the first piece and this one.
    pub missing_ms: u64,
    /// The media's own clock starts over with it.
    pub discontinuity: bool,
}

enum Store {
    Disk(Files),
    Twitch(Chunks),
    Aired(Aired),
    #[cfg(test)]
    Memory(Vec<Vec<u8>>),
}

pub struct Past {
    store: Store,
    /// Never empty.
    pieces: Vec<Piece>,
    /// The piece that a seek was last answered from, with its media. The lane
    /// that starts there takes it instead of reading it again.
    sought: RefCell<Option<(usize, Vec<u8>)>>,
}

impl Past {
    /// A recording, whose `files` hold the bytes of `pieces`.
    pub fn recorded(files: Files, pieces: Vec<Piece>) -> io::Result<Self> {
        Self::new(Store::Disk(files), pieces)
    }

    /// A VOD, whose `chunks` are `pieces`.
    pub fn vod(chunks: Chunks, pieces: Vec<Piece>) -> io::Result<Self> {
        Self::new(Store::Twitch(chunks), pieces)
    }

    /// What a live stream aired, whose `media` is `pieces`.
    pub fn aired(media: Aired, pieces: Vec<Piece>) -> io::Result<Self> {
        Self::new(Store::Aired(media), pieces)
    }

    /// `media` that begins at these times and lasts for `length_ms` each.
    #[cfg(test)]
    pub fn in_memory(media: Vec<(u64, Vec<u8>)>, length_ms: u64) -> Self {
        let first_ms = media.first().map_or(0, |(start_ms, _)| *start_ms);
        let pieces = (0..)
            .zip(&media)
            .map(|(before, (start_ms, _))| Piece {
                init: None,
                start_ms: *start_ms,
                end_ms: start_ms + length_ms,
                missing_ms: start_ms - first_ms - before * length_ms,
                discontinuity: false,
            })
            .collect();
        let media = media.into_iter().map(|(_, bytes)| bytes).collect();
        Self::new(Store::Memory(media), pieces).expect("some media")
    }

    fn new(store: Store, pieces: Vec<Piece>) -> io::Result<Self> {
        if pieces.is_empty() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Self {
            store,
            pieces,
            sought: RefCell::default(),
        })
    }

    pub fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    /// The media of the piece with this number.
    pub async fn read_media(&self, piece: usize) -> io::Result<Vec<u8>> {
        match &self.store {
            Store::Disk(files) => files.media(piece).await,
            Store::Twitch(chunks) => chunks.media(piece).await,
            Store::Aired(aired) => aired.media(piece).await,
            #[cfg(test)]
            Store::Memory(media) => Ok(media[piece].clone()),
        }
    }

    /// [`Self::read_media`], for playing it after a seek.
    pub async fn play_media(&self, piece: usize) -> io::Result<Vec<u8>> {
        let sought = self.sought.borrow_mut().take();
        match sought {
            Some((at, media)) if at == piece => Ok(media),
            _ => self.read_media(piece).await,
        }
    }

    pub async fn read_init(&self, init: usize) -> io::Result<Vec<u8>> {
        match &self.store {
            Store::Disk(files) => files.init(init).await,
            Store::Twitch(chunks) => chunks.init(init).await,
            Store::Aired(aired) => aired.init(init).await,
            #[cfg(test)]
            Store::Memory(_) => Err(io::ErrorKind::NotFound.into()),
        }
    }

    /// `position_ms` on a clock that stands still where media is missing. A lane
    /// is paced by it, because playing over a gap takes no time.
    #[must_use]
    pub fn paced_ms(&self, position_ms: u64) -> u64 {
        let after = self
            .pieces
            .partition_point(|piece| piece.start_ms <= position_ms);
        after.checked_sub(1).map_or(position_ms, |at| {
            let piece = &self.pieces[at];
            position_ms
                .min(piece.end_ms)
                .saturating_sub(piece.missing_ms)
        })
    }

    #[must_use]
    pub fn end_ms(&self) -> u64 {
        self.pieces.last().map_or(0, |piece| piece.end_ms)
    }

    #[must_use]
    pub fn place(&self) -> LanePlace {
        LanePlace {
            position_ms: Some(self.end_ms()),
            window_start_ms: None,
            sequence: self.pieces.len().checked_sub(1).map(|last| last as u64),
        }
    }

    /// The piece that goes on where piece `at` of another quality would, which
    /// begins at `start_ms`. All qualities are cut at the same places, or nearly.
    #[must_use]
    pub fn same_piece(&self, at: usize, start_ms: u64) -> usize {
        const NEARLY_MS: u64 = 500;
        let same = self.pieces.get(at);
        if same.is_some_and(|same| same.start_ms.abs_diff(start_ms) < NEARLY_MS) {
            at
        } else {
            self.piece_at(start_ms)
        }
    }

    /// The piece to begin with for `target_ms`: the one it is in, or what follows
    /// when there is nothing there.
    #[must_use]
    pub fn piece_at(&self, target_ms: u64) -> usize {
        let after = self
            .pieces
            .partition_point(|piece| piece.start_ms <= target_ms);
        let within = after
            .checked_sub(1)
            .filter(|at| target_ms < self.pieces[*at].end_ms || after == self.pieces.len());
        within.unwrap_or(after)
    }

    /// Where playing from `target_ms` begins: the last keyframe before it, or
    /// what follows when there is nothing there.
    pub async fn seek_point(&self, target_ms: u64) -> io::Result<StreamStarted> {
        let at = self.piece_at(target_ms);
        let piece = &self.pieces[at];
        let media = self.play_media(at).await?;
        let init = match piece.init {
            Some(init) if Container::detect(&media) == Some(Container::Fmp4) => {
                Some(self.read_init(init).await?)
            }
            _ => None,
        };
        let keyframe = SegmentSource::open(&media, init.as_deref())
            .ok()
            .and_then(|source| source.seek_keyframe(piece.start_ms, target_ms));
        let start_pts_ms = keyframe.unwrap_or(piece.start_ms);
        *self.sought.borrow_mut() = Some((at, media));
        Ok(StreamStarted {
            start_pts_ms,
            start_sequence: at as u64,
            trimmed: start_pts_ms > target_ms,
        })
    }
}
