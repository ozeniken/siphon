//! Where each stream of the wall goes, and how wide the chat is, with no gaps and
//! no cropped video.
//!
//! Videos of any shape join into one solid rectangle: side by side at the same
//! height, or on top of each other at the same width, and such rectangles join in
//! the same two ways again. So the search tries ways to join the streams, and takes
//! the one with the best sizes and the least black. Black is left only around the
//! whole, and an open chat grows into what is at its side.

use std::num::NonZeroU16;
use std::rc::Rc;

/// The most streams that can be primary: with three, the others share the last
/// quarter.
pub(super) const MAX_PRIMARY: usize = 3;

/// The chat is never narrower than this. What is in it is made for that width.
pub(super) const CHAT_WIDTH: f32 = 340.0;

/// Wider than this, its lines are too long to read fast.
const CHAT_WIDEST: f32 = 600.0;

/// The usual shape of a stream, and the one until its own is known.
pub(super) const WIDE: f32 = 16.0 / 9.0;
const TALL: f32 = 9.0 / 16.0;

/// A wall this much higher than 16:9 is one with the chat beside it.
const NARROW: f32 = 1.05;

/// From this part of it on, a wall counts as full: what does so on a whole screen
/// still does below a title bar and above a taskbar.
const FULL: f32 = 0.9;

/// How much of its size a primary stream keeps at least when the chat closes and the
/// videos still leave much black.
const KEPT: f32 = 0.85;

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

/// A stream to place.
#[derive(Clone, Copy, Debug)]
pub(super) struct Stream {
    pub(super) primary: bool,
    /// Its video's width over its height.
    pub(super) shape: f32,
}

/// What the streams and the chat share.
#[derive(Clone, Copy, Debug)]
pub(super) struct Room {
    pub(super) width: f32,
    pub(super) height: f32,
    /// Whether the chat is beside the wall.
    pub(super) chat: bool,
}

impl Room {
    /// The widest the wall can be.
    fn widest(&self) -> f32 {
        if self.chat {
            (self.width - CHAT_WIDTH).max(1.0)
        } else {
            self.width
        }
    }

    /// The wall's width beside videos that are `used` wide: the chat takes what
    /// they leave, up to a point.
    fn wall(&self, used: f32) -> f32 {
        if self.chat {
            used.max(self.width - CHAT_WIDEST).min(self.widest())
        } else {
            self.width
        }
    }
}

/// Streams that can trade places, because they have the same part and shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Kind {
    primary: bool,
    tall: bool,
}

impl Kind {
    const fn index(self) -> usize {
        self.primary as usize * 2 + self.tall as usize
    }
}

/// The shortest and the longest of some videos' longer sides. Those of 16:9 and of
/// 9:16 are equally long where the videos are equally large.
#[derive(Clone, Copy)]
struct Sizes {
    least: f32,
    most: f32,
}

impl Sizes {
    const NONE: Self = Self {
        least: f32::INFINITY,
        most: 0.0,
    };

    fn with(self, other: Self, scale: f32) -> Self {
        Self {
            least: self.least.min(other.least * scale),
            most: self.most.max(other.most * scale),
        }
    }

    /// Whether none is more than `times` as large as another.
    fn within(self, times: f32) -> bool {
        self.most <= self.least * times
    }
}

/// A rectangle of videos that is one wide.
#[derive(Clone, Copy)]
struct Shape {
    height: f32,
    /// How much of it is video.
    video: f32,
    /// By [`Kind::index`].
    sizes: [Sizes; 4],
}

impl Shape {
    /// The width of a part that is `height` high for each unit of its width.
    fn part(&self, down: bool, height: f32) -> f32 {
        if down { 1.0 } else { self.height / height }
    }

    fn join(down: bool, parts: impl Iterator<Item = Self> + Clone) -> Self {
        let height = if down {
            parts.clone().map(|part| part.height).sum()
        } else {
            1.0 / parts.clone().map(|part| 1.0 / part.height).sum::<f32>()
        };
        let mut joined = Self {
            height,
            video: 0.0,
            sizes: [Sizes::NONE; 4],
        };
        for part in parts {
            let width = joined.part(down, part.height);
            joined.video = (part.video * width).mul_add(width, joined.video);
            for (all, one) in joined.sizes.iter_mut().zip(part.sizes) {
                *all = all.with(one, width);
            }
        }
        joined
    }

