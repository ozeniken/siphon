//! The bytes of one live segment, held only while somebody is likely to read
//! them.
//!
//! The playlist lists the last half minute of a broadcast, some 30 MB at source
//! quality, and a viewer at the live edge reads the last few seconds of it. So
//! the scheduler lets go of the bytes of older segments and keeps their address.
//! Whoever wants one then, such as a seek, a recording that starts or a lane that
//! is behind, opens it and waits for the download like for any other.
//!
//! A viewer who plays behind the edge reads old segments all the time. While
//! that goes on nothing is let go, or each segment would be downloaded twice.

use std::cell::Cell;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use kanal::AsyncSender;
use tracing::debug;
use tracing::debug_span;

use crate::downloader::FetchRequest;
use crate::spool::ArenaSet;
use crate::spool::Reader;
use crate::spool::Spool;
use crate::spool::WakeSet;

/// How long everything is kept after an old segment was read.
const KEPT_FOR: Duration = Duration::from_secs(60);

/// Downloads the segments of one pipeline again.
pub struct Refetch {
    arena: Rc<ArenaSet>,
    wakes: Rc<WakeSet>,
    downloaders: AsyncSender<FetchRequest>,
    /// When an old segment was last read.
    old_read: Cell<Option<Instant>>,
}

impl Refetch {
    #[must_use]
    pub const fn new(
        arena: Rc<ArenaSet>,
        wakes: Rc<WakeSet>,
        downloaders: AsyncSender<FetchRequest>,
    ) -> Self {
        Self {
            arena,
            wakes,
            downloaders,
            old_read: Cell::new(None),
        }
    }

    /// Whether somebody is reading old segments.
    fn is_busy(&self) -> bool {
        self.old_read
            .get()
            .is_some_and(|read| read.elapsed() < KEPT_FOR)
    }

    /// Starts the download of `url`. `None` when there is no memory for it.
    fn fetch(&self, url: &Rc<str>) -> Option<Reader> {
        let (writer, reader) = Spool::open(&self.arena, &self.wakes).ok()?;
        debug!(%url, "fetching a live segment again");
        let mut request = Some(FetchRequest {
            url: Rc::clone(url),
            map: None,
            writer,
            span: debug_span!("old segment"),
            done: None,
        });
        // A closed queue drops the request, and with it the writer: the reader
        // then ends as failed.
        if matches!(self.downloaders.try_send_option(&mut request), Ok(false))
            && let Some(request) = request
        {
            let downloaders = self.downloaders.clone();
            compio::runtime::spawn(async move {
                let _ = downloaders.send(request).await;
            })
            .detach();
        }
        Some(reader)
    }
}

/// One segment's bytes, or where to get them. Clones share both.
#[derive(Clone)]
pub struct SegmentData(Rc<Inner>);

struct Inner {
    held: RefCell<Option<Reader>>,
    /// Where the bytes come from once they are gone. `None` keeps them.
    source: Option<(Rc<str>, Rc<Refetch>)>,
    /// The segment is behind what a viewer at the live edge reads.
    old: Cell<bool>,
}

impl SegmentData {
    /// A segment that is being downloaded, or `None` for `reader` to start with
    /// nothing until it is opened.
    #[must_use]
    pub fn new(reader: Option<Reader>, url: Rc<str>, refetch: &Rc<Refetch>) -> Self {
        Self(Rc::new(Inner {
            old: Cell::new(reader.is_none()),
            held: RefCell::new(reader),
            source: Some((url, Rc::clone(refetch))),
        }))
    }

    /// A reader at the start of the segment, which is downloaded again when its
    /// bytes are gone. `None` when there is no memory for that.
    #[must_use]
    pub fn open(&self) -> Option<Reader> {
        let Inner { held, source, old } = &*self.0;
        if let Some((_, refetch)) = source
            && old.get()
        {
            refetch.old_read.set(Some(Instant::now()));
        }
        let mut held = held.borrow_mut();
        if held.is_none()
            && let Some((url, refetch)) = source
        {
            *held = refetch.fetch(url);
        }
        held.clone()
    }

