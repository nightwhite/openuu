//! The decoder must end with exactly the encoder's picture, whatever happens on the way.

use std::time::{Duration, Instant};

use openuu_screen::{DecodeError, Decoder, Encoder};

#[derive(Clone)]
struct Picture {
    width: usize,
    height: usize,
    pixels: Vec<u32>,
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}

impl Picture {
    fn new(width: usize, height: usize, colour: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![colour | 0xFF00_0000; width * height],
        }
    }

    fn rect(&mut self, x: usize, y: usize, width: usize, height: usize, colour: u32) {
        for row in y..(y + height).min(self.height) {
            for column in x..(x + width).min(self.width) {
                self.pixels[row * self.width + column] = colour | 0xFF00_0000;
            }
        }
    }

    /// Lines of small shapes from a fixed alphabet, the way text looks.
    fn text(&mut self, random: &mut Random, x: usize, y: usize, width: usize, lines: usize) {
        for line in 0..lines {
            let top = y + line * 14;
            let mut left = x;
            while left + 8 < (x + width).min(self.width) && top + 10 < self.height {
                let glyph = random.below(20) as u64;
                for row in 0..10 {
                    for column in 0..7 {
                        if (glyph.wrapping_mul(2_654_435_761) >> ((row * 7 + column) % 61)) & 1 == 1
                        {
                            let shade = 0x40 + 0x20 * ((row + column) % 4) as u32;
                            self.rect(left + column, top + row, 1, 1, shade * 0x01_01_01);
                        }
                    }
                }
                left += 8 + random.below(2) * 4;
            }
        }
    }

    fn noise(&mut self, random: &mut Random, x: usize, y: usize, width: usize, height: usize) {
        for row in y..(y + height).min(self.height) {
            for column in x..(x + width).min(self.width) {
                self.pixels[row * self.width + column] = random.next() as u32 | 0xFF00_0000;
            }
        }
    }

    fn gradient(&mut self, x: usize, y: usize, width: usize, height: usize) {
        for row in y..(y + height).min(self.height) {
            for column in x..(x + width).min(self.width) {
                let value = ((row * 3 + column) % 256) as u32;
                self.pixels[row * self.width + column] =
                    0xFF00_0000 | value << 16 | (255 - value) << 8 | 0x33;
            }
        }
    }

    /// Each pixel two wide and two high, as an app not made for a Retina screen looks on one.
    fn doubled(&self) -> Self {
        let rows = self.pixels.chunks_exact(self.width);
        Self {
            width: self.width * 2,
            height: self.height * 2,
            pixels: rows
                .flat_map(|row| [row, row])
                .flatten()
                .flat_map(|&pixel| [pixel, pixel])
                .collect(),
        }
    }

    /// The picture moved up, white below.
    fn moved_up(&self, rows: usize) -> Self {
        let mut pixels = self.pixels[rows * self.width..].to_vec();
        pixels.resize(self.pixels.len(), 0xFFFF_FFFF);
        Self { pixels, ..*self }
    }

    fn bytes(&self, stride: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; stride * self.height];
        for (y, row) in self.pixels.chunks_exact(self.width).enumerate() {
            for (x, pixel) in row.iter().enumerate() {
                bytes[y * stride + x * 4..][..4].copy_from_slice(&pixel.to_le_bytes());
            }
        }
        bytes
    }
}

/// Encodes a picture in as many steps as the budget needs and checks the decoder's copy.
fn send(encoder: &mut Encoder, decoder: &mut Decoder, picture: &Picture, budget: usize) -> usize {
    send_within(encoder, decoder, picture, budget, Duration::MAX)
        .iter()
        .sum()
}

/// As `send`, with a time for each step. Returns the size of each frame.
fn send_within(
    encoder: &mut Encoder,
    decoder: &mut Decoder,
    picture: &Picture,
    budget: usize,
    time: Duration,
) -> Vec<usize> {
    let stride = picture.width * 4 + 64;
    let bytes = picture.bytes(stride);
    let mut sizes = Vec::new();
    for _ in 0..1_000 {
        let Some(frame) = encoder.encode_within(&bytes, stride, budget, time) else {
            break;
        };
        let complete = frame.complete;
        sizes.push(frame.data.len());
        let shown = decoder.decode(frame.data).expect("a frame decodes");
        assert_eq!(shown.complete, complete);
        if complete {
            break;
        }
    }
    let (pixels, width, height) = decoder.picture();
    assert_eq!((width, height), (picture.width, picture.height));
    let wrong = pixels
        .iter()
        .zip(&picture.pixels)
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(wrong, 0, "{wrong} pixels differ");
    sizes
}