    fn is_solid(&self) -> bool {
        self.video > self.height * 0.999
    }
}

enum Block {
    Video(Kind),
    /// Nothing, where a row or column is shorter than the ones beside it.
    Gap,
    Join {
        down: bool,
        parts: Vec<Pack>,
    },
}

/// A block with its shape, which is asked for far more often than it changes.
#[derive(Clone)]
struct Pack {
    block: Rc<Block>,
    shape: Shape,
}

impl Pack {
    fn video(kind: Kind, shape: f32) -> Self {
        let height = 1.0 / shape;
        let longer = height.max(1.0);
        let mut sizes = [Sizes::NONE; 4];
        sizes[kind.index()] = Sizes {
            least: longer,
            most: longer,
        };
        Self {
            block: Rc::new(Block::Video(kind)),
            shape: Shape {
                height,
                video: height,
                sizes,
            },
        }
    }

    fn gap(shape: f32) -> Self {
        Self {
            block: Rc::new(Block::Gap),
            shape: Shape {
                height: 1.0 / shape,
                video: 0.0,
                sizes: [Sizes::NONE; 4],
            },
        }
    }

    fn join(down: bool, parts: Vec<Self>) -> Self {
        if let [one] = parts.as_slice() {
            return one.clone();
        }
        let shape = Shape::join(down, parts.iter().map(|part| part.shape));
        Self {
            block: Rc::new(Block::Join { down, parts }),
            shape,
        }
    }

    /// The same with `gap` of nothing, in units of its length, shared by both ends.
    fn centered(self, down: bool, gap: f32) -> Self {
        // How long it is across its thickness.
        let length = if down {
            self.shape.height
        } else {
            1.0 / self.shape.height
        };
        let half = length * gap / 2.0;
        let end = || Self::gap(if down { 1.0 / half } else { half });
        Self::join(down, vec![end(), self, end()])
    }

    /// Puts its videos at `x` and `y`, `width` wide.
    fn place(&self, x: f32, y: f32, width: f32, found: &mut Vec<(Kind, Place)>) {
        match &*self.block {
            Block::Gap => {}
            Block::Video(kind) => found.push((
                *kind,
                Place {
                    x,
                    y,
                    width,
                    height: width * self.shape.height,
                },
            )),
            Block::Join { down, parts } => {
                let (mut x, mut y) = (x, y);
                for part in parts {
                    let across = width * self.shape.part(*down, part.shape.height);
                    part.place(x, y, across, found);
                    if *down {
                        y = across.mul_add(part.shape.height, y);
                    } else {
                        x += across;
                    }
                }
            }
        }
    }
}

/// How many of a group are 16:9 or alike, and how many 9:16.
#[derive(Clone, Copy)]
struct Group {
    wide: usize,
    tall: usize,
}

impl Group {
    const fn count(self) -> usize {
        self.wide + self.tall
    }
}

/// The ways to put some of the streams that are not primary into full rows, or
/// full columns.
struct Packer {
    wide: f32,
    tall: f32,
}

impl Packer {
    fn packs(&self, group: Group) -> Vec<Pack> {
        let count = group.count();
        let mixed = group.wide > 0 && group.tall > 0;
        let mut packs = Vec::new();
        for lines in 1..=count {
            // A row can hold both shapes. In a column a 9:16 one would be huge.
            self.lines(group, lines, true, &mut packs);
            if !mixed && lines > 1 {
                self.lines(group, lines, false, &mut packs);
            }
        }
        packs
    }

