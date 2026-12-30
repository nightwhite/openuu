//! The picture copied into a Bitmap of the app's (`AndroidBitmap`, from libjnigraphics): the words go
//! straight into the Bitmap's pixels, one copy and no other.

#[cfg(target_os = "android")]
use crate::pixels::write_rgba;

#[cfg(target_os = "android")]
mod ffi {
    use std::ffi::c_void;

    use jni::sys::{JNIEnv, jobject};

    /// `AndroidBitmapInfo` of `<android/bitmap.h>`.
    #[repr(C)]
    #[derive(Default)]
    pub struct BitmapInfo {
        pub width: u32,
        pub height: u32,
        pub stride: u32,
        pub format: i32,
        pub flags: u32,
    }

    /// `ANDROID_BITMAP_FORMAT_RGBA_8888`: what `Bitmap.Config.ARGB_8888` holds.
    pub const RGBA_8888: i32 = 1;

    #[link(name = "jnigraphics")]
    unsafe extern "C" {
        pub fn AndroidBitmap_getInfo(
            env: *mut JNIEnv,
            bitmap: jobject,
            info: *mut BitmapInfo,
        ) -> i32;
        pub fn AndroidBitmap_lockPixels(
            env: *mut JNIEnv,
            bitmap: jobject,
            addr: *mut *mut c_void,
        ) -> i32;
        pub fn AndroidBitmap_unlockPixels(env: *mut JNIEnv, bitmap: jobject) -> i32;
    }
}

/// Writes the picture into `bitmap`, which must be an ARGB_8888 Bitmap of exactly its size. False when
/// it is not, or when it cannot be locked; the view then did not take the picture.
#[cfg(target_os = "android")]
pub fn copy_into(
    env: *mut jni::sys::JNIEnv,
    bitmap: jni::sys::jobject,
    words: &[u32],
    width: usize,
    height: usize,
) -> bool {
    use std::ffi::c_void;

    let mut info = ffi::BitmapInfo::default();
    // SAFETY: `env` is the calling thread's environment and `bitmap` a local reference that stays
    // valid for this call; `info` is a place of the size the call writes.
    if unsafe { ffi::AndroidBitmap_getInfo(env, bitmap, &mut info) } != 0
        || info.format != ffi::RGBA_8888
        || info.width as usize != width
        || info.height as usize != height
    {
        return false;
    }
    let mut pixels: *mut c_void = std::ptr::null_mut();
    // SAFETY: as above; `pixels` is a place for the address the call writes.
    if unsafe { ffi::AndroidBitmap_lockPixels(env, bitmap, &mut pixels) } != 0 || pixels.is_null() {
        return false;
    }
    let stride = info.stride as usize;
    // SAFETY: a locked Bitmap has `stride * height` bytes at `pixels` until it is unlocked below,
    // and nothing else touches them meanwhile.
    let out = unsafe { std::slice::from_raw_parts_mut(pixels.cast::<u8>(), stride * height) };
    let written = write_rgba(words, width, height, out, stride);
    // SAFETY: the Bitmap was locked above by this thread.
    let unlocked = unsafe { ffi::AndroidBitmap_unlockPixels(env, bitmap) } == 0;
    written && unlocked
}

/// Off Android there is no Bitmap: the crate is only built here to test the code above it.
#[cfg(not(target_os = "android"))]
pub fn copy_into(
    _env: *mut jni::sys::JNIEnv,
    _bitmap: jni::sys::jobject,
    _words: &[u32],
    _width: usize,
    _height: usize,
) -> bool {
    false
}
