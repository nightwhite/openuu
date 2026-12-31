//! The two ends of a transfer. The sender reads files a chunk at a time, as fast as the pacer
//! allows; the receiver writes them into a directory of their own and answers what it has.

use super::pacer::{Pacer, SHARED_QUEUE_WINDOW};
use super::tree::{self, Entry, Error, Kind, Source, Stamp};
use super::{Clip, Frame, MANIFEST, MAX_FILE_BYTES, Reason, Rep};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The list of 20 000 entries with long names fits well within this.
const MAX_MANIFEST: u64 = 8 << 20;

struct Outgoing {
    id: u32,
    manifest: Vec<u8>,
    entries: Vec<(Entry, Option<Source>)>,
    /// What is being read: the manifest, then each entry that has contents.
    entry: u32,
    offset: u64,
    /// The file being read, and its stamp as it was listed.
    file: Option<(File, Stamp)>,
    /// Bytes of the manifest and of the contents.
    sent: u64,
    answered: u64,
    total: u64,
}

impl Outgoing {
    fn length(&self, entry: u32) -> u64 {
        match entry {
            MANIFEST => self.manifest.len() as u64,
            index => self.entries[index as usize].0.size,
        }
    }

    /// Moves on to the next entry that has contents. An empty file is passed over, but one that was
    /// written to since it was listed is not what was promised.
    fn advance(&mut self) -> Result<(), Error> {
        let mut index = if self.entry == MANIFEST {
            0
        } else {
            self.entry + 1
        };
        while let Some((entry, source)) = self.entries.get(index as usize) {
            if entry.size > 0 {
                break;
            }
            if let Some(source) = source {
                not_replaced(source)?;
            }
            index += 1;
        }
        self.entry = index.min(self.entries.len() as u32);
        self.offset = 0;
        self.file = None;
        Ok(())
    }
}

pub struct Sender {
    next_id: u32,
    pacer: Pacer,
    /// What a transfer may keep on its way at most.
    window: usize,
    current: Option<Outgoing>,
}

impl Default for Sender {
    fn default() -> Self {
        Self::new(SHARED_QUEUE_WINDOW)
    }
}

impl Sender {
    /// A sender that keeps at most `window` bytes on their way unanswered.
    pub fn new(window: usize) -> Self {
        Self {
            next_id: 0,
            pacer: Pacer::new(window),
            window,
            current: None,
        }
    }

    /// Begins sending `clip` in place of what was under way, and returns the frame that says so.
    /// `after` is the last offer of the other side that had arrived when it was copied.
    pub fn start(&mut self, clip: &Clip, after: u32) -> Result<Vec<u8>, Error> {
        self.current = None;
        // The link may be a different one, or busier, than when something was last sent.
        self.pacer = Pacer::new(self.window);
        let entries = tree::list(clip)?;
        if entries.is_empty() {
            return Err(Error::Invalid("nothing to send".into()));
        }
        let listed: Vec<&Entry> = entries.iter().map(|(entry, _)| entry).collect();
        let manifest = serde_json::to_vec(&listed).map_err(std::io::Error::from)?;
        let contents: u64 = entries.iter().map(|(entry, _)| entry.size).sum();
        let (id, manifest_len) = (self.pass(), manifest.len() as u64);
        self.current = Some(Outgoing {
            id,
            manifest,
            entries,
            entry: MANIFEST,
            offset: 0,
            file: None,
            sent: 0,
            answered: 0,
            total: manifest_len + contents,
        });
        let offer = Frame::Offer {
            id,
            after,
            manifest: manifest_len,
            total: contents,
            concealed: clip.concealed,
        };
        Ok(offer.encode())
    }