fn desktop(width: usize, height: usize, seed: u64) -> Picture {
    let mut random = Random(seed);
    let mut picture = Picture::new(width, height, 0x1E_1E1E);
    picture.rect(0, 0, width, 20, 0xEC_ECEC);
    picture.text(&mut random, 10, 30, width / 2, height / 20);
    picture.gradient(width * 2 / 3, height / 3, width / 4, height / 3);
    picture.noise(&mut random, width * 2 / 3, height * 3 / 4, 70, 50);
    picture
}

#[test]
fn every_change_arrives_exactly() {
    let (width, height) = (643, 481);
    let mut encoder = Encoder::new(width, height);
    let mut decoder = Decoder::default();
    let mut picture = desktop(width, height, 1);
    send(&mut encoder, &mut decoder, &picture, usize::MAX);

    let mut random = Random(2);
    for round in 0..60 {
        match round % 6 {
            0 => picture.text(&mut random, 40, 30 + round * 3, 300, 1),
            // Scrolled up by some rows.
            1 => {
                let dy = 1 + random.below(40);
                let above = picture.pixels[dy * width..].to_vec();
                picture.pixels[..above.len()].copy_from_slice(&above);
                picture.text(&mut random, 10, height - 30, 500, 1);
            }
            // Scrolled down.
            2 => {
                let dy = 1 + random.below(40);
                let below = picture.pixels[..width * (height - dy)].to_vec();
                picture.pixels[dy * width..].copy_from_slice(&below);
            }
            3 => {
                let (x, y) = (random.below(width), random.below(height));
                picture.noise(&mut random, x, y, 90, 40);
            }
            4 => {
                let (x, y) = (random.below(width), random.below(height));
                picture.rect(x, y, 200, 3, 0x3F_6FF0);
            }
            _ => picture = desktop(width, height, round as u64),
        }
        send(&mut encoder, &mut decoder, &picture, usize::MAX);
    }
}

/// Thin slanted lines `apart` pixels from one another, as on a map or a drawing. Each is a shape
/// of its own, as tall as the picture, and the pieces it is cut into cover the lines beside it
/// as well. No two pieces are alike, as the lines are an irrational distance apart.
fn lines(width: usize, height: usize, apart: f64) -> Picture {
    let mut picture = Picture::new(width, height, 0xFF_FFFF);
    for (i, pixel) in picture.pixels.iter_mut().enumerate() {
        let (x, y) = ((i % width) as f64, (i / width) as f64);
        let from_line = ((y - 0.7 * x) / 1.49f64.sqrt()).rem_euclid(apart);
        let shade = (from_line.min(apart - from_line).min(1.0) * 255.0) as u32;
        *pixel = 0xFF00_0000 | (shade * 0x01_0101);
    }
    picture
}

/// The size of each frame of a new stream that shows a picture.
fn frame_sizes(picture: &Picture, budget: usize, time: Duration) -> Vec<usize> {
    let mut encoder = Encoder::new(picture.width, picture.height);
    send_within(&mut encoder, &mut Decoder::default(), picture, budget, time)
}

/// How many frames a picture takes with all the bytes it wants. `send` checks each one.
fn steps(picture: &Picture) -> usize {
    let mut encoder = Encoder::new(picture.width, picture.height);
    let bytes = picture.bytes(picture.width * 4);
    let mut steps = 0;
    while let Some(frame) = encoder.encode(&bytes, picture.width * 4, usize::MAX) {
        steps += 1;
        if frame.complete {
            break;
        }
    }
    steps
}

/// A frame the decoder refuses is asked for again, made the same, and refused again.
#[test]
fn shapes_that_cover_one_another_never_make_a_frame_the_decoder_refuses() {
    let picture = lines(800, 600, 4.0);
    let (mut encoder, mut decoder) = (Encoder::new(800, 600), Decoder::default());
    send(&mut encoder, &mut decoder, &picture, usize::MAX);
}

/// The capture waits while a frame is made, so one frame takes only so much work, even with all
/// the bytes it wants. A page of text is far below that and still goes at once.
#[test]
fn a_frame_ends_before_its_making_holds_the_capture_up() {
    let mut noise = Picture::new(1024, 768, 0);
    noise.noise(&mut Random(7), 0, 0, 1024, 768);
    assert!(steps(&noise) > 1);
    assert_eq!(steps(&desktop(1024, 768, 3)), 1);
}

