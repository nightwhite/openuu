//! The controller's end of the lossless screen stream for one session: the messages of the "screen"
//! channel go in, pictures and what the host is told come out. The app's clock is nanoseconds on
//! one steady clock; the stream counts in instants from the moment the session was made.

use std::time::{Duration, Instant};

use openuu_screen::channel::Reassembly;
use openuu_screen::{ScreenSay, ScreenSide};

/// What a turn asks of the host.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Said {
    /// An older host starts its stream over when it is asked for a keyframe.
    pub keyframe: bool,
    /// Every frame up to this one is here.
    pub ack: Option<u32>,
    /// The frames `first` to `last` are wanted again.
    pub resend: Option<(u32, u32)>,
    /// Nothing can be made of the stream as it is: it has to start over.
    pub restart: bool,
}

/// What a turn did: whether the view took the picture, and what the host is told.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Turn {
    pub gave: bool,
    pub said: Said,
}

pub struct Session {
    side: ScreenSide,
    reassembly: Reassembly,
    origin: Instant,
    first: i64,
}

impl Session {
    /// A session whose clock says `now` nanoseconds at this moment.
    pub fn new(now: i64) -> Self {
        let origin = Instant::now();
        Self {
            side: ScreenSide::new(origin),
            reassembly: Reassembly::default(),
            origin,
            first: now,
        }
    }

    /// The instant the app's clock shows `now` at. A clock that goes back stands still rather than
    /// taking the stream back in time.
    fn at(&self, now: i64) -> Instant {
        let elapsed = now.saturating_sub(self.first).max(0).unsigned_abs();
        self.origin
            .checked_add(Duration::from_nanos(elapsed))
            .unwrap_or(self.origin)
    }

    /// A message of the "screen" channel, as it arrives. True when it was the last piece of a
    /// frame, which is then taken in.
    pub fn message(&mut self, message: &[u8]) -> bool {
        let Some(frame) = self.reassembly.push(message) else {
            return false;
        };
        self.side.frame(frame);
        true
    }

    /// The app showed a video frame. It is newer than every frame of the stream so far.
    pub fn video_shown(&mut self) {
        self.side.video_shown();
    }

    /// One turn. `give` receives the picture as BGRA words with its width and height, and says
    /// whether the view took it. `view_lost`: the view shows nothing of what it was given.
    /// `repairs`: the host sends lost frames again.
    pub fn turn(
        &mut self,
        view_lost: bool,
        repairs: bool,
        now: i64,
        give: impl FnOnce(&[u32], usize, usize) -> bool,
    ) -> Turn {
        let at = self.at(now);
        let turn = self.side.turn(view_lost, repairs, at, give);
        let mut said = Said {
            keyframe: turn.keyframe,
            ..Said::default()
        };
        for say in turn.say {
            match say {
                ScreenSay::Ack { seq } => said.ack = Some(seq),
                ScreenSay::Resend { first, last } => said.resend = Some((first, last)),
                ScreenSay::Restart => said.restart = true,
            }
        }
        Turn {
            gave: turn.gave,
            said,
        }
    }

    /// The picture's width and height in pixels, both 0 before the first frame.
    pub fn picture_size(&self) -> (usize, usize) {
        let (_, width, height) = self.side.picture();
        (width, height)
    }

