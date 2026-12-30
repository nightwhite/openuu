//! The screen stream's frames over the "screen" data channel, for a controller that does not read
//! the packets of the video track itself. A frame is cut into messages, which may come in any
//! order, twice or not at all.
//!
//! A message is the frame's number (u32), the number of the piece (u16), how many pieces the frame
//! has (u16), all little-endian, and the piece.

use std::collections::{BTreeMap, VecDeque};

use crate::seq_of;

/// Most bytes of a message, its header included.
pub const CHUNK: usize = 16 << 10;
const HEADER: usize = 8;

/// Cuts a frame into messages of at most `most` bytes. There are none for a frame of more pieces
/// than a message can number.
pub fn messages(frame: &[u8], most: usize) -> Vec<Vec<u8>> {
    let pieces = frame.chunks(most.saturating_sub(HEADER).max(1));
    let Ok(count) = u16::try_from(pieces.len()) else {
        return Vec::new();
    };
    let seq = seq_of(frame).unwrap_or(0).to_le_bytes();
    (0..count)
        .zip(pieces)
        .map(|(index, piece)| {
            let (index, count) = (index.to_le_bytes(), count.to_le_bytes());
            [&seq[..], &index, &count, piece].concat()
        })
        .collect()
}

/// A frame whose pieces are not all here.
struct Partial {
    seq: u32,
    count: u16,
    pieces: BTreeMap<u16, Vec<u8>>,
}

/// Puts frames together from their pieces.
#[derive(Default)]
pub struct Reassembly {
    /// The one that came first is at the front.
    partial: VecDeque<Partial>,
    /// Bytes of all their pieces.
    bytes: usize,
}

impl Reassembly {
    /// Most frames kept whose pieces are not all here, and most bytes of their pieces. Those that
    /// came first make room.
    const MOST_FRAMES: usize = 8;
    const MOST_BYTES: usize = 8 << 20;

    /// Takes a message as it arrives. Returns the frame it was the last piece of, if any.
    pub fn push(&mut self, message: &[u8]) -> Option<Vec<u8>> {
        let (header, piece) = message.split_first_chunk::<HEADER>()?;
        let [s0, s1, s2, s3, i0, i1, c0, c1] = *header;
        let seq = u32::from_le_bytes([s0, s1, s2, s3]);
        let index = u16::from_le_bytes([i0, i1]);
        let count = u16::from_le_bytes([c0, c1]);
        if index >= count || piece.is_empty() {
            return None;
        }
        let known = self.partial.iter().position(|partial| partial.seq == seq);
        let at = known.unwrap_or_else(|| {
            let pieces = BTreeMap::new();
            self.partial.push_back(Partial { seq, count, pieces });
            self.partial.len() - 1
        });
        let partial = &mut self.partial[at];
        if partial.count != count || partial.pieces.contains_key(&index) {
            return None;
        }
        partial.pieces.insert(index, piece.to_vec());
        self.bytes += piece.len();
        if partial.pieces.len() == usize::from(count) {
            return self.forget(at).map(|pieces| pieces.concat());
        }
        while self.partial.len() > Self::MOST_FRAMES || self.bytes > Self::MOST_BYTES {
            self.forget(0)?;
        }
        None
    }

    /// Lets go of a frame. Returns its pieces in their order.
    fn forget(&mut self, at: usize) -> Option<Vec<Vec<u8>>> {
        let pieces: Vec<_> = self.partial.remove(at)?.pieces.into_values().collect();
        self.bytes -= pieces.iter().map(Vec::len).sum::<usize>();
        Some(pieces)
    }

    /// Forgets the frames whose pieces are not all here.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame of `length` bytes with the number `seq` in its header.
    fn frame(seq: u32, length: usize) -> Vec<u8> {
        let mut frame: Vec<u8> = (0..length).map(|at| (at * 7 + at / 251) as u8).collect();
        frame[2..6].copy_from_slice(&seq.to_le_bytes());
        frame
    }

