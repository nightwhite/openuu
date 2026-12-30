//! Finds what changed and writes it as scroll copies, known blocks and new blocks.
//!
//! The encoder keeps the picture the decoder has and changes it only through the operations it
//! writes, so the two stay equal. Changed tiles of a text or flat background are cut into the
//! connected shapes drawn on it, mostly glyphs, which repeat; other tiles go out as pictures.

use std::cmp::Reverse;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::Write as _;
use std::time::{Duration, Instant};

use crate::format::*;

/// Tile rows that shapes are looked for in together.
const BAND: usize = 8;
/// Tile columns of a band that one area takes at most, unless a wider one is cheap. An area is
/// written whole, so a frame can go past its budget and its time by one of them.
const SPAN: usize = 8;
/// Pixels a frame draws at least, as many as an area of SPAN columns has, before its time can end
/// it. On a busy Mac the time can be up before the first tile, and a photograph would go tile by
/// tile.
const LEAST_DRAWN: usize = BAND * SPAN * TILE_SIZE * TILE_SIZE;
/// Bytes of operations between two looks at the budget, and the most that the shapes of an area
/// wider than SPAN may take.
const LOOK: usize = 32 << 10;
/// Tiles of the same background around changed ones, so that shapes are not cut at their edge.
const CONTEXT: usize = 3;
/// How often a row may occur in an area and still tell where it went. In an app drawn at twice its
/// size every row occurs twice. One that occurs all over, as a blank one does, tells nothing.
const ALIKE: usize = 4;
/// Colours counted to find a tile's background.
const COLOURS: usize = 12;
/// Side of the pieces a large shape is cut into.
const PIECE: usize = 32;
const LEVEL: i32 = 6;
const WINDOW_LOG: u32 = 22;
/// Most bytes of operations in a frame before it ends, however small they compress: the capture
/// waits while a frame is made, and the decoder takes four bytes a pixel and a mebibyte in one.
const STEP: usize = 2 << 20;

pub struct Encoded<'a> {
    pub data: &'a [u8],
    /// The decoder's picture now equals the one given.
    pub complete: bool,
}

pub struct Encoder {
    /// What the decoder has.
    canvas: Canvas,
    /// The picture being encoded.
    frame: Vec<u32>,
    blocks: Blocks,
    known: HashMap<u64, u64>,
    zstd: zstd::stream::write::Encoder<'static, Vec<u8>>,
    out: Vec<u8>,
    seq: u32,
    reset: bool,
    complete: bool,
    /// Pixels the frame being made draws.
    drawn: usize,
}

fn compressor() -> zstd::stream::write::Encoder<'static, Vec<u8>> {
    let mut zstd = zstd::stream::write::Encoder::new(Vec::new(), LEVEL)
        .expect("zstd accepts a fixed compression level");
    zstd.window_log(WINDOW_LOG)
        .expect("zstd accepts a fixed window size");
    zstd
}

impl Encoder {
    /// Panics on a size the format cannot carry; callers check `MOST_WIDTH` and `MOST_HEIGHT`.
    pub fn new(width: usize, height: usize) -> Self {
        assert!((1..=MOST_WIDTH).contains(&width) && (1..=MOST_HEIGHT).contains(&height));
        Self {
            canvas: Canvas::new(width, height),
            frame: vec![OPAQUE; width * height],
            blocks: Blocks::default(),
            known: HashMap::new(),
            zstd: compressor(),
            out: Vec::new(),
            // A number of its own, so that an answer to a stream before this one is not taken
            // for an answer to this one.
            seq: RandomState::new().build_hasher().finish() as u32,
            reset: true,
            complete: false,
            drawn: 0,
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.canvas.width, self.canvas.height)
    }

    /// The next frame starts the stream over, for a decoder that lost part of it.
    pub fn reset(&mut self) {
        self.reset = true;
        self.complete = false;
    }

    /// The number of the last frame made.
    pub fn seq(&self) -> u32 {
        self.seq
    }

