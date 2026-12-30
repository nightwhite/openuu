//! Rebuilds the picture from the encoder's frames. Frames come from the network, so every
//! length and place is checked, and a frame that does not follow the last one is refused.

use std::io::{self, Write as _};

use crate::format::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// A frame before this one is missing; only a refresh can follow.
    OutOfStep,
    /// Not a frame this version can read.
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shown {
    pub seq: u32,
    /// The picture equals the one on the screen of the encoder.
    pub complete: bool,
}

/// Decompressed operations, limited so that a small frame cannot fill memory.
#[derive(Default)]
struct Bounded {
    bytes: Vec<u8>,
    most: usize,
}

impl io::Write for Bounded {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.bytes.len() + data.len() > self.most {
            return Err(io::Error::other("screen frame too large"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Decoder {
    canvas: Canvas,
    blocks: Blocks,
    zstd: zstd::stream::write::Decoder<'static, Bounded>,
    /// The sequence number the next frame must have, when a stream is running.
    next: Option<u32>,
}

fn decompressor() -> zstd::stream::write::Decoder<'static, Bounded> {
    zstd::stream::write::Decoder::new(Bounded::default()).expect("zstd allocates a decoder")
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            canvas: Canvas::new(0, 0),
            blocks: Blocks::default(),
            zstd: decompressor(),
            next: None,
        }
    }
}

impl Decoder {
    /// Applies a frame. After an error only a refresh is accepted.
    pub fn decode(&mut self, frame: &[u8]) -> Result<Shown, DecodeError> {
        let shown = self.apply(frame);
        if shown.is_err() {
            self.next = None;
        }
        shown
    }

    /// The picture as BGRA words, with its width and height.
    pub fn picture(&self) -> (&[u32], usize, usize) {
        (&self.canvas.pixels, self.canvas.width, self.canvas.height)
    }

    /// The sequence number the next frame must have, unless it starts the stream over. `None`
    /// when only such a frame is accepted.
    pub fn next(&self) -> Option<u32> {
        self.next
    }

    fn apply(&mut self, frame: &[u8]) -> Result<Shown, DecodeError> {
        if frame.len() < HEADER || frame[0] != VERSION {
            return Err(DecodeError::Invalid);
        }
        let flags = frame[1];
        let seq = u32::from_le_bytes([frame[2], frame[3], frame[4], frame[5]]);
        let width = usize::from(u16::from_le_bytes([frame[6], frame[7]]));
        let height = usize::from(u16::from_le_bytes([frame[8], frame[9]]));
        if !(1..=MOST_WIDTH).contains(&width) || !(1..=MOST_HEIGHT).contains(&height) {
            return Err(DecodeError::Invalid);
        }
        if flags & RESET != 0 {
            self.canvas = Canvas::new(width, height);
            self.blocks = Blocks::default();
            self.zstd = decompressor();
        } else if self.next != Some(seq)
            || (width, height) != (self.canvas.width, self.canvas.height)
        {
            return Err(DecodeError::OutOfStep);
        }
        let most = width * height * 4 + (1 << 20);
        let output = self.zstd.get_mut();
        output.bytes.clear();
        output.most = most;
        if frame.len() > HEADER {
            self.zstd
                .write_all(&frame[HEADER..])
                .and_then(|()| self.zstd.flush())
                .map_err(|_| DecodeError::Invalid)?;
        }
        let ops = std::mem::take(&mut self.zstd.get_mut().bytes);
        if !ops.is_empty() {
            self.run(&mut Cursor { bytes: &ops, at: 0 })?;
        }
        self.zstd.get_mut().bytes = ops;
        self.next = Some(seq.wrapping_add(1));
        Ok(Shown {
            seq,
            complete: flags & COMPLETE != 0,
        })
    }

