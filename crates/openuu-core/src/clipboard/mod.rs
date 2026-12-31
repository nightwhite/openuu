//! Clipboard sync between a controlling and a controlled computer: what travels on the
//! `clipboard` data channel and the two ends of a transfer. Nothing here touches a network or a
//! pasteboard, which the host and the controller bring themselves.

mod driver;
mod pacer;
mod transfer;
mod tree;

pub use driver::{Config, Count, Event, Pasteboard, Role, Running, room, spawn, sync};
pub use transfer::{Receiver, Sender, Step};
pub use tree::{Entry, Kind};

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The data channel both ends speak on. A side that never says anything there cannot sync.
pub const CHANNEL: &str = "clipboard";
/// The protocol a controller opens it with, so that the transport of both sides queues what it
/// carries apart from input and lets input go first (third_party/webrtc-sctp/OPENUU.md). An
/// older controller opens it with none; an older host takes no notice.
pub const PROTOCOL: &str = "bulk";

/// The most a transfer may keep on its way, on a channel opened with `protocol`.
pub fn window(protocol: &str) -> usize {
    if protocol == PROTOCOL {
        pacer::OWN_QUEUE_WINDOW
    } else {
        pacer::SHARED_QUEUE_WINDOW
    }
}
/// Copied files and folders, together.
pub const MAX_FILE_BYTES: u64 = 500 << 20;
/// Copied text or pictures, in all their forms.
pub const MAX_REP_BYTES: u64 = 64 << 20;

/// Where transfers are written. What is pasted from there stays until a day has passed.
pub fn cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME").filter(|_| cfg!(target_os = "macos"));
    match home {
        Some(home) => PathBuf::from(home).join("Library/Caches/openuu/clipboard"),
        None => std::env::temp_dir().join("openuu-clipboard"),
    }
}

/// What a pasteboard holds, its data in files.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    /// Marked by its app as a password or the like: the copy is marked the same way.
    #[serde(default)]
    pub concealed: bool,
    #[serde(default)]
    pub reps: Vec<Rep>,
    #[serde(default)]
    pub files: Vec<PathBuf>,
}

/// One form of the copied text or picture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rep {
    /// A uniform type identifier, such as `public.utf8-plain-text`.
    pub uti: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reason {
    TooBig,
    Failed,
    /// The receiving side takes no more of it, and there is nothing to tell anyone.
    Stopped,
}

impl Reason {
    fn byte(self) -> u8 {
        match self {
            Reason::TooBig => 1,
            Reason::Failed => 2,
            Reason::Stopped => 3,
        }
    }

    fn from_byte(byte: u8) -> Self {
        match byte {
            1 => Reason::TooBig,
            3 => Reason::Stopped,
            _ => Reason::Failed,
        }
    }
}

/// The entry number under which the list of entries itself travels.
pub const MANIFEST: u32 = u32::MAX;

/// One message on the channel.
#[derive(Debug, PartialEq)]
pub enum Frame<'a> {
    /// The host says that it syncs. An older one says nothing.
    Hello,
    Enable(bool),
    /// A new transfer, which replaces one under way: `manifest` bytes of entries come first,
    /// then `total` bytes of their contents.
    Offer {
        id: u32,
        /// The last offer of the other side that had arrived when this was copied, 0 if none.
        after: u32,
        manifest: u64,
        total: u64,
        concealed: bool,
    },
    Chunk {
        id: u32,
        entry: u32,
        offset: u64,
        sent_us: u64,
        data: &'a [u8],
    },
    /// `received` bytes of the transfer are written. `sent_us` is that of the chunk that brought
    /// the count there, for the round trip time.
    Ack {
        id: u32,
        received: u64,
        sent_us: u64,
    },
    Cancel {
        id: u32,
    },
    Reject {
        id: u32,
        reason: Reason,
    },
    /// Something copied after every offer so far is not coming. It takes the number `id`.
    Unsent {
        id: u32,
        reason: Reason,
    },
    /// The other side's read of its pasteboard takes long, or is over: it may be waiting to be
    /// allowed to paste.
    Reading {
        on: bool,
    },
}

