//! Where each stream of the wall goes, with no gaps, no margins and no cropped
//! video.
//!
//! Every video is 16:9, so rows and columns of them join into one solid
//! rectangle. The closer its shape is to the wall's, the less black is left, and
//! that is only at two opposite edges. Without a primary stream all are equal and
//! as large as they fit. With primary ones, [`favor`] tries the ways to join them
//! with full rows or columns of the others.

use std::num::NonZeroU16;

/// The most streams that can be primary: with three, the others share the last
/// quarter.
pub(super) const MAX_PRIMARY: usize = 3;

const ASPECT: f32 = 16.0 / 9.0;

/// A wall this much higher than 16:9 is one with the chat beside it.
const NARROW: f32 = 1.05;

/// The heights Twitch serves.
const HEIGHTS: [u16; 6] = [160, 360, 480, 720, 1080, 1440];

/// Up to this many equal streams get a height that Twitch serves at the full
/// frame rate.
const FEW: usize = 9;

/// One tile, in CSS pixels from the wall's top left corner.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Place {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) width: f32,
    pub(super) height: f32,
}

impl Place {
    fn at(x: f32, y: f32, width: f32) -> Self {
        Self {
            x,
            y,
            width,
            height: width / ASPECT,
        }
    }
}

/// How large the videos of a block are when it is one wide. Heights are in units
/// of a video, so a row of four is 1/4 high and two on top of each other are 2.
#[derive(Clone, Copy)]
struct Shape {
    height: f32,
    /// The narrowest and the widest primary stream.
    primary: (f32, f32),
    /// The narrowest and the widest of the others.
    other: (f32, f32),
    /// The area of the places that stay empty.
    empty: f32,
}

const NONE: (f32, f32) = (f32::INFINITY, 0.0);

impl Shape {
    /// The width of a part that is `height` high in this block.
    fn part(&self, down: bool, height: f32) -> f32 {
        if down { 1.0 } else { self.height / height }
    }

    fn join(down: bool, parts: &[Self]) -> Self {
        let height = if down {
            parts.iter().map(|part| part.height).sum()
        } else {
            1.0 / parts.iter().map(|part| 1.0 / part.height).sum::<f32>()
        };
        let mut joined = Self {
            height,
            primary: NONE,
            other: NONE,
            empty: 0.0,
        };
        for part in parts {
            let width = joined.part(down, part.height);
            let widen = |all: (f32, f32), one: (f32, f32)| {
                (all.0.min(one.0 * width), all.1.max(one.1 * width))
            };
            joined.primary = widen(joined.primary, part.primary);
            joined.other = widen(joined.other, part.other);
            joined.empty = (part.empty * width).mul_add(width, joined.empty);
        }
        joined
    }

    /// Whether the primary streams look like it, and like each other.
    fn is_clear(&self, primary: usize) -> bool {
        let larger = if primary == 1 { 1.5 } else { 0.999 };
        self.primary.0 > self.other.1 * larger
            && self.primary.1 < self.primary.0 * 1.2
            && self.other.1 < self.other.0 * 1.7
    }

    /// How good it is on a wall `room` high and one wide.
    fn score(&self, primary: usize, room: f32) -> f32 {
        let width = (room / self.height).min(1.0);
        let fill = (room / self.height).min(self.height / room) * (1.0 - self.empty / self.height);
        let large: f32 = (0..primary).map(|_| self.primary.0 * width).product();
        let small = self.other.0 * width;
        // Empty places beside a single large stream look like a mistake, and a full
        // row of the others leaves it larger as well.
        let holes = match primary {
            _ if self.empty <= 0.0 => 1.0,
            1 => 0.55,
            _ => 0.92,
        };
        let alike = if self.primary.0 < self.other.1 * 1.49 {
            0.7
        } else {
            1.0
        };
        large * small * fill * fill * holes * alike
    }
}

/// Videos joined into a rectangle.
#[derive(Clone)]
enum Block {
    /// Videos in a row, or in a column. The last `empty` places have none.
    Line {
        down: bool,
        primary: bool,
        count: usize,
        empty: usize,
    },
    Join {
        down: bool,
        parts: Vec<Self>,
    },
}

impl Block {
    const fn line(down: bool, primary: bool, count: usize) -> Self {
        Self::Line {
            down,
            primary,
            count,
            empty: 0,
        }
    }