    fn run(&mut self, cursor: &mut Cursor<'_>) -> Result<(), DecodeError> {
        let (across, down) = self.canvas.tiles();
        let tiles = across * down;
        let (width, height) = (self.canvas.width, self.canvas.height);
        // A few bytes can ask for any amount of drawing. The encoder copies once in a frame and
        // draws a few times the picture at most.
        let mut copied = false;
        let mut left = width * height * 64 + (1 << 20);
        let mut draw = |pixels: usize| {
            left = left.checked_sub(pixels).ok_or(DecodeError::Invalid)?;
            Ok::<_, DecodeError>(())
        };
        loop {
            match cursor.byte()? {
                END => return Ok(()),
                COPY => {
                    let x0 = cursor.at_most(width)?;
                    let y0 = cursor.at_most(height)?;
                    let x1 = cursor.at_most(width)?;
                    let y1 = cursor.at_most(height)?;
                    let dy = unzigzag(cursor.varint()?);
                    if x0 > x1 || y0 > y1 || dy.unsigned_abs() > height as u64 || copied {
                        return Err(DecodeError::Invalid);
                    }
                    copied = true;
                    self.canvas.copy(x0, y0, x1, y1, dy);
                }
                TILE => {
                    let index = cursor.at_most(tiles.saturating_sub(1))?;
                    let (x, y, w, h) = self.canvas.tile(index);
                    let block = block(&mut self.blocks, cursor)?;
                    if (block.width, block.height) != (w, h) {
                        return Err(DecodeError::Invalid);
                    }
                    draw(w * h)?;
                    self.canvas.draw(x, y, block, None);
                }
                AREA => {
                    let colour = cursor.colour()?;
                    let count = cursor.at_most(tiles)?;
                    let mut index = 0i64;
                    for _ in 0..count {
                        index = index
                            .checked_add(unzigzag(cursor.varint()?))
                            .filter(|i| (0..tiles as i64).contains(i))
                            .ok_or(DecodeError::Invalid)?;
                        let (x, y, w, h) = self.canvas.tile(index as usize);
                        draw(w * h)?;
                        self.canvas.fill(x, y, w, h, colour);
                    }
                    let mut origin = (0i64, 0i64);
                    loop {
                        match cursor.byte()? {
                            END_AREA => break,
                            BOX => {
                                let x = origin.0.checked_add(unzigzag(cursor.varint()?));
                                let y = origin.1.checked_add(unzigzag(cursor.varint()?));
                                let block = block(&mut self.blocks, cursor)?;
                                let inside = |at: Option<i64>, size: usize, most: usize| {
                                    at.filter(|&at| {
                                        at >= 0 && at as u64 + size as u64 <= most as u64
                                    })
                                };
                                let (Some(x), Some(y)) = (
                                    inside(x, block.width, width),
                                    inside(y, block.height, height),
                                ) else {
                                    return Err(DecodeError::Invalid);
                                };
                                origin = (x, y);
                                draw(block.width * block.height)?;
                                self.canvas
                                    .draw(x as usize, y as usize, block, Some(colour));
                            }
                            _ => return Err(DecodeError::Invalid),
                        }
                    }
                }
                _ => return Err(DecodeError::Invalid),
            }
        }
    }
}

/// A block sent before, or a new one, remembered as the encoder does.
fn block<'a>(blocks: &'a mut Blocks, cursor: &mut Cursor<'_>) -> Result<&'a Block, DecodeError> {
    let distance = cursor.varint()?;
    let number = if distance == 0 {
        let width = cursor.at_most(MOST_BLOCK)?;
        let height = cursor.at_most(MOST_BLOCK)?;
        if width == 0 || height == 0 {
            return Err(DecodeError::Invalid);
        }
        let pixels = literal(cursor, width, height)?;
        let number = blocks.next();
        blocks.push(
            Block {
                width,
                height,
                pixels,
                hash: 0,
            },
            |_, _| {},
        );
        number
    } else {
        blocks
            .next()
            .checked_sub(distance)
            .ok_or(DecodeError::Invalid)?
    };
    blocks.get(number).ok_or(DecodeError::Invalid)
}

fn literal(cursor: &mut Cursor<'_>, width: usize, height: usize) -> Result<Vec<u32>, DecodeError> {
    let count = width * height;
    match cursor.byte()? {
        SOLID => Ok(vec![cursor.colour()?; count]),
        PALETTE => {
            let colours = usize::from(cursor.byte()?) + 1;
            let mut palette = Vec::with_capacity(colours);
            for _ in 0..colours {
                palette.push(cursor.colour()?);
            }
            cursor
                .take(count)?
                .iter()
                .map(|&place| {
                    palette
                        .get(usize::from(place))
                        .copied()
                        .ok_or(DecodeError::Invalid)
                })
                .collect()
        }
        kind @ (LEFT | PLANAR) => {
            let residuals = cursor.take(count * 3)?;
            let mut pixels = vec![[0u8; 4]; count];
            for i in 0..count {
                let (x, y) = (i % width, i / width);
                for k in 0..3 {
                    let at = |j: usize| pixels[j][k];
                    let guess = match (x > 0, y > 0) {
                        (true, true) if kind == PLANAR => at(i - 1)
                            .wrapping_add(at(i - width))
                            .wrapping_sub(at(i - width - 1)),
                        (true, _) => at(i - 1),
                        (false, true) => at(i - width),
                        (false, false) => 0,
                    };
                    pixels[i][k] = guess.wrapping_add(residuals[i * 3 + k]);
                }
                pixels[i][3] = 0xFF;
            }
            Ok(pixels.into_iter().map(u32::from_le_bytes).collect())
        }
        _ => Err(DecodeError::Invalid),
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.at.checked_add(count).ok_or(DecodeError::Invalid)?;
        let taken = self.bytes.get(self.at..end).ok_or(DecodeError::Invalid)?;
        self.at = end;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn colour(&mut self) -> Result<u32, DecodeError> {
        let bytes = self.take(3)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]) | OPAQUE)
    }

    fn varint(&mut self) -> Result<u64, DecodeError> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(DecodeError::Invalid)
    }

    fn at_most(&mut self, most: usize) -> Result<usize, DecodeError> {
        usize::try_from(self.varint()?)
            .ok()
            .filter(|&v| v <= most)
            .ok_or(DecodeError::Invalid)
    }
}
