//! The controller's end for an app that is not written in Rust. It uses each handle from one queue
//! only, and tells the time in seconds on any one steady clock.
//!
//! The functions return `FAILED` for arguments that cannot be used and for a failure inside.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use crate::channel::Reassembly;
use crate::ffi::FAILED;
use crate::{ScreenSay, ScreenSide, ScreenTurn};

pub struct OpenuuScreenSide {
    side: ScreenSide,
    reassembly: Reassembly,
    /// When the app's clock said `first`.
    origin: Instant,
    first: f64,
}

impl OpenuuScreenSide {
    /// When the app's clock says `now`. One that says no number is taken to stand at the start.
    fn at(&self, now: f64) -> Instant {
        if !now.is_finite() {
            return self.origin;
        }
        // Thirty years at most, which an instant can take.
        self.origin + Duration::from_secs_f64((now - self.first).clamp(0.0, 1e9))
    }
}

/// What a turn wants done. `gave`, `keyframe`, `ack`, `resend` and `restart` are 1 for yes.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OpenuuScreenAction {
    /// The view is to show the picture now.
    pub gave: u8,
    /// An older host starts its stream over when it is asked for a keyframe.
    pub keyframe: u8,
    /// The host is told that every frame up to `ack_seq` is here.
    pub ack: u8,
    /// The host is asked for the frames `resend_first` to `resend_last` again.
    pub resend: u8,
    /// The host is asked to start the stream over.
    pub restart: u8,
    pub ack_seq: u32,
    pub resend_first: u32,
    pub resend_last: u32,
}

impl From<ScreenTurn> for OpenuuScreenAction {
    fn from(turn: ScreenTurn) -> Self {
        let mut action = Self {
            gave: turn.gave.into(),
            keyframe: turn.keyframe.into(),
            ..Self::default()
        };
        for say in turn.say {
            match say {
                ScreenSay::Ack { seq } => (action.ack, action.ack_seq) = (1, seq),
                ScreenSay::Resend { first, last } => {
                    action.resend = 1;
                    (action.resend_first, action.resend_last) = (first, last);
                }
                ScreenSay::Restart => action.restart = 1,
            }
        }
        action
    }
}

/// What `run` makes of the handle, or `failed` for a null one and for a failure inside.
///
/// # Safety
/// `side` is null, or live and used by no one else meanwhile.
unsafe fn with<T>(
    side: *mut OpenuuScreenSide,
    failed: T,
    run: impl FnOnce(&mut OpenuuScreenSide) -> T,
) -> T {
    // SAFETY: the caller keeps the handle live and its own.
    match unsafe { side.as_mut() } {
        Some(side) => catch_unwind(AssertUnwindSafe(|| run(side))).unwrap_or(failed),
        None => failed,
    }
}

/// The app's bytes. `None` when there cannot be that many at `data`.
///
/// # Safety
/// `data` is null or has `length` bytes, which are readable for as long as the slice is used.
unsafe fn bytes<'a>(data: *const u8, length: usize) -> Option<&'a [u8]> {
    if length == 0 {
        return Some(&[]);
    }
    if data.is_null() || isize::try_from(length).is_err() {
        return None;
    }
    // SAFETY: the caller has that many bytes there, and a slice can hold them.
    Some(unsafe { std::slice::from_raw_parts(data, length) })
}