    /// A message with this header, whatever it makes of a frame.
    fn message(seq: u32, index: u16, count: u16, piece: &[u8]) -> Vec<u8> {
        let mut message = seq.to_le_bytes().to_vec();
        message.extend_from_slice(&index.to_le_bytes());
        message.extend_from_slice(&count.to_le_bytes());
        message.extend_from_slice(piece);
        message
    }

    /// The frames that these messages complete.
    fn taken(reassembly: &mut Reassembly, messages: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let push = |message: &Vec<u8>| reassembly.push(message);
        messages.iter().filter_map(push).collect()
    }

    #[test]
    fn a_frame_survives_being_cut() {
        let mut reassembly = Reassembly::default();
        let most = CHUNK - HEADER;
        for (length, count) in [(10, 1), (most, 1), (most + 1, 2), (3 * most, 3)] {
            let frame = frame(0x0102_0304, length);
            let messages = messages(&frame, CHUNK);
            assert_eq!(messages.len(), count, "{length} bytes");
            for (index, message) in messages.iter().enumerate() {
                assert!(message.len() <= CHUNK);
                assert_eq!(message[..6], [4, 3, 2, 1, index as u8, 0]);
                assert_eq!(message[6..8], [count as u8, 0]);
                let whole = reassembly.push(message);
                assert_eq!(whole, (index + 1 == count).then(|| frame.clone()));
            }
        }
        // Too short to have a number, and still what was sent.
        assert_eq!(messages(&[9; 3], CHUNK), [message(0, 0, 1, &[9; 3])]);
        assert!(messages(&[], CHUNK).is_empty());
    }

    #[test]
    fn a_frame_of_more_pieces_than_can_be_numbered_is_not_cut() {
        let most = u16::MAX as usize;
        let cut = messages(&frame(5, most), HEADER + 1);
        assert_eq!(cut.len(), most);
        let whole = taken(&mut Reassembly::default(), &cut);
        assert!(whole == [frame(5, most)]);
        assert!(messages(&frame(5, most + 1), HEADER + 1).is_empty());
        // Less room than the header takes: a byte at a time.
        assert_eq!(messages(&frame(5, 10), 0).len(), 10);
    }

    #[test]
    fn pieces_come_in_any_order() {
        let frame = frame(7, 1000);
        let messages = messages(&frame, 108);
        assert_eq!(messages.len(), 10);
        let mut order: Vec<usize> = (0..10).collect();
        for turn in 0..10 {
            order.rotate_left(3);
            order.swap(turn, 9 - turn);
            let mut reassembly = Reassembly::default();
            let came: Vec<Vec<u8>> = order.iter().map(|&at| messages[at].clone()).collect();
            assert_eq!(taken(&mut reassembly, &came[..9]), [[0u8; 0]; 0]);
            assert_eq!(reassembly.push(&came[9]), Some(frame.clone()), "{order:?}");
        }
    }

    #[test]
    fn pieces_of_several_frames_come_mixed() {
        let frames = [frame(u32::MAX, 500), frame(0, 700), frame(1, 300)];
        let cut = frames.each_ref().map(|frame| messages(frame, 108));
        let longest = cut.iter().map(Vec::len).max().unwrap();
        let mixed: Vec<Vec<u8>> = (0..longest)
            .flat_map(|at| cut.iter().filter_map(move |messages| messages.get(at)))
            .cloned()
            .collect();
        let [first, second, third] = frames;
        // The shortest one is whole first.
        assert_eq!(
            taken(&mut Reassembly::default(), &mixed),
            [third, first, second]
        );
    }

    #[test]
    fn a_piece_that_comes_twice_counts_once() {
        let frame = frame(7, 250);
        let messages = messages(&frame, 108);
        let mut reassembly = Reassembly::default();
        assert_eq!(reassembly.push(&messages[0]), None);
        assert_eq!(reassembly.push(&messages[0]), None);
        assert_eq!(reassembly.push(&message(7, 0, 3, &[0; 100])), None);
        assert_eq!(reassembly.push(&messages[1]), None);
        assert_eq!(reassembly.push(&messages[2]), Some(frame.clone()));
        // A frame that is sent again is put together again.
        assert_eq!(taken(&mut reassembly, &messages), [frame]);
    }