    /// Encodes the change to a BGRA picture, stopping once about `budget` bytes are made. `None`
    /// when nothing changed. Panics when `bgra` is shorter than the picture.
    pub fn encode(&mut self, bgra: &[u8], stride: usize, budget: usize) -> Option<Encoded<'_>> {
        self.encode_within(bgra, stride, budget, Duration::MAX)
    }

    /// As `encode`, and the frame also ends about `time` after the picture is taken in and
    /// compared, once it carries a fair share.
    pub fn encode_within(
        &mut self,
        bgra: &[u8],
        stride: usize,
        budget: usize,
        time: Duration,
    ) -> Option<Encoded<'_>> {
        let (width, height) = self.size();
        assert!(stride >= width * 4 && bgra.len() >= stride * (height - 1) + width * 4);
        let mut new = false;
        for (y, row) in self.frame.chunks_exact_mut(width).enumerate() {
            let source = &bgra[y * stride..y * stride + width * 4];
            for (to, from) in row.iter_mut().zip(source.as_chunks::<4>().0) {
                let pixel = u32::from_le_bytes(*from) | OPAQUE;
                new |= *to != pixel;
                *to = pixel;
            }
        }

        let restart = std::mem::take(&mut self.reset);
        if restart {
            self.canvas = Canvas::new(width, height);
            self.blocks = Blocks::default();
            self.known.clear();
            self.zstd = compressor();
        }
        let (across, down) = self.canvas.tiles();
        let mut dirty = vec![false; across * down];
        self.mark(&mut dirty, 0, down);
        if !restart && !dirty.contains(&true) {
            self.complete = true;
            return None;
        }

        let mut ops = Vec::new();
        // The rest of a picture is sent without another search, which is most of the work so far.
        if new {
            self.scroll(&mut ops, &mut dirty);
        }

        // An area is as wide as its band while that is cheap: a line of text in one piece reads as
        // it did a step before, and next to nothing is sent. The rest of a picture sent in steps
        // has been shown to be costly.
        let mut wide = restart || self.complete;
        let started = Instant::now();
        self.begin(if restart { RESET } else { 0 });
        let mut colours = vec![None; across * down];
        let mut seen = vec![false; across * down];
        let mut complete = true;
        // An area is two bytes a pixel of the picture at most and draws twice the picture at
        // most, so the frame stays well within what the decoder takes.
        let most = STEP.min(width * height * 2 + (1 << 19));
        let most_drawn = width * height * 8;
        let mut made = 0;
        let mut stop = false;
        self.drawn = 0;
        let bands = down.div_ceil(BAND);
        for band in 0..bands {
            let rows = band * BAND..((band + 1) * BAND).min(down);
            let mut wrote = false;
            'band: for row in rows {
                for column in 0..across {
                    let index = row * across + column;
                    if !dirty[index] || seen[index] {
                        continue;
                    }
                    wrote = true;
                    match self.colour(&mut colours, index) {
                        None => {
                            seen[index] = true;
                            self.picture(&mut ops, index);
                        }
                        Some(colour) => {
                            let mut members =
                                self.members(&dirty, &mut seen, &mut colours, index, wide);
                            let limit = wide.then_some(LOOK);
                            let mut written =
                                self.area(&mut ops, &mut members, colour, &mut colours, limit);
                            if wide && !written {
                                // It is costly, as the rest of the frame may be.
                                wide = false;
                                for &member in &members {
                                    seen[member] = false;
                                }
                                members =
                                    self.members(&dirty, &mut seen, &mut colours, index, wide);
                                written =
                                    self.area(&mut ops, &mut members, colour, &mut colours, None);
                            }
                            if !written {
                                // They go as pictures, each at its turn, so that the frame can
                                // end between them.
                                for &member in &members {
                                    colours[member] = Some(None);
                                    seen[member] = member == index;
                                }
                                self.picture(&mut ops, index);
                            }
                        }
                    }
                    stop = made + ops.len() >= most
                        || self.drawn >= most_drawn
                        || self.drawn >= LEAST_DRAWN && started.elapsed() >= time;
                    if !stop && ops.len() >= LOOK {
                        made += ops.len();
                        self.compress(&ops);
                        ops.clear();
                        stop = self.zstd.get_ref().len() >= budget;
                    }
                    if stop {
                        break 'band;
                    }
                }
            }
            if !wrote {
                continue;
            }
            if !ops.is_empty() {
                made += ops.len();
                self.compress(&ops);
                ops.clear();
            }
            let more = dirty
                .iter()
                .zip(&seen)
                .any(|(&dirty, &seen)| dirty && !seen);
            if more && (stop || self.zstd.get_ref().len() >= budget) {
                complete = false;
                break;
            }
        }
        ops.push(END);
        self.compress(&ops);
        Some(self.finish(complete))
    }

    /// A frame with no change, so that a lost last frame shows as a gap and an idle screen is
    /// told apart from a dead path. `None` before the first frame.
    pub fn heartbeat(&mut self) -> Option<Encoded<'_>> {
        if self.reset {
            return None;
        }
        self.begin(0);
        let complete = self.complete;
        Some(self.finish(complete))
    }

    fn begin(&mut self, flags: u8) {
        self.seq = self.seq.wrapping_add(1);
        let (width, height) = self.size();
        self.out.clear();
        self.out.extend_from_slice(&[VERSION, flags]);
        self.out.extend_from_slice(&self.seq.to_le_bytes());
        self.out.extend_from_slice(&(width as u16).to_le_bytes());
        self.out.extend_from_slice(&(height as u16).to_le_bytes());
    }

    fn compress(&mut self, ops: &[u8]) {
        // Writing into a Vec does not fail.
        self.zstd.write_all(ops).expect("compress into memory");
        self.zstd.flush().expect("compress into memory");
    }

    fn finish(&mut self, complete: bool) -> Encoded<'_> {
        self.complete = complete;
        if complete {
            self.out[1] |= COMPLETE;
        }
        self.out.append(self.zstd.get_mut());
        Encoded {
            data: &self.out,
            complete,
        }
    }

    /// Marks the tiles that differ, in tile rows `from..to`.
    fn mark(&self, dirty: &mut [bool], from: usize, to: usize) {
        let width = self.canvas.width;
        let across = self.canvas.tiles().0;
        for y in from * TILE_SIZE..(to * TILE_SIZE).min(self.canvas.height) {
            let new = &self.frame[y * width..(y + 1) * width];
            let old = &self.canvas.pixels[y * width..(y + 1) * width];
            if new == old {
                continue;
            }
            let row = (y / TILE_SIZE) * across;
            for (column, (new, old)) in new.chunks(TILE_SIZE).zip(old.chunks(TILE_SIZE)).enumerate()
            {
                dirty[row + column] |= new != old;
            }
        }
    }

    /// Copies a scrolled area first, when the rows of a changed area moved up or down.
    fn scroll(&mut self, ops: &mut Vec<u8>, dirty: &mut [bool]) {
        let (across, down) = self.canvas.tiles();
        for (left, top, right, bottom) in changed_areas(dirty, across, down) {
            let (x0, y0) = (left * TILE_SIZE, top * TILE_SIZE);
            let x1 = (right * TILE_SIZE).min(self.canvas.width);
            let y1 = (bottom * TILE_SIZE).min(self.canvas.height);
            if x1 - x0 < 64 || y1 - y0 < 48 {
                continue;
            }
            let Some((dy, first, last)) = self.shift(x0, y0, x1, y1) else {
                continue;
            };
            // Only the rows that moved and the rows they came from; the rest may stand still.
            let y0 = first.saturating_add_signed((dy.min(0)) as isize).max(y0);
            let y1 = (last + 1)
                .saturating_add_signed((dy.max(0)) as isize)
                .min(y1);
            self.canvas.copy(x0, y0, x1, y1, dy);
            ops.push(COPY);
            for value in [x0, y0, x1, y1] {
                put_varint(ops, value as u64);
            }
            put_varint(ops, zigzag(dy));
            let (top, bottom) = (y0 / TILE_SIZE, y1.div_ceil(TILE_SIZE));
            dirty[top * across..bottom * across].fill(false);
            self.mark(dirty, top, bottom);
            return;
        }
    }

    /// How far below each row of the area was before, if most moved rows agree, and the first
    /// and last row that moved so.
    fn shift(&self, x0: usize, y0: usize, x1: usize, y1: usize) -> Option<(i64, usize, usize)> {
        let width = self.canvas.width;
        let old = |y: usize| &self.canvas.pixels[y * width + x0..y * width + x1];
        let mut before: HashMap<u64, ([usize; ALIKE], usize)> = HashMap::new();
        for y in y0..y1 {
            let (places, count) = before.entry(hash(old(y), 0)).or_default();
            if let Some(place) = places.get_mut(*count) {
                *place = y;
            }
            *count += 1;
        }
        let mut votes: HashMap<i64, (usize, usize, usize)> = HashMap::new();
        let mut moved = 0;
        for y in y0..y1 {
            let new = &self.frame[y * width + x0..y * width + x1];
            if new == old(y) {
                continue;
            }
            moved += 1;
            // None where there are more than ALIKE.
            let places = before.get(&hash(new, 0));
            let places = places.and_then(|(places, count)| places.get(..*count));
            for &from in places.unwrap_or_default() {
                if old(from) == new {
                    let vote = votes.entry(from as i64 - y as i64).or_insert((0, y, y));
                    vote.0 += 1;
                    vote.2 = y;
                }
            }
        }
        // The nearest of those with the most votes. Where every row comes twice and all of them
        // moved by one, only every other row has changed, and it votes for one and for two.
        let (dy, (count, first, last)) = votes
            .into_iter()
            .max_by_key(|&(dy, (count, ..))| (count, Reverse(dy.abs()), dy))?;
        (count >= (moved / 4).max(8)).then_some((dy, first, last))
    }

    /// The colour covering at least a quarter of a tile.
    fn colour(&self, known: &mut [Option<Option<u32>>], index: usize) -> Option<u32> {
        if let Some(colour) = known[index] {
            return colour;
        }
        let (x, y, width, height) = self.canvas.tile(index);
        let mut counts = [(0u32, 0usize); COLOURS];
        let mut used = 0;
        for row in y..y + height {
            let start = row * self.canvas.width + x;
            for &pixel in &self.frame[start..start + width] {
                match counts[..used].iter_mut().find(|count| count.0 == pixel) {
                    Some(count) => count.1 += 1,
                    None if used < COLOURS => {
                        counts[used] = (pixel, 1);
                        used += 1;
                    }
                    None => {}
                }
            }
        }
        let colour = counts[..used]
            .iter()
            .max_by_key(|count| count.1)
            .filter(|count| count.1 * 4 >= width * height)
            .map(|count| count.0);
        known[index] = Some(colour);
        colour
    }

    /// The changed tiles around one that have its background too, in its band and, unless `wide`,
    /// in its SPAN columns.
    fn members(
        &self,
        dirty: &[bool],
        seen: &mut [bool],
        colours: &mut [Option<Option<u32>>],
        first: usize,
        wide: bool,
    ) -> Vec<usize> {
        let (across, down) = self.canvas.tiles();
        let part = |index: usize| {
            let column = if wide { 0 } else { index % across / SPAN };
            (index / across / BAND, column)
        };
        let colour = self.colour(colours, first);
        let mut members = vec![first];
        seen[first] = true;
        let mut next = 0;
        while next < members.len() {
            for near in neighbours(members[next], across, down) {
                if part(near) == part(first)
                    && dirty[near]
                    && !seen[near]
                    && self.colour(colours, near) == colour
                {
                    seen[near] = true;
                    members.push(near);
                }
            }
            next += 1;
        }
        members
    }

    fn cut(&self, x: usize, y: usize, width: usize, height: usize) -> Block {
        let mut pixels = Vec::with_capacity(width * height);
        for row in y..y + height {
            let start = row * self.canvas.width + x;
            pixels.extend_from_slice(&self.frame[start..start + width]);
        }
        hashed(width, height, pixels)
    }

    /// Writes a tile without a background colour.
    fn picture(&mut self, ops: &mut Vec<u8>, index: usize) {
        let (x, y, width, height) = self.canvas.tile(index);
        let block = self.cut(x, y, width, height);
        self.drawn += width * height;
        ops.push(TILE);
        put_varint(ops, index as u64);
        self.canvas.draw(x, y, &block, None);
        self.reference(ops, block, true);
    }

    /// Fills changed tiles with their background and draws the shapes that reach them. Shapes
    /// that cover one another, as thin lines close together do, would take many times what the
    /// tiles take as pictures: then it writes nothing and returns false. So it does when the
    /// shapes may take more than `limit` bytes.
    fn area(
        &mut self,
        ops: &mut Vec<u8>,
        members: &mut [usize],
        colour: u32,
        colours: &mut [Option<Option<u32>>],
        limit: Option<usize>,
    ) -> bool {
        members.sort_unstable();
        let (across, down) = self.canvas.tiles();
        let columns = members.iter().map(|&i| i % across);
        let rows = members.iter().map(|&i| i / across);
        let left = columns.clone().min().unwrap_or(0).saturating_sub(CONTEXT);
        let right = (columns.max().unwrap_or(0) + CONTEXT).min(across - 1);
        let top = rows.clone().min().unwrap_or(0).saturating_sub(CONTEXT);
        let bottom = (rows.max().unwrap_or(0) + CONTEXT).min(down - 1);

        let (x0, y0) = (left * TILE_SIZE, top * TILE_SIZE);
        let width = ((right + 1) * TILE_SIZE).min(self.canvas.width) - x0;
        let height = ((bottom + 1) * TILE_SIZE).min(self.canvas.height) - y0;
        let mut ink = vec![false; width * height];
        for row in top..=bottom {
            for column in left..=right {
                let index = row * across + column;
                if members.binary_search(&index).is_err()
                    && self.colour(colours, index) != Some(colour)
                {
                    continue;
                }
                let (x, y, w, h) = self.canvas.tile(index);
                for yy in y..y + h {
                    let pixels = &self.frame[yy * self.canvas.width + x..][..w];
                    let marks = &mut ink[(yy - y0) * width + x - x0..][..w];
                    for (mark, &pixel) in marks.iter_mut().zip(pixels) {
                        *mark = pixel != colour;
                    }
                }
            }
        }

        let area = Area {
            x0,
            y0,
            width,
            colour,
        };
        // Where the rows of the changed tiles begin and end.
        let from = members[0] / across * TILE_SIZE - y0;
        let to = (members[members.len() - 1] / across + 1) * TILE_SIZE - y0;
        let mut runs = Vec::new();
        let mut y = 0;
        while y < height {
            if !ink[y * width..(y + 1) * width].contains(&true) {
                y += 1;
                continue;
            }
            let mut end = y + 1;
            while end < height && ink[end * width..(end + 1) * width].contains(&true) {
                end += 1;
            }
            // Shapes wholly above or below the changed tiles reach none of them.
            if end > from && y < to {
                runs.push(self.shapes(&ink, &area, y..end, members));
            }
            y = end;
        }

        let pieces = runs.iter().flat_map(|run| &run.pieces);
        let covered: usize = pieces.clone().map(|piece| piece.2 * piece.3).sum();
        // At most three bytes a pixel of a piece and twelve around them.
        let most = 3 * covered + 12 * pieces.count() + 3 * members.len() + 9;
        if covered > width * height || most > 2 * self.canvas.width * self.canvas.height {
            return false;
        }
        let Some(boxes) = self.boxes(&area, &runs, limit) else {
            return false;
        };

        self.drawn += covered + members.len() * TILE_SIZE * TILE_SIZE;
        ops.push(AREA);
        ops.extend_from_slice(&colour.to_le_bytes()[..3]);
        put_varint(ops, members.len() as u64);
        let mut last = 0i64;
        for &index in members.iter() {
            put_varint(ops, zigzag(index as i64 - last));
            last = index as i64;
            let (x, y, w, h) = self.canvas.tile(index);
            self.canvas.fill(x, y, w, h, colour);
        }
        let mut origin = (0i64, 0i64);
        for (x, y, block) in boxes {
            ops.push(BOX);
            put_varint(ops, zigzag(x as i64 - origin.0));
            put_varint(ops, zigzag(y as i64 - origin.1));
            origin = (x as i64, y as i64);
            self.canvas.draw(x, y, &block, Some(colour));
            self.reference(ops, block, false);
        }
        ops.push(END_AREA);
        true
    }

    /// Finds the connected shapes of one run of rows with ink and cuts them into pieces.
    fn shapes(
        &self,
        ink: &[bool],
        area: &Area,
        rows: std::ops::Range<usize>,
        members: &[usize],
    ) -> Run {
        let width = area.width;
        let height = rows.len();
        let cells = &ink[rows.start * width..rows.end * width];
        let mut parent: Vec<u32> = (0..cells.len() as u32).collect();
        for y in 0..height {
            for x in 0..width {
                let i = y * width + x;
                if !cells[i] {
                    continue;
                }
                let mut join = |j: usize| {
                    if cells[j] {
                        let a = root(&mut parent, i as u32);
                        let b = root(&mut parent, j as u32);
                        parent[a.max(b) as usize] = a.min(b);
                    }
                };
                if x > 0 {
                    join(i - 1);
                }
                if y > 0 {
                    join(i - width);
                    if x > 0 {
                        join(i - width - 1);
                    }
                    if x + 1 < width {
                        join(i - width + 1);
                    }
                }
            }
        }

        let labels: Vec<u32> = (0..cells.len())
            .map(|i| match cells[i] {
                true => root(&mut parent, i as u32),
                false => NONE,
            })
            .collect();

        let across = self.canvas.tiles().0;
        let on_member = |x: usize, y: usize| {
            let tile = (area.y0 + rows.start + y) / TILE_SIZE * across + (area.x0 + x) / TILE_SIZE;
            members.binary_search(&tile).is_ok()
        };

        // Bounding boxes of the shapes, and whether each reaches a changed tile.
        let mut shapes: HashMap<u32, Shape> = HashMap::new();
        for (i, &label) in labels.iter().enumerate() {
            if label == NONE {
                continue;
            }
            let (x, y) = (i % width, i / width);
            let shape = shapes.entry(label).or_insert(Shape {
                line: 0,
                label,
                left: x,
                top: y,
                right: x + 1,
                bottom: y + 1,
                reaches: false,
            });
            shape.left = shape.left.min(x);
            shape.right = shape.right.max(x + 1);
            shape.bottom = shape.bottom.max(y + 1);
            shape.reaches |= on_member(x, y);
        }
        let mut shapes: Vec<Shape> = shapes.into_values().filter(|s| s.reaches).collect();
        let large = |shape: &Shape| {
            shape.right - shape.left > MOST_BLOCK || shape.bottom - shape.top > MOST_BLOCK
        };

        // Shapes that share rows are a line, and lines are drawn one after the other, so that each
        // reads as it did wherever it was before. A large shape, such as the edge of a window,
        // shares rows with every line beside it and is drawn before them.
        shapes.sort_unstable_by_key(|s| s.top);
        let (mut line, mut end) = (0, 0);
        for shape in shapes.iter_mut().filter(|shape| !large(shape)) {
            if shape.top >= end {
                line += 1;
            }
            end = end.max(shape.bottom);
            shape.line = line;
        }
        shapes.sort_unstable_by_key(|s| (s.line, s.left, s.top, s.label));

        // A large shape is cut into pieces, of which only those with a part of it on a changed tile
        // are drawn. The rest of it is there already or comes with the area it is in.
        let mut reached: HashMap<u32, (Shape, Vec<bool>)> = shapes
            .iter()
            .filter(|shape| large(shape))
            .map(|shape| {
                let across = (shape.right - shape.left).div_ceil(PIECE);
                let down = (shape.bottom - shape.top).div_ceil(PIECE);
                (shape.label, (*shape, vec![false; across * down]))
            })
            .collect();
        if !reached.is_empty() {
            for (i, &label) in labels.iter().enumerate() {
                let (x, y) = (i % width, i / width);
                if label != NONE
                    && on_member(x, y)
                    && let Some((shape, pieces)) = reached.get_mut(&label)
                {
                    let across = (shape.right - shape.left).div_ceil(PIECE);
                    pieces[(y - shape.top) / PIECE * across + (x - shape.left) / PIECE] = true;
                }
            }
        }

        let mut pieces = Vec::new();
        for shape in shapes {
            let (w, h) = (shape.right - shape.left, shape.bottom - shape.top);
            let Some((_, reached)) = reached.get(&shape.label) else {
                pieces.push((shape.left, shape.top, w, h, shape.label));
                continue;
            };
            let mut reached = reached.iter();
            for top in (shape.top..shape.bottom).step_by(PIECE) {
                for left in (shape.left..shape.right).step_by(PIECE) {
                    if reached.next() == Some(&true) {
                        let (w, h) = (PIECE.min(shape.right - left), PIECE.min(shape.bottom - top));
                        pieces.push((left, top, w, h, shape.label));
                    }
                }
            }
        }
        Run {
            rows,
            labels,
            pieces,
        }
    }

    /// The pieces as blocks, each with its place. `None` as soon as they may take more than
    /// `limit` bytes.
    fn boxes(
        &self,
        area: &Area,
        runs: &[Run],
        limit: Option<usize>,
    ) -> Option<Vec<(usize, usize, Block)>> {
        let mut boxes = Vec::new();
        let mut new = HashSet::new();
        let mut bytes = 0;
        for run in runs {
            for &(left, top, w, h, label) in &run.pieces {
                let (x, y) = (area.x0 + left, area.y0 + run.rows.start + top);
                let mut pixels = Vec::with_capacity(w * h);
                for row in 0..h {
                    let labels = &run.labels[(top + row) * area.width + left..][..w];
                    let frame = &self.frame[(y + row) * self.canvas.width + x..][..w];
                    pixels.extend(labels.iter().zip(frame).map(|(&part_of, &pixel)| {
                        if part_of == label { pixel } else { area.colour }
                    }));
                }
                let block = hashed(w, h, pixels);
                if let Some(limit) = limit {
                    // The number of a block takes about six bytes, a new one twelve and three a
                    // pixel at most. It is new only once, however often it is drawn.
                    let known = self.sent(&block).is_some() || !new.insert(block.hash);
                    bytes += if known { 6 } else { 12 + 3 * w * h };
                    if bytes > limit {
                        return None;
                    }
                }
                boxes.push((x, y, block));
            }
        }
        Some(boxes)
    }

    /// The number of a block sent before.
    fn sent(&self, block: &Block) -> Option<u64> {
        let &number = self.known.get(&block.hash)?;
        let sent = self.blocks.get(number)?;
        (sent.width == block.width && sent.height == block.height && sent.pixels == block.pixels)
            .then_some(number)
    }

    /// Writes a block as a number sent before, or whole.
    fn reference(&mut self, ops: &mut Vec<u8>, block: Block, picture: bool) {
        if let Some(number) = self.sent(&block) {
            put_varint(ops, self.blocks.next() - number);
            return;
        }
        put_varint(ops, 0);
        put_varint(ops, block.width as u64);
        put_varint(ops, block.height as u64);
        put_literal(ops, &block, picture);
        self.known.insert(block.hash, self.blocks.next());
        let known = &mut self.known;
        self.blocks.push(block, |number, old| {
            if known.get(&old.hash) == Some(&number) {
                known.remove(&old.hash);
            }
        });
    }
}