    /// `lines` rows, or columns, as alike as they can be: once all equally long, and
    /// once all equally thick, the shorter ones in the middle.
    fn lines(&self, group: Group, lines: usize, down: bool, packs: &mut Vec<Pack>) {
        let mut rows = vec![(Vec::new(), 0.0f32); lines];
        for (count, shape, tall) in [
            (group.wide, self.wide, false),
            (group.tall, self.tall, true),
        ] {
            let kind = Kind {
                primary: false,
                tall,
            };
            let length = if down { shape } else { 1.0 / shape };
            for _ in 0..count {
                let shortest = rows
                    .iter_mut()
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .expect("there is a line");
                shortest.0.push(Pack::video(kind, shape));
                shortest.1 += length;
            }
        }
        let longest = rows.iter().map(|row| row.1).fold(0.0, f32::max);
        let even = rows.iter().all(|row| row.1 > longest * 0.999);
        // With the gap in its own lengths.
        let missing: f32 = rows.iter().map(|row| longest - row.1).sum();
        let rows: Vec<(Pack, f32)> = rows
            .into_iter()
            .map(|(videos, length)| (Pack::join(!down, videos), longest / length - 1.0))
            .collect();
        // Even columns are even rows too.
        if down || !even {
            let rows = rows.iter().map(|(row, _)| row.clone());
            packs.push(Pack::join(down, rows.collect()));
        }
        // With more missing than one of them has, it is not one block any more.
        if !even && missing < longest * 0.999 {
            let centered = rows.iter().cloned().map(|(row, gap)| {
                if gap > 0.001 {
                    row.centered(!down, gap)
                } else {
                    row
                }
            });
            packs.push(Pack::join(down, centered.collect()));
        }
        // Alone beside something large, a few would be as large as that.
        let count = group.count();
        if count <= 3 && (lines == 1 || lines == count) {
            let whole = Pack::join(down, rows.into_iter().map(|(row, _)| row).collect());
            let ways: &[bool] = match (count, lines) {
                (1, _) => &[false, true],
                (_, 1) => &[!down],
                _ => &[down],
            };
            for way in ways {
                for gap in 1..=3 {
                    let gap = gap as f32 / count as f32;
                    packs.push(whole.clone().centered(*way, gap));
                }
            }
        }
    }
}

/// The best block so far for a room.
struct Search {
    room: Room,
    /// How many are primary.
    primary: usize,
    /// The least size of a primary stream, unless the wall is [`FULL`].
    least: f32,
    top: f32,
    best: Option<Pack>,
}

impl Search {
    /// Whether the primary streams look like it and like each other, and so do the
    /// others.
    fn is_clear(&self, shape: &Shape) -> bool {
        let [wide, tall, main_wide, main_tall] = shape.sizes;
        let main = main_wide.with(main_tall, 1.0);
        let (beside_wide, beside_tall, alike) = match self.primary {
            0 => (0.0, 0.0, 1.25),
            1 => (1.5, 1.1, 1.7),
            _ => (0.999, 0.999, 1.7),
        };
        main.least >= wide.most * beside_wide
            && main.least >= tall.most * beside_tall
            && main_wide.within(1.2)
            && main_tall.within(1.2)
            && main.within(1.8)
            && wide.within(alike)
            && tall.within(alike)
    }

    fn score(&self, shape: &Shape) -> f32 {
        let Room { width, height, .. } = self.room;
        let across = self.room.widest().min(height / shape.height);
        let wall = self.room.wall(across);
        // What the chat grows by is better used than black, but video is better still.
        let extra = self.room.widest() - wall;
        let fill = shape.video * across * across / (extra.mul_add(0.7, wall) * height);
        let [wide, tall, main_wide, main_tall] = shape.sizes;
        let large = main_wide.least.min(main_tall.least) * across;
        if self.primary > 0 && fill < FULL && large < self.least {
            return 0.0;
        }
        // In a row with others a 9:16 one is smaller than they are. That is fine.
        let small = wide.least.min(tall.least * 1.15) * across / width;
        // Gaps beside a single large stream look like a mistake.
        let gaps = match self.primary {
            _ if shape.is_solid() => 1.0,
            0 => 1.0,
            1 => 0.55,
            _ => 0.92,
        };
        let alike = if self.primary > 0 && main_wide.least.min(main_tall.least) < wide.most * 1.49 {
            0.7
        } else {
            1.0
        };
        // A single one is what is watched, so its size counts for more.
        let large = match self.primary {
            1 => (large / width).powf(1.3),
            count => (large / width).powi(count as i32),
        };
        large * small * fill * fill * gaps * alike
    }

    /// Takes the parts joined one after the other: each to all before it.
    fn consider(&mut self, first: &Pack, then: &[(bool, &Pack)]) {
        let shape = then.iter().fold(first.shape, |all, (down, part)| {
            Shape::join(*down, [all, part.shape].into_iter())
        });
        if !self.is_clear(&shape) {
            return;
        }
        let score = self.score(&shape);
        // An equal one from a later way is not worth a change.
        if score > self.top * 1.001 {
            self.top = score;
            self.best = Some(then.iter().fold(first.clone(), |all, (down, part)| {
                Pack::join(*down, vec![all, (*part).clone()])
            }));
        }
    }

