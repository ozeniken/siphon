//! Writes access units as an MP4 file, front to back.
//!
//! The media goes out as it comes, in `mdat` boxes of about a second, and the
//! `moov` box that says where everything is comes last. So nothing that was
//! written has to be changed, and the file can be sent on while it is made.

use siphon_shared::riffle::AudioConfig;
use siphon_shared::riffle::VideoCodec;
use siphon_shared::riffle::VideoConfig;

use crate::media::h264::split_annex_b;

/// Ticks per second of every time that is given: the clock of MPEG-TS.
pub const TICKS: i64 = 90_000;
/// The movie header's clock, for the lengths of the whole.
const MOVIE_TICKS: i64 = 1_000;
/// How many samples a frame of AAC has.
const FRAME: i64 = 1_024;
/// No rotation and no scaling.
const MATRIX: [u32; 9] = [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000];

struct Written {
    size: u32,
    /// Ticks until the next one is decoded. The last one's is a guess.
    duration: u32,
    /// How much later than it is decoded it is shown.
    shown_after: i32,
    keyframe: bool,
}

struct Chunk {
    offset: u64,
    samples: u32,
    /// Which sample entry it needs, from 1.
    entry: u32,
}

/// One track, and what waits to be written of it.
struct Track {
    /// Ticks per second of its own times.
    clock: i64,
    /// The sample entries, one for each configuration there was.
    entries: Vec<Vec<u8>>,
    /// Which one is in use, from 1.
    entry: u32,
    samples: Vec<Written>,
    chunks: Vec<Chunk>,
    first_dts: i64,
    first_pts: i64,
    last_dts: i64,
    waiting: Vec<u8>,
    waiting_samples: u32,
    waiting_from: i64,
}

impl Track {
    const fn new(clock: i64) -> Self {
        Self {
            clock,
            entries: Vec::new(),
            entry: 0,
            samples: Vec::new(),
            chunks: Vec::new(),
            first_dts: 0,
            first_pts: 0,
            last_dts: 0,
            waiting: Vec::new(),
            waiting_samples: 0,
            waiting_from: 0,
        }
    }

    fn use_entry(&mut self, entry: Vec<u8>) {
        let known = self.entries.iter().position(|known| *known == entry);
        let at = known.unwrap_or_else(|| {
            self.entries.push(entry);
            self.entries.len() - 1
        });
        self.entry = u32_of(at + 1);
    }

    /// Notes a sample whose bytes were put behind the waiting ones.
    fn add(&mut self, len: usize, pts: i64, dts: i64, keyframe: bool) {
        let mut dts = dts;
        if let Some(last) = self.samples.last_mut() {
            // Two parts of a broadcast can overlap by a few ticks.
            dts = dts.max(self.last_dts + 1);
            last.duration = u32::try_from(dts - self.last_dts).unwrap_or(u32::MAX);
        } else {
            (self.first_dts, self.first_pts) = (dts, pts);
        }
        if self.waiting_samples == 0 {
            self.waiting_from = dts;
        }
        self.last_dts = dts;
        self.waiting_samples += 1;
        self.samples.push(Written {
            size: u32_of(len),
            duration: self.samples.last().map_or(1, |last| last.duration),
            shown_after: i32::try_from(pts - dts).unwrap_or_default(),
            keyframe,
        });
    }

    /// Puts what waits into an `mdat` whose media begins at `offset`.
    fn place(&mut self, offset: u64, out: &mut Vec<u8>) {
        if self.waiting_samples == 0 {
            return;
        }
        self.chunks.push(Chunk {
            offset,
            samples: std::mem::take(&mut self.waiting_samples),
            entry: self.entry,
        });
        out.append(&mut self.waiting);
    }

    fn length(&self) -> u64 {
        let ticks = self.samples.iter().map(|sample| u64::from(sample.duration));
        ticks.sum()
    }
}

/// The file so far. What there is of it is taken with [`Self::take`].
pub struct Muxer {
    out: Vec<u8>,
    /// How long the file is, with what was taken.
    len: u64,
    video: Track,
    size: (u32, u32),
    audio: Track,
    nals: Vec<(usize, usize)>,
}

impl Default for Muxer {
    fn default() -> Self {
        Self {
            out: Vec::new(),
            len: 0,
            video: Track::new(TICKS),
            size: (0, 0),
            audio: Track::new(TICKS),
            nals: Vec::new(),
        }
    }
}

