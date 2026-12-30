//! The Android app's end of the lossless screen stream (contract C3): a thin JNI layer over
//! `openuu_screen::ScreenSide`. The app calls each handle from one thread only, the one that owns it.
//! Pictures are copied once, into a Bitmap of the app's. Nothing panics across the boundary.

mod bitmap;
#[cfg(any(target_os = "android", test))]
mod pixels;
mod session;

use std::panic::{AssertUnwindSafe, catch_unwind};

use jni::JNIEnv;
use jni::objects::{JByteArray, JIntArray, JObject};
use jni::sys::{jboolean, jdouble, jint, jlong};

use session::Session;

/// What `body` makes of the call, or `failed` when it panics.
fn guarded<T>(failed: T, body: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or(failed)
}

/// The session behind a handle from `sideNew`, or `None` for 0.
///
/// # Safety
/// `handle` is 0, or the value `sideNew` returned and `sideFree` has not been given yet, and the
/// caller is the thread that uses the handle.
unsafe fn session<'a>(handle: jlong) -> Option<&'a mut Session> {
    // SAFETY: the caller keeps the handle live and its own, as the contract above says.
    unsafe { (handle as *mut Session).as_mut() }
}

/// The `CHANNEL_EXCHANGE` version of `openuu_screen`: the frames over the "screen" data channel.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_openuu_app_ScreenNative_channelExchange(
    _env: JNIEnv,
    _this: JObject,
) -> jint {
    jint::from(openuu_screen::CHANNEL_EXCHANGE)
}

/// A session whose clock says `now` nanoseconds, or 0 when it could not be made.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_openuu_app_ScreenNative_sideNew(
    _env: JNIEnv,
    _this: JObject,
    now: jlong,
) -> jlong {
    guarded(0, || Box::into_raw(Box::new(Session::new(now))) as jlong)
}

/// Frees a session. Its handle is not used afterwards.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_openuu_app_ScreenNative_sideFree(
    _env: JNIEnv,
    _this: JObject,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    guarded((), || {
        // SAFETY: a handle from `sideNew`, freed once, by the thread that uses it.
        drop(unsafe { Box::from_raw(handle as *mut Session) });
    });
}

/// A message of the "screen" channel. True when it completed a frame, which is then taken in.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_openuu_app_ScreenNative_sideMessage(
    env: JNIEnv,
    _this: JObject,
    handle: jlong,
    message: JByteArray,
) -> jboolean {
    guarded(0, || {
        // SAFETY: the app's handle, used by the thread that owns it.
        let Some(session) = (unsafe { session(handle) }) else {
            return 0;
        };
        let Ok(bytes) = env.convert_byte_array(&message) else {
            return 0;
        };
        jboolean::from(session.message(&bytes))
    })
}

/// The app showed a video frame.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_openuu_app_ScreenNative_sideVideoShown(
    _env: JNIEnv,
    _this: JObject,
    handle: jlong,
) {
    guarded((), || {
        // SAFETY: as for `sideMessage`.
        if let Some(session) = unsafe { session(handle) } {
            session.video_shown();
        }
    });
}

/// One turn. `target` is the ARGB_8888 Bitmap the picture is copied into when the view takes it, or
/// null when there is no view for it. `out` gets, in order: keyframe, ack flag, ack seq, resend flag,
/// resend first, resend last, restart flag. Returns whether the picture was copied.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_openuu_app_ScreenNative_sideTurn(
    env: JNIEnv,
    _this: JObject,
    handle: jlong,
    target: JObject,
    view_lost: jboolean,
    repairs: jboolean,
    now: jlong,
    out: JIntArray,
) -> jboolean {
    guarded(0, || {
        // SAFETY: as for `sideMessage`.
        let Some(session) = (unsafe { session(handle) }) else {
            return 0;
        };
        let (raw_env, raw_target) = (env.get_raw(), target.as_raw());
        let turn = session.turn(view_lost != 0, repairs != 0, now, |words, width, height| {
            !raw_target.is_null() && bitmap::copy_into(raw_env, raw_target, words, width, height)
        });
        let said = turn.said;
        let values: [jint; 7] = [
            jint::from(said.keyframe),
            jint::from(said.ack.is_some()),
            said.ack.unwrap_or(0) as jint,
            jint::from(said.resend.is_some()),
            said.resend.map_or(0, |(first, _)| first) as jint,
            said.resend.map_or(0, |(_, last)| last) as jint,
            jint::from(said.restart),
        ];
        if env.set_int_array_region(&out, 0, &values).is_err() {
            return 0;
        }
        jboolean::from(turn.gave)
    })
}

/// The picture's size: width in the high 32 bits, height in the low ones; 0 before the first frame.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_openuu_app_ScreenNative_sidePictureSize(
    _env: JNIEnv,
    _this: JObject,
    handle: jlong,
) -> jlong {
    guarded(0, || {
        // SAFETY: as for `sideMessage`.
        match unsafe { session(handle) } {
            Some(session) => {
                let (width, height) = session.picture_size();
                ((width as jlong) << 32) | (height as jlong)
            }
            None => 0,
        }
    })
}

/// Seconds until the next turn is due even if nothing arrives, 0 when it is due already; -1 when
/// none is.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_openuu_app_ScreenNative_sideNext(
    _env: JNIEnv,
    _this: JObject,
    handle: jlong,
    now: jlong,
) -> jdouble {
    guarded(-1.0, || {
        // SAFETY: as for `sideMessage`.
        unsafe { session(handle) }
            .and_then(|session| session.next_turn(now))
            .unwrap_or(-1.0)
    })
}