    fn run(&mut self, mains: &[Pack], thirds: &[(Pack, Pack)], packer: &Packer, others: Group) {
        let both = [true, false];
        let rest = packer.packs(others);
        for pack in &rest {
            if mains.is_empty() {
                self.consider(pack, &[]);
            }
            for main in mains {
                for down in both {
                    self.consider(main, &[(down, pack)]);
                }
            }
            // Three primary streams, and the others in the last quarter.
            for (two, one) in thirds {
                for down in both {
                    let half = Pack::join(!down, vec![one.clone(), pack.clone()]);
                    self.consider(two, &[(down, &half)]);
                }
            }
        }

        // Two groups of them, at different sides. With more than a few, gaps in
        // either make it look untidy.
        let Group { wide, tall } = others;
        let few = others.count() <= 4;
        let parts = |tall| -> Vec<Vec<Pack>> {
            (0..=wide)
                .map(|wide| {
                    let mut packs = packer.packs(Group { wide, tall });
                    packs.retain(|pack| few || pack.shape.is_solid());
                    packs
                })
                .collect()
        };
        let without = parts(0);
        let with = if tall > 0 { parts(tall) } else { Vec::new() };
        for count in 0..=wide {
            let ones = &without[count];
            let more = if tall > 0 { &with } else { &without };
            for (one, more) in ones
                .iter()
                .flat_map(|one| more[wide - count].iter().map(move |more| (one, more)))
            {
                for down in both {
                    for main in mains {
                        self.consider(main, &[(!down, one), (down, more)]);
                        if tall > 0 {
                            self.consider(main, &[(!down, more), (down, one)]);
                            self.consider(main, &[(down, one), (down, more)]);
                        }
                    }
                    if mains.is_empty() {
                        self.consider(one, &[(down, more)]);
                    }
                }
            }
        }

        // And the 9:16 ones at a third. Many streams have good ways enough without.
        if tall > 0 && !mains.is_empty() && wide <= 10 {
            let mut side = packer.packs(Group { wide: 0, tall });
            side.retain(|pack| pack.shape.is_solid());
            for count in 1..wide {
                for one in &without[count] {
                    for more in &without[wide - count] {
                        for (main, side) in mains
                            .iter()
                            .flat_map(|main| side.iter().map(move |side| (main, side)))
                        {
                            for (a, b) in
                                [(true, true), (true, false), (false, true), (false, false)]
                            {
                                self.consider(main, &[(a, one), (!a, more), (b, side)]);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Lays out the streams of a wall where they are not all equal. Of the ways to join
/// them it takes the one with the best size of both parts and the least black, and
/// with primary ones at least `least` long.
fn favor(kinds: &[Kind], shapes: (f32, f32), room: Room, least: f32) -> Option<Pack> {
    let count = |primary, tall| {
        kinds
            .iter()
            .filter(|kind| **kind == Kind { primary, tall })
            .count()
    };
    let video = |tall| {
        let kind = Kind {
            primary: true,
            tall,
        };
        Pack::video(kind, if tall { shapes.1 } else { shapes.0 })
    };
    let large: Vec<Pack> = (0..count(true, false))
        .map(|_| video(false))
        .chain((0..count(true, true)).map(|_| video(true)))
        .collect();
    let primary = large.len();
    // Beside the chat two of them stand on top of each other, whatever the count
    // of the others: each is larger that way, and adding a stream moves neither.
    let narrow = room.chat && room.height / room.widest() * WIDE > NARROW;
    let mut mains = Vec::new();
    if primary > 0 {
        let stacked = primary == 2 && narrow && count(true, true) == 0;
        if !stacked {
            mains.push(Pack::join(false, large.clone()));
        }
        if primary > 1 {
            mains.push(Pack::join(true, large.clone()));
        }
    }
    let mut thirds = Vec::new();
    if let [a, b, c] = large.as_slice() {
        for down in [true, false] {
            for (one, two) in [(c, [a, b]), (a, [b, c])] {
                let two = Pack::join(down, two.map(Pack::clone).to_vec());
                thirds.push((two, one.clone()));
            }
        }
    }
    let mut search = Search {
        room,
        primary,
        least,
        top: 0.0,
        best: None,
    };
    let packer = Packer {
        wide: shapes.0,
        tall: shapes.1,
    };
    let others = Group {
        wide: count(false, false),
        tall: count(false, true),
    };
    search.run(&mains, &thirds, &packer, others);
    search.best
}

/// `count` equal tiles as large as they fit, a last row that is not full in the
/// middle.
fn equal(count: usize, shape: f32, room: Room) -> (Vec<Place>, f32) {
    let mut best = (1, 0.0);
    for cols in (1..=count).rev() {
        let rows = count.div_ceil(cols) as f32;
        let tile = (room.widest() / cols as f32).min(room.height / rows * shape);
        if tile > best.1 + 0.5 {
            best = (cols, tile);
        }
    }
    let (cols, tile) = best;
    let wall = room.wall(tile * cols as f32);
    let down = tile / shape;
    let top = (count.div_ceil(cols) as f32).mul_add(-down, room.height) / 2.0;
    let places = (0..count)
        .map(|index| {
            let (row, col) = (index / cols, index % cols);
            let in_row = cols.min(count - row * cols) as f32;
            let left = in_row.mul_add(-tile, wall) / 2.0;
            Place {
                x: (col as f32).mul_add(tile, left),
                y: (row as f32).mul_add(down, top),
                width: tile,
                height: down,
            }
        })
        .collect();
    (places, wall)
}

/// Puts a block in the middle of the wall, and gives each stream the next place of
/// its kind. Also says how wide the wall is.
fn settle(pack: &Pack, kinds: &[Kind], room: Room) -> (Vec<Place>, f32) {
    let across = room.widest().min(room.height / pack.shape.height);
    let wall = room.wall(across);
    let down = across * pack.shape.height;
    let mut found = Vec::new();
    let (x, y) = ((wall - across) / 2.0, (room.height - down) / 2.0);
    pack.place(x, y, across, &mut found);
    // As one reads them, whatever way they were joined.
    found.sort_by(|(_, a), (_, b)| {
        let row = |place: &Place| place.y.round();
        row(a).total_cmp(&row(b)).then(a.x.total_cmp(&b.x))
    });
    let places = kinds
        .iter()
        .map(|kind| {
            let next = found.iter().position(|(found, _)| found == kind);
            next.map_or_else(Place::default, |next| found.remove(next).1)
        })
        .collect();
    (places, wall)
}

/// The shape all of `shapes` have, or else the `usual` one.
fn common(shapes: impl Iterator<Item = f32> + Clone, usual: f32) -> f32 {
    let (least, most) = shapes.fold((f32::INFINITY, 0.0f32), |(least, most), shape| {
        (least.min(shape), most.max(shape))
    });
    if most > 0.0 && most < least * 1.02 {
        (least * most).sqrt()
    } else {
        usual
    }
}

/// Where each tile goes, and how wide the wall is. The chat has the rest of the room.
///
/// Closing the chat makes a primary stream much smaller only where the videos
/// then fill the wall: what fit beside the chat still fits.
pub(super) fn arrange(streams: &[Stream], room: Room) -> (Vec<Place>, f32) {
    let room = Room {
        width: room.width.max(1.0),
        height: room.height.max(1.0),
        ..room
    };
    let all = streams.iter().map(|stream| stream.shape.clamp(0.25, 4.0));
    let wide = common(all.clone().filter(|shape| *shape >= 1.0), WIDE);
    let tall = common(all.filter(|shape| *shape < 1.0), TALL);
    let primary = streams.iter().filter(|stream| stream.primary).count();
    let only = primary == streams.len();
    let kinds: Vec<Kind> = streams
        .iter()
        .map(|stream| Kind {
            primary: stream.primary && !only,
            tall: stream.shape < 1.0,
        })
        .collect();
    let same = kinds.windows(2).all(|two| two[0] == two[1]);

    let favored = if same {
        None
    } else {
        let least = if room.chat || only || primary == 0 {
            0.0
        } else {
            let open = Room { chat: true, ..room };
            favor(&kinds, (wide, tall), open, 0.0).map_or(0.0, |pack| {
                let across = open.widest().min(room.height / pack.shape.height);
                let [_, _, wide, tall] = pack.shape.sizes;
                wide.least.min(tall.least) * across * KEPT
            })
        };
        favor(&kinds, (wide, tall), room, least)
    };
    let (mut places, wall) = favored.map_or_else(
        || {
            let one_tall = kinds.iter().all(|kind| kind.tall);
            equal(streams.len(), if one_tall { tall } else { wide }, room)
        },
        |pack| settle(&pack, &kinds, room),
    );
    for place in &mut places {
        // Neighbors round the edge between them the same way, so that nothing
        // shows there.
        let (right, bottom) = (place.x + place.width, place.y + place.height);
        place.x = place.x.round();
        place.y = place.y.round();
        place.width = (right.round() - place.x).max(1.0);
        place.height = (bottom.round() - place.y).max(1.0);
    }
    // Not narrower than the last of them, rounded as it was.
    (places, (wall - 0.01).ceil())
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

    const SCREEN: (f32, f32) = (1920.0, 1080.0);

    fn room((width, height): (f32, f32), chat: bool) -> Room {
        Room {
            width,
            height,
            chat,
        }
    }

    /// Lays out streams written as letters: `w` is a wide one and `t` a tall one,
    /// and capitals are primary.
    fn lay(streams: &str, room: Room) -> (Vec<Place>, f32) {
        let streams: Vec<Stream> = streams
            .chars()
            .map(|letter| Stream {
                primary: letter.is_ascii_uppercase(),
                shape: if letter.eq_ignore_ascii_case(&'t') {
                    TALL
                } else {
                    WIDE
                },
            })
            .collect();
        arrange(&streams, room)
    }

    fn many(primary: &str, wide: usize, tall: usize) -> String {
        format!("{primary}{}{}", "w".repeat(wide), "t".repeat(tall))
    }

    fn fill(places: &[Place], room: Room, wall: f32) -> f32 {
        let video: f32 = places.iter().map(|place| place.width * place.height).sum();
        video / (wall * room.height)
    }

    fn near(value: f32, wanted: f32) -> bool {
        (value - wanted).abs() <= wanted * 0.02
    }

    #[test]
    fn nothing_overlaps_is_cropped_or_leaves_the_wall() {
        let areas = [SCREEN, (1000.0, 1080.0), (840.0, 500.0), (3440.0, 1400.0)];
        for (area, chat) in areas
            .into_iter()
            .flat_map(|area| [(area, true), (area, false)])
        {
            for primary in ["", "W", "T", "WW", "WT", "WWW", "WTT"] {
                for (wide, tall) in (0..=12).flat_map(|wide| [(wide, 0), (wide, 1), (wide, 3)]) {
                    let streams = many(primary, wide, tall);
                    let room = room(area, chat);
                    let (places, wall) = lay(&streams, room);
                    let what = format!("{streams} in {room:?}");
                    assert_eq!(places.len(), streams.len(), "{what}");
                    for (index, (a, letter)) in places.iter().zip(streams.chars()).enumerate() {
                        assert!(a.width > 1.0 && a.x >= 0.0 && a.y >= 0.0, "{what}: {a:?}");
                        assert!(a.x + a.width <= wall, "{what}: {a:?}");
                        assert!(a.y + a.height <= area.1, "{what}: {a:?}");
                        let tall = letter.eq_ignore_ascii_case(&'t');
                        let height = a.width / if tall { TALL } else { WIDE };
                        assert!((a.height - height).abs() < 3.0, "{what}: {a:?}");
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
    fn the_chat_takes_the_black_at_its_side() {
        for streams in ["w", "t", "tt", "Wwww", "WWwwww", "Wwwt", "wwt", "wwwwwww"] {
            let (_, wall) = lay(streams, room(SCREEN, true));
            let chat = SCREEN.0 - wall;
            assert!(
                (CHAT_WIDTH..=CHAT_WIDEST).contains(&chat),
                "{streams}: {chat}"
            );
            assert!(near(lay(streams, room(SCREEN, false)).1, SCREEN.0));
        }
        for streams in ["Wwww", "WWwwww", "Wwwt", "wwt"] {
            let room = room(SCREEN, true);
            let (places, wall) = lay(streams, room);
            assert!(fill(&places, room, wall) > 0.98, "{streams}");
        }
    }

    #[test]
    fn a_tall_stream_has_no_black_at_its_sides() {
        let (places, _) = lay("wwt", room(SCREEN, false));
        assert!(near(places[2].height, 1080.0), "{places:?}");
        assert!(near(places[0].width, 960.0), "{places:?}");
        // Nor one beside a primary stream.
        let (places, _) = lay("Wwwt", room((1920.0, 1036.0), false));
        assert!(near(places[3].height, 1036.0), "{places:?}");
        // One that is primary is as high as the wall.
        let (places, _) = lay("Twwwwww", room(SCREEN, false));
        assert!(near(places[0].height, 1080.0), "{places:?}");
    }

    #[test]
    fn without_a_primary_stream_all_are_equal() {
        for count in 2..=32 {
            let (places, _) = lay(&many("", count, 0), room(SCREEN, false));
            let width = places[0].width;
            let same = |place: &Place| (place.width - width).abs() <= 1.0;
            assert!(places.iter().all(same), "{count}");
        }
        let width = |count| lay(&many("", count, 0), room(SCREEN, false)).0[0].width;
        assert!(near(width(4), 960.0));
        assert!(near(width(16), 480.0));
    }

    #[test]
    fn two_or_three_primary_streams_take_a_quarter_each() {
        for (primary, others) in [
            ("WW", 2),
            ("WW", 8),
            ("WW", 18),
            ("WWW", 1),
            ("WWW", 4),
            ("WWW", 9),
        ] {
            let (places, _) = lay(&many(primary, others, 0), room(SCREEN, false));
            for place in &places[..primary.len()] {
                assert!(
                    near(place.width, 960.0),
                    "{primary} and {others}: {place:?}"
                );
            }
        }
    }

    #[test]
    fn beside_the_chat_two_primary_streams_stand_on_top_of_each_other() {
        for others in 1..=30 {
            let (places, _) = lay(&many("WW", others, 0), room(SCREEN, true));
            let (a, b) = (places[0], places[1]);
            assert!(a.width >= 780.0, "{others}: {a:?}");
            assert!((a.x - b.x).abs() < 1.0 && b.y > a.y, "{others}");
            assert!(
                places[2..].iter().any(|other| other.x >= a.x + a.width),
                "{others}: between them and the chat"
            );
        }
    }

    #[test]
    fn one_primary_stream_is_large_beside_the_others() {
        for others in 1..=31 {
            let (places, _) = lay(&many("W", others, 0), room(SCREEN, false));
            assert!(places[0].width >= 950.0, "{others}: {:?}", places[0]);
            assert!(places[0].width >= places[1].width * 1.49, "{others}");
        }
        // Three stand in a row below it, with the chat and without.
        for chat in [true, false] {
            let (places, _) = lay("Wwww", room(SCREEN, chat));
            assert!(near(places[0].width, 1440.0), "{places:?}");
            for other in &places[1..] {
                assert!(near(other.width, 480.0), "{places:?}");
                assert!((other.y - places[0].height).abs() <= 1.0, "{places:?}");
            }
        }
        // Five stand around it at half its size, also in a window with a title bar
        // above it and a taskbar below.
        for height in [1080.0, 1036.0, 988.0] {
            let (places, _) = lay("Wwwwww", room((1920.0, height), false));
            let width = height / 1.5 * WIDE;
            assert!(near(places[0].width, width), "{places:?}");
            assert!(
                places[1..]
                    .iter()
                    .all(|place| near(place.width, width / 2.0))
            );
        }
    }

    #[test]
    fn closing_the_chat_keeps_a_primary_stream_large() {
        for area in [SCREEN, (1920.0, 1036.0), (1280.0, 676.0), (3440.0, 1440.0)] {
            for primary in ["W", "WW", "WWW", "T", "WT"] {
                for (wide, tall) in (1..=14).flat_map(|wide| [(wide, 0), (wide, 1), (wide, 2)]) {
                    let streams = many(primary, wide, tall);
                    let size = |chat| {
                        let room = room(area, chat);
                        let (places, wall) = lay(&streams, room);
                        let large = places[..primary.len()]
                            .iter()
                            .map(|place| place.width.max(place.height));
                        (large.fold(f32::MAX, f32::min), fill(&places, room, wall))
                    };
                    let (open, _) = size(true);
                    let (closed, fill) = size(false);
                    assert!(
                        closed >= open.mul_add(KEPT, -2.0) || fill > FULL - 0.01,
                        "{streams} in {area:?}: {open} {closed} {fill}"
                    );
                }
            }
        }
    }

    #[test]
    fn tiles_keep_the_order_they_came_in() {
        let (places, _) = lay("wWw", room(SCREEN, false));
        assert!(places[1].width > places[0].width);
        assert!(near(places[0].width, places[2].width));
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
