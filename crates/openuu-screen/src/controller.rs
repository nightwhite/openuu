//! The controller's end of the lossless screen stream: which picture its view is given, and what the
//! host is told of the frames that came and of those that did not.

use std::time::{Duration, Instant};

pub use crate::repair::after as later;
use crate::{Missing, Received, Shown, is_refresh, seq_of};

/// The host paces the screen stream by what arrives; more often than this would only add traffic.
pub const SCREEN_ACK_EVERY: Duration = Duration::from_millis(30);
/// Lost frames of it are asked for this often and this many times, before it has to start over.
pub const RESEND_EVERY: Duration = Duration::from_millis(250);
pub const RESEND_TRIES: u32 = 4;
/// Each new start costs a whole picture.
pub const RESTART_EVERY: Duration = Duration::from_secs(1);
/// An older host does not send frames again. It starts over on a keyframe request.
pub const OLDER_HOST_EVERY: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
struct AskedFrames {
    first: u32,
    last: u32,
    times: u32,
    again: Instant,
}

/// What the host was asked for because the lossless stream lacks it.
#[derive(Default)]
struct ScreenRequests {
    frames: Option<AskedFrames>,
    restarted: Option<Instant>,
    /// When something is due even if nothing arrives.
    next: Option<Instant>,
}

impl ScreenRequests {
    /// What to ask for now, `Missing::Stream` for a new start. `repairs`: the host sends lost
    /// frames again.
    fn due(&mut self, missing: Option<Missing>, repairs: bool, now: Instant) -> Option<Missing> {
        let Some(missing) = missing else {
            (self.frames, self.next) = (None, None);
            return None;
        };
        if repairs && let Missing::Frames { first, last } = missing {
            let mut asked = match self.frames {
                // The first of them came, so the rest is on its way.
                Some(asked) if asked.last == last && asked.first != first => AskedFrames {
                    first,
                    last,
                    times: 1,
                    again: now + RESEND_EVERY,
                },
                Some(asked) if asked.last == last => asked,
                _ => AskedFrames {
                    first,
                    last,
                    times: 0,
                    again: now,
                },
            };
            let due = now >= asked.again;
            if due {
                asked.times += 1;
                asked.again = now + RESEND_EVERY;
            }
            self.frames = Some(asked);
            if asked.times <= RESEND_TRIES {
                self.next = Some(asked.again);
                return due.then_some(missing);
            }
        }
        let every = if repairs {
            RESTART_EVERY
        } else {
            OLDER_HOST_EVERY
        };
        let due = self.restarted.is_none_or(|at| now >= at + every);
        if due {
            self.restarted = Some(now);
        }
        self.next = self.restarted.map(|at| at + every);
        due.then_some(Missing::Stream)
    }
}

/// A view that did not take a picture is offered it again this much later.
pub const OFFER_AGAIN: Duration = Duration::from_millis(80);

/// Which picture of the lossless stream the view is given: a whole one whose last frame came
/// after the newest video frame shown, once for every change.
#[derive(Default)]
struct ScreenShown {
    /// The newest frame of the stream that arrived, applied or not.
    newest: Option<u32>,
    /// `newest` when the last video frame was shown. Frames up to it are older than that video,
    /// also when they are sent again later. An older one that comes late with none after it there
    /// yet counts as newer: the host does not say which frame it had sent before the video.
    before_video: Option<u32>,
    /// The frame the picture is whole as of.
    whole: Option<u32>,
    /// The count of changes the view was given.
    given: Option<u64>,
    /// When a picture the view did not take is offered again.
    again: Option<Instant>,
}

impl ScreenShown {
    fn arrived(&mut self, seq: u32) {
        if self.newest.is_none_or(|newest| later(seq, newest)) {
            self.newest = Some(seq);
        }
    }

    fn applied(&mut self, shown: Shown) {
        self.whole = shown.complete.then_some(shown.seq);
    }

    fn video_shown(&mut self) {
        self.before_video = self.newest;
        // The view shows video now; the picture is given it again when the stream has one.
        self.given = None;
    }

    /// A frame that starts the stream over was applied, and the picture is given again. Sent again,
    /// it comes after frames that follow it, and these stay the newest. A new encoder numbers its
    /// frames anew: they count from this one, and what video showed before is older.
    fn restarted(&mut self, seq: u32) {
        let numbered_anew = self
            .newest
            .is_none_or(|newest| newest.wrapping_sub(seq) > Received::MOST_FRAMES as u32);
        if numbered_anew {
            self.newest = Some(seq);
            self.before_video = None;
        }
        self.given = None;
        self.again = None;
    }