    /// The next chunk, if the pacer lets one go now. A file that changed under the transfer is an
    /// error: what was promised cannot be sent.
    pub fn next(&mut self, now: Duration) -> Result<Option<Vec<u8>>, Error> {
        let chunk = self.pacer.chunk() as u64;
        let window = self.pacer.window();
        let Some(out) = self.current.as_mut() else {
            return Ok(None);
        };
        let in_flight = out.sent - out.answered;
        if out.sent >= out.total || (in_flight > 0 && in_flight + chunk > window) {
            return Ok(None);
        }
        let length = out.length(out.entry);
        let mut data = vec![0; chunk.min(length - out.offset) as usize];
        if out.entry == MANIFEST {
            let from = out.offset as usize;
            let to = from + data.len();
            data.copy_from_slice(&out.manifest[from..to]);
        } else {
            if out.file.is_none() {
                let source = out.entries[out.entry as usize].1.as_ref();
                let source =
                    source.ok_or_else(|| Error::Invalid("an entry with no file".into()))?;
                named_as_listed(&source.path, &source.stamp)?;
                let file = open_plain(&source.path)?;
                unchanged(&file, &source.stamp)?;
                out.file = Some((file, source.stamp));
            }
            out.file
                .as_mut()
                .expect("opened above")
                .0
                .read_exact(&mut data)?;
        }
        let frame = Frame::Chunk {
            id: out.id,
            entry: out.entry,
            offset: out.offset,
            sent_us: now.as_micros() as u64,
            data: &data,
        }
        .encode();
        out.sent += data.len() as u64;
        out.offset += data.len() as u64;
        if out.offset >= length {
            if let Some((file, listed)) = &out.file {
                unchanged(file, listed)?;
            }
            // Most apps save by putting a new file in place of the old, which stays as it was for the one who reads it.
            if let Some((_, Some(source))) = out.entries.get(out.entry as usize) {
                not_replaced(source)?;
            }
            out.advance()?;
        }
        Ok(Some(frame))
    }

    pub fn ack(&mut self, id: u32, received: u64, sent_us: u64, now: Duration) {
        let Some(out) = self.current.as_mut().filter(|out| out.id == id) else {
            return;
        };
        let received = received.min(out.sent);
        let fresh = received.saturating_sub(out.answered);
        out.answered = out.answered.max(received);
        let rtt = now.saturating_sub(Duration::from_micros(sent_us));
        self.pacer.acked(fresh, rtt, now);
        if out.answered >= out.total {
            self.current = None;
        }
    }

    /// Takes the next number without making an offer, as for a copy that cannot be sent.
    pub fn pass(&mut self) -> u32 {
        // Never zero, which stands for no transfer.
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    /// The number of the last offer made or passed over, 0 if none.
    pub fn offered(&self) -> u32 {
        self.next_id
    }

    /// Whether the transfer under way is `id`.
    pub fn is_sending(&self, id: u32) -> bool {
        self.current.as_ref().is_some_and(|out| out.id == id)
    }

    /// Stops what is under way, and returns the frame that says so.
    pub fn cancel(&mut self) -> Option<Vec<u8>> {
        self.current
            .take()
            .map(|out| Frame::Cancel { id: out.id }.encode())
    }

    /// Bytes of contents answered and in all, while a transfer is under way.
    pub fn progress(&self) -> Option<(u64, u64)> {
        let out = self.current.as_ref()?;
        let manifest = out.manifest.len() as u64;
        Some((out.answered.saturating_sub(manifest), out.total - manifest))
    }
}

/// What a frame brought about on the receiving side.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    /// To send back.
    pub reply: Option<Vec<u8>>,
    /// All of a clip has arrived.
    pub done: Option<Clip>,
}