/// A new controller's end of the stream, or null for a failure inside.
#[unsafe(no_mangle)]
pub extern "C" fn openuu_screen_side_new(now: f64) -> *mut OpenuuScreenSide {
    catch_unwind(|| {
        let origin = Instant::now();
        Box::into_raw(Box::new(OpenuuScreenSide {
            side: ScreenSide::new(origin),
            reassembly: Reassembly::default(),
            origin,
            first: if now.is_finite() { now } else { 0.0 },
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// `side` is null or from `openuu_screen_side_new`, and not used after.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_side_free(side: *mut OpenuuScreenSide) {
    if side.is_null() {
        return;
    }
    // SAFETY: the caller owns it and drops it once.
    let side = unsafe { Box::from_raw(side) };
    let _ = catch_unwind(AssertUnwindSafe(|| drop(side)));
}

/// A message from the "screen" data channel, as it arrives. Returns 1 when it was the last piece
/// of a frame, which is then taken in, and 0 when it was not.
///
/// # Safety
/// `side` is live and used by no one else meanwhile; `data` has `length` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_side_message(
    side: *mut OpenuuScreenSide,
    data: *const u8,
    length: usize,
) -> i32 {
    // SAFETY: the caller's bytes are readable for this call.
    let Some(message) = (unsafe { bytes(data, length) }) else {
        return FAILED;
    };
    let run = |it: &mut OpenuuScreenSide| {
        let Some(frame) = it.reassembly.push(message) else {
            return 0;
        };
        it.side.frame(frame);
        1
    };
    // SAFETY: the caller keeps the handle live and its own.
    unsafe { with(side, FAILED, run) }
}

/// A whole frame of the stream, as it arrives. Returns 1 when it was taken in, and 0 when there is
/// nothing of it.
///
/// # Safety
/// As for `openuu_screen_side_message`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_side_frame(
    side: *mut OpenuuScreenSide,
    data: *const u8,
    length: usize,
) -> i32 {
    // SAFETY: the caller's bytes are readable for this call.
    let Some(frame) = (unsafe { bytes(data, length) }) else {
        return FAILED;
    };
    let run = |it: &mut OpenuuScreenSide| {
        if frame.is_empty() {
            return 0;
        }
        it.side.frame(frame.to_vec());
        1
    };
    // SAFETY: the caller keeps the handle live and its own.
    unsafe { with(side, FAILED, run) }
}

/// The view was given a video frame. It is newer than every frame of the stream so far.
///
/// # Safety
/// `side` is live and used by no one else meanwhile.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_side_video_shown(side: *mut OpenuuScreenSide) {
    // SAFETY: the caller keeps the handle live and its own.
    unsafe { with(side, (), |it| it.side.video_shown()) }
}

/// Writes to `out` what is to be done now. To be called when a frame came, when the view lost what
/// it showed, and when `openuu_screen_side_next` says so. `view_lost`: the view shows nothing of
/// what it was given. `repairs`: the host sends lost frames again. Returns 1 when the view is to
/// show the picture, which then counts as given, and 0 when it is not.
///
/// # Safety
/// `side` is live and used by no one else meanwhile; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_side_turn(
    side: *mut OpenuuScreenSide,
    view_lost: bool,
    repairs: bool,
    now: f64,
    out: *mut OpenuuScreenAction,
) -> i32 {
    if out.is_null() {
        return FAILED;
    }
    // SAFETY: the caller's place to write to.
    unsafe { out.write(OpenuuScreenAction::default()) };
    let run = |it: &mut OpenuuScreenSide| {
        let turn = it.side.turn(view_lost, repairs, it.at(now), |_, _, _| true);
        let action = OpenuuScreenAction::from(turn);
        // SAFETY: the caller's place to write to.
        unsafe { out.write(action) };
        i32::from(action.gave)
    };
    // SAFETY: the caller keeps the handle live and its own.
    unsafe { with(side, FAILED, run) }
}

/// The picture: `width * height` BGRA words, which hold until the handle's next use. Null when
/// there is none.
///
/// # Safety
/// `side` is live and used by no one else meanwhile; `width` and `height` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_side_picture(
    side: *mut OpenuuScreenSide,
    width: *mut u32,
    height: *mut u32,
) -> *const u32 {
    if width.is_null() || height.is_null() {
        return std::ptr::null();
    }
    let run = |it: &mut OpenuuScreenSide| {
        let (pixels, across, down) = it.side.picture();
        // SAFETY: the caller's two places to write to.
        unsafe {
            width.write(across as u32);
            height.write(down as u32);
        }
        if pixels.is_empty() {
            return std::ptr::null();
        }
        pixels.as_ptr()
    };
    // SAFETY: the caller keeps the handle live and its own.
    unsafe { with(side, std::ptr::null(), run) }
}

