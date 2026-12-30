//! Lossless screen coding.
//!
//! A picture is sent as what changed since the last one: a copy of an area that scrolled, then
//! new blocks or references to blocks sent before, all through one zstd stream. Text and flat
//! surfaces cost a few bytes a change. Photographs stay exact but are large, so an encoder
//! takes a byte budget for each step and sends the rest in later steps.

pub mod channel;
mod controller;
mod decoder;
mod encoder;
mod ffi;
mod format;
mod pacer;
mod repair;
pub mod rtp;
mod side_ffi;

pub use controller::{
    OFFER_AGAIN, OLDER_HOST_EVERY, RESEND_EVERY, RESEND_TRIES, RESTART_EVERY, SCREEN_ACK_EVERY,
    ScreenSay, ScreenSide, ScreenTurn, later,
};
pub use decoder::{DecodeError, Decoder, Shown};
pub use encoder::{Encoded, Encoder};
pub use format::{MOST_HEIGHT, MOST_WIDTH, VERSION, is_refresh};
pub use pacer::Pacer;
pub use repair::{Missing, Received, Sent, seq_of};

/// What a controller announces and a host answers with: besides reading the frames of `VERSION`
/// and acknowledging them, it asks again for those that are lost. An end that names less takes
/// video only from one that names this.
pub const EXCHANGE: u8 = 2;
/// What a controller announces when it reads the frames of the stream over the "screen" data
/// channel instead of the video track. A host that speaks it answers with it and sends the frames
/// there; one that speaks only `EXCHANGE` answers with that and sends them over the video track.
pub const CHANNEL_EXCHANGE: u8 = 3;