struct Incoming {
    id: u32,
    concealed: bool,
    dir: PathBuf,
    manifest_len: u64,
    total: u64,
    manifest: Vec<u8>,
    /// Set once the manifest has arrived and its entries are laid out.
    entries: Option<Vec<Entry>>,
    next: usize,
    offset: u64,
    file: Option<File>,
    /// Bytes of the manifest and of the contents.
    received: u64,
    /// Whether all has arrived, after which the directory stays.
    complete: bool,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if !self.complete {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

impl Incoming {
    /// The list of what is coming has arrived: makes its directories and empty files.
    fn lay_out(&mut self) -> Result<(), Error> {
        let entries: Vec<Entry> =
            serde_json::from_slice(&self.manifest).map_err(|e| Error::Invalid(e.to_string()))?;
        tree::check(&entries)?;
        if entries.is_empty() {
            return Err(Error::Invalid("nothing is coming".into()));
        }
        if entries.iter().map(|e| e.size).sum::<u64>() != self.total {
            return Err(Error::Invalid("sizes do not add up".into()));
        }
        tree::make_private(&self.dir)?;
        for entry in entries.iter().filter(|e| e.kind == Kind::Dir) {
            let dir = tree::below(&self.dir, &entry.path);
            std::fs::create_dir_all(&dir)?;
            if let Some(mark) = &entry.quarantine {
                tree::set_quarantine(&dir, mark)?;
            }
        }
        for entry in entries
            .iter()
            .filter(|e| matches!(e.kind, Kind::File { .. } | Kind::Rep(_)) && e.size == 0)
        {
            let path = tree::below(&self.dir, &entry.path);
            finish_file(&File::create_new(&path)?, &entry.kind)?;
            if let Some(mark) = &entry.quarantine {
                tree::set_quarantine(&path, mark)?;
            }
        }
        self.entries = Some(entries);
        self.next = self.content_from(0);
        Ok(())
    }

    fn content_from(&self, index: usize) -> usize {
        let entries = self.entries.as_deref().unwrap_or_default();
        (index..entries.len())
            .find(|&i| entries[i].size > 0)
            .unwrap_or(entries.len())
    }

    fn write(&mut self, entry: u32, offset: u64, data: &[u8]) -> Result<(), Error> {
        let out_of_turn = || Error::Invalid("a chunk out of turn".into());
        if self.entries.is_none() {
            if entry != MANIFEST || offset != self.manifest.len() as u64 {
                return Err(out_of_turn());
            }
            self.manifest.extend_from_slice(data);
            return match (self.manifest.len() as u64).cmp(&self.manifest_len) {
                std::cmp::Ordering::Less => Ok(()),
                std::cmp::Ordering::Equal => self.lay_out(),
                std::cmp::Ordering::Greater => Err(out_of_turn()),
            };
        }
        let at = self.next;
        let current = self
            .entries
            .as_deref()
            .and_then(|e| e.get(at))
            .ok_or_else(out_of_turn)?;
        let (size, kind, path) = (
            current.size,
            current.kind.clone(),
            tree::below(&self.dir, &current.path),
        );
        let mark = current.quarantine.clone();
        if entry as usize != at || offset != self.offset || data.len() as u64 > size - offset {
            return Err(out_of_turn());
        }
        if self.file.is_none() {
            self.file = Some(File::create_new(&path)?);
        }
        let file = self.file.as_mut().expect("opened above");
        file.write_all(data)?;
        self.offset += data.len() as u64;
        if self.offset == size {
            finish_file(file, &kind)?;
            if let Some(mark) = &mark {
                tree::set_quarantine(&path, mark)?;
            }
            self.file = None;
            self.offset = 0;
            self.next = self.content_from(at + 1);
        }
        Ok(())
    }

    /// What has arrived, once all of it has.
    fn finished(&mut self) -> Result<Option<Clip>, Error> {
        let Some(entries) = self.entries.as_deref() else {
            return Ok(None);
        };
        if self.next < entries.len() {
            return Ok(None);
        }
        for entry in entries {
            if let Kind::Link(target) = &entry.kind {
                link(target, &tree::below(&self.dir, &entry.path))?;
            }
        }
        let mut clip = Clip {
            concealed: self.concealed,
            ..Clip::default()
        };
        for entry in entries {
            let path = tree::below(&self.dir, &entry.path);
            match &entry.kind {
                Kind::Rep(uti) => clip.reps.push(Rep {
                    uti: uti.clone(),
                    path,
                }),
                _ if !entry.path.contains('/') => clip.files.push(path),
                _ => {}
            }
        }
        self.complete = true;
        Ok(Some(clip))
    }
}

#[cfg(unix)]
fn finish_file(file: &File, kind: &Kind) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if *kind == (Kind::File { exec: true }) {
        file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn finish_file(_: &File, _: &Kind) -> std::io::Result<()> {
    Ok(())
}

/// `O_NOFOLLOW` where its number is known: macOS, and Linux on x86-64 and arm64.
#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )
))]
const NOFOLLOW: Option<i32> = Some(if cfg!(target_os = "macos") {
    0x0100
} else {
    0o400000
});
#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )
)))]
const NOFOLLOW: Option<i32> = None;