/// The seconds until a turn is due even if nothing arrives, 0 when it is due already. Less than 0
/// when none is, and for a handle that cannot be used.
///
/// # Safety
/// `side` is live and used by no one else meanwhile.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_side_next(side: *mut OpenuuScreenSide, now: f64) -> f64 {
    let run = |it: &mut OpenuuScreenSide| match it.side.next() {
        Some(due) => due.saturating_duration_since(it.at(now)).as_secs_f64(),
        None => -1.0,
    };
    // SAFETY: the caller keeps the handle live and its own.
    unsafe { with(side, -1.0, run) }
}

#[cfg(test)]
mod tests {
    use std::ptr::{null, null_mut};

    use super::*;
    use crate::channel::{CHUNK, messages};
    use crate::{Encoder, RESEND_EVERY, SCREEN_ACK_EVERY, seq_of};

    const WIDTH: usize = 96;
    const HEIGHT: usize = 64;
    /// What the app's clock says when a handle is made.
    const START: f64 = 5_000.25;
    const NOTHING: OpenuuScreenAction = OpenuuScreenAction {
        gave: 0,
        keyframe: 0,
        ack: 0,
        resend: 0,
        restart: 0,
        ack_seq: 0,
        resend_first: 0,
        resend_last: 0,
    };

    /// A picture of noise, another one for each step.
    fn picture(step: u32) -> Vec<u8> {
        let mut seed = step;
        (0..WIDTH * HEIGHT * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    }

    fn words(step: u32) -> Vec<u32> {
        picture(step)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from_le_bytes(*pixel) | 0xFF00_0000)
            .collect()
    }

    /// The frames of `count` pictures in a row, and their numbers.
    fn stream<const COUNT: usize>(encoder: &mut Encoder) -> ([Vec<u8>; COUNT], [u32; COUNT]) {
        let frames: [Vec<u8>; COUNT] = std::array::from_fn(|at| {
            let picture = picture(at as u32 + 1);
            let frame = encoder.encode(&picture, WIDTH * 4, usize::MAX);
            let frame = frame.expect("each picture differs from the last");
            assert!(frame.complete);
            frame.data.to_vec()
        });
        let numbers = frames.each_ref().map(|frame| seq_of(frame).unwrap());
        (frames, numbers)
    }

    /// A handle that is freed at the end.
    struct Side(*mut OpenuuScreenSide);

    impl Drop for Side {
        fn drop(&mut self) {
            // SAFETY: made by `openuu_screen_side_new` and not used after.
            unsafe { openuu_screen_side_free(self.0) }
        }
    }

    impl Side {
        fn new(now: f64) -> Self {
            let side = openuu_screen_side_new(now);
            assert!(!side.is_null());
            Self(side)
        }

        fn message(&self, message: &[u8]) -> i32 {
            // SAFETY: a live handle and readable bytes.
            unsafe { openuu_screen_side_message(self.0, message.as_ptr(), message.len()) }
        }

        /// Hands over the messages of a frame. Only the last one completes it.
        fn frame(&self, frame: &[u8]) {
            let messages = messages(frame, CHUNK);
            let codes: Vec<i32> = messages.iter().map(|m| self.message(m)).collect();
            assert_eq!(codes, [0, 1]);
        }

        fn video_shown(&self) {
            // SAFETY: a live handle.
            unsafe { openuu_screen_side_video_shown(self.0) }
        }