    /// Whether the whole segment is here. If it is not, it is on its way after
    /// this.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.open().is_some_and(|reader| reader.is_closed())
    }

    /// Whether this is the live edge, still being sent by Twitch: reading it takes as
    /// long as the broadcast does.
    #[must_use]
    pub fn is_growing(&self) -> bool {
        let held = self.0.held.borrow();
        !self.0.old.get() && held.as_ref().is_some_and(|reader| !reader.is_closed())
    }

    /// Whether the download gave up.
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.0.held.borrow().as_ref().is_some_and(Reader::is_failed)
    }

    /// The live edge has moved on: lets go of the bytes, unless old segments are
    /// being read.
    pub fn grow_old(&self) {
        let Some((_, refetch)) = &self.0.source else {
            return;
        };
        self.0.old.set(true);
        if !refetch.is_busy() {
            self.0
                .held
                .borrow_mut()
                .take_if(|reader| reader.is_closed());
        }
    }
}

/// Bytes that stay for as long as the segment does.
impl From<Reader> for SegmentData {
    fn from(reader: Reader) -> Self {
        Self(Rc::new(Inner {
            held: RefCell::new(Some(reader)),
            source: None,
            old: Cell::new(false),
        }))
    }
}

impl fmt::Debug for SegmentData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentData")
            .field("held", &self.0.held.borrow())
            .field("old", &self.0.old.get())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refetch() -> (Rc<Refetch>, kanal::Receiver<FetchRequest>) {
        let (downloaders, fetches) = kanal::unbounded();
        let arena = Rc::new(ArenaSet::new());
        let refetch = Refetch::new(arena, WakeSet::new(), downloaders.to_async());
        (Rc::new(refetch), fetches)
    }

    /// A segment that is here as a whole.
    fn arrived(refetch: &Rc<Refetch>, url: &str) -> SegmentData {
        let reader = Spool::filled(&refetch.arena, &refetch.wakes, b"bytes").expect("spool");
        SegmentData::new(Some(reader), url.into(), refetch)
    }

    #[test]
    fn an_old_segment_is_let_go_and_fetched_again_once() {
        let (refetch, fetches) = refetch();
        let data = arrived(&refetch, "a");
        assert!(data.is_ready());
        assert_eq!(refetch.arena.live_slots(), 1);

        data.grow_old();
        assert_eq!(refetch.arena.live_slots(), 0, "its bytes are gone");
        assert!(!data.is_growing(), "what comes back is no live edge");
        assert!(fetches.try_recv().expect("open").is_none());

        let shared = data.clone();
        assert!(!data.is_ready(), "it is on its way");
        let request = fetches.try_recv().expect("open").expect("a download");
        assert_eq!(&*request.url, "a");
        request.writer.finish();
        assert!(shared.is_ready());
        assert!(!shared.is_growing());
        assert!(fetches.try_recv().expect("open").is_none(), "only once");
    }

    #[test]
    fn nothing_is_let_go_while_old_segments_are_read() {
        let (refetch, _fetches) = refetch();
        let (read, other) = (arrived(&refetch, "a"), arrived(&refetch, "b"));
        read.grow_old();
        let _ = read.open();
        other.grow_old();
        assert!(other.is_ready());
        assert_eq!(refetch.arena.live_slots(), 2);
    }

    #[test]
    fn a_segment_that_is_arriving_stays() {
        let (refetch, _fetches) = refetch();
        let (writer, reader) = Spool::open(&refetch.arena, &refetch.wakes).expect("spool");
        let data = SegmentData::new(Some(reader), "a".into(), &refetch);
        assert!(data.is_growing());
        data.grow_old();
        writer.finish();
        assert_eq!(refetch.arena.live_slots(), 1);
        data.grow_old();
        assert_eq!(refetch.arena.live_slots(), 0);
    }
}