impl Muxer {
    /// The picture is of `config` from here on.
    pub fn set_video(&mut self, config: &VideoConfig) {
        self.flush();
        self.video.use_entry(video_entry(config));
        self.size.0 = self.size.0.max(config.width);
        self.size.1 = self.size.1.max(config.height);
    }

    /// The sound is of `config` from here on.
    pub fn set_audio(&mut self, config: &AudioConfig) {
        self.flush();
        if self.audio.samples.is_empty() && config.sample_rate > 0 {
            // Players count what to leave out at the start in samples.
            self.audio.clock = config.sample_rate.into();
        }
        self.audio.use_entry(audio_entry(config));
    }

    /// The next picture, in Annex B. Left out while there is no configuration.
    pub fn video(&mut self, data: &[u8], pts: i64, dts: i64, keyframe: bool) {
        if self.video.entry == 0 {
            return;
        }
        self.nals.clear();
        split_annex_b(data, &mut self.nals);
        let before = self.video.waiting.len();
        for &(start, end) in &self.nals {
            let nal = &data[start..end];
            self.video.waiting.extend(u32_of(nal.len()).to_be_bytes());
            self.video.waiting.extend_from_slice(nal);
        }
        let len = self.video.waiting.len() - before;
        self.video.add(len, pts, dts, keyframe);
        self.flush_when_due();
    }

    /// The next frame of sound. Left out while there is no configuration.
    pub fn audio(&mut self, data: &[u8], pts: i64) {
        if self.audio.entry == 0 {
            return;
        }
        let mut pts = scaled(pts, self.audio.clock);
        // The other clock rounds a frame's length up or down.
        let follows = self.audio.last_dts + FRAME;
        if !self.audio.samples.is_empty() && (pts - follows).abs() <= 2 {
            pts = follows;
        }
        self.audio.waiting.extend_from_slice(data);
        self.audio.add(data.len(), pts, pts, true);
        self.flush_when_due();
    }

    /// What was made since the last time.
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// Ends the file, which shows what is between `from` and `to`. The media may
    /// begin earlier, at a keyframe, and end later. `false` when there is none.
    pub fn finish(&mut self, from: i64, to: i64) -> bool {
        self.flush();
        if self.video.samples.is_empty() && self.audio.samples.is_empty() {
            return false;
        }
        let moov = self.moov(from, to);
        self.write(&moov);
        true
    }

