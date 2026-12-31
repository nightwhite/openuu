//! The picture's bytes in the order an Android Bitmap keeps them. Only the order changes: every channel
//! keeps its value, so the view shows the colours the Mac captured.

/// Writes `words` (the picture as BGRA words, so 0xAARRGGBB, `width` of them to a row) into `dst` as
/// RGBA bytes, `stride` bytes to a row. False, and nothing written, when the sizes do not fit.
pub fn write_rgba(
    words: &[u32],
    width: usize,
    height: usize,
    dst: &mut [u8],
    stride: usize,
) -> bool {
    let row = width * 4;
    if width == 0 || height == 0 {
        return words.is_empty();
    }
    let needed = (height - 1) * stride + row;
    if words.len() != width * height || stride < row || dst.len() < needed {
        return false;
    }
    for (y, source) in words.chunks_exact(width).enumerate() {
        let out = &mut dst[y * stride..y * stride + row];
        for (pixel, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(source) {
            pixel.copy_from_slice(&[
                (word >> 16) as u8,
                (word >> 8) as u8,
                *word as u8,
                (word >> 24) as u8,
            ]);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_keep_their_values_and_only_change_order() {
        let words = [0xFF10_2030, 0x80FF_EEDD];
        let mut dst = [0u8; 8];
        assert!(write_rgba(&words, 2, 1, &mut dst, 8));
        assert_eq!(dst, [0x10, 0x20, 0x30, 0xFF, 0xFF, 0xEE, 0xDD, 0x80]);
    }

    #[test]
    fn padding_at_the_end_of_a_row_is_left_alone() {
        let words = [0xFF01_0000, 0xFF02_0000];
        let mut dst = [0xAAu8; 12];
        assert!(write_rgba(&words, 1, 2, &mut dst, 6));
        assert_eq!(dst, [1, 0, 0, 0xFF, 0xAA, 0xAA, 2, 0, 0, 0xFF, 0xAA, 0xAA]);
    }

    #[test]
    fn sizes_that_do_not_fit_are_refused_untouched() {
        let words = [0xFF00_0000; 4];
        // The last row ends 16 bytes in: 15 are too few.
        let mut short = [0x55u8; 15];
        assert!(!write_rgba(&words, 2, 2, &mut short, 8));
        assert_eq!(short, [0x55u8; 15]);
        let mut dst = [0x55u8; 32];
        assert!(!write_rgba(&words, 2, 2, &mut dst, 7));
        assert!(!write_rgba(&words[..3], 2, 2, &mut dst, 8));
        assert_eq!(dst, [0x55u8; 32]);
        assert!(write_rgba(&[], 0, 5, &mut dst, 0));
    }
}
