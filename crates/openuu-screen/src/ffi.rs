//! The encoder for the Mac's Swift bridge, which uses each handle from one queue only.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use crate::{Encoder, MOST_HEIGHT, MOST_WIDTH, Pacer, Sent};

pub struct OpenuuScreen {
    encoder: Encoder,
    pacer: Pacer,
    sent: Sent,
}

/// Nothing to send: the picture did not change.
pub const UNCHANGED: i32 = 0;
/// A frame to send, whose picture is not all there yet.
pub const PARTIAL: i32 = 1;
/// A frame to send, after which the receiver has the whole picture.
pub const COMPLETE: i32 = 2;
/// Bad arguments or a failure inside; the handle must not be used again.
pub const FAILED: i32 = -1;
/// A frame asked for again is no longer kept: the stream has to start over.
pub const GONE: i32 = -2;
/// How long the operations of a frame may take to make. The pictures captured meanwhile wait, and
/// so does the video made of them. Taking the picture in and looking for a scroll come before
/// it, another 12 ms on a large screen. A scrolled page takes about half of this.
const LONGEST: Duration = Duration::from_millis(40);

/// A new encoder, or null for a size it cannot take.
#[unsafe(no_mangle)]
pub extern "C" fn openuu_screen_new(width: u32, height: u32) -> *mut OpenuuScreen {
    let (width, height) = (width as usize, height as usize);
    if !(1..=MOST_WIDTH).contains(&width) || !(1..=MOST_HEIGHT).contains(&height) {
        return std::ptr::null_mut();
    }
    catch_unwind(|| {
        Box::into_raw(Box::new(OpenuuScreen {
            encoder: Encoder::new(width, height),
            pacer: Pacer::default(),
            sent: Sent::default(),
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// `screen` is null or from `openuu_screen_new`, and not used after.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_free(screen: *mut OpenuuScreen) {
    if !screen.is_null() {
        // SAFETY: the caller owns it and drops it once.
        drop(unsafe { Box::from_raw(screen) });
    }
}

/// Encodes a BGRA picture of the encoder's size, no more than the link takes now. `out` points
/// into the handle and holds until its next use.
///
/// # Safety
/// `screen` is live and used by no one else meanwhile; `bgra` has `stride * height` readable
/// bytes; `out` and `out_length` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_encode(
    screen: *mut OpenuuScreen,
    bgra: *const u8,
    stride: usize,
    now: f64,
    out: *mut *const u8,
    out_length: *mut usize,
) -> i32 {
    // SAFETY: the caller keeps the handle live and its own.
    let Some(screen) = (unsafe { screen.as_mut() }) else {
        return FAILED;
    };
    let (width, height) = screen.encoder.size();
    if bgra.is_null() || out.is_null() || out_length.is_null() || stride < width * 4 {
        return FAILED;
    }
    let Some(length) = stride.checked_mul(height) else {
        return FAILED;
    };
    // SAFETY: the caller's picture holds `stride * height` bytes for this call.
    let picture = unsafe { std::slice::from_raw_parts(bgra, length) };
    catch_unwind(AssertUnwindSafe(|| {
        let budget = screen.pacer.budget();
        let frame = screen
            .encoder
            .encode_within(picture, stride, budget, LONGEST);
        let Some(frame) = frame else {
            return UNCHANGED;
        };
        let (data, size, complete) = (frame.data.as_ptr(), frame.data.len(), frame.complete);
        screen.sent.keep(frame.data);
        screen.pacer.sent(screen.encoder.seq(), size, now);
        // SAFETY: the caller's two places to write to.
        unsafe {
            out.write(data);
            out_length.write(size);
        }
        if complete { COMPLETE } else { PARTIAL }
    }))
    .unwrap_or(FAILED)
}

/// A frame without a change, or `UNCHANGED` before the first one.
///
/// # Safety
/// As for `openuu_screen_encode`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_heartbeat(
    screen: *mut OpenuuScreen,
    now: f64,
    out: *mut *const u8,
    out_length: *mut usize,
) -> i32 {
    // SAFETY: the caller keeps the handle live and its own.
    let Some(screen) = (unsafe { screen.as_mut() }) else {
        return FAILED;
    };
    if out.is_null() || out_length.is_null() {
        return FAILED;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let Some(frame) = screen.encoder.heartbeat() else {
            return UNCHANGED;
        };
        let (data, size, complete) = (frame.data.as_ptr(), frame.data.len(), frame.complete);
        screen.sent.keep(frame.data);
        screen.pacer.sent(screen.encoder.seq(), size, now);
        // SAFETY: the caller's two places to write to.
        unsafe {
            out.write(data);
            out_length.write(size);
        }
        if complete { COMPLETE } else { PARTIAL }
    }))
    .unwrap_or(FAILED)
}

/// Whether the link has room for another frame.
///
/// # Safety
/// `screen` is live and used by no one else meanwhile.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_ready(screen: *mut OpenuuScreen, now: f64) -> bool {
    // SAFETY: the caller keeps the handle live and its own.
    unsafe { screen.as_mut() }.is_some_and(|screen| screen.pacer.ready(now))
}