/// A whole page of new text takes several times the sixtieth of a second a picture has, and
/// the video encoder gets the picture only after. With a time to keep, the frame ends early and
/// the rest follows.
#[test]
fn a_frame_ends_when_its_time_is_up() {
    let picture = desktop(320, 240, 5);
    let bytes = picture.bytes(320 * 4);
    let (mut encoder, mut decoder) = (Encoder::new(320, 240), Decoder::default());
    let mut frames = 0;
    while let Some(frame) = encoder.encode_within(&bytes, 320 * 4, usize::MAX, Duration::ZERO) {
        frames += 1;
        let complete = frame.complete;
        decoder.decode(frame.data).expect("a frame decodes");
        if complete {
            break;
        }
    }
    assert!(frames > 3, "{frames} frames");
    assert_eq!(decoder.picture().0, picture.pixels);
}

/// A page shown before costs a few bytes a glyph, but its shapes are found anew. That is most of
/// the work, so the time ends its frames too.
#[test]
fn a_frame_of_a_page_shown_before_ends_when_its_time_is_up() {
    let page = desktop(1024, 768, 3);
    let blank = Picture::new(1024, 768, 0xFF_FFFF);
    let (mut encoder, mut decoder) = (Encoder::new(1024, 768), Decoder::default());
    send(&mut encoder, &mut decoder, &page, usize::MAX);
    send(&mut encoder, &mut decoder, &blank, usize::MAX);
    let time = Duration::ZERO;
    let frames = send_within(&mut encoder, &mut decoder, &page, usize::MAX, time).len();
    assert!(frames > 3, "{frames} frames");
}

/// On a busy Mac the time can be up before the first tile. Were that the end of the frame, a
/// photograph would go one tile at a time and take half an hour.
#[test]
fn a_frame_out_of_time_still_carries_a_fair_share() {
    let mut noise = Picture::new(512, 256, 0);
    noise.noise(&mut Random(9), 0, 0, 512, 256);
    let frames = frame_sizes(&noise, usize::MAX, Duration::ZERO).len();
    // At least 64 tiles in each frame, or 49 kB of operations.
    assert!(frames <= 8, "{frames} frames for 512 tiles");
}

/// Taking in a large picture and comparing it can use up the whole time on a busy Mac. The time
/// is for the work after that, or every frame would end at the least it may carry.
#[test]
fn the_time_of_a_frame_starts_once_the_picture_is_taken_in() {
    let (width, height) = (3840, 2160);
    let stride = width * 4;
    let mut bytes = vec![0x1E; stride * height];
    let mut encoder = Encoder::new(width, height);
    encoder.encode(&bytes, stride, usize::MAX);
    // With no change in the picture, taking it in is all there is to do.
    let taking_in = (0..3)
        .map(|_| {
            let started = Instant::now();
            assert!(encoder.encode(&bytes, stride, usize::MAX).is_none());
            started.elapsed()
        })
        .min()
        .expect("three times");
    // 96 tiles of noise are more than the least a frame carries and take a small part of that
    // time. Anything may interrupt the test, so one frame of many has to make it.
    let mut random = Random(9);
    let whole = (0..20).any(|_| {
        for row in bytes.chunks_exact_mut(stride).take(192) {
            row[..128 * 4].fill_with(|| random.next() as u8);
        }
        encoder
            .encode_within(&bytes, stride, usize::MAX, taking_in / 2)
            .is_some_and(|frame| frame.complete)
    });
    assert!(whole, "never within {:?}", taking_in / 2);
}

/// A row of tiles of a photograph is many times a small budget. Sent as one frame it would hold
/// the link for seconds, and everything typed meanwhile would wait behind it.
#[test]
fn a_frame_ends_soon_after_its_budget_within_a_row_of_tiles() {
    let mut noise = Picture::new(1024, 256, 0);
    noise.noise(&mut Random(9), 0, 0, 1024, 256);
    let mut encoder = Encoder::new(1024, 256);
    let bytes = noise.bytes(1024 * 4);
    let mut frames = 0;
    while let Some(frame) = encoder.encode(&bytes, 1024 * 4, 32_000) {
        assert!(frame.data.len() < 80_000, "{} bytes", frame.data.len());
        frames += 1;
        if frame.complete {
            break;
        }
    }
    assert!(frames > 8, "{frames} frames");
}