    #[test]
    fn what_is_not_a_piece_of_the_frame_is_ignored() {
        let frame = frame(7, 250);
        let messages = messages(&frame, 108);
        let mut reassembly = Reassembly::default();
        assert_eq!(reassembly.push(&messages[1]), None);
        for stray in [
            vec![],
            messages[0][..HEADER - 1].to_vec(),
            // Neither has a place in its frame.
            message(7, 0, 0, &[1]),
            message(7, 3, 3, &[1]),
            // Empty.
            message(7, 0, 3, &[]),
            message(8, 0, 1, &[]),
            // Of a frame that was cut otherwise.
            message(7, 0, 2, &[1]),
            message(7, 0, 1, &[1]),
        ] {
            assert_eq!(reassembly.push(&stray), None, "{stray:?}");
        }
        assert_eq!(reassembly.push(&messages[0]), None);
        assert_eq!(reassembly.push(&messages[2]), Some(frame));
    }

    #[test]
    fn the_oldest_frames_make_room_for_new_ones() {
        let most = Reassembly::MOST_FRAMES as u32;
        let mut reassembly = Reassembly::default();
        for seq in 0..most {
            assert_eq!(reassembly.push(&message(seq, 0, 2, &[1])), None);
        }
        // Whole at once, a frame needs no room.
        assert_eq!(reassembly.push(&message(99, 0, 1, &[5])), Some(vec![5]));
        // One more than there is room for: the first is gone, and the others are not.
        assert_eq!(reassembly.push(&message(most, 0, 2, &[1])), None);
        for seq in 1..=most {
            let whole = reassembly.push(&message(seq, 1, 2, &[2]));
            assert_eq!(whole, Some(vec![1, 2]), "frame {seq}");
        }
        assert_eq!(reassembly.push(&message(0, 1, 2, &[2])), None);
    }

    #[test]
    fn frames_that_take_too_many_bytes_make_room() {
        let half = vec![1; Reassembly::MOST_BYTES / 2];
        let mut reassembly = Reassembly::default();
        let mut push = |seq, index, count, piece: &[u8]| {
            let whole = reassembly.push(&message(seq, index, count, piece));
            whole.map(|frame| frame.len())
        };
        // Two halves fit. With one byte more, whichever frame it is of, the first has to go.
        assert_eq!(push(0, 0, 3, &half), None);
        assert_eq!(push(1, 0, 3, &half), None);
        assert_eq!(push(1, 1, 3, &[2]), None);
        assert_eq!(push(1, 2, 3, &[2]), Some(half.len() + 2));
        assert_eq!(push(0, 1, 3, &[2]), None);
        assert_eq!(push(0, 2, 3, &[2]), None);
        // Neither what went nor what came together takes room any more.
        assert_eq!(push(2, 0, 2, &half), None);
        assert_eq!(push(3, 0, 2, &half), None);
        assert_eq!(push(2, 1, 2, &[2]), Some(half.len() + 1));
        assert_eq!(push(3, 1, 2, &[2]), Some(half.len() + 1));
        // A frame of more bytes than there is room for does not come together.
        for index in 0..4 {
            assert_eq!(push(4, index, 4, &half), None);
        }
    }

    #[test]
    fn cleared_it_keeps_nothing() {
        let half = vec![1; Reassembly::MOST_BYTES / 2];
        let mut reassembly = Reassembly::default();
        for seq in 0..2 {
            assert!(reassembly.push(&message(seq, 0, 2, &half)).is_none());
        }
        reassembly.clear();
        for seq in 0..2 {
            assert!(reassembly.push(&message(seq, 1, 2, &half)).is_none());
        }
        for seq in 0..2 {
            assert!(reassembly.push(&message(seq, 0, 2, &half)).is_some());
        }
    }
}