    /// The stream has to start over: what there is of its picture is not to be shown again.
    fn stream_lost(&mut self) {
        self.whole = None;
    }

    /// The view shows nothing of what it was given.
    fn view_lost(&mut self) {
        self.given = None;
    }

    /// Whether the view is to be given the picture, which `changes` frames have changed so far.
    fn owed(&self, changes: u64) -> bool {
        self.given != Some(changes)
            && self
                .whole
                .is_some_and(|seq| self.before_video.is_none_or(|video| later(seq, video)))
    }

    fn due(&self, changes: u64, now: Instant) -> bool {
        self.owed(changes) && self.again.is_none_or(|at| now >= at)
    }

    /// The view was offered the picture and took it or not.
    fn offered(&mut self, changes: u64, taken: bool, now: Instant) {
        (self.given, self.again) = if taken {
            (Some(changes), None)
        } else {
            (self.given, Some(now + OFFER_AGAIN))
        };
    }

    /// When the picture is offered again even if nothing arrives.
    fn next(&self, changes: u64) -> Option<Instant> {
        self.again.filter(|_| self.owed(changes))
    }
}

/// What the host is told of the lossless screen stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenSay {
    /// Every frame up to this one is here.
    Ack { seq: u32 },
    /// The frames `first` to `last` are wanted again.
    Resend { first: u32, last: u32 },
    /// Nothing can be made of the stream as it is: it has to start over.
    Restart,
}

/// What the lossless stream wants done after the events of one turn.
#[derive(Default)]
pub struct ScreenTurn {
    /// The view took the picture now.
    pub gave: bool,
    /// What the host is told.
    pub say: Vec<ScreenSay>,
    /// An older host starts its stream over when it is asked for a keyframe.
    pub keyframe: bool,
}

/// The lossless screen stream on this end: its picture, what the view was given of it and what
/// the host is told.
pub struct ScreenSide {
    received: Received,
    shown: ScreenShown,
    requests: ScreenRequests,
    /// The newest frame applied that the host has not been told of.
    unacked: Option<u32>,
    acked: Instant,
}

impl ScreenSide {
    pub fn new(now: Instant) -> Self {
        Self {
            received: Received::default(),
            shown: ScreenShown::default(),
            requests: ScreenRequests::default(),
            unacked: None,
            acked: now,
        }
    }

    /// A frame of the stream, as it arrives.
    pub fn frame(&mut self, frame: Vec<u8>) {
        let restart = is_refresh(&frame).then(|| seq_of(&frame)).flatten();
        if let Some(seq) = seq_of(&frame) {
            self.shown.arrived(seq);
        }
        if let Some(applied) = self.received.take(frame) {
            if let Some(seq) = restart {
                self.shown.restarted(seq);
            }
            self.unacked = Some(applied.seq);
            self.shown.applied(applied);
        }
    }

    /// The view was given a video frame. It is newer than every frame of the stream so far.
    pub fn video_shown(&mut self) {
        self.shown.video_shown();
    }

    /// When something is due even if nothing arrives.
    pub fn next(&self) -> Option<Instant> {
        let ack = self.unacked.map(|_| self.acked + SCREEN_ACK_EVERY);
        let offer = self.shown.next(self.received.changes());
        [ack, self.requests.next, offer].into_iter().flatten().min()
    }

    /// The picture as BGRA words, with its width and height.
    pub fn picture(&self) -> (&[u32], usize, usize) {
        self.received.picture()
    }

    /// How many frames have changed the picture.
    pub fn changes(&self) -> u64 {
        self.received.changes()
    }