/// So is a picture with film grain on black. Black is the background of all its tiles, and the
/// grain on them is one shape as wide as the picture.
#[test]
fn a_frame_of_grain_on_black_ends_soon_after_its_budget() {
    let mut random = Random(9);
    let mut grain = Picture::new(1024, 256, 0);
    grain.noise(&mut random, 0, 0, 1024, 256);
    for pixel in &mut grain.pixels {
        if random.below(10) < 4 {
            *pixel = 0xFF00_0000;
        }
    }
    let sizes = frame_sizes(&grain, 32_000, Duration::MAX);
    assert!(sizes.iter().all(|&size| size < 80_000), "{sizes:?} bytes");
}

/// Only what is cheap goes in one area as wide as the picture. Glyphs never sent before end a
/// frame soon after its budget as grain does, on the first band as on one that follows a cheap one.
#[test]
fn a_costly_band_ends_a_frame_soon_after_its_budget() {
    let (width, height) = (2048, 256);
    for costly in [0, 128] {
        let cheap = 128 - costly;
        let mut random = Random(9);
        let mut glyphs = Picture::new(width, height, 0xFF_FFFF);
        glyphs.text(&mut random, 0, cheap + 2, width, 8);
        for y in (costly + 2..costly + 114).step_by(14) {
            for x in (0..width - 8).step_by(10) {
                glyphs.noise(&mut random, x, y, 7, 10);
            }
        }
        let mut grain = Picture::new(width, height, 0);
        grain.rect(0, cheap, width, 128, 0xFF_FFFF);
        grain.text(&mut random, 0, cheap + 2, width, 8);
        grain.noise(&mut random, 0, costly, width, 128);
        for pixel in &mut grain.pixels[costly * width..][..128 * width] {
            if random.below(10) < 4 {
                *pixel = 0xFF00_0000;
            }
        }
        for (name, picture) in [("glyphs", glyphs), ("grain", grain)] {
            let sizes = frame_sizes(&picture, 32_000, Duration::MAX);
            assert!(
                sizes.iter().all(|&size| size < 80_000),
                "{name} at row {costly}: {sizes:?} bytes"
            );
        }
    }
}

/// An area as wide as the picture that turns out too costly is given up before any of it is
/// written or remembered. Its frames are the same, byte for byte, as those of an encoder that
/// does not try: one that still owed the rest of the picture before.
#[test]
fn a_wide_area_given_up_leaves_no_trace() {
    let (width, height) = (1024, 384);
    let mut random = Random(9);
    // Both send the first band as their first frame. That is all of this picture, as the rest is
    // black like the decoder's at the start, and not all of the other one.
    let mut all = Picture::new(width, height, 0);
    all.rect(0, 0, width, 128, 0xFF_FFFF);
    all.text(&mut random, 8, 4, width, 8);
    let mut owing = all.clone();
    owing.rect(0, 128, width, 256, 0x12_3456);

    // Half a band of glyphs, with nothing at its end, then a band of glyphs sent before.
    let mut cheap = all.clone();
    cheap.rect(0, 128, width, 64, 0xFF_FFFF);
    cheap.rect(0, 256, width, 128, 0xFF_FFFF);
    cheap.text(&mut random, 8, 260, width, 8);
    let mut costly = cheap.clone();
    cheap.text(&mut random, 8, 132, width - 200, 4);
    for y in (132..188).step_by(14) {
        for x in (8..width - 200).step_by(10) {
            costly.noise(&mut random, x, y, 7, 10);
        }
    }

    let frames = |first: &Picture, next: &Picture, time: Duration| {
        let (mut encoder, mut decoder) = (Encoder::new(width, height), Decoder::default());
        let bytes = first.bytes(width * 4);
        let frame = encoder.encode(&bytes, width * 4, 1).expect("a first frame");
        assert_eq!(frame.complete, first.pixels == all.pixels);
        decoder.decode(frame.data).expect("a frame decodes");
        let bytes = next.bytes(width * 4);
        let mut frames = Vec::new();
        while let Some(frame) = encoder.encode_within(&bytes, width * 4, usize::MAX, time) {
            decoder.decode(frame.data).expect("a frame decodes");
            // Without the header, as every stream starts at a number of its own.
            frames.push(frame.data[10..].to_vec());
            if frame.complete {
                break;
            }
        }
        assert!(decoder.picture().0 == next.pixels, "not exact");
        frames
    };
    // In one frame, and in as many as there can be.
    for time in [Duration::MAX, Duration::ZERO] {
        let (tried, untried) = (frames(&all, &costly, time), frames(&owing, &costly, time));
        assert!(
            tried == untried,
            "{} and {} frames",
            tried.len(),
            untried.len()
        );
        // What is cheap does go as one area, but not in a frame that sends the rest of a picture.
        let (tried, untried) = (frames(&all, &cheap, time), frames(&owing, &cheap, time));
        assert!(tried != untried, "the same {} frames", tried.len());
    }
}