/// Opens a listed file. Where the flag is known, a link that has taken the file's place is not
/// followed. Elsewhere it is, and [`unchanged`] refuses what it leads to before a byte is read.
#[cfg(unix)]
fn open_plain(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    match NOFOLLOW {
        Some(flag) => std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flag)
            .open(path),
        None => File::open(path),
    }
}

#[cfg(not(unix))]
fn open_plain(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// Whether the path still names the file that was listed, as `listed` says. It is looked at before
/// the file is opened: opening a named pipe that has taken the file's place waits for a writer.
fn named_as_listed(path: &Path, listed: &Stamp) -> Result<(), Error> {
    if Stamp::of(&std::fs::symlink_metadata(path)?) == *listed {
        Ok(())
    } else {
        Err(Error::Changed)
    }
}

/// Whether nothing else has taken the place of a listed file whose contents are known. Its deletion changes nothing
/// of what was listed.
fn not_replaced(source: &Source) -> Result<(), Error> {
    match named_as_listed(&source.path, &source.stamp) {
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        looked => looked,
    }
}

/// Whether `file` is still the file that was listed, as `listed` says.
fn unchanged(file: &File, listed: &Stamp) -> Result<(), Error> {
    if Stamp::of(&file.metadata()?) == *listed {
        Ok(())
    } else {
        Err(Error::Changed)
    }
}

#[cfg(unix)]
fn link(target: &str, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

/// Links need a privilege there that a copy should not ask for.
#[cfg(not(unix))]
fn link(_: &str, _: &Path) -> std::io::Result<()> {
    Ok(())
}

pub struct Receiver {
    root: PathBuf,
    current: Option<Incoming>,
}

impl Receiver {
    /// Each transfer is written into a directory of its own below `root`.
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            current: None,
        }
    }

    pub fn frame(&mut self, frame: &Frame<'_>) -> Step {
        match *frame {
            Frame::Offer {
                id,
                manifest,
                total,
                concealed,
                ..
            } => {
                self.current = None;
                if manifest > MAX_MANIFEST || total > MAX_FILE_BYTES {
                    return refused(id, Reason::TooBig);
                }
                self.current = Some(Incoming {
                    id,
                    concealed,
                    dir: self.root.join(format!("{:016x}", rand::random::<u64>())),
                    manifest_len: manifest,
                    total,
                    manifest: Vec::new(),
                    entries: None,
                    next: 0,
                    offset: 0,
                    file: None,
                    received: 0,
                    complete: false,
                });
                Step::default()
            }
            Frame::Chunk {
                id,
                entry,
                offset,
                sent_us,
                data,
            } => {
                let Some(incoming) = self.current.as_mut().filter(|i| i.id == id) else {
                    return Step::default();
                };
                let done = match incoming
                    .write(entry, offset, data)
                    .and_then(|()| incoming.finished())
                {
                    Ok(done) => done,
                    Err(e) => {
                        eprintln!("openuu clipboard: {e}");
                        self.current = None;
                        let reason = match e {
                            Error::TooBig(_) => Reason::TooBig,
                            _ => Reason::Failed,
                        };
                        return refused(id, reason);
                    }
                };
                incoming.received += data.len() as u64;
                let ack = Frame::Ack {
                    id,
                    received: incoming.received,
                    sent_us,
                };
                if done.is_some() {
                    self.current = None;
                }
                Step {
                    reply: Some(ack.encode()),
                    done,
                }
            }
            Frame::Cancel { id } => {
                self.current.take_if(|i| i.id == id);
                Step::default()
            }
            _ => Step::default(),
        }
    }

    /// Stops taking what is under way, and returns its number.
    pub fn drop_current(&mut self) -> Option<u32> {
        self.current.take().map(|incoming| incoming.id)
    }

    /// Bytes of contents written and in all, while a transfer is under way.
    pub fn progress(&self) -> Option<(u64, u64)> {
        let incoming = self.current.as_ref()?;
        Some((
            incoming.received.saturating_sub(incoming.manifest_len),
            incoming.total,
        ))
    }
}

