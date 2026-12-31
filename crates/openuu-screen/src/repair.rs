//! A frame lost on the way is sent again, so that the stream goes on from where it was instead of
//! starting over with the whole picture.

use std::collections::VecDeque;

use crate::format::{HEADER, is_refresh};
use crate::{Decoder, Shown};

/// A frame's sequence number.
pub fn seq_of(frame: &[u8]) -> Option<u32> {
    let bytes = frame.get(2..6)?;
    (frame.len() >= HEADER).then(|| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Whether `a` comes after `b`. Sequence numbers wrap.
pub fn after(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < 1 << 31
}

/// The picture size a frame carries.
fn size_of(frame: &[u8]) -> (u16, u16) {
    let side = |at: usize| u16::from_le_bytes([frame[at], frame[at + 1]]);
    (side(6), side(8))
}

/// The sender's side: the frames the receiver has not said it has.
#[derive(Default)]
pub struct Sent {
    frames: VecDeque<Vec<u8>>,
    bytes: usize,
    /// The receiver has every frame up to this one.
    have: Option<u32>,
    /// The last frame that went out.
    newest: Option<u32>,
}

impl Sent {
    /// Most bytes kept. A receiver that wants a frame from before these starts over.
    const MOST: usize = 32 << 20;

    /// A frame that goes out now.
    pub fn keep(&mut self, frame: &[u8]) {
        if is_refresh(frame) {
            // Nothing before it is of use to anyone.
            self.frames.clear();
            self.bytes = 0;
        }
        self.newest = seq_of(frame);
        self.bytes += frame.len();
        self.frames.push_back(frame.to_vec());
        while self.bytes > Self::MOST && self.frames.len() > 1 {
            self.drop_first();
        }
    }

    fn drop_first(&mut self) {
        if let Some(frame) = self.frames.pop_front() {
            self.bytes -= frame.len();
        }
    }

    /// The receiver has every frame up to `seq`.
    pub fn acked(&mut self, seq: u32) {
        if self.newest.is_none_or(|newest| after(seq, newest)) {
            // It never went out: this is of the stream before, which numbered its frames differently.
            return;
        }
        if self.have.is_none_or(|have| after(seq, have)) {
            self.have = Some(seq);
        }
        while self
            .frames
            .front()
            .and_then(|frame| seq_of(frame))
            .is_some_and(|first| !after(first, seq))
        {
            self.drop_first();
        }
    }

    /// The frames `first` to `last` that the receiver still lacks, to send again. `None` when one
    /// of them is no longer kept: the stream then has to start over.
    pub fn again(&self, first: u32, last: u32) -> Option<Vec<&[u8]>> {
        let first = match self.have {
            Some(have) if !after(first, have) => have.wrapping_add(1),
            _ => first,
        };
        if after(first, last) {
            return Some(Vec::new());
        }
        let front = self.frames.front()?;
        let kept = seq_of(front)?;
        // A frame that starts the stream over stands for all that came before it.
        if after(kept, first) && !is_refresh(front) {
            return None;
        }
        let from = if after(kept, first) { kept } else { first };
        Some(
            self.frames
                .iter()
                .filter(|frame| {
                    seq_of(frame).is_some_and(|seq| !after(from, seq) && !after(seq, last))
                })
                .map(Vec::as_slice)
                .collect(),
        )
    }
}

/// What a receiver lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// The frames `first` to `last`.
    Frames { first: u32, last: u32 },
    /// A stream to follow: this one has to start over.
    Stream,
}

/// The receiver's side: decodes the frames in their order, keeps those that come early and says
/// which are missing.
#[derive(Default)]
pub struct Received {
    decoder: Decoder,
    /// Frames that came before one they follow.
    early: Vec<(u32, Vec<u8>)>,
    bytes: usize,
    lost: bool,
    changes: u64,
}

impl Received {
    /// Most frames and bytes kept while one before them is missing.
    pub(crate) const MOST_FRAMES: usize = 1024;
    const MOST_BYTES: usize = 32 << 20;

    /// Takes a frame as it arrives, in any order. Returns the last frame this let the decoder
    /// apply, if any.
    pub fn take(&mut self, frame: Vec<u8>) -> Option<Shown> {
        let Some(seq) = seq_of(&frame) else {
            self.lose();
            return None;
        };
        if is_refresh(&frame) {
            // A copy of a refresh that was applied already: what it started is here.
            if self.decoder.next().is_some_and(|next| {
                (1..=Self::MOST_FRAMES as u32).contains(&next.wrapping_sub(seq))
            }) {
                return None;
            }
            // What follows it stays of use when it belongs to the stream it starts: a stream of its
            // own may number its frames beside those of the one before.
            let size = size_of(&frame);
            self.early.retain(|(early, kept)| {
                after(*early, seq)
                    && early.wrapping_sub(seq) <= Self::MOST_FRAMES as u32 + 1
                    && size_of(kept) == size
            });
            self.bytes = self.early.iter().map(|(_, frame)| frame.len()).sum();
            self.lost = false;
        } else {
            match self.decoder.next() {
                None => {
                    self.lose();
                    return None;
                }
                // Its start never came, so it can neither be applied nor asked for again.
                Some(next) if self.other_stream(&frame, seq, next) => {
                    self.lose();
                    return None;
                }
                Some(next) if after(seq, next) => {
                    self.keep(seq, frame);
                    return None;
                }
                // One the decoder already has, sent again.
                Some(next) if seq != next => return None,
                Some(_) => {}
            }
        }
        let mut shown = self.decode(&frame)?;
        while let Some(next) = self.decoder.next()
            && let Some(at) = self.early.iter().position(|(early, _)| *early == next)
        {
            let (_, frame) = self.early.swap_remove(at);
            self.bytes -= frame.len();
            shown = self.decode(&frame)?;
        }
        Some(shown)
    }

    /// Whether a frame belongs to another stream than the one followed: it is of another size, or
    /// numbered further from the frame that is due than frames are kept or sent again.
    fn other_stream(&self, frame: &[u8], seq: u32, due: u32) -> bool {
        let (_, width, height) = self.decoder.picture();
        let (frame_width, frame_height) = size_of(frame);
        let apart = seq.wrapping_sub(due).min(due.wrapping_sub(seq));
        (usize::from(frame_width), usize::from(frame_height)) != (width, height)
            || apart > Self::MOST_FRAMES as u32
    }

    fn keep(&mut self, seq: u32, frame: Vec<u8>) {
        if self.early.iter().any(|(early, _)| *early == seq) {
            return;
        }
        if self.early.len() >= Self::MOST_FRAMES || self.bytes + frame.len() > Self::MOST_BYTES {
            self.lose();
            return;
        }
        self.bytes += frame.len();
        self.early.push((seq, frame));
    }

    fn decode(&mut self, frame: &[u8]) -> Option<Shown> {
        let shown = self.decoder.decode(frame).ok();
        if shown.is_none() {
            self.lose();
        } else if frame.len() > HEADER {
            self.changes += 1;
        }
        shown
    }

    fn lose(&mut self) {
        self.lost = true;
        self.early.clear();
        self.bytes = 0;
    }

    /// What has to be asked for, if anything.
    pub fn missing(&self) -> Option<Missing> {
        if self.lost {
            return Some(Missing::Stream);
        }
        let next = self.decoder.next()?;
        let ahead = self
            .early
            .iter()
            .map(|(early, _)| early.wrapping_sub(next))
            .min()?;
        Some(Missing::Frames {
            first: next,
            last: next.wrapping_add(ahead - 1),
        })
    }

    /// The picture as BGRA words, with its width and height.
    pub fn picture(&self) -> (&[u32], usize, usize) {
        self.decoder.picture()
    }

    /// How many frames that changed the picture were applied: a frame without a change can let
    /// changed ones through that came before the one they follow.
    pub fn changes(&self) -> u64 {
        self.changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Encoder;

    const WIDTH: usize = 96;
    const HEIGHT: usize = 64;

    /// A picture that differs from the one before in a few rows.
    fn picture(step: u32) -> Vec<u8> {
        (0..WIDTH * HEIGHT)
            .flat_map(|at| {
                let row = (at / WIDTH) as u32;
                let shade = if row / 8 <= step % 8 {
                    step * 37 + row
                } else {
                    0
                };
                [shade as u8, (shade >> 3) as u8, (shade >> 5) as u8, 0xFF]
            })
            .collect()
    }

    /// The frames of `count` pictures in a row, each complete, and the last picture.
    fn stream(encoder: &mut Encoder, from: u32, count: u32) -> Vec<Vec<u8>> {
        (from..from + count)
            .map(|step| {
                let frame = encoder
                    .encode(&picture(step), WIDTH * 4, usize::MAX)
                    .expect("each picture differs from the last");
                assert!(frame.complete);
                frame.data.to_vec()
            })
            .collect()
    }

    fn words(bgra: &[u8]) -> Vec<u32> {
        bgra.as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from_le_bytes(*pixel) | 0xFF00_0000)
            .collect()
    }

    fn renumbered(mut frame: Vec<u8>, seq: u32) -> Vec<u8> {
        frame[2..6].copy_from_slice(&seq.to_le_bytes());
        frame
    }

    #[test]
    fn frames_that_come_out_of_order_are_applied_in_order() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames = stream(&mut encoder, 1, 5);
        let first = seq_of(&frames[0]).unwrap();
        let mut received = Received::default();

        assert_eq!(received.take(frames[0].clone()).map(|s| s.seq), Some(first));
        assert_eq!(received.take(frames[2].clone()), None);
        assert_eq!(received.take(frames[3].clone()), None);
        assert_eq!(
            received.missing(),
            Some(Missing::Frames {
                first: first + 1,
                last: first + 1
            })
        );
        let shown = received.take(frames[1].clone()).unwrap();
        assert_eq!((shown.seq, shown.complete), (first + 3, true));
        assert_eq!(received.missing(), None);
        assert_eq!(
            received.take(frames[4].clone()).map(|s| s.seq),
            Some(first + 4)
        );
        assert_eq!(received.picture().0, words(&picture(5)));
    }

    #[test]
    fn a_lost_frame_is_sent_again_and_the_stream_goes_on() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let (mut sent, mut received) = (Sent::default(), Received::default());
        let frames = stream(&mut encoder, 1, 6);
        for (at, frame) in frames.iter().enumerate() {
            sent.keep(frame);
            // The third and fourth are lost on the way.
            if at != 2 && at != 3 {
                received.take(frame.clone());
            }
        }
        let Some(Missing::Frames { first, last }) = received.missing() else {
            panic!("two frames are missing");
        };
        assert_eq!(last, first + 1);
        let again: Vec<Vec<u8>> = sent
            .again(first, last)
            .expect("they are kept")
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect();
        assert_eq!(again, frames[2..4]);
        let mut shown = None;
        for frame in again {
            shown = received.take(frame).or(shown);
        }
        assert_eq!(shown.map(|s| s.seq), seq_of(&frames[5]));
        assert_eq!(received.missing(), None);
        assert_eq!(received.picture().0, words(&picture(6)));
        // None of this started the stream over.
        assert!(frames[1..].iter().all(|frame| !is_refresh(frame)));
    }

    #[test]
    fn a_frame_that_arrives_twice_changes_nothing() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames = stream(&mut encoder, 1, 3);
        let mut received = Received::default();
        for frame in &frames {
            received.take(frame.clone());
        }
        assert_eq!(received.take(frames[1].clone()), None);
        assert_eq!(received.missing(), None);
        assert_eq!(received.picture().0, words(&picture(3)));
    }

    #[test]
    fn what_the_receiver_has_is_not_sent_again() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let mut sent = Sent::default();
        let frames = stream(&mut encoder, 1, 4);
        for frame in &frames {
            sent.keep(frame);
        }
        let first = seq_of(&frames[0]).unwrap();
        sent.acked(first + 1);
        assert_eq!(sent.frames.len(), 2);
        // The request was on its way while the frames arrived after all.
        assert_eq!(sent.again(first, first + 1), Some(Vec::new()));
        assert_eq!(
            sent.again(first, first + 2),
            Some(vec![frames[2].as_slice()])
        );
        // An answer that comes late does not bring back what a later one let go.
        sent.acked(first);
        assert_eq!(sent.again(first, first + 1), Some(Vec::new()));
    }

    /// The stream starts anew when the screen changes its size, with numbers of its own. What the receiver still says
    /// of the one before must not let go of what it lacks of this one.
    #[test]
    fn what_the_receiver_says_of_another_stream_lets_go_of_nothing() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let mut sent = Sent::default();
        // Nothing went out yet.
        sent.acked(3);
        let frames = stream(&mut encoder, 1, 3);
        for frame in &frames {
            sent.keep(frame);
        }
        let first = seq_of(&frames[0]).unwrap();
        sent.acked(first + 1000);
        assert_eq!(
            sent.again(first + 1, first + 1),
            Some(vec![frames[1].as_slice()])
        );
        sent.acked(first + 2);
        assert_eq!(sent.again(first + 1, first + 2), Some(Vec::new()));
    }

    #[test]
    fn a_frame_that_is_no_longer_kept_makes_the_stream_start_over() {
        let mut sent = Sent::default();
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames = stream(&mut encoder, 1, 3);
        let first = seq_of(&frames[0]).unwrap();
        // More than is kept, after the first frame.
        let large = vec![0u8; Sent::MOST / 2 + 1];
        sent.keep(&frames[0]);
        for seq in 1..=2 {
            let mut frame = renumbered(frames[1].clone(), first + seq);
            frame.extend_from_slice(&large);
            sent.keep(&frame);
        }
        assert_eq!(sent.again(first + 1, first + 2), None);
        // Nothing was ever sent: there is no stream to go on with.
        assert_eq!(Sent::default().again(7, 7), None);
    }

    #[test]
    fn a_stream_that_starts_over_ends_the_wait_for_what_came_before() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let (mut sent, mut received) = (Sent::default(), Received::default());
        let mut frames = stream(&mut encoder, 1, 3);
        encoder.reset();
        frames.extend(stream(&mut encoder, 4, 2));
        for frame in &frames {
            sent.keep(frame);
        }
        // The second frame, the third and the one that starts over are lost.
        received.take(frames[0].clone());
        received.take(frames[4].clone());
        let Some(Missing::Frames { first, last }) = received.missing() else {
            panic!("frames are missing");
        };
        let again: Vec<Vec<u8>> = sent
            .again(first, last)
            .expect("the frame that starts over stands for the others")
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect();
        assert_eq!(again, frames[3..4]);
        let shown = received.take(again[0].clone()).unwrap();
        assert_eq!(Some(shown.seq), seq_of(&frames[4]));
        assert_eq!(received.missing(), None);
        assert_eq!(received.picture().0, words(&picture(5)));
    }

    #[test]
    fn a_frame_with_no_stream_to_follow_asks_for_a_new_one() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames = stream(&mut encoder, 1, 2);
        let mut received = Received::default();
        assert_eq!(received.missing(), None);
        assert_eq!(received.take(frames[1].clone()), None);
        assert_eq!(received.missing(), Some(Missing::Stream));
        // The stream that starts over is taken.
        assert!(received.take(frames[0].clone()).is_some());
        assert_eq!(received.missing(), None);
    }

    #[test]
    fn a_frame_that_cannot_be_read_asks_for_a_new_stream() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames = stream(&mut encoder, 1, 2);
        let mut received = Received::default();
        received.take(frames[0].clone());
        let mut broken = frames[1].clone();
        let end = broken.len() - 1;
        broken.truncate(end);
        broken.extend_from_slice(&[0xFF; 9]);
        assert_eq!(received.take(broken), None);
        assert_eq!(received.missing(), Some(Missing::Stream));
        assert_eq!(received.take(vec![1, 2, 3]), None);
        assert_eq!(received.missing(), Some(Missing::Stream));
    }

    #[test]
    fn numbers_that_wrap_keep_their_order() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames: Vec<Vec<u8>> = stream(&mut encoder, 1, 4)
            .into_iter()
            .zip([u32::MAX - 1, u32::MAX, 0, 1])
            .map(|(frame, seq)| renumbered(frame, seq))
            .collect();
        let (mut sent, mut received) = (Sent::default(), Received::default());
        for frame in &frames {
            sent.keep(frame);
        }
        received.take(frames[0].clone());
        received.take(frames[3].clone());
        assert_eq!(
            received.missing(),
            Some(Missing::Frames {
                first: u32::MAX,
                last: 0
            })
        );
        let again = sent.again(u32::MAX, 0).unwrap();
        assert_eq!(again, [frames[1].as_slice(), frames[2].as_slice()]);
        sent.acked(0);
        assert_eq!(sent.again(u32::MAX, 1), Some(vec![frames[3].as_slice()]));
        for frame in [frames[2].clone(), frames[1].clone()] {
            received.take(frame);
        }
        assert_eq!(received.missing(), None);
        assert_eq!(received.picture().0, words(&picture(4)));
    }

    #[test]
    fn a_receiver_that_keeps_too_much_asks_for_a_new_stream() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames = stream(&mut encoder, 1, 2);
        let first = seq_of(&frames[0]).unwrap();
        let mut received = Received::default();
        received.take(frames[0].clone());
        for ahead in 2..=Received::MOST_FRAMES as u32 + 2 {
            received.take(renumbered(frames[1].clone(), first + ahead));
        }
        assert_eq!(received.missing(), Some(Missing::Stream));
    }

    /// A host that starts another stream, as it does for a screen of another size, numbers it
    /// anew. When the frame that starts it is lost, what follows can neither be applied nor
    /// asked for again.
    #[test]
    fn frames_of_a_stream_whose_start_never_came_ask_for_a_new_one() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames = stream(&mut encoder, 1, 3);
        let due = seq_of(&frames[2]).unwrap().wrapping_add(1);
        let far = Received::MOST_FRAMES as u32 + 1;
        let mut other_size = renumbered(frames[2].clone(), due.wrapping_add(1));
        other_size[6..8].copy_from_slice(&(WIDTH as u16 + 16).to_le_bytes());
        for stray in [
            renumbered(frames[2].clone(), due.wrapping_sub(far)),
            renumbered(frames[2].clone(), due.wrapping_add(far)),
            other_size,
        ] {
            let mut received = Received::default();
            for frame in &frames {
                received.take(frame.clone());
            }
            assert_eq!(received.take(stray), None);
            assert_eq!(received.missing(), Some(Missing::Stream));
            // The picture stays until the new stream comes.
            assert_eq!(received.picture().0, words(&picture(3)));
        }
    }

    #[test]
    fn frames_near_the_one_that_is_due_belong_to_the_stream() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let frames = stream(&mut encoder, 1, 3);
        let due = seq_of(&frames[2]).unwrap().wrapping_add(1);
        let near = Received::MOST_FRAMES as u32;
        let mut received = Received::default();
        for frame in &frames {
            received.take(frame.clone());
        }
        // One sent again that long ago, and one that many ahead.
        assert_eq!(
            received.take(renumbered(frames[2].clone(), due.wrapping_sub(near))),
            None
        );
        assert_eq!(received.missing(), None);
        assert_eq!(
            received.take(renumbered(frames[2].clone(), due.wrapping_add(near))),
            None
        );
        assert_eq!(
            received.missing(),
            Some(Missing::Frames {
                first: due,
                last: due.wrapping_add(near - 1)
            })
        );
    }

    #[test]
    fn changes_are_counted_as_they_are_applied() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let mut frames = stream(&mut encoder, 1, 2);
        frames.push(encoder.heartbeat().expect("a stream runs").data.to_vec());
        let mut received = Received::default();
        received.take(frames[0].clone());
        assert_eq!(received.changes(), 1);
        // The frame without a change comes before the change it follows.
        assert_eq!(received.take(frames[2].clone()), None);
        assert_eq!(received.changes(), 1);
        let shown = received.take(frames[1].clone()).unwrap();
        assert_eq!(Some(shown.seq), seq_of(&frames[2]));
        assert_eq!(received.changes(), 2);
        let unchanged = encoder.heartbeat().expect("a stream runs").data.to_vec();
        assert!(received.take(unchanged).is_some());
        assert_eq!(received.changes(), 2);
    }

    /// A stream that starts at a number of its own is beside the one before, and a frame of the
    /// old stream that came late is not part of it.
    #[test]
    fn a_refresh_forgets_frames_of_the_stream_before() {
        let mut old = Encoder::new(WIDTH, HEIGHT);
        let old_frames = stream(&mut old, 1, 4);
        let mut received = Received::default();
        assert!(received.take(old_frames[0].clone()).is_some());
        assert!(received.take(old_frames[1].clone()).is_some());
        // The fourth frame of the old stream comes late.
        assert_eq!(received.take(old_frames[3].clone()), None);
        // A new stream starts far behind the old one, as a new encoder's numbers can.
        let mut fresh = Encoder::new(WIDTH, HEIGHT);
        let fresh_frames = stream(&mut fresh, 1, 2);
        let start = seq_of(&old_frames[1]).unwrap().wrapping_sub(5000);
        let refresh = renumbered(fresh_frames[0].clone(), start);
        let next = renumbered(fresh_frames[1].clone(), start + 1);
        assert!(received.take(refresh).is_some());
        assert_eq!(received.missing(), None);
        assert!(received.take(next).is_some());
        assert_eq!(received.picture().0, words(&picture(2)));
    }

    /// A refresh asked for again before its first copy was answered arrives twice. The copy is not
    /// applied: it would put the picture it started back.
    #[test]
    fn a_refresh_that_arrives_twice_is_applied_once() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let mut received = Received::default();
        assert!(
            received
                .take(stream(&mut encoder, 1, 1)[0].clone())
                .is_some()
        );
        encoder.reset();
        let refresh = stream(&mut encoder, 2, 1)[0].clone();
        let after = stream(&mut encoder, 3, 1)[0].clone();
        assert!(is_refresh(&refresh));
        assert!(received.take(refresh.clone()).is_some());
        assert!(received.take(after).is_some());
        assert_eq!(received.picture().0, words(&picture(3)));
        // The copy came after the frames it asked for were here.
        assert_eq!(received.take(refresh), None);
        assert_eq!(received.missing(), None);
        assert_eq!(received.picture().0, words(&picture(3)));
    }

    /// Whatever is lost and in whatever order the rest arrives, asking again ends with the
    /// sender's picture, and the stream never starts over.
    #[test]
    fn any_loss_is_repaired_by_asking_again() {
        let mut seed = 0x2545_F491u32;
        let mut random = move |limit: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % limit
        };
        for round in 0..40 {
            let mut encoder = Encoder::new(WIDTH, HEIGHT);
            let (mut sent, mut received) = (Sent::default(), Received::default());
            let frames = stream(&mut encoder, round, 24);
            let mut on_way = Vec::new();
            for (at, frame) in frames.iter().enumerate() {
                sent.keep(frame);
                // The first frame starts the stream and the last shows that others are missing.
                if at == 0 || at == frames.len() - 1 || random(3) != 0 {
                    on_way.push(frame.clone());
                }
            }
            // Later frames overtake earlier ones.
            for at in 1..on_way.len() - 1 {
                if random(4) == 0 {
                    on_way.swap(at, at + 1);
                }
            }
            let mut acked = None;
            for frame in on_way {
                acked = received.take(frame).map(|shown| shown.seq).or(acked);
            }
            let mut asked = 0;
            while let Some(missing) = received.missing() {
                let Missing::Frames { first, last } = missing else {
                    panic!("round {round}: the stream was given up");
                };
                if let Some(seq) = acked {
                    sent.acked(seq);
                }
                let again: Vec<Vec<u8>> = sent
                    .again(first, last)
                    .expect("frames not acknowledged are kept")
                    .into_iter()
                    .map(<[u8]>::to_vec)
                    .collect();
                assert!(!again.is_empty(), "round {round}: nothing to send again");
                for frame in again {
                    // One in three of these is lost too.
                    if random(3) != 0 {
                        acked = received.take(frame).map(|shown| shown.seq).or(acked);
                    }
                }
                asked += 1;
                assert!(asked < 1000, "round {round}: asking again never ends");
            }
            assert_eq!(acked, seq_of(&frames[23]), "round {round}");
            assert_eq!(
                received.picture().0,
                words(&picture(round + 23)),
                "round {round}"
            );
        }
    }
}