/// So is a wide drawing of thin lines, whose tiles go as pictures although they have a background.
#[test]
fn a_frame_of_thin_lines_ends_soon_after_its_budget() {
    let sizes = frame_sizes(&lines(7680, 128, 4.0), 32_000, Duration::MAX);
    assert!(sizes.iter().all(|&size| size < 80_000), "{sizes:?} bytes");
}

/// Lines a little further apart cover one another less, and their tiles are still smaller as
/// pictures: 29 kB for all of these.
#[test]
fn thin_lines_go_as_pictures_where_that_is_smaller() {
    let sizes = frame_sizes(&lines(800, 600, 9.0), usize::MAX, Duration::MAX);
    let total: usize = sizes.iter().sum();
    assert!(total < 40_000, "{total} bytes");
}

/// Tiles whose shapes cover one another go as pictures, 49 kB of operations for each of the four
/// areas here. The frame can end between two of those tiles as between any others.
#[test]
fn a_frame_ends_between_tiles_whose_shapes_cover_one_another() {
    let frames = frame_sizes(&lines(512, 128, 4.0), 1, Duration::MAX).len();
    assert!(frames > 4, "{frames} frames");
}

/// Tiles of two colours like a chessboard, a cross on each. The crosses of one colour meet at
/// the corners, but not from one block of four by four tiles to the next. So every tile is an
/// area of its own, whose shape is as large as the block and drawn whole: a frame would draw
/// many times the picture. The decoder refuses such a frame, which a few bytes can ask for, so
/// the encoder ends its own frames well before.
#[test]
fn a_frame_draws_only_a_few_times_the_picture() {
    let (width, height) = (512, 384);
    let mut board = Picture::new(width, height, 0);
    for (i, pixel) in board.pixels.iter_mut().enumerate() {
        let (x, y) = (i % width, i / width);
        let ground = [0x20_2020, 0xE0_E0E0][(x / 16 + y / 16) % 2];
        let cross = (x % 16 == y % 16 || x % 16 == 15 - y % 16) && x % 64 != 63 && y % 64 != 63;
        *pixel = 0xFF00_0000 | if cross { 0x80_4020 } else { ground };
    }
    assert!(steps(&board) > 1);
    let (mut encoder, mut decoder) = (Encoder::new(width, height), Decoder::default());
    send(&mut encoder, &mut decoder, &board, usize::MAX);
}

/// Two streams must not number their frames alike: an answer still on its way to the one before
/// would be taken for an answer to a frame just sent, and the link for much faster than it is.
#[test]
fn every_stream_starts_at_a_number_of_its_own() {
    let number = || {
        let mut encoder = Encoder::new(16, 16);
        encoder.encode(&[9; 16 * 16 * 4], 64, usize::MAX);
        encoder.seq()
    };
    assert_ne!(number(), number());
}

/// A frame of a given picture size, made by hand from operations.
fn frame(width: u16, height: u16, ops: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut frame = vec![1, 1 | 2, 7, 0, 0, 0];
    frame.extend_from_slice(&width.to_le_bytes());
    frame.extend_from_slice(&height.to_le_bytes());
    let mut zstd = zstd::stream::write::Encoder::new(frame, 3).unwrap();
    zstd.write_all(ops).unwrap();
    zstd.flush().unwrap();
    zstd.get_ref().clone()
}

/// The encoder copies once in a frame at most. A few bytes that copy the picture thousands of
/// times would keep the decoder busy for minutes.
#[test]
fn a_frame_that_copies_twice_is_refused() {
    let copy = [1, 0, 0, 64, 64, 2];
    let once = frame(64, 64, &[&copy[..], &[0]].concat());
    assert!(Decoder::default().decode(&once).is_ok());
    let twice = frame(64, 64, &[&copy[..], &copy[..], &[0]].concat());
    assert_eq!(Decoder::default().decode(&twice), Err(DecodeError::Invalid));
}