    fn shape(&self) -> Shape {
        match self {
            Self::Line {
                down,
                primary,
                count,
                empty,
            } => {
                let count_f = *count as f32;
                let (width, height) = if *down {
                    (1.0, count_f)
                } else {
                    (1.0 / count_f, 1.0 / count_f)
                };
                let videos = if empty < count { (width, width) } else { NONE };
                Shape {
                    height,
                    primary: if *primary { videos } else { NONE },
                    other: if *primary { NONE } else { videos },
                    empty: *empty as f32 * width * width,
                }
            }
            Self::Join { down, parts } => {
                let shapes: Vec<Shape> = parts.iter().map(Self::shape).collect();
                Shape::join(*down, &shapes)
            }
        }
    }

    /// Puts its videos at `x` and `y`, `width` wide.
    fn place(&self, x: f32, y: f32, width: f32, found: &mut Found) {
        match self {
            Self::Line {
                down,
                primary,
                count,
                empty,
            } => {
                let videos = if *primary {
                    &mut found.primary
                } else {
                    &mut found.others
                };
                let each = if *down { width } else { width / *count as f32 };
                videos.extend((0..count - empty).map(|index| {
                    let index = index as f32;
                    if *down {
                        Place::at(x, index.mul_add(each / ASPECT, y), each)
                    } else {
                        Place::at(index.mul_add(each, x), y, each)
                    }
                }));
            }
            Self::Join { down, parts } => {
                let whole = self.shape();
                let (mut x, mut y) = (x, y);
                for part in parts {
                    let height = part.shape().height;
                    let across = width * whole.part(*down, height);
                    part.place(x, y, across, found);
                    if *down {
                        y += across * height / ASPECT;
                    } else {
                        x += across;
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct Found {
    primary: Vec<Place>,
    others: Vec<Place>,
}

/// A block with its shape, which is asked for far more often than it changes.
struct Pack {
    block: Block,
    shape: Shape,
}

impl Pack {
    fn new(block: Block) -> Self {
        let shape = block.shape();
        Self { block, shape }
    }
}

/// `count` videos as full rows, or full columns, whose lengths differ by one at
/// most, and the last `empty` places of them without a video.
fn packs(count: usize, empty: usize) -> impl Iterator<Item = Pack> {
    let places = count + empty;
    (1..=places)
        .flat_map(|lines| [(lines, true), (lines, false)])
        .filter(|(lines, down)| *down || *lines > 1)
        .map(move |(lines, down)| {
            let mut empty = empty;
            let mut parts: Vec<Block> = (0..lines)
                .rev()
                .map(|line| {
                    let count = (places + line) / lines;
                    let without = empty.min(count);
                    empty -= without;
                    Block::Line {
                        down: !down,
                        primary: false,
                        count,
                        empty: without,
                    }
                })
                .collect();
            parts.reverse();
            Pack::new(Block::Join { down, parts })
        })
}

/// The best block so far for a wall.
struct Search {
    primary: usize,
    /// The wall's height over its width, in units of a video.
    room: f32,
    /// The least width of a primary stream.
    least: f32,
    top: f32,
    best: Option<Block>,
}

impl Search {
    fn consider(&mut self, shape: Shape, block: impl FnOnce() -> Block) {
        let width = shape.primary.0 * (self.room / shape.height).min(1.0);
        if width >= self.least && shape.is_clear(self.primary) {
            let score = shape.score(self.primary, self.room);
            // An equal one from a later way is not worth a change.
            if score > self.top * 1.001 {
                self.top = score;
                self.best = Some(block());
            }
        }
    }

    /// The others on one side of the primary streams, or on two if there are
    /// `more`.
    fn around(&mut self, main: &Pack, one: &Pack, more: Option<&Pack>) {
        for down in [true, false] {
            // The first ones go the other way where there are more.
            let first = down == more.is_none();
            let inner = Shape::join(first, &[main.shape, one.shape]);
            let block = || Block::Join {
                down: first,
                parts: vec![main.block.clone(), one.block.clone()],
            };
            if let Some(more) = more {
                self.consider(Shape::join(down, &[inner, more.shape]), || Block::Join {
                    down,
                    parts: vec![block(), more.block.clone()],
                });
            } else {
                self.consider(inner, block);
            }
        }
    }

    /// Three primary streams, and the others in the last quarter.
    fn last_quarter(&mut self, others: &Pack) {
        let one = Pack::new(Block::line(false, true, 1));
        for down in [true, false] {
            let two = Pack::new(Block::line(!down, true, 2));
            let half = Shape::join(!down, &[one.shape, others.shape]);
            self.consider(Shape::join(down, &[two.shape, half]), || Block::Join {
                down,
                parts: vec![
                    two.block.clone(),
                    Block::Join {
                        down: !down,
                        parts: vec![one.block.clone(), others.block.clone()],
                    },
                ],
            });
        }
    }
}

/// Lays out `primary` streams and `others`, primary ones first. Of the ways to
/// join them it takes the one with the best size of both and the least black, and
/// with primary ones at least `least` wide.
fn favor(
    primary: usize,
    others: usize,
    (width, height): (f32, f32),
    least: f32,
) -> Option<Vec<Place>> {
    // A few places may stay empty where that leaves less black.
    let loose = |count| (0..=3).flat_map(move |empty| packs(count, empty));
    let rest: Vec<Pack> = loose(others).collect();
    let parts: Vec<Vec<Pack>> = (1..others)
        .map(|count| {
            if others <= 4 {
                loose(count).collect()
            } else {
                packs(count, 0).collect()
            }
        })
        .collect();
    let mut search = Search {
        primary,
        room: height / width * ASPECT,
        least: least / width,
        top: 0.0,
        best: None,
    };
    // Beside the chat two of them stand on top of each other, whatever the count
    // of the others: each is larger that way, and adding a stream moves neither.
    let ways: &[bool] = match primary {
        1 => &[false],
        2 if search.room > NARROW => &[true],
        _ => &[false, true],
    };
    let mains: Vec<Pack> = ways
        .iter()
        .map(|down| Pack::new(Block::line(*down, true, primary)))
        .collect();
    for main in &mains {
        for pack in &rest {
            search.around(main, pack, None);
        }
    }
    for main in &mains {
        for (ones, more) in parts.iter().zip(parts.iter().rev()) {
            for one in ones {
                for more in more {
                    search.around(main, one, Some(more));
                }
            }
        }
    }
    if primary == MAX_PRIMARY {
        for pack in &rest {
            search.last_quarter(pack);
        }
    }

    let block = search.best?;
    let tall = block.shape().height;
    let across = width.min(height * ASPECT / tall);
    let down = across * tall / ASPECT;
    let mut found = Found::default();
    block.place(
        (width - across) / 2.0,
        (height - down) / 2.0,
        across,
        &mut found,
    );
    // As one reads them, whatever way they were joined.
    let row = |place: &Place| place.y.round();
    found
        .others
        .sort_by(|a, b| row(a).total_cmp(&row(b)).then(a.x.total_cmp(&b.x)));
    found.primary.append(&mut found.others);
    Some(found.primary)
}

/// `count` equal tiles as large as they fit, a last row that is not full in the
/// middle.
fn equal(count: usize, (width, height): (f32, f32)) -> Vec<Place> {
    let mut best = (1, 0.0);
    for cols in (1..=count).rev() {
        let rows = count.div_ceil(cols) as f32;
        let tile = (width / cols as f32).min(height / rows * ASPECT);
        if tile > best.1 + 0.5 {
            best = (cols, tile);
        }
    }
    let (cols, tile) = best;
    let down = tile / ASPECT;
    let top = (count.div_ceil(cols) as f32).mul_add(-down, height) / 2.0;
    (0..count)
        .map(|index| {
            let (row, col) = (index / cols, index % cols);
            let in_row = cols.min(count - row * cols) as f32;
            let left = in_row.mul_add(-tile, width) / 2.0;
            Place::at(
                (col as f32).mul_add(tile, left),
                (row as f32).mul_add(down, top),
                tile,
            )
        })
        .collect()
}

/// Where each tile goes. `primary` says for each whether it is a primary one.
///
/// `chat` is how much of the wall's width a chat would take that is closed now, and
/// 0 when it is open. Closing it never makes a primary stream smaller: what fit
/// beside the chat still fits.
pub(super) fn arrange(primary: &[bool], area: (f32, f32), chat: f32) -> Vec<Place> {
    let count = primary.len();
    let big = primary.iter().filter(|primary| **primary).count();
    let area = (area.0.max(1.0), area.1.max(1.0));
    let mixed = big > 0 && big < count;
    let favored = mixed
        .then(|| {
            let beside = (chat > 0.0 && area.0 > chat)
                .then(|| favor(big, count - big, (area.0 - chat, area.1), 0.0))
                .flatten();
            let least = beside.map_or(0.0, |places| {
                let widths = places[..big].iter().map(|place| place.width);
                widths.fold(f32::INFINITY, f32::min) - 1.0
            });
            favor(big, count - big, area, least)
        })
        .flatten();
    let mut places = favored.unwrap_or_else(|| equal(count, area));
    for place in &mut places {
        // Neighbors round the edge between them the same way, so that nothing
        // shows there.
        let (right, bottom) = (place.x + place.width, place.y + place.height);
        place.x = place.x.round();
        place.y = place.y.round();
        place.width = (right.round() - place.x).max(1.0);
        place.height = (bottom.round() - place.y).max(1.0);
    }

    // Back from primary ones first to the order they came in.
    let mut places = places.into_iter();
    let mut firsts = places.by_ref().take(big).collect::<Vec<_>>().into_iter();
    primary
        .iter()
        .filter_map(|primary| {
            if *primary {
                firsts.next()
            } else {
                places.next()
            }
        })
        .collect()
}

/// How many lines of picture a tile `height` device pixels high has a use for,
/// among `count` of them. `None` is all there are.
///
/// Only streams that are small beside others get less than they could: every one
/// is decoded, and the graphics card has to keep up.
pub(super) fn lines(
    auxiliary: bool,
    any_primary: bool,
    count: usize,
    height: f32,
) -> Option<NonZeroU16> {
    if !auxiliary && (any_primary || count <= 4) {
        return None;
    }
    let height = if !auxiliary && count <= FEW {
        height.max(720.0)
    } else {
        height
    };
    HEIGHTS
        .into_iter()
        .find(|lines| f32::from(*lines) >= height * 0.95)
        .and_then(NonZeroU16::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: (f32, f32) = (1920.0, 1080.0);
    /// Full screen with the chat beside it.
    const WITH_CHAT: (f32, f32) = (1580.0, 1080.0);

    const CHAT: f32 = 340.0;

    fn wall(primary: usize, others: usize, area: (f32, f32)) -> Vec<Place> {
        let kinds: Vec<bool> = (0..primary + others).map(|index| index < primary).collect();
        let chat = if area == WITH_CHAT { 0.0 } else { CHAT };
        arrange(&kinds, area, chat)
    }

    fn near(value: f32, wanted: f32) -> bool {
        (value - wanted).abs() <= wanted * 0.02
    }

    #[test]
    fn nothing_overlaps_or_leaves_the_wall() {
        let areas = [
            WIDE,
            WITH_CHAT,
            (1000.0, 1080.0),
            (840.0, 500.0),
            (3440.0, 1400.0),
        ];
        for area in areas {
            for primary in 0..=MAX_PRIMARY {
                for others in 0..=32 - primary {
                    let places = wall(primary, others, area);
                    let what = format!("{primary} and {others} in {area:?}");
                    for (index, a) in places.iter().enumerate() {
                        assert!(a.x >= 0.0 && a.y >= 0.0, "{what}");
                        assert!(a.x + a.width <= area.0, "{what}");
                        assert!(a.y + a.height <= area.1, "{what}");
                        let height = a.width / ASPECT;
                        assert!((a.height - height).abs() < 2.0, "{what}: {a:?}");
                        for b in &places[index + 1..] {
                            let apart = a.x + a.width <= b.x
                                || b.x + b.width <= a.x
                                || a.y + a.height <= b.y
                                || b.y + b.height <= a.y;
                            assert!(apart, "{what}: {a:?} {b:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn without_a_primary_stream_all_are_equal() {
        for count in 2..=32 {
            let places = wall(0, count, WIDE);
            let (least, most) = places
                .iter()
                .fold((f32::MAX, 0.0f32), |(least, most), place| {
                    (least.min(place.width), most.max(place.width))
                });
            assert!(most - least <= 1.0, "{count}");
        }
        assert!(near(wall(0, 4, WIDE)[0].width, 960.0));
        assert!(near(wall(0, 16, WIDE)[0].width, 480.0));
    }

    #[test]
    fn two_or_three_primary_streams_take_a_quarter_each() {
        for (primary, others) in [(2, 1), (2, 8), (2, 16), (2, 30), (3, 1), (3, 4), (3, 15)] {
            let places = wall(primary, others, WIDE);
            for place in &places[..primary] {
                assert!(
                    near(place.width, 960.0),
                    "{primary} and {others}: {place:?}"
                );
            }
        }
        // Eight share the other half as quarters of the width, sixteen as sixths.
        assert!(near(wall(2, 8, WIDE)[9].width, 480.0));
        assert!(near(wall(2, 16, WIDE)[17].width, 320.0));
        assert!(near(wall(3, 4, WIDE)[6].width, 480.0));
    }

    #[test]
    fn beside_the_chat_two_primary_streams_stand_on_top_of_each_other() {
        for others in 1..=30 {
            let places = wall(2, others, WITH_CHAT);
            let (a, b) = (places[0], places[1]);
            assert!(a.width >= 860.0, "{others}: {a:?}");
            assert_eq!(a.x, b.x, "{others}");
            assert!(b.y > a.y);
            assert!(
                places[2..].iter().any(|other| other.x >= a.x + a.width),
                "{others}: between them and the chat"
            );
        }
    }

    #[test]
    fn one_primary_stream_is_large_beside_a_few() {
        for others in 1..=31 {
            let places = wall(1, others, WIDE);
            assert!(places[0].width >= 950.0, "{others}: {:?}", places[0]);
            assert!(places[0].width >= places[1].width * 1.49, "{others}");
        }
        assert!(near(wall(1, 7, WIDE)[0].width, 1440.0));
    }

    #[test]
    fn closing_the_chat_never_makes_a_primary_stream_smaller() {
        for area in [WIDE, (1920.0, 1036.0), (1280.0, 676.0), (3440.0, 1440.0)] {
            for primary in 1..=MAX_PRIMARY {
                for others in 1..=32 - primary {
                    let kinds: Vec<bool> =
                        (0..primary + others).map(|index| index < primary).collect();
                    let least = |places: Vec<Place>| {
                        let widths = places[..primary].iter().map(|place| place.width);
                        widths.fold(f32::INFINITY, f32::min)
                    };
                    let open = least(arrange(&kinds, (area.0 - CHAT, area.1), 0.0));
                    let closed = least(arrange(&kinds, area, CHAT));
                    let what = format!("{primary} and {others} in {area:?}: {open} {closed}");
                    assert!(closed >= open - 2.0, "{what}");
                }
            }
        }
    }

    #[test]
    fn three_others_fill_the_row_below_a_primary_stream() {
        for area in [WIDE, WITH_CHAT] {
            let places = wall(1, 3, area);
            let main = places[0];
            assert!(near(main.width, 1440.0), "{main:?}");
            for other in &places[1..] {
                assert!(near(other.width, 480.0), "{other:?}");
                assert!((other.y - main.height).abs() <= 1.0, "{other:?}");
            }
        }
    }

    #[test]
    fn tiles_keep_the_order_they_came_in() {
        let places = arrange(&[false, true, false], WIDE, CHAT);
        assert!(places[1].width > places[0].width);
        assert_eq!(places[0].width, places[2].width);
        let first = |place: Place| (place.y, place.x);
        assert!(first(places[0]) < first(places[2]));
    }

    #[test]
    fn small_streams_need_fewer_lines() {
        let of = |auxiliary, primary, count, height| {
            lines(auxiliary, primary, count, height).map(NonZeroU16::get)
        };
        assert_eq!(of(false, false, 2, 444.0), None, "a few are never lowered");
        assert_eq!(of(false, true, 18, 540.0), None, "nor is a primary one");
        assert_eq!(of(true, true, 18, 180.0), Some(360));
        assert_eq!(of(true, true, 3, 372.0), Some(360), "nearly");
        assert_eq!(of(false, false, 9, 358.0), Some(720), "at 60 frames");
        assert_eq!(of(false, false, 16, 268.0), Some(360));
        assert_eq!(of(true, true, 2, 2000.0), None);
    }
}