/// The receiver has every frame up to `seq`.
///
/// # Safety
/// `screen` is live and used by no one else meanwhile.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_acked(screen: *mut OpenuuScreen, seq: u32, now: f64) {
    // SAFETY: the caller keeps the handle live and its own.
    if let Some(screen) = unsafe { screen.as_mut() } {
        screen.pacer.acked(seq, now);
        screen.sent.acked(seq);
    }
}

/// One of the frames `first` to `last` that the receiver still lacks, to send again: the one at
/// `index`, counted from 0. Returns `PARTIAL` with the frame in `out`, which holds until the
/// handle's next use; `UNCHANGED` when there is none at `index`; `GONE` when they are no longer
/// kept.
///
/// # Safety
/// `screen` is live and used by no one else meanwhile; `out` and `out_length` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_again(
    screen: *mut OpenuuScreen,
    first: u32,
    last: u32,
    index: usize,
    out: *mut *const u8,
    out_length: *mut usize,
) -> i32 {
    // SAFETY: the caller keeps the handle live and its own.
    let Some(screen) = (unsafe { screen.as_mut() }) else {
        return FAILED;
    };
    if out.is_null() || out_length.is_null() {
        return FAILED;
    }
    let Some(frames) = screen.sent.again(first, last) else {
        return GONE;
    };
    let Some(frame) = frames.get(index) else {
        return UNCHANGED;
    };
    // SAFETY: the caller's two places to write to.
    unsafe {
        out.write(frame.as_ptr());
        out_length.write(frame.len());
    }
    PARTIAL
}

/// The next frame starts over, for a receiver that lost part of the stream.
///
/// # Safety
/// `screen` is live and used by no one else meanwhile.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openuu_screen_reset(screen: *mut OpenuuScreen) {
    // SAFETY: the caller keeps the handle live and its own.
    if let Some(screen) = unsafe { screen.as_mut() } {
        screen.encoder.reset();
        screen.pacer.restart();
        // What was sent is of no use once the stream starts over.
        screen.sent = Sent::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame that was lost is never answered. The refresh asked for must not wait behind it.
    #[test]
    fn a_refresh_leaves_at_once() {
        let (width, height) = (512usize, 256usize);
        let mut seed = 1u32;
        let picture: Vec<u8> = (0..width * height * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect();
        let screen = openuu_screen_new(width as u32, height as u32);
        let (mut out, mut length) = (std::ptr::null(), 0usize);
        // SAFETY: a live handle, a picture of its size and two places to write to.
        unsafe {
            // Frames go out until the link is full, and none of them is answered.
            for _ in 0..100 {
                if !openuu_screen_ready(screen, 0.0) {
                    break;
                }
                let stride = width * 4;
                let code = openuu_screen_encode(
                    screen,
                    picture.as_ptr(),
                    stride,
                    0.0,
                    &mut out,
                    &mut length,
                );
                assert_eq!(code, PARTIAL);
            }
            assert!(!openuu_screen_ready(screen, 0.3));
            openuu_screen_reset(screen);
            assert!(openuu_screen_ready(screen, 0.3));
            openuu_screen_free(screen);
        }
    }

    #[test]
    fn a_frame_is_given_again_until_the_receiver_has_it() {
        let (width, height) = (64usize, 32usize);
        let screen = openuu_screen_new(width as u32, height as u32);
        let (mut out, mut length) = (std::ptr::null(), 0usize);
        let mut frames = Vec::new();
        // SAFETY: a live handle, pictures of its size and two places to write to.
        unsafe {
            for shade in 1..=3u8 {
                let picture = vec![shade * 40; width * height * 4];
                let code = openuu_screen_encode(
                    screen,
                    picture.as_ptr(),
                    width * 4,
                    0.0,
                    &mut out,
                    &mut length,
                );
                assert_eq!(code, COMPLETE);
                frames.push(std::slice::from_raw_parts(out, length).to_vec());
            }
            let first = crate::seq_of(&frames[0]).unwrap();
            let mut again = |index| {
                let code =
                    openuu_screen_again(screen, first + 1, first + 2, index, &mut out, &mut length);
                (code == PARTIAL)
                    .then(|| std::slice::from_raw_parts(out, length).to_vec())
                    .ok_or(code)
            };
            assert_eq!(again(0), Ok(frames[1].clone()));
            assert_eq!(again(1), Ok(frames[2].clone()));
            assert_eq!(again(2), Err(UNCHANGED));

            openuu_screen_acked(screen, first + 1, 0.1);
            let mut again = |index| {
                let code =
                    openuu_screen_again(screen, first + 1, first + 2, index, &mut out, &mut length);
                (code == PARTIAL)
                    .then(|| std::slice::from_raw_parts(out, length).to_vec())
                    .ok_or(code)
            };
            assert_eq!(again(0), Ok(frames[2].clone()));
            assert_eq!(again(1), Err(UNCHANGED));

            // A stream that starts over keeps nothing of what was sent.
            openuu_screen_reset(screen);
            let code = openuu_screen_again(screen, first + 2, first + 2, 0, &mut out, &mut length);
            assert_eq!(code, GONE);
            openuu_screen_free(screen);
        }
    }
}