/// So would a frame that fills the same tiles over and over.
#[test]
fn a_frame_that_draws_far_more_than_the_picture_is_refused() {
    // An area of one colour over all sixteen tiles of the picture.
    let mut area = vec![3, 0, 0, 0, 16, 0];
    area.extend_from_slice(&[2; 15]);
    area.push(5);
    let fills = |times: usize| frame(64, 64, &[area.repeat(times), vec![0]].concat());
    assert!(Decoder::default().decode(&fills(20)).is_ok());
    assert_eq!(
        Decoder::default().decode(&fills(400)),
        Err(DecodeError::Invalid)
    );
}

#[test]
fn a_budget_splits_the_work_and_still_ends_exact() {
    let (width, height) = (800, 600);
    let mut encoder = Encoder::new(width, height);
    let mut decoder = Decoder::default();
    let picture = desktop(width, height, 7);
    let bytes = picture.bytes(width * 4);
    let first = encoder.encode(&bytes, width * 4, 1).expect("a first frame");
    assert!(!first.complete, "one band cannot hold the screen");
    decoder.decode(first.data).expect("decodes");
    send(&mut encoder, &mut decoder, &picture, 1);
    assert!(encoder.encode(&bytes, width * 4, 1).is_none());
}

#[test]
fn typing_costs_little() {
    let (width, height) = (1280, 800);
    let mut encoder = Encoder::new(width, height);
    let mut decoder = Decoder::default();
    let mut picture = desktop(width, height, 3);
    let first = send(&mut encoder, &mut decoder, &picture, usize::MAX);
    let mut random = Random(9);
    picture.text(&mut random, 600, 400, 40, 1);
    let typed = send(&mut encoder, &mut decoder, &picture, usize::MAX);
    assert!(first > 10_000, "first {first}");
    assert!(typed < 500, "typing cost {typed} bytes");
}

#[test]
fn a_scroll_costs_little() {
    let (width, height) = (800, 700);
    let mut random = Random(11);
    let mut picture = Picture::new(width, height, 0xFF_FFFF);
    picture.text(&mut random, 8, 8, 780, 49);
    let mut encoder = Encoder::new(width, height);
    let mut decoder = Decoder::default();
    let first = send(&mut encoder, &mut decoder, &picture, usize::MAX);
    let above = picture.pixels[28 * width..].to_vec();
    picture.pixels[..above.len()].copy_from_slice(&above);
    picture.rect(0, height - 28, width, 28, 0xFF_FFFF);
    let scrolled = send(&mut encoder, &mut decoder, &picture, usize::MAX);
    assert!(scrolled * 20 < first, "scroll {scrolled} of {first}");
}

/// Scrolled sideways, no row moves up or down, so there is nothing to copy and every glyph is
/// named again. In an area as wide as the page a line of them reads as it did a step before:
/// 767 bytes for these four steps. Cut into columns the lines read anew each time, for 24 kB.
#[test]
fn a_wide_page_scrolled_sideways_costs_little() {
    let (width, height) = (1200, 512);
    let mut page = Picture::new(width, height, 0xFF_FFFF);
    page.text(&mut Random(11), 100, 8, 1000, 35);
    let (mut encoder, mut decoder) = (Encoder::new(width, height), Decoder::default());
    send(&mut encoder, &mut decoder, &page, usize::MAX);
    let steps: Vec<usize> = (0..4)
        .map(|_| {
            page.pixels.rotate_left(4);
            send(&mut encoder, &mut decoder, &page, usize::MAX)
        })
        .collect();
    assert!(steps.iter().sum::<usize>() < 1_000, "{steps:?} bytes");
}

/// The lines of an empty table are one shape, cut into a few pieces that repeat all over it.
/// Each is new only once, so the table is cheap enough for one area a band: 437 bytes, which
/// would be 1132 in columns.
#[test]
fn a_new_shape_drawn_many_times_is_counted_once() {
    let (width, height) = (1600, 512);
    let mut table = Picture::new(width, height, 0xFF_FFFF);
    for y in (0..height).step_by(20) {
        table.rect(0, y, width, 1, 0x80_8080);
    }
    for x in (0..width).step_by(64) {
        table.rect(x, 0, 1, height, 0x80_8080);
    }
    let sizes = frame_sizes(&table, usize::MAX, Duration::MAX);
    assert!(sizes.iter().sum::<usize>() < 600, "{sizes:?} bytes");
}