    fn flush_when_due(&mut self) {
        let due = |track: &Track| {
            track.waiting_samples > 0 && track.last_dts - track.waiting_from >= track.clock
        };
        if due(&self.video) || due(&self.audio) {
            self.flush();
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
        self.len += bytes.len() as u64;
    }

    fn flush(&mut self) {
        let video = self.video.waiting.len();
        let media = video + self.audio.waiting.len();
        if media == 0 {
            return;
        }
        if self.len == 0 {
            self.write(&boxed(*b"ftyp", |out| {
                out.extend_from_slice(b"isom");
                out.extend(0x200_u32.to_be_bytes());
                out.extend_from_slice(b"isomiso2mp41");
            }));
        }
        self.write(&u32_of(media + 8).to_be_bytes());
        self.write(b"mdat");
        self.video.place(self.len, &mut self.out);
        self.audio.place(self.len + video as u64, &mut self.out);
        self.len += media as u64;
    }

    fn moov(&self, from: i64, to: i64) -> Vec<u8> {
        let length = u32_of_ticks((to - from).max(0) * MOVIE_TICKS / TICKS);
        let tracks = [(&self.video, true), (&self.audio, false)]
            .into_iter()
            .filter(|(track, _)| !track.samples.is_empty());
        boxed(*b"moov", |out| {
            out.extend(full(*b"mvhd", 0, 0, |out| {
                words(out, &[0, 0, u32_of_ticks(MOVIE_TICKS), length, 0x1_0000]);
                // Full volume, then reserved.
                words(out, &[0x0100_0000, 0, 0]);
                words(out, &MATRIX);
                words(out, &[0; 6]);
                words(out, &[3]);
            }));
            for (at, (track, is_video)) in tracks.enumerate() {
                let size = if is_video { self.size } else { (0, 0) };
                out.extend(trak(track, u32_of(at + 1), is_video, size, length, from));
            }
        })
    }
}

fn trak(
    track: &Track,
    id: u32,
    is_video: bool,
    (width, height): (u32, u32),
    length: u32,
    from: i64,
) -> Vec<u8> {
    boxed(*b"trak", |out| {
        // Enabled, and part of the movie.
        out.extend(full(*b"tkhd", 0, 3, |out| {
            words(out, &[0, 0, id, 0, length, 0, 0, 0]);
            words(out, &[if is_video { 0 } else { 0x0100_0000 }]);
            words(out, &MATRIX);
            words(out, &[width << 16, height << 16]);
        }));
        out.extend(boxed(*b"edts", |out| {
            out.extend(full(*b"elst", 0, 0, |out| edits(out, track, length, from)));
        }));
        out.extend(boxed(*b"mdia", |out| {
            // Version 1, because 32 bits of ticks are only 13 hours.
            out.extend(full(*b"mdhd", 1, 0, |out| {
                words(out, &[0; 4]);
                words(out, &[u32_of_ticks(track.clock)]);
                out.extend(track.length().to_be_bytes());
                // The language is undetermined.
                words(out, &[0x55C4_0000]);
            }));
            out.extend(full(*b"hdlr", 0, 0, |out| {
                words(out, &[0]);
                out.extend_from_slice(if is_video { b"vide" } else { b"soun" });
                words(out, &[0; 3]);
                out.extend_from_slice(b"Siphon\0");
            }));
            out.extend(boxed(*b"minf", |out| {
                if is_video {
                    out.extend(full(*b"vmhd", 0, 1, |out| words(out, &[0, 0])));
                } else {
                    out.extend(full(*b"smhd", 0, 0, |out| words(out, &[0])));
                }
                out.extend(boxed(*b"dinf", |out| {
                    out.extend(full(*b"dref", 0, 0, |out| {
                        words(out, &[1]);
                        // The media is in this file.
                        out.extend(full(*b"url ", 0, 1, |_| {}));
                    }));
                }));
                out.extend(boxed(*b"stbl", |out| sample_table(out, track, is_video)));
            }));
        }));
    })
}

/// What of the track is shown: from `from` on, which is not where its media
/// begins.
fn edits(out: &mut Vec<u8>, track: &Track, length: u32, from: i64) {
    let from = scaled(from, track.clock);
    let late = (track.first_pts - from).max(0) * MOVIE_TICKS / track.clock;
    let late = u32_of_ticks(late).min(length);
    let begin = u32_of_ticks((from.max(track.first_pts) - track.first_dts).max(0));
    words(out, &[1 + u32::from(late > 0)]);
    if late > 0 {
        // Nothing at first.
        words(out, &[late, u32::MAX, 0x1_0000]);
    }
    words(out, &[length - late, begin, 0x1_0000]);
}

fn sample_table(out: &mut Vec<u8>, track: &Track, is_video: bool) {
    let samples = &track.samples;
    out.extend(full(*b"stsd", 0, 0, |out| {
        words(out, &[u32_of(track.entries.len())]);
        out.extend(track.entries.iter().flatten());
    }));
    out.extend(full(*b"stts", 0, 0, |out| {
        runs(out, samples.iter().map(|sample| sample.duration));
    }));
    if samples.iter().any(|sample| sample.shown_after != 0) {
        // Version 1 has a sign.
        out.extend(full(*b"ctts", 1, 0, |out| {
            runs(
                out,
                samples
                    .iter()
                    .map(|sample| sample.shown_after.cast_unsigned()),
            );
        }));
    }
    if is_video {
        out.extend(full(*b"stss", 0, 0, |out| {
            let keyframes = samples.iter().enumerate();
            let keyframes = keyframes.filter(|(_, sample)| sample.keyframe);
            counted(out, |out| {
                keyframes
                    .map(|(at, _)| words(out, &[u32_of(at + 1)]))
                    .count()
            });
        }));
    }
    out.extend(full(*b"stsc", 0, 0, |out| {
        counted(out, |out| {
            let mut last = None;
            let mut rows = 0;
            for (at, chunk) in track.chunks.iter().enumerate() {
                let what = (chunk.samples, chunk.entry);
                if last.replace(what) != Some(what) {
                    words(out, &[u32_of(at + 1), chunk.samples, chunk.entry]);
                    rows += 1;
                }
            }
            rows
        });
    }));
    out.extend(full(*b"stsz", 0, 0, |out| {
        words(out, &[0, u32_of(samples.len())]);
        out.extend(samples.iter().flat_map(|sample| sample.size.to_be_bytes()));
    }));
    out.extend(full(*b"co64", 0, 0, |out| {
        words(out, &[u32_of(track.chunks.len())]);
        out.extend(track.chunks.iter().flat_map(|at| at.offset.to_be_bytes()));
    }));
}

fn video_entry(config: &VideoConfig) -> Vec<u8> {
    // The media's NAL lengths are four bytes here, whatever they were before.
    let (kind, record, lengths) = match config.codec {
        VideoCodec::H264 => (*b"avc1", *b"avcC", Some(4)),
        VideoCodec::H265 => (*b"hvc1", *b"hvcC", Some(21)),
        VideoCodec::Av1 => (*b"av01", *b"av1C", None),
    };
    let mut codec = config.extradata.clone();
    if let Some(byte) = lengths.and_then(|at| codec.get_mut(at)) {
        *byte |= 3;
    }
    boxed(kind, |out| {
        words(out, &[0, 1]);
        words(out, &[0; 4]);
        words(out, &[config.width << 16 | config.height & 0xFFFF]);
        // 72 dots per inch, and one picture in each sample.
        words(out, &[0x48_0000, 0x48_0000, 0]);
        out.extend(1_u16.to_be_bytes());
        // No name, and 24 bits of color.
        out.extend_from_slice(&[0; 32]);
        out.extend_from_slice(&[0, 0x18, 0xFF, 0xFF]);
        out.extend(boxed(record, |out| out.extend_from_slice(&codec)));
    })
}

fn audio_entry(config: &AudioConfig) -> Vec<u8> {
    boxed(*b"mp4a", |out| {
        words(out, &[0, 1, 0, 0]);
        words(out, &[u32::from(config.channels) << 16 | 16, 0]);
        // 16.16, where a rate past 65535 has no place: readers take the record's.
        let rate = u16::try_from(config.sample_rate).unwrap_or_default();
        words(out, &[u32::from(rate) << 16]);
        out.extend(full(*b"esds", 0, 0, |out| {
            let mut decoder = vec![0x40, 0x15];
            decoder.extend_from_slice(&[0; 11]);
            decoder.extend(descriptor(5, &config.extradata));
            let mut stream = vec![0, 0, 0];
            stream.extend(descriptor(4, &decoder));
            stream.extend(descriptor(6, &[2]));
            out.extend(descriptor(3, &stream));
        }));
    })
}

/// One descriptor of MPEG-4 systems. The ones here are far below 128 bytes, which
/// is where a length needs a second byte.
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag, u8::try_from(body.len()).unwrap_or(0x7F)];
    out.extend_from_slice(body);
    out
}