impl<'a> Frame<'a> {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let ids = |out: &mut Vec<u8>, id: u32| out.extend(id.to_le_bytes());
        match *self {
            Frame::Hello => out.push(1),
            Frame::Enable(on) => out.extend([2, u8::from(on)]),
            Frame::Offer {
                id,
                after,
                manifest,
                total,
                concealed,
            } => {
                out.push(3);
                ids(&mut out, id);
                ids(&mut out, after);
                out.extend(manifest.to_le_bytes());
                out.extend(total.to_le_bytes());
                out.push(u8::from(concealed));
            }
            Frame::Chunk {
                id,
                entry,
                offset,
                sent_us,
                data,
            } => {
                out.reserve(25 + data.len());
                out.push(4);
                ids(&mut out, id);
                out.extend(entry.to_le_bytes());
                out.extend(offset.to_le_bytes());
                out.extend(sent_us.to_le_bytes());
                out.extend(data);
            }
            Frame::Ack {
                id,
                received,
                sent_us,
            } => {
                out.push(5);
                ids(&mut out, id);
                out.extend(received.to_le_bytes());
                out.extend(sent_us.to_le_bytes());
            }
            Frame::Cancel { id } => {
                out.push(6);
                ids(&mut out, id);
            }
            Frame::Reject { id, reason } => {
                out.push(7);
                ids(&mut out, id);
                out.push(reason.byte());
            }
            Frame::Unsent { id, reason } => {
                out.push(8);
                ids(&mut out, id);
                out.push(reason.byte());
            }
            Frame::Reading { on } => out.extend([9, u8::from(on)]),
        }
        out
    }

    /// `None` for a frame of a kind from a newer version, or a broken one.
    pub fn decode(bytes: &'a [u8]) -> Option<Frame<'a>> {
        let (&tag, mut rest) = bytes.split_first()?;
        fn take<const N: usize>(rest: &mut &[u8]) -> Option<[u8; N]> {
            let (head, tail) = rest.split_first_chunk::<N>()?;
            *rest = tail;
            Some(*head)
        }
        let id = |rest: &mut &[u8]| take(rest).map(u32::from_le_bytes);
        let long = |rest: &mut &[u8]| take(rest).map(u64::from_le_bytes);
        let flag = |rest: &mut &[u8]| take::<1>(rest).map(|b| b[0]);
        Some(match tag {
            1 => Frame::Hello,
            2 => Frame::Enable(flag(&mut rest)? != 0),
            3 => Frame::Offer {
                id: id(&mut rest)?,
                after: id(&mut rest)?,
                manifest: long(&mut rest)?,
                total: long(&mut rest)?,
                concealed: flag(&mut rest)? != 0,
            },
            4 => Frame::Chunk {
                id: id(&mut rest)?,
                entry: id(&mut rest)?,
                offset: long(&mut rest)?,
                sent_us: long(&mut rest)?,
                data: rest,
            },
            5 => Frame::Ack {
                id: id(&mut rest)?,
                received: long(&mut rest)?,
                sent_us: long(&mut rest)?,
            },
            6 => Frame::Cancel { id: id(&mut rest)? },
            7 => Frame::Reject {
                id: id(&mut rest)?,
                reason: Reason::from_byte(flag(&mut rest)?),
            },
            8 => Frame::Unsent {
                id: id(&mut rest)?,
                reason: Reason::from_byte(flag(&mut rest)?),
            },
            9 => Frame::Reading {
                on: flag(&mut rest)? != 0,
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_reads_back_as_it_was_written() {
        let frames = [
            Frame::Hello,
            Frame::Enable(true),
            Frame::Enable(false),
            Frame::Offer {
                id: 7,
                after: 3,
                manifest: 300,
                total: 1 << 33,
                concealed: true,
            },
            Frame::Chunk {
                id: 7,
                entry: MANIFEST,
                offset: 9,
                sent_us: 123_456,
                data: b"abc",
            },
            Frame::Ack {
                id: 7,
                received: 5000,
                sent_us: 8,
            },
            Frame::Cancel { id: 7 },
            Frame::Reject {
                id: 7,
                reason: Reason::TooBig,
            },
            Frame::Reject {
                id: 8,
                reason: Reason::Failed,
            },
            Frame::Reject {
                id: 9,
                reason: Reason::Stopped,
            },
            Frame::Unsent {
                id: 10,
                reason: Reason::TooBig,
            },
            Frame::Reading { on: true },
            Frame::Reading { on: false },
        ];
        for frame in frames {
            let bytes = frame.encode();
            assert_eq!(Frame::decode(&bytes), Some(frame));
        }
        for broken in [&b""[..], &[99], &[4, 1, 0], &[3]] {
            assert_eq!(Frame::decode(broken), None, "{broken:?}");
        }
    }
}