        fn turn(&self, view_lost: bool, repairs: bool, now: f64) -> OpenuuScreenAction {
            // What a caller has there before does not count.
            let mut out = OpenuuScreenAction {
                restart: 1,
                ack_seq: 9,
                resend_last: 9,
                ..NOTHING
            };
            // SAFETY: a live handle and a place to write to.
            let code =
                unsafe { openuu_screen_side_turn(self.0, view_lost, repairs, now, &mut out) };
            assert_eq!(code, i32::from(out.gave));
            out
        }

        fn picture(&self) -> Option<Vec<u32>> {
            let (mut width, mut height) = (0, 0);
            // SAFETY: a live handle, two places to write to, and the picture is read before the
            // next use of the handle.
            unsafe {
                let pixels = openuu_screen_side_picture(self.0, &mut width, &mut height);
                if pixels.is_null() {
                    return None;
                }
                assert_eq!((width as usize, height as usize), (WIDTH, HEIGHT));
                Some(std::slice::from_raw_parts(pixels, WIDTH * HEIGHT).to_vec())
            }
        }

        fn shows(&self, step: u32) -> bool {
            self.picture() == Some(words(step))
        }

        fn next(&self, now: f64) -> f64 {
            // SAFETY: a live handle.
            unsafe { openuu_screen_side_next(self.0, now) }
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn frames_that_come_over_the_channel_are_shown_and_acknowledged() {
        let (frames, seqs) = stream::<2>(&mut Encoder::new(WIDTH, HEIGHT));
        let ack_every = SCREEN_ACK_EVERY.as_secs_f64();
        let side = Side::new(START);
        assert_eq!(side.picture(), None);
        assert_eq!(side.turn(false, true, START), NOTHING);

        // A frame of two messages, and the second one comes first.
        let messages = messages(&frames[0], CHUNK);
        assert_eq!(messages.len(), 2);
        assert_eq!(side.message(&messages[1]), 0);
        assert_eq!(side.turn(false, true, START), NOTHING);
        assert_eq!(side.message(&messages[0]), 1);
        let gave = OpenuuScreenAction { gave: 1, ..NOTHING };
        assert_eq!(side.turn(false, true, START), gave);
        assert!(side.shows(1));
        // The host hears what arrived at most every so often.
        let ack = OpenuuScreenAction {
            ack: 1,
            ack_seq: seqs[0],
            ..NOTHING
        };
        assert_eq!(side.turn(false, true, START + ack_every), ack);

        side.frame(&frames[1]);
        let both = OpenuuScreenAction {
            gave: 1,
            ack: 1,
            ack_seq: seqs[1],
            ..NOTHING
        };
        assert_eq!(side.turn(false, true, START + 2.0 * ack_every), both);
        assert!(side.shows(2));
        assert_eq!(side.turn(false, true, START + 60.0), NOTHING);
    }

    #[test]
    fn a_lost_frame_is_asked_for_until_it_comes() {
        let (frames, seqs) = stream::<4>(&mut Encoder::new(WIDTH, HEIGHT));
        let resend_every = RESEND_EVERY.as_secs_f64();
        let side = Side::new(START);
        side.frame(&frames[0]);
        assert_eq!(side.turn(false, true, START + 0.1).ack_seq, seqs[0]);

        // The second and third are lost, and the fourth shows that.
        side.frame(&frames[3]);
        let lost = OpenuuScreenAction {
            resend: 1,
            resend_first: seqs[1],
            resend_last: seqs[2],
            ..NOTHING
        };
        let asked = START + 0.2;
        assert_eq!(side.turn(false, true, asked), lost);
        // Given time to come, and asked for again when they do not.
        assert_eq!(side.turn(false, true, asked + resend_every - 0.01), NOTHING);
        assert_eq!(side.turn(false, true, asked + resend_every), lost);
        assert!(side.shows(1));

        // Sent again, they let the fourth through as well.
        side.frame(&frames[1]);
        side.frame(&frames[2]);
        let whole = OpenuuScreenAction {
            gave: 1,
            ack: 1,
            ack_seq: seqs[3],
            ..NOTHING
        };
        assert_eq!(side.turn(false, true, asked + 0.4), whole);
        assert!(side.shows(4));
    }

    #[test]
    fn a_stream_that_cannot_be_read_has_to_start_over() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let ([first, mut broken], _) = stream(&mut encoder);
        broken.truncate(CHUNK + 100);
        broken[100..].fill(0xFF);
        let restart = OpenuuScreenAction {
            restart: 1,
            ..NOTHING
        };
        // An older host knows only a keyframe request.
        let keyframe = OpenuuScreenAction {
            keyframe: 1,
            ..NOTHING
        };
        for (repairs, wanted) in [(true, restart), (false, keyframe)] {
            let side = Side::new(START);
            side.frame(&first);
            assert_eq!(side.turn(false, repairs, START + 0.1).gave, 1);
            side.frame(&broken);
            // Nothing is given of a stream that may be half applied.
            assert_eq!(side.turn(true, repairs, START + 0.2), wanted);
            side.frame(&first);
            assert_eq!(side.turn(false, repairs, START + 0.3).gave, 1);
            assert!(side.shows(1));
        }
    }