struct Area {
    x0: usize,
    y0: usize,
    width: usize,
    colour: u32,
}

/// A cell without ink, which belongs to no shape.
const NONE: u32 = u32::MAX;

/// The shapes of one run of rows with ink.
struct Run {
    rows: std::ops::Range<usize>,
    /// The shape each cell belongs to.
    labels: Vec<u32>,
    /// Left, top, width, height and shape of every piece to draw, in order.
    pieces: Vec<(usize, usize, usize, usize, u32)>,
}

#[derive(Clone, Copy)]
struct Shape {
    /// The line it is part of, from the top; 0 for a large shape.
    line: usize,
    label: u32,
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
    reaches: bool,
}

fn root(parent: &mut [u32], mut i: u32) -> u32 {
    while parent[i as usize] != i {
        parent[i as usize] = parent[parent[i as usize] as usize];
        i = parent[i as usize];
    }
    i
}

fn neighbours(index: usize, across: usize, down: usize) -> impl Iterator<Item = usize> {
    let (column, row) = (index % across, index / across);
    [
        (column > 0).then(|| index - 1),
        (column + 1 < across).then(|| index + 1),
        (row > 0).then(|| index - across),
        (row + 1 < down).then(|| index + across),
    ]
    .into_iter()
    .flatten()
}