/// A rule beside a page of text leaves no row between two lines blank. The lines are written one
/// after the other all the same, or the rule would nearly double what the page costs.
#[test]
fn a_rule_beside_text_does_not_mix_its_lines() {
    let (width, height) = (1024, 512);
    let mut page = Picture::new(width, height, 0xFF_FFFF);
    page.text(&mut Random(11), 40, 8, width - 80, 35);
    let without: usize = frame_sizes(&page, usize::MAX, Duration::MAX).iter().sum();
    page.rect(16, 0, 1, height, 0x80_8080);
    let with: usize = frame_sizes(&page, usize::MAX, Duration::MAX).iter().sum();
    assert!(
        with * 10 < without * 11,
        "{with} bytes with a rule, {without} without"
    );
}

/// The bytes each picture takes after the one before it, and whether it starts with a copy.
fn copies(pictures: &[Picture]) -> Vec<(usize, bool)> {
    use std::io::Write as _;
    let (width, height) = (pictures[0].width, pictures[0].height);
    let (mut encoder, mut decoder) = (Encoder::new(width, height), Decoder::default());
    let mut stream = zstd::stream::write::Decoder::new(Vec::new()).unwrap();
    let mut copies = Vec::new();
    for picture in pictures {
        let bytes = picture.bytes(width * 4);
        let frame = encoder.encode(&bytes, width * 4, usize::MAX);
        let frame = frame.expect("a changed picture");
        decoder.decode(frame.data).expect("a frame decodes");
        assert!(decoder.picture().0 == picture.pixels, "not exact");
        stream.get_mut().clear();
        stream.write_all(&frame.data[10..]).unwrap();
        stream.flush().unwrap();
        copies.push((frame.data.len(), stream.get_ref()[0] == 1));
    }
    copies
}

/// An app that is not made for a Retina screen is drawn at twice its size on one, so every row of
/// it comes twice. It scrolls with a copy as others do, by any number of rows. By one, only every
/// other row changes, and what it shows now was one row below and two rows below alike.
#[test]
fn a_page_of_equal_pairs_of_rows_scrolls_with_a_copy() {
    let mut small = Picture::new(400, 350, 0xFF_FFFF);
    small.text(&mut Random(11), 8, 8, 380, 24);
    let page = small.doubled();
    for (rows, steps) in [(28, 2), (27, 2), (1, 10)] {
        let pictures: Vec<Picture> = (0..=steps).map(|i| page.moved_up(i * rows)).collect();
        let sent = copies(&pictures);
        let (first, _) = sent[0];
        for &(bytes, copied) in &sent[1..] {
            assert!(copied && bytes * 20 < first, "by {rows} rows: {sent:?}");
        }
    }
}

/// Rows that occur all over a page do not tell where one of them came from. Here two lines become
/// like three between them, then two others are blanked. Were blank rows heard, a copy would move
/// the seventeen lines between those two, which stand still, and they would be sent again.
#[test]
fn a_page_of_equal_pairs_of_rows_that_changes_in_place_gets_no_copy() {
    let mut small = Picture::new(400, 350, 0xFF_FFFF);
    small.text(&mut Random(11), 8, 8, 380, 24);
    let mut change = |lines: &[usize], blank: bool| {
        for line in lines {
            small.rect(0, 8 + line * 14, 400, 14, 0xFF_FFFF);
            if !blank {
                small.text(&mut Random(5), 8, 8 + line * 14, 380, 1);
            }
        }
        small.doubled()
    };
    let pictures = [
        change(&[5, 7, 8], false),
        change(&[3, 10], false),
        change(&[2, 20], true),
    ];
    let sent = copies(&pictures);
    assert!(sent.iter().all(|&(_, copied)| !copied), "{sent:?}");
}

/// Looking for a scroll is most of what a frame costs before its first tile, so a picture that
/// takes several frames is searched only once. A second search could find a second pane that
/// scrolled by another distance; that one goes as tiles.
#[test]
fn a_picture_sent_in_steps_is_searched_for_a_scroll_once() {
    use std::io::Write as _;
    let (width, height) = (800, 400);
    let mut random = Random(11);
    let mut picture = Picture::new(width, height, 0xFF_FFFF);
    picture.text(&mut random, 8, 8, 360, 27);
    picture.text(&mut random, 440, 8, 340, 27);
    let mut encoder = Encoder::new(width, height);
    let mut stream = zstd::stream::write::Decoder::new(Vec::new()).unwrap();
    let mut starts_with_copy = |picture: &Picture| {
        let bytes = picture.bytes(width * 4);
        let mut frames = Vec::new();
        while let Some(frame) = encoder.encode(&bytes, width * 4, 1) {
            stream.get_mut().clear();
            stream.write_all(&frame.data[10..]).unwrap();
            stream.flush().unwrap();
            frames.push(stream.get_ref()[0] == 1);
            if frame.complete {
                break;
            }
        }
        frames
    };
    starts_with_copy(&picture);
    let before = picture.pixels.clone();
    for (left, dy) in [(0, 28), (400, 70)] {
        for y in 0..height - dy {
            picture.pixels[y * width + left..][..400]
                .copy_from_slice(&before[(y + dy) * width + left..][..400]);
        }
    }
    let frames = starts_with_copy(&picture);
    assert!(frames[0] && frames.len() > 1, "{frames:?}");
    assert!(!frames[1..].contains(&true), "{frames:?}");
}