    #[test]
    fn a_view_that_lost_the_picture_is_given_the_same_one_again() {
        let ([frame], _) = stream(&mut Encoder::new(WIDTH, HEIGHT));
        let side = Side::new(START);
        side.frame(&frame);
        assert_eq!(side.turn(false, true, START + 0.1).gave, 1);
        assert_eq!(side.turn(false, true, START + 0.2), NOTHING);
        let gave = OpenuuScreenAction { gave: 1, ..NOTHING };
        assert_eq!(side.turn(true, true, START + 0.3), gave);
        assert!(side.shows(1));
        assert_eq!(side.turn(false, true, START + 0.4), NOTHING);
    }

    /// The pieces come over the channel here. The video track carries whole frames.
    #[test]
    fn a_picture_that_is_older_than_the_video_is_not_given() {
        let mut encoder = Encoder::new(WIDTH, HEIGHT);
        let (frames, _) = stream::<3>(&mut encoder);
        let side = Side::new(START);
        let take = |frame: &[u8]| {
            // SAFETY: a live handle and readable bytes.
            unsafe { openuu_screen_side_frame(side.0, frame.as_ptr(), frame.len()) }
        };
        assert_eq!(take(&frames[0]), 1);
        // The second is lost, the third comes, and then the page goes as video.
        assert_eq!(take(&frames[2]), 1);
        side.video_shown();
        assert_eq!(take(&frames[1]), 1);
        assert_eq!(side.turn(true, true, START).gave, 0);
        assert!(side.shows(3));
        // A frame that says nothing changed shows that the picture is as it was, after the video.
        let unchanged = encoder.heartbeat().unwrap().data.to_vec();
        assert_eq!(take(&unchanged), 1);
        assert_eq!(side.turn(false, true, START).gave, 1);
    }

    #[test]
    fn the_time_to_the_next_turn_is_told_in_seconds() {
        let (frames, _) = stream::<3>(&mut Encoder::new(WIDTH, HEIGHT));
        let side = Side::new(START);
        assert_eq!(side.next(START), -1.0);
        side.frame(&frames[0]);
        // What came is acknowledged 30 ms after the start.
        assert!(close(side.next(START), 0.03));
        assert!(close(side.next(START + 0.01), 0.02));
        assert_eq!(side.next(START + 0.03), 0.0);
        assert_eq!(side.next(START + 7.0), 0.0);
        assert_eq!(side.turn(false, true, START + 7.0).ack, 1);
        assert_eq!(side.next(START + 7.0), -1.0);
        // A lost frame is asked for again after 250 ms.
        side.frame(&frames[2]);
        assert_eq!(side.turn(false, true, START + 8.0).resend, 1);
        assert!(close(side.next(START + 8.1), 0.15));
    }