    /// `view_lost`: the view shows nothing of what it was given. `repairs`: the host sends lost
    /// frames again. `give` hands the view a picture and says whether it took it.
    pub fn turn(
        &mut self,
        view_lost: bool,
        repairs: bool,
        now: Instant,
        give: impl FnOnce(&[u32], usize, usize) -> bool,
    ) -> ScreenTurn {
        let missing = self.received.missing();
        if missing == Some(Missing::Stream) {
            self.shown.stream_lost();
        }
        if view_lost {
            self.shown.view_lost();
        }
        let mut turn = ScreenTurn::default();
        // The picture is kept here, so a view that lost it is simply given it again.
        let changes = self.received.changes();
        if self.shown.due(changes, now) {
            let (pixels, width, height) = self.received.picture();
            turn.gave = give(pixels, width, height);
            self.shown.offered(changes, turn.gave, now);
        }
        match self.requests.due(missing, repairs, now) {
            Some(Missing::Frames { first, last }) => {
                turn.say.push(ScreenSay::Resend { first, last });
            }
            Some(Missing::Stream) if repairs => turn.say.push(ScreenSay::Restart),
            Some(Missing::Stream) => turn.keyframe = true,
            None => {}
        }
        if let Some(seq) = self.unacked
            && now >= self.acked + SCREEN_ACK_EVERY
        {
            turn.say.push(ScreenSay::Ack { seq });
            (self.unacked, self.acked) = (None, now);
        }
        turn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is asked for in the first `ms` while nothing arrives, and when.
    fn asked_for(missing: Missing, repairs: bool, ms: u128) -> Vec<(u128, Missing)> {
        let start = Instant::now();
        let (mut now, mut asked) = (start, Vec::new());
        let mut requests = ScreenRequests::default();
        while (now - start).as_millis() < ms {
            let due = requests.due(Some(missing), repairs, now);
            asked.extend(due.map(|due| ((now - start).as_millis(), due)));
            let next = requests.next.expect("it is still missing");
            assert!(next > now, "the loop spins");
            now = next;
        }
        assert_eq!(requests.due(None, repairs, now), None);
        assert_eq!(requests.next, None);
        asked
    }

    #[test]
    fn controller_asks_for_lost_screen_frames_until_only_a_new_start_can_help() {
        let lost = Missing::Frames { first: 7, last: 9 };
        let start_over = Missing::Stream;
        assert_eq!(
            asked_for(lost, true, 3000),
            [
                (0, lost),
                (250, lost),
                (500, lost),
                (750, lost),
                (1000, start_over),
                (2000, start_over),
            ]
        );
        assert_eq!(
            asked_for(start_over, true, 2000),
            [(0, start_over), (1000, start_over)]
        );
        // An older host knows only one answer.
        for missing in [lost, start_over] {
            assert_eq!(
                asked_for(missing, false, 1500),
                [(0, start_over), (500, start_over), (1000, start_over)]
            );
        }
    }

    #[test]
    fn controller_lets_the_frames_it_asked_for_arrive() {
        let start = Instant::now();
        let mut requests = ScreenRequests::default();
        let mut asks = |first, last, ms| {
            let missing = Missing::Frames { first, last };
            let due = requests.due(Some(missing), true, start + Duration::from_millis(ms));
            assert!(due.is_none() || due == Some(missing));
            due.is_some()
        };
        assert!(asks(7, 12, 0));
        // They come one by one, and the last one is late.
        for (first, ms) in [(8, 100), (9, 200), (10, 300), (11, 400), (12, 500)] {
            assert!(!asks(first, 12, ms), "asked for frame {first} once more");
        }
        assert!(!asks(12, 12, 749));
        assert!(asks(12, 12, 750));
        // Another gap has not been asked for yet.
        assert!(asks(20, 22, 760));
        // Frame 22 came, so 20 and 21 were lost again.
        assert!(asks(20, 21, 770));
    }

    fn whole(seq: u32) -> Shown {
        let complete = true;
        Shown { seq, complete }
    }

    #[test]
    fn controller_gives_the_view_each_whole_screen_picture_once() {
        let now = Instant::now();
        let mut shown = ScreenShown::default();
        assert!(!shown.due(0, now));
        // A part of a picture is not shown.
        shown.arrived(5);
        let complete = false;
        shown.applied(Shown { seq: 5, complete });
        assert!(!shown.due(1, now));
        shown.arrived(6);
        shown.applied(whole(6));
        assert!(shown.due(2, now));
        shown.offered(2, true, now);
        // A frame that says nothing changed.
        shown.arrived(7);
        shown.applied(whole(7));
        assert!(!shown.due(2, now));
        assert_eq!(shown.next(2), None);
        // One of them let a changed frame through that had come before the frame it follows.
        shown.arrived(9);
        shown.arrived(8);
        shown.applied(whole(9));
        assert!(shown.due(3, now));
    }

    #[test]
    fn controller_keeps_video_that_is_newer_than_a_screen_picture() {
        let now = Instant::now();
        let mut shown = ScreenShown::default();
        // A session starts with video, and the first lossless picture follows it.
        shown.video_shown();
        shown.arrived(6);
        shown.applied(whole(6));
        assert!(shown.due(1, now));
        shown.offered(1, true, now);
        // Frame 7 is lost, 8 and 9 come, and then the page changes and goes as video.
        shown.arrived(8);
        shown.arrived(9);
        shown.video_shown();
        // Sent again, frame 7 makes the picture whole as it was before that video.
        shown.arrived(7);
        shown.applied(whole(9));
        assert!(!shown.due(4, now));
        // What was sent after the video shows the page as it is now.
        shown.arrived(10);
        shown.applied(whole(10));
        assert!(shown.due(5, now));

        // Numbers wrap.
        let mut shown = ScreenShown::default();
        shown.arrived(u32::MAX);
        shown.video_shown();
        shown.arrived(0);
        shown.applied(whole(0));
        assert!(shown.due(1, now));
    }

    #[test]
    fn controller_keeps_video_over_a_picture_whose_start_was_sent_again() {
        let now = Instant::now();
        let (width, height) = (32, 16);
        let mut encoder = crate::Encoder::new(width, height);
        let mut frame = |shade: u8, start_over: bool| {
            if start_over {
                encoder.reset();
            }
            let picture = vec![shade; width * height * 4];
            let frame = encoder.encode(&picture, width * 4, usize::MAX).unwrap();
            frame.data.to_vec()
        };
        let mut side = ScreenSide::new(now);
        let gives = |side: &mut ScreenSide, ms| {
            side.turn(false, true, now + Duration::from_millis(ms), |_, _, _| true)
                .gave
        };
        side.frame(frame(10, false));
        assert!(gives(&mut side, 0));
        // The frame that starts the stream over is lost, and the two after it wait for it.
        let start = frame(20, true);
        side.frame(frame(30, false));
        side.frame(frame(40, false));
        side.frame(start);
        assert!(gives(&mut side, 100));
        // The page moves and goes as video from here on: nothing older covers it.
        for ms in [200, 300, 400] {
            side.video_shown();
            assert!(!gives(&mut side, ms), "an old picture covers the video");
        }
        side.frame(frame(50, false));
        assert!(gives(&mut side, 500));
    }

    /// Nothing here says that such a frame is older than the video: the picture shows until the next
    /// video frame.
    #[test]
    fn controller_takes_a_late_frame_with_nothing_after_it_for_newer_than_the_video() {
        let now = Instant::now();
        let mut shown = ScreenShown::default();
        shown.arrived(6);
        shown.applied(whole(6));
        shown.offered(1, true, now);
        shown.video_shown();
        shown.arrived(7);
        shown.applied(whole(7));
        assert!(shown.due(2, now));
        shown.offered(2, true, now);
        shown.video_shown();
        assert!(!shown.due(2, now));
    }

    #[test]
    fn controller_gives_a_view_that_lost_the_screen_picture_the_same_one_again() {
        let now = Instant::now();
        let mut shown = ScreenShown::default();
        shown.arrived(6);
        shown.applied(whole(6));
        shown.offered(1, true, now);
        assert!(!shown.due(1, now));
        shown.view_lost();
        assert!(shown.due(1, now));
        // A view that is not there is offered it again a little later, and not with every packet.
        shown.offered(1, false, now);
        assert!(!shown.due(1, now));
        assert_eq!(shown.next(1), Some(now + OFFER_AGAIN));
        assert!(shown.due(1, now + OFFER_AGAIN));
        shown.offered(1, true, now + OFFER_AGAIN);
        assert_eq!(shown.next(1), None);
        // Once video is newer, it is video that the view has to get again, and nothing is left
        // to wake up for.
        shown.video_shown();
        shown.view_lost();
        assert!(!shown.due(1, now));
        shown.again = Some(now);
        assert_eq!(shown.next(1), None);

        // Nothing is shown of a stream that has to start over.
        let mut shown = ScreenShown::default();
        shown.arrived(6);
        shown.applied(whole(6));
        shown.stream_lost();
        assert!(!shown.due(1, now));
    }

    #[test]
    fn controller_reads_the_screen_picture_and_how_often_it_changed() {
        let (width, height) = (32, 16);
        let mut encoder = crate::Encoder::new(width, height);
        let mut side = ScreenSide::new(Instant::now());
        assert_eq!((side.picture(), side.changes()), ((&[][..], 0, 0), 0));
        for (changes, shade) in [(1, 40), (2, 80)] {
            let picture = vec![shade; width * height * 4];
            let frame = encoder.encode(&picture, width * 4, usize::MAX).unwrap();
            side.frame(frame.data.to_vec());
            let word = u32::from_le_bytes([shade, shade, shade, 0xFF]);
            let pixels = vec![word; width * height];
            assert_eq!(side.picture(), (&pixels[..], width, height));
            assert_eq!(side.changes(), changes);
        }
        // A frame that says nothing changed.
        side.frame(encoder.heartbeat().unwrap().data.to_vec());
        assert_eq!(side.changes(), 2);
    }
}