/// The bounds, in tiles, to look for scrolling in: around every changed tile, then around the
/// largest connected group of them, for when something else changed away from the scroll.
fn changed_areas(dirty: &[bool], across: usize, down: usize) -> Vec<(usize, usize, usize, usize)> {
    let mut seen = vec![false; dirty.len()];
    let mut group = Vec::new();
    let mut all: Option<(usize, usize, usize, usize)> = None;
    let mut largest: Option<(usize, (usize, usize, usize, usize))> = None;
    for first in 0..dirty.len() {
        if !dirty[first] || seen[first] {
            continue;
        }
        seen[first] = true;
        group.clear();
        group.push(first);
        let mut next = 0;
        let (mut left, mut top, mut right, mut bottom) = (across, down, 0, 0);
        while next < group.len() {
            let index = group[next];
            next += 1;
            left = left.min(index % across);
            top = top.min(index / across);
            right = right.max(index % across + 1);
            bottom = bottom.max(index / across + 1);
            for near in neighbours(index, across, down) {
                if dirty[near] && !seen[near] {
                    seen[near] = true;
                    group.push(near);
                }
            }
        }
        if largest.is_none_or(|(size, _)| group.len() > size) {
            largest = Some((group.len(), (left, top, right, bottom)));
        }
        all = Some(match all {
            Some((l, t, r, b)) => (l.min(left), t.min(top), r.max(right), b.max(bottom)),
            None => (left, top, right, bottom),
        });
    }
    let mut areas: Vec<_> = all.into_iter().collect();
    if let Some((_, bounds)) = largest
        && areas.first() != Some(&bounds)
    {
        areas.push(bounds);
    }
    areas
}