    /// Neither a clock that shows no number nor one that jumps back stops the stream.
    #[test]
    fn any_time_will_do() {
        let ([frame], _) = stream(&mut Encoder::new(WIDTH, HEIGHT));
        for start in [f64::NAN, f64::INFINITY, f64::MIN, f64::MAX, -1.0, 0.0] {
            let side = Side::new(start);
            side.frame(&frame);
            for now in [f64::NAN, f64::NEG_INFINITY, start - 1.0, f64::MIN, f64::MAX] {
                assert!((0.0..=0.03).contains(&side.next(now)), "{start} {now}");
            }
            assert_eq!(side.turn(false, true, f64::NAN).gave, 1);
            assert!(side.shows(1));
        }
        // From any number on, a clock that shows none counts as standing at its start.
        let side = Side::new(START);
        side.frame(&frame);
        assert!(close(side.next(f64::NAN), 0.03));
        assert!(close(side.next(START - 100.0), 0.03));
        assert_eq!(side.next(f64::MAX), 0.0);
        assert_eq!(side.turn(false, true, f64::MAX).ack, 1);
    }

    #[test]
    fn a_failure_inside_does_not_end_the_app() {
        let side = Side::new(START);
        // SAFETY: a live handle.
        let code = unsafe { with(side.0, FAILED, |_| panic!("as a mistake would")) };
        assert_eq!(code, FAILED);
        assert_eq!(side.turn(false, true, START), NOTHING);
    }

    #[test]
    fn what_cannot_be_used_is_refused() {
        let bytes = [1u8; 40];
        let (mut width, mut height) = (7, 7);
        let mut action = OpenuuScreenAction {
            restart: 1,
            ..NOTHING
        };
        // SAFETY: a null handle, readable bytes and places to write to.
        unsafe {
            openuu_screen_side_free(null_mut());
            openuu_screen_side_video_shown(null_mut());
            for take in [openuu_screen_side_message, openuu_screen_side_frame] {
                assert_eq!(take(null_mut(), bytes.as_ptr(), bytes.len()), FAILED);
                assert_eq!(take(null_mut(), null(), 0), FAILED);
            }
            let code = openuu_screen_side_turn(null_mut(), false, true, START, &mut action);
            assert_eq!((code, action), (FAILED, NOTHING));
            assert!(openuu_screen_side_picture(null_mut(), &mut width, &mut height).is_null());
            assert_eq!(openuu_screen_side_next(null_mut(), START), -1.0);
        }

        let ([frame], _) = stream(&mut Encoder::new(WIDTH, HEIGHT));
        let side = Side::new(START);
        // SAFETY: a live handle, and no pointer is read that is null or claims too much.
        unsafe {
            for take in [openuu_screen_side_message, openuu_screen_side_frame] {
                assert_eq!(take(side.0, null(), 4), FAILED);
                assert_eq!(take(side.0, bytes.as_ptr(), usize::MAX), FAILED);
                assert_eq!(take(side.0, null(), 0), 0);
                assert_eq!(take(side.0, bytes.as_ptr(), 0), 0);
            }
            assert_eq!(openuu_screen_side_message(side.0, bytes.as_ptr(), 40), 0);
            let code = openuu_screen_side_turn(side.0, false, true, START, null_mut());
            assert_eq!(code, FAILED);
            assert_eq!(side.turn(false, true, START), NOTHING);
            // Something that is no frame at all.
            let code = openuu_screen_side_frame(side.0, bytes.as_ptr(), bytes.len());
            assert_eq!(code, 1);
            assert_eq!(side.turn(false, true, START).restart, 1);

            side.frame(&frame);
            assert!(openuu_screen_side_picture(side.0, null_mut(), &mut height).is_null());
            assert!(openuu_screen_side_picture(side.0, &mut width, null_mut()).is_null());
        }
        assert!(side.shows(1));
    }
}