    /// Seconds until a turn is due even if nothing arrives, 0 when it is due already; `None` when
    /// none is.
    pub fn next_turn(&self, now: i64) -> Option<f64> {
        let at = self.at(now);
        self.side
            .next()
            .map(|due| due.saturating_duration_since(at).as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openuu_screen::channel::{CHUNK, messages};
    use openuu_screen::{Encoder, seq_of};

    const WIDTH: usize = 64;
    const HEIGHT: usize = 48;
    const START: i64 = 7_000_000_000;
    const MILLI: i64 = 1_000_000;

    /// A picture that differs from the one before it by its seed.
    fn picture(seed: u32) -> Vec<u8> {
        let mut state = seed;
        (0..WIDTH * HEIGHT * 4)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect()
    }

    /// The BGRA words the controller must show for `picture(seed)`: alpha is always opaque.
    fn words(seed: u32) -> Vec<u32> {
        picture(seed)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from_le_bytes(*pixel) | 0xFF00_0000)
            .collect()
    }

    /// The frames of consecutive pictures, as the host sends them.
    fn frames(count: u32) -> Vec<Vec<u8>> {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        (1..=count)
            .map(|seed| {
                let encoded = encoder
                    .encode(&picture(seed), WIDTH * 4, usize::MAX)
                    .expect("each picture differs from the last");
                assert!(encoded.complete);
                encoded.data.to_vec()
            })
            .collect()
    }

    /// Hands the messages of a frame over, in the order given, and says how many completed frames.
    fn deliver(session: &mut Session, frame: &[u8], reverse: bool) -> usize {
        let mut pieces = messages(frame, CHUNK);
        if reverse {
            pieces.reverse();
        }
        pieces.iter().filter(|piece| session.message(piece)).count()
    }

    /// A turn whose view takes whatever it is given and keeps a copy of it.
    fn take(session: &mut Session, now: i64) -> (Turn, Option<Vec<u32>>) {
        let mut shown = None;
        let turn = session.turn(false, true, now, |pixels, width, height| {
            assert_eq!((width, height), (WIDTH, HEIGHT));
            shown = Some(pixels.to_vec());
            true
        });
        (turn, shown)
    }

    #[test]
    fn a_picture_comes_out_of_its_messages_whatever_their_order() {
        let frames = frames(2);
        for reverse in [false, true] {
            let mut session = Session::new(START);
            assert_eq!(session.picture_size(), (0, 0));
            let completed = deliver(&mut session, &frames[0], reverse);
            assert_eq!(completed, 1);
            let (turn, shown) = take(&mut session, START);
            assert!(turn.gave);
            assert_eq!(shown, Some(words(1)));
            assert_eq!(session.picture_size(), (WIDTH, HEIGHT));
        }
    }

    #[test]
    fn a_message_that_is_no_piece_of_a_frame_is_not_taken_in() {
        let mut session = Session::new(START);
        assert!(!session.message(&[1, 2, 3]));
        assert!(!session.message(&[]));
        assert_eq!(session.picture_size(), (0, 0));
    }

    #[test]
    fn the_host_is_told_of_what_came_and_the_view_is_given_the_newest_picture() {
        let frames = frames(3);
        let mut session = Session::new(START);
        deliver(&mut session, &frames[0], false);
        let (first, _) = take(&mut session, START + 100 * MILLI);
        assert_eq!(first.said.ack, Some(seq_of(&frames[0]).unwrap()));
        deliver(&mut session, &frames[1], false);
        deliver(&mut session, &frames[2], false);
        let (second, shown) = take(&mut session, START + 200 * MILLI);
        assert!(second.gave);
        assert_eq!(shown, Some(words(3)));
        assert_eq!(second.said.ack, Some(seq_of(&frames[2]).unwrap()));
    }

    #[test]
    fn a_view_that_refuses_the_picture_is_offered_it_again_after_a_moment() {
        let frames = frames(1);
        let mut session = Session::new(START);
        deliver(&mut session, &frames[0], false);
        let turn = session.turn(false, true, START, |_, _, _| false);
        assert!(!turn.gave);
        let mut asked = false;
        let early = session.turn(false, true, START + 79 * MILLI, |_, _, _| {
            asked = true;
            true
        });
        assert!(!early.gave && !asked);
        let (later, shown) = take(&mut session, START + 80 * MILLI);
        assert!(later.gave);
        assert_eq!(shown, Some(words(1)));
    }

    #[test]
    fn the_next_turn_is_told_in_seconds_and_nothing_is_due_before_a_frame() {
        let frames = frames(1);
        let mut session = Session::new(START);
        assert_eq!(session.next_turn(START), None);
        deliver(&mut session, &frames[0], false);
        let due = session
            .next_turn(START)
            .expect("the frame is acknowledged later");
        assert!((due - 0.03).abs() < 1e-6, "due in {due}");
        assert_eq!(session.next_turn(START + 40 * MILLI), Some(0.0));
    }

    #[test]
    fn a_clock_that_goes_back_does_not_take_the_stream_back_in_time() {
        let frames = frames(1);
        let mut session = Session::new(START);
        deliver(&mut session, &frames[0], false);
        let (turn, shown) = take(&mut session, START - 5_000 * MILLI);
        assert!(turn.gave);
        assert_eq!(shown, Some(words(1)));
        assert!(session.next_turn(START - 5_000 * MILLI).is_some());
    }

    #[test]
    fn a_video_frame_shown_makes_an_older_picture_stale() {
        let frames = frames(2);
        let mut session = Session::new(START);
        deliver(&mut session, &frames[0], false);
        session.video_shown();
        // The picture that was made before the video frame is not given again.
        let (turn, shown) = take(&mut session, START);
        assert!(!turn.gave);
        assert_eq!(shown, None);
        deliver(&mut session, &frames[1], false);
        let (newer, shown) = take(&mut session, START + 60 * MILLI);
        assert!(newer.gave);
        assert_eq!(shown, Some(words(2)));
    }
}