fn refused(id: u32, reason: Reason) -> Step {
    Step {
        reply: Some(Frame::Reject { id, reason }.encode()),
        done: None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tree::tests::Scratch;
    use super::*;

    /// Carries frames from `sender` to `receiver` and their answers back until neither has more,
    /// or `stop_after` chunks have gone. Returns the clip if it arrived.
    fn carry(sender: &mut Sender, receiver: &mut Receiver, stop_after: usize) -> Option<Clip> {
        let mut done = None;
        let mut now = Duration::ZERO;
        for _ in 0..stop_after {
            let Some(bytes) = sender.next(now).unwrap() else {
                break;
            };
            let step = receiver.frame(&Frame::decode(&bytes).unwrap());
            now += Duration::from_millis(1);
            if let Some(reply) = step.reply
                && let Some(Frame::Ack {
                    id,
                    received,
                    sent_us,
                }) = Frame::decode(&reply)
            {
                sender.ack(id, received, sent_us, now);
            }
            done = done.or(step.done);
        }
        done
    }

    fn begin(sender: &mut Sender, receiver: &mut Receiver, clip: &Clip) {
        let offer = sender.start(clip, 0).unwrap();
        receiver.frame(&Frame::decode(&offer).unwrap());
    }

    #[test]
    fn a_folder_and_a_text_arrive_as_they_left() {
        let from = Scratch::new();
        let to = Scratch::new();
        let folder = from.0.join("photos");
        std::fs::create_dir_all(folder.join("empty")).unwrap();
        let picture: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(folder.join("big.bin"), &picture).unwrap();
        std::fs::write(folder.join("none.txt"), "").unwrap();
        let (mut sender, mut receiver) = (Sender::default(), Receiver::new(to.0.clone()));

        begin(
            &mut sender,
            &mut receiver,
            &Clip {
                files: vec![folder],
                ..Clip::default()
            },
        );
        let clip = carry(&mut sender, &mut receiver, usize::MAX).unwrap();
        assert_eq!(clip.files.len(), 1);
        assert_eq!(clip.files[0].file_name().unwrap(), "photos");
        assert!(clip.files[0].starts_with(&to.0));
        assert!(clip.files[0].join("empty").is_dir());
        assert_eq!(
            std::fs::read(clip.files[0].join("big.bin")).unwrap(),
            picture
        );
        assert_eq!(std::fs::read(clip.files[0].join("none.txt")).unwrap(), b"");
        assert_eq!(sender.progress(), None);
        assert_eq!(receiver.progress(), None);

        std::fs::write(from.0.join("text"), "你好").unwrap();
        let reps = vec![Rep {
            uti: "public.utf8-plain-text".into(),
            path: from.0.join("text"),
        }];
        begin(
            &mut sender,
            &mut receiver,
            &Clip {
                concealed: true,
                reps,
                ..Clip::default()
            },
        );
        let clip = carry(&mut sender, &mut receiver, usize::MAX).unwrap();
        assert!(clip.concealed);
        assert_eq!(clip.reps[0].uti, "public.utf8-plain-text");
        assert_eq!(std::fs::read_to_string(&clip.reps[0].path).unwrap(), "你好");
    }

    #[test]
    fn a_newer_copy_takes_the_place_of_one_still_under_way() {
        let from = Scratch::new();
        let to = Scratch::new();
        std::fs::write(from.0.join("old"), vec![1; 200_000]).unwrap();
        std::fs::write(from.0.join("new"), "new").unwrap();
        let (mut sender, mut receiver) = (Sender::default(), Receiver::new(to.0.clone()));
        let clip = |name: &str| Clip {
            files: vec![from.0.join(name)],
            ..Clip::default()
        };

        begin(&mut sender, &mut receiver, &clip("old"));
        assert_eq!(carry(&mut sender, &mut receiver, 3), None);
        assert!(sender.progress().is_some() && receiver.progress().is_some());

        begin(&mut sender, &mut receiver, &clip("new"));
        let arrived = carry(&mut sender, &mut receiver, usize::MAX).unwrap();
        assert_eq!(std::fs::read_to_string(&arrived.files[0]).unwrap(), "new");
        // What was half written is not left behind.
        assert_eq!(std::fs::read_dir(&to.0).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_clip_with_nothing_to_send_is_neither_offered_nor_taken() {
        let from = Scratch::new();
        let to = Scratch::new();
        // A link that leads out is all that was copied.
        std::os::unix::fs::symlink("/etc/hosts", from.0.join("hosts")).unwrap();
        let mut sender = Sender::default();
        let clip = Clip {
            files: vec![from.0.join("hosts")],
            ..Clip::default()
        };
        assert!(sender.start(&clip, 0).is_err());
        assert_eq!(sender.progress(), None);

        let mut receiver = Receiver::new(to.0.clone());
        receiver.frame(&Frame::Offer {
            id: 1,
            after: 0,
            manifest: 2,
            total: 0,
            concealed: false,
        });
        let step = receiver.frame(&Frame::Chunk {
            id: 1,
            entry: MANIFEST,
            offset: 0,
            sent_us: 0,
            data: b"[]",
        });
        assert_eq!(step.done, None);
        assert_eq!(
            step.reply.as_deref().and_then(Frame::decode),
            Some(Frame::Reject {
                id: 1,
                reason: Reason::Failed
            })
        );
        assert_eq!(std::fs::read_dir(&to.0).unwrap().count(), 0);
    }

    #[test]
    fn each_transfer_starts_as_carefully_as_the_first() {
        let from = Scratch::new();
        let to = Scratch::new();
        std::fs::write(from.0.join("big"), vec![1; 1 << 20]).unwrap();
        let (mut sender, mut receiver) = (Sender::default(), Receiver::new(to.0.clone()));
        let clip = Clip {
            files: vec![from.0.join("big")],
            ..Clip::default()
        };
        let careful = sender.pacer.window();
        begin(&mut sender, &mut receiver, &clip);
        carry(&mut sender, &mut receiver, usize::MAX).unwrap();
        assert!(sender.pacer.window() > careful);
        // The link may be a different one by the time something else is copied.
        sender.start(&clip, 0).unwrap();
        assert_eq!(sender.pacer.window(), careful);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn what_was_downloaded_stays_marked_as_downloaded() {
        let from = Scratch::new();
        let to = Scratch::new();
        let app = from.0.join("tool");
        std::fs::write(&app, "x").unwrap();
        tree::set_quarantine(&app, "0081;00000000;Safari;").unwrap();
        let (mut sender, mut receiver) = (Sender::default(), Receiver::new(to.0.clone()));
        begin(
            &mut sender,
            &mut receiver,
            &Clip {
                files: vec![app],
                ..Clip::default()
            },
        );
        let clip = carry(&mut sender, &mut receiver, usize::MAX).unwrap();
        assert_eq!(
            tree::quarantine(&clip.files[0]).as_deref(),
            Some("0081;00000000;Safari;")
        );
    }

    #[test]
    fn a_transfer_that_would_step_outside_is_refused() {
        let to = Scratch::new();
        let mut receiver = Receiver::new(to.0.clone());
        let escape = Entry {
            path: "../escape".into(),
            kind: Kind::File { exec: false },
            size: 1,
            quarantine: None,
        };
        let manifest = serde_json::to_vec(&[escape]).unwrap();
        receiver.frame(&Frame::Offer {
            id: 1,
            after: 0,
            manifest: manifest.len() as u64,
            total: 1,
            concealed: false,
        });
        let step = receiver.frame(&Frame::Chunk {
            id: 1,
            entry: MANIFEST,
            offset: 0,
            sent_us: 0,
            data: &manifest,
        });
        assert_eq!(step.done, None);
        assert_eq!(
            step.reply.as_deref().and_then(Frame::decode),
            Some(Frame::Reject {
                id: 1,
                reason: Reason::Failed
            })
        );
        assert!(!to.0.join("escape").exists() && !to.0.parent().unwrap().join("escape").exists());
    }

    /// Takes every chunk of `sender` as the pacer lets it go, answering each as the receiver does,
    /// and runs `after` after each. Returns how many there were, or why the sender stopped.
    fn drain(sender: &mut Sender, mut after: impl FnMut(usize)) -> Result<usize, Error> {
        let (mut chunks, mut received) = (0, 0u64);
        let mut now = Duration::ZERO;
        while let Some(bytes) = sender.next(now)? {
            if let Some(Frame::Chunk { id, data, .. }) = Frame::decode(&bytes) {
                received += data.len() as u64;
                let sent_us = now.saturating_sub(Duration::from_millis(1)).as_micros() as u64;
                sender.ack(id, received, sent_us, now);
            }
            after(chunks);
            chunks += 1;
            now += Duration::from_millis(1);
        }
        Ok(chunks)
    }

    /// Rewrites `file` in place at the same size, as if it had been written later.
    fn rewrite(file: &Path, byte: u8) {
        let size = std::fs::metadata(file).unwrap().len() as usize;
        std::fs::write(file, vec![byte; size]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
    }

    #[test]
    fn a_file_rewritten_while_it_is_sent_fails_the_copy() {
        let from = Scratch::new();
        let file = from.0.join("big");
        std::fs::write(&file, vec![1u8; 300_000]).unwrap();
        // No answers come back here, so the window is never the limit.
        let mut sender = Sender::new(16 << 20);
        sender
            .start(
                &Clip {
                    files: vec![file.clone()],
                    ..Clip::default()
                },
                0,
            )
            .unwrap();
        let result = drain(&mut sender, |chunk| {
            if chunk == 3 {
                rewrite(&file, 2);
            }
        });
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn a_file_rewritten_before_its_turn_fails_the_copy() {
        let from = Scratch::new();
        let (small, big) = (from.0.join("a"), from.0.join("b"));
        std::fs::write(&small, "hello").unwrap();
        std::fs::write(&big, vec![1u8; 300_000]).unwrap();
        let mut sender = Sender::new(16 << 20);
        sender
            .start(
                &Clip {
                    files: vec![small, big.clone()],
                    ..Clip::default()
                },
                0,
            )
            .unwrap();
        rewrite(&big, 2);
        assert!(drain(&mut sender, |_| {}).is_err());
    }

    #[test]
    fn a_file_replaced_after_it_was_listed_fails_the_copy() {
        let from = Scratch::new();
        let file = from.0.join("note");
        std::fs::write(&file, "hello").unwrap();
        let mut sender = Sender::new(16 << 20);
        sender
            .start(
                &Clip {
                    files: vec![file.clone()],
                    ..Clip::default()
                },
                0,
            )
            .unwrap();
        let other = from.0.join("other");
        std::fs::write(&other, "HELLO").unwrap();
        std::fs::rename(&other, &file).unwrap();
        assert!(drain(&mut sender, |_| {}).is_err());
    }

    /// Most apps save a file by putting a new one in its place.
    #[test]
    fn a_file_replaced_while_it_is_sent_fails_the_copy_and_one_deleted_does_not() {
        for replaced in [true, false] {
            let from = Scratch::new();
            let (file, other) = (from.0.join("note"), from.0.join("other"));
            std::fs::write(&file, vec![1u8; 300_000]).unwrap();
            std::fs::write(&other, vec![2u8; 300_000]).unwrap();
            let mut sender = Sender::new(16 << 20);
            sender
                .start(
                    &Clip {
                        files: vec![file.clone()],
                        ..Clip::default()
                    },
                    0,
                )
                .unwrap();
            // The first chunk is the list, and the next ones are of the file.
            let result = drain(&mut sender, |chunk| {
                if chunk == 1 {
                    match replaced {
                        true => std::fs::rename(&other, &file).unwrap(),
                        false => std::fs::remove_file(&file).unwrap(),
                    }
                }
            });
            match replaced {
                true => assert!(matches!(result, Err(Error::Changed)), "{result:?}"),
                false => assert!(result.is_ok(), "{result:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_swapped_for_a_link_after_it_was_listed_is_not_followed() {
        let from = Scratch::new();
        let file = from.0.join("note");
        let secret = from.0.join("secret");
        std::fs::write(&file, "hello").unwrap();
        // The same size, so that following the link would send all of it.
        std::fs::write(&secret, "HELLO").unwrap();
        let mut sender = Sender::new(16 << 20);
        sender
            .start(
                &Clip {
                    files: vec![file.clone()],
                    ..Clip::default()
                },
                0,
            )
            .unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&secret, &file).unwrap();
        let result = drain(&mut sender, |_| {});
        assert!(matches!(result, Err(Error::Changed)), "{result:?}");
    }

    /// Where `O_NOFOLLOW` is known, the open itself refuses a link, with ELOOP.
    #[cfg(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    ))]
    #[test]
    fn open_plain_refuses_a_link_where_the_flag_is_known() {
        let from = Scratch::new();
        let (file, secret) = (from.0.join("note"), from.0.join("secret"));
        std::fs::write(&secret, "HELLO").unwrap();
        std::os::unix::fs::symlink(&secret, &file).unwrap();
        let error = open_plain(&file).unwrap_err();
        // ELOOP is 62 on macOS and 40 on Linux.
        let eloop = if cfg!(target_os = "macos") { 62 } else { 40 };
        assert_eq!(error.raw_os_error(), Some(eloop), "{error:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_swapped_for_a_named_pipe_after_it_was_listed_fails_the_copy_without_waiting() {
        let from = Scratch::new();
        let file = from.0.join("note");
        std::fs::write(&file, "hello").unwrap();
        let mut sender = Sender::new(16 << 20);
        sender
            .start(
                &Clip {
                    files: vec![file.clone()],
                    ..Clip::default()
                },
                0,
            )
            .unwrap();
        std::fs::remove_file(&file).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&file).status();
        assert!(made.unwrap().success());
        // Opening a named pipe waits for a writer that does not come, so the copy must refuse it first.
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(drain(&mut sender, |_| {}));
        });
        match outcome.recv_timeout(Duration::from_secs(10)) {
            Ok(result) => assert!(matches!(result, Err(Error::Changed)), "{result:?}"),
            Err(_) => panic!("the copy waits for a named pipe that took the place of the file"),
        }
    }

    #[test]
    fn an_empty_file_that_is_not_written_to_is_sent_as_it_was_listed() {
        let from = Scratch::new();
        let (empty, text) = (from.0.join("empty"), from.0.join("text"));
        std::fs::write(&empty, "").unwrap();
        std::fs::write(&text, "hello").unwrap();
        let mut sender = Sender::new(16 << 20);
        sender
            .start(
                &Clip {
                    files: vec![empty, text],
                    ..Clip::default()
                },
                0,
            )
            .unwrap();
        let result = drain(&mut sender, |_| {});
        assert!(result.is_ok(), "{result:?}");
    }

    /// Programs keep empty files as locks, which come and go.
    #[test]
    fn an_empty_file_deleted_after_it_was_listed_is_sent_as_it_was_listed() {
        let from = Scratch::new();
        let (lock, text) = (from.0.join("lock"), from.0.join("text"));
        std::fs::write(&lock, "").unwrap();
        std::fs::write(&text, "hello").unwrap();
        let mut sender = Sender::new(16 << 20);
        sender
            .start(
                &Clip {
                    files: vec![lock.clone(), text],
                    ..Clip::default()
                },
                0,
            )
            .unwrap();
        std::fs::remove_file(&lock).unwrap();
        let result = drain(&mut sender, |_| {});
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn an_empty_file_written_to_after_it_was_listed_fails_the_copy() {
        let from = Scratch::new();
        let (empty, text) = (from.0.join("empty"), from.0.join("text"));
        std::fs::write(&empty, "").unwrap();
        std::fs::write(&text, "hello").unwrap();
        let mut sender = Sender::new(16 << 20);
        sender
            .start(
                &Clip {
                    files: vec![empty.clone(), text],
                    ..Clip::default()
                },
                0,
            )
            .unwrap();
        std::fs::write(&empty, "written meanwhile").unwrap();
        let result = drain(&mut sender, |_| {});
        assert!(matches!(result, Err(Error::Changed)), "{result:?}");
    }
}