fn boxed(kind: [u8; 4], body: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut out = vec![0; 4];
    out.extend(kind);
    body(&mut out);
    let len = u32_of(out.len()).to_be_bytes();
    out[..4].copy_from_slice(&len);
    out
}

/// A box with a version and flags.
fn full(kind: [u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    boxed(kind, |out| {
        words(out, &[u32::from(version) << 24 | flags]);
        body(out);
    })
}

fn words(out: &mut Vec<u8>, words: &[u32]) {
    out.extend(words.iter().flat_map(|word| word.to_be_bytes()));
}

/// A table that begins with how many rows `rows` says it wrote.
fn counted(out: &mut Vec<u8>, rows: impl FnOnce(&mut Vec<u8>) -> usize) {
    let at = out.len();
    words(out, &[0]);
    let count = u32_of(rows(out)).to_be_bytes();
    out[at..at + 4].copy_from_slice(&count);
}

/// A table of equal values in a row: how many, then which.
fn runs(out: &mut Vec<u8>, values: impl Iterator<Item = u32>) {
    counted(out, |out| {
        let mut rows = 0;
        let mut run: Option<[u32; 2]> = None;
        for value in values {
            match &mut run {
                Some([count, of]) if *of == value => *count += 1,
                run => {
                    if let Some(row) = run.replace([1, value]) {
                        words(out, &row);
                        rows += 1;
                    }
                }
            }
        }
        if let Some(row) = run {
            words(out, &row);
            rows += 1;
        }
        rows
    });
}

/// A time in [`TICKS`] on another clock, to the nearest tick.
const fn scaled(ticks: i64, clock: i64) -> i64 {
    (ticks * clock + TICKS / 2).div_euclid(TICKS)
}

fn u32_of(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

fn u32_of_ticks(ticks: i64) -> u32 {
    u32::try_from(ticks).unwrap_or(u32::MAX)
}
