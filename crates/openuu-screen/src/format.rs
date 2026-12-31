//! What both ends agree on: the frame header, the operations, the picture and the blocks sent.

use std::collections::VecDeque;

pub const VERSION: u8 = 1;
/// The stream starts over: nothing sent before this frame counts.
pub const RESET: u8 = 1;
/// The picture now equals the one on the screen.
pub const COMPLETE: u8 = 2;
/// Version, flags, sequence number, width, height.
pub const HEADER: usize = 10;

pub const END: u8 = 0;
/// A rectangle moved up or down: x0, y0, x1, y1, how far below it was.
pub const COPY: u8 = 1;
/// A tile of a picture without a background colour: tile number, block.
pub const TILE: u8 = 2;
/// Tiles filled with one colour: colour, count, tile numbers; boxes follow.
pub const AREA: u8 = 3;
/// A block drawn over an area, leaving the area's colour out: offset from the last box, block.
pub const BOX: u8 = 4;
pub const END_AREA: u8 = 5;

pub const SOLID: u8 = 0;
pub const PALETTE: u8 = 1;
/// Each byte minus the one to its left.
pub const LEFT: u8 = 2;
/// Each byte minus left plus up minus up-left.
pub const PLANAR: u8 = 3;

pub const TILE_SIZE: usize = 16;
/// Largest side of a block.
pub const MOST_BLOCK: usize = 64;
pub const MOST_WIDTH: usize = 7680;
pub const MOST_HEIGHT: usize = 4320;
/// Alpha of every pixel kept, so that whole rows compare as bytes.
pub const OPAQUE: u32 = 0xFF00_0000;

/// Whether a frame starts the stream over.
pub fn is_refresh(frame: &[u8]) -> bool {
    frame.len() >= HEADER && frame[1] & RESET != 0
}

pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

pub fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

pub fn unzigzag(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

#[derive(Clone)]
pub struct Canvas {
    pub width: usize,
    pub height: usize,
    /// BGRA as little-endian words, so 0xAARRGGBB.
    pub pixels: Vec<u32>,
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            pixels: vec![OPAQUE; width * height],
        }
    }

    pub fn tiles(&self) -> (usize, usize) {
        (
            self.width.div_ceil(TILE_SIZE),
            self.height.div_ceil(TILE_SIZE),
        )
    }

    /// The pixel rectangle of a tile: x, y, width, height.
    pub fn tile(&self, index: usize) -> (usize, usize, usize, usize) {
        let across = self.tiles().0;
        let x = (index % across) * TILE_SIZE;
        let y = (index / across) * TILE_SIZE;
        (
            x,
            y,
            TILE_SIZE.min(self.width - x),
            TILE_SIZE.min(self.height - y),
        )
    }

    /// Moves the rectangle's content: each row takes what was `dy` rows below it, where that
    /// row lies in the rectangle too.
    pub fn copy(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, dy: i64) {
        let width = self.width;
        let from = |y: usize| {
            let source = y as i64 + dy;
            (source >= y0 as i64 && source < y1 as i64).then_some(source as usize)
        };
        // Rows are read before they are written over.
        let mut row = |y: usize| {
            if let Some(source) = from(y) {
                self.pixels
                    .copy_within(source * width + x0..source * width + x1, y * width + x0);
            }
        };
        if dy > 0 {
            (y0..y1).for_each(&mut row);
        } else {
            (y0..y1).rev().for_each(&mut row);
        }
    }

    pub fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, colour: u32) {
        for row in y..y + height {
            let start = row * self.width + x;
            self.pixels[start..start + width].fill(colour);
        }
    }

    /// Draws a block, leaving out pixels of `skip`.
    pub fn draw(&mut self, x: usize, y: usize, block: &Block, skip: Option<u32>) {
        for (row, line) in block.pixels.chunks_exact(block.width).enumerate() {
            let start = (y + row) * self.width + x;
            let target = &mut self.pixels[start..start + block.width];
            match skip {
                None => target.copy_from_slice(line),
                Some(skip) => {
                    for (to, &from) in target.iter_mut().zip(line) {
                        if from != skip {
                            *to = from;
                        }
                    }
                }
            }
        }
    }
}

pub struct Block {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
    /// The encoder's index of it; the decoder leaves it zero.
    pub hash: u64,
}

/// Blocks sent, numbered in the order sent. Both ends forget the oldest in the same way.
#[derive(Default)]
pub struct Blocks {
    first: u64,
    blocks: VecDeque<Block>,
    pixels: usize,
}

impl Blocks {
    pub const MOST: usize = 1 << 15;
    pub const MOST_PIXELS: usize = 1 << 23;

    /// The number the next block gets.
    pub fn next(&self) -> u64 {
        self.first + self.blocks.len() as u64
    }

    pub fn get(&self, number: u64) -> Option<&Block> {
        let index = number.checked_sub(self.first)?;
        self.blocks.get(usize::try_from(index).ok()?)
    }

    /// Adds a block, then forgets the oldest ones past the limits, telling `forgotten`.
    pub fn push(&mut self, block: Block, mut forgotten: impl FnMut(u64, &Block)) {
        self.pixels += block.pixels.len();
        self.blocks.push_back(block);
        while self.blocks.len() > Self::MOST || self.pixels > Self::MOST_PIXELS {
            let Some(old) = self.blocks.pop_front() else {
                break;
            };
            self.pixels -= old.pixels.len();
            forgotten(self.first, &old);
            self.first += 1;
        }
    }
}