#[test]
fn a_lost_frame_is_refused_until_a_refresh() {
    let (width, height) = (320, 240);
    let mut encoder = Encoder::new(width, height);
    let mut decoder = Decoder::default();
    let mut picture = desktop(width, height, 5);
    send(&mut encoder, &mut decoder, &picture, usize::MAX);

    picture.rect(10, 100, 50, 50, 0x12_3456);
    let bytes = picture.bytes(width * 4);
    let lost = encoder
        .encode(&bytes, width * 4, usize::MAX)
        .expect("a frame");
    assert!(!lost.data.is_empty());
    picture.rect(100, 100, 50, 50, 0x65_4321);
    let bytes = picture.bytes(width * 4);
    let next = encoder
        .encode(&bytes, width * 4, usize::MAX)
        .expect("a frame");
    assert_eq!(decoder.decode(next.data), Err(DecodeError::OutOfStep));

    encoder.reset();
    send(&mut encoder, &mut decoder, &picture, usize::MAX);
}

#[test]
fn a_heartbeat_shows_a_lost_frame() {
    let (width, height) = (320, 240);
    let mut encoder = Encoder::new(width, height);
    assert!(encoder.heartbeat().is_none());
    let mut decoder = Decoder::default();
    let picture = desktop(width, height, 5);
    send(&mut encoder, &mut decoder, &picture, usize::MAX);
    let beat = encoder.heartbeat().expect("a heartbeat");
    assert!(beat.complete && beat.data.len() < 16);
    assert!(decoder.decode(beat.data).expect("decodes").complete);
}

#[test]
fn damaged_frames_are_refused_without_panic() {
    let (width, height) = (200, 150);
    let mut encoder = Encoder::new(width, height);
    let mut picture = desktop(width, height, 13);
    let stride = width * 4;
    let mut frames = vec![
        encoder
            .encode(&picture.bytes(stride), stride, usize::MAX)
            .expect("a frame")
            .data
            .to_vec(),
    ];
    let mut random = Random(17);
    picture.text(&mut random, 10, 40, 150, 4);
    picture.noise(&mut random, 50, 50, 40, 40);
    frames.push(
        encoder
            .encode(&picture.bytes(stride), stride, usize::MAX)
            .expect("a frame")
            .data
            .to_vec(),
    );
    // Damage in the header and in the stream; a frame may still decode, but nothing panics.
    for _ in 0..3_000 {
        let mut decoder = Decoder::default();
        let _ = decoder.decode(&frames[0]);
        let mut damaged = frames[random.below(2)].clone();
        for _ in 0..1 + random.below(4) {
            let at = random.below(damaged.len());
            damaged[at] ^= 1 << random.below(8);
        }
        damaged.truncate(1 + random.below(damaged.len()));
        let _ = decoder.decode(&damaged);
    }
    for length in 0..frames[0].len().min(200) {
        let _ = Decoder::default().decode(&frames[0][..length]);
    }
}

/// The blocks remembered are forgotten in the same order on both ends.
#[test]
fn both_ends_forget_the_same_blocks() {
    let (width, height) = (1024, 512);
    let mut encoder = Encoder::new(width, height);
    let mut decoder = Decoder::default();
    let mut random = Random(23);
    let mut kept = Picture::new(width, height, 0);
    kept.noise(&mut random, 0, 0, width, height);
    send(&mut encoder, &mut decoder, &kept, usize::MAX);
    // 2048 new tiles a round: more than the 32768 blocks kept after 17 rounds.
    for _ in 0..18 {
        let mut picture = Picture::new(width, height, 0);
        picture.noise(&mut random, 0, 0, width, height);
        send(&mut encoder, &mut decoder, &picture, usize::MAX);
    }
    // The first picture's blocks are forgotten, so it goes out whole again, and exactly.
    let again = send(&mut encoder, &mut decoder, &kept, usize::MAX);
    assert!(again > width * height, "{again}");
}