/// A block with the hash it is known by.
fn hashed(width: usize, height: usize, pixels: Vec<u32>) -> Block {
    let hash = hash(&pixels, (width as u64) << 32 | height as u64);
    Block {
        width,
        height,
        pixels,
        hash,
    }
}

/// A fast hash of pixels. Matches are checked against the pixels themselves.
fn hash(pixels: &[u32], seed: u64) -> u64 {
    let mut hash = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut mix = |value: u64| {
        hash = (hash.rotate_left(23) ^ value).wrapping_mul(0x2545_F491_4F6C_DD1D);
    };
    let (pairs, rest) = pixels.as_chunks::<2>();
    for &[low, high] in pairs {
        mix(u64::from(low) | u64::from(high) << 32);
    }
    for &pixel in rest {
        mix(u64::from(pixel));
    }
    hash ^ (hash >> 29)
}

/// Writes a new block's pixels in whichever form is smallest.
fn put_literal(out: &mut Vec<u8>, block: &Block, picture: bool) {
    if !picture && put_palette(out, &block.pixels) {
        return;
    }
    let residual = |planar: bool| {
        let pixels = &block.pixels;
        let width = block.width;
        let mut out = Vec::with_capacity(pixels.len() * 3);
        for (i, pixel) in pixels.iter().enumerate() {
            let (x, y) = (i % width, i / width);
            let bytes = pixel.to_le_bytes();
            for (k, &byte) in bytes.iter().take(3).enumerate() {
                let at = |j: usize| pixels[j].to_le_bytes()[k];
                let guess = match (x > 0, y > 0) {
                    (true, true) if planar => at(i - 1)
                        .wrapping_add(at(i - width))
                        .wrapping_sub(at(i - width - 1)),
                    (true, _) => at(i - 1),
                    (false, true) => at(i - width),
                    (false, false) => 0,
                };
                out.push(byte.wrapping_sub(guess));
            }
        }
        out
    };
    let cost = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|&b| u64::from((b as i8).unsigned_abs()))
            .sum::<u64>()
    };
    let (left, planar) = (residual(false), residual(true));
    let (kind, best) = if cost(&left) <= cost(&planar) {
        (LEFT, left)
    } else {
        (PLANAR, planar)
    };
    out.push(kind);
    out.extend_from_slice(&best);
}

/// Writes few colours and their places; false when there are too many to gain.
fn put_palette(out: &mut Vec<u8>, pixels: &[u32]) -> bool {
    let mut palette: Vec<u32> = Vec::new();
    let mut places: HashMap<u32, u8> = HashMap::new();
    let mut indices = Vec::with_capacity(pixels.len());
    for &pixel in pixels {
        let place = match places.get(&pixel) {
            Some(&place) => place,
            None => {
                let Ok(place) = u8::try_from(palette.len()) else {
                    return false;
                };
                palette.push(pixel);
                places.insert(pixel, place);
                place
            }
        };
        indices.push(place);
    }
    if palette.len() == 1 {
        out.push(SOLID);
        out.extend_from_slice(&palette[0].to_le_bytes()[..3]);
        return true;
    }
    if palette.len() * 3 >= pixels.len() * 2 {
        return false;
    }
    out.push(PALETTE);
    out.push((palette.len() - 1) as u8);
    for colour in &palette {
        out.extend_from_slice(&colour.to_le_bytes()[..3]);
    }
    out.extend_from_slice(&indices);
    true
}
