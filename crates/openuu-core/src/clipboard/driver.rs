//! One end of a clipboard sync: watches the local pasteboard, sends what is newly copied there and
//! puts there what arrives. The host and the controller run the same loop.

use super::tree::{Error, make_private, restrict};
use super::{Clip, Frame, Reason, Receiver, Sender};
use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::{Instant, MissedTickBehavior};

/// What a pasteboard says of itself when asked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Count {
    /// It may be read and written. The number changes whenever something is copied.
    Open(i64),
    /// It may not be touched, as on a locked computer: what is copied meanwhile is never sent.
    /// The number, where it can be had, tells that apart from what is copied afterwards.
    Closed(Option<i64>),
    /// It could not be asked, which changes nothing.
    Unknown,
}

/// The local pasteboard. Its methods may block.
pub trait Pasteboard: Send + Sync + 'static {
    fn change_count(&self) -> Count;
    /// Whether the computer may ask the person before this lets it be read.
    fn asks(&self) -> bool;
    /// What is on it now, the data of its forms written below `dir`. `None`: nothing to sync.
    fn read(&self, dir: &Path) -> Result<Option<Clip>, String>;
    /// Puts `clip` on it if its change count is still `count`, and returns the one it then has.
    /// `None`: something was copied meanwhile, which stays.
    fn write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, String>;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Role {
    /// Says that it syncs, and follows the controller's switch.
    Host,
    /// Sends nothing before the host has said that it syncs.
    Controller,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub role: Role,
    /// Transfers are written below this, each in a directory of its own.
    pub dir: PathBuf,
    /// How often the pasteboard is looked at.
    pub poll: Duration,
    /// The most a transfer keeps on its way: [`super::window`] of the channel's protocol.
    pub window: usize,
}

/// What a person may want to be told about.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    /// The other side syncs.
    Available,
    Sending {
        done: u64,
        total: u64,
    },
    Receiving {
        done: u64,
        total: u64,
    },
    /// What was copied is on the pasteboard of the other computer, or on this one's.
    Done {
        sending: bool,
    },
    /// Nothing is under way any more.
    Idle,
    /// What was copied at the other side is read slowly, and the person there may be asked to allow it.
    Waiting,
    /// What was copied is more than is synced.
    TooBig,
    Failed,
}

/// Written transfers are kept this long: the pasteboard may still name their files.
const KEPT: Duration = Duration::from_secs(24 * 3600);

/// The file beside the transfers that names the copy of files last put on the pasteboard. The
/// pasteboard refers to those files, so they stay until it no longer does.
const PASTED: &str = "pasted-files";
/// What earlier versions wrote for the copy last put on the pasteboard, text or files alike.
const EARLIER_PASTED: &str = "pasted";

/// An app clears the pasteboard, which moves the count, and writes to it up to this much later,
/// which does not.
const WRITTEN_WITHIN: Duration = Duration::from_secs(2);
/// A read of the pasteboard that the person may be asked about, and that takes at least this
/// long, is told to the other side: it is waiting for the paste to be allowed.
const READING_AFTER: Duration = Duration::from_secs(1);
/// The transfers are swept this often while the channel is open, as well as when it opens.
#[cfg(not(test))]
const SWEEP_EVERY: Duration = Duration::from_secs(3600);
#[cfg(test)]
const SWEEP_EVERY: Duration = Duration::from_millis(50);

/// A read of the pasteboard that is under way, and what its result is applied to.
struct Look {
    /// The read, and the change count taken straight after it.
    read: JoinHandle<(Result<Option<Clip>, String>, Count)>,
    /// The change count the read was started for, and the one before it.
    count: i64,
    before: Option<i64>,
    newly: bool,
    late: bool,
    /// The last offer of the other side that had arrived when what is read was copied.
    known: u32,
    dir: PathBuf,
    /// The state the read was started in. A switch or a lock since then makes its result stale.
    epoch: u64,
    /// When the other side is told that the read takes long, if the person may be asked about it.
    told_at: Instant,
    /// Whether the other side has been told so.
    announced: bool,
    /// Whether the read was started for a copy that waits for the pasteboard to be looked at.
    for_put: bool,
}

/// A copy from the other side that has arrived whole, and waits for the pasteboard to be looked at
/// before it is put on it.
struct Waiting {
    id: u32,
    clip: Clip,
    landed: Option<PathBuf>,
    /// The answer to the last chunk, which goes out once the copy is on the pasteboard.
    reply: Option<Vec<u8>>,
}

struct State<E> {
    pasteboard: Arc<dyn Pasteboard>,
    dir: PathBuf,
    sender: Sender,
    receiver: Receiver,
    /// The other side takes part: the host has said so, or the controller has a switch at all.
    available: bool,
    on: bool,
    /// The last change dealt with. `None` while the pasteboard may not or cannot be looked at.
    seen: Option<i64>,
    /// A change dealt with that had nothing to read, and until when it is looked at again.
    unwritten: Option<(i64, Instant)>,
    /// The change count when the transfer now arriving was offered.
    offered_at: Option<i64>,
    /// The last offer of the other side that had arrived when what is here was copied.
    known: u32,
    /// The last offer to arrive, and the change count then; `None` until it can be had.
    arrived: Option<(u32, Option<i64>)>,
    /// Where the data being sent was written down.
    written: Option<PathBuf>,
    /// Where the pasteboard is being read into.
    reading: Option<PathBuf>,
    /// The pasteboard is being read, and the person may be asked about that first.
    asking: Arc<AtomicBool>,
    /// False once the sync has ended: a read still under way then cleans up after itself.
    alive: Arc<AtomicBool>,
    /// The read of the pasteboard under way, if any.
    look: Option<Look>,
    /// A copy that waits for the pasteboard to be looked at before it is put.
    waiting: Option<Waiting>,
    /// Frames held back while a read is out, in the order they came.
    held: VecDeque<Vec<u8>>,
    /// Counts the switches and the clears that make what a read found stale.
    epoch: u64,
    /// Frames to send before the next chunk.
    outbox: Vec<Vec<u8>>,
    events: E,
    /// The percent of a transfer last told of, and whether it was going out.
    told: Option<(bool, u64)>,
}

/// Runs `call` where it may block.
async fn blocking<T: Send + 'static>(
    pasteboard: &Arc<dyn Pasteboard>,
    call: impl FnOnce(&dyn Pasteboard) -> T + Send + 'static,
) -> Option<T> {
    let pasteboard = pasteboard.clone();
    tokio::task::spawn_blocking(move || call(pasteboard.as_ref()))
        .await
        .ok()
}

impl<E: FnMut(Event)> State<E> {
    async fn count(&self) -> Count {
        blocking(&self.pasteboard, |p| p.change_count())
            .await
            .unwrap_or(Count::Unknown)
    }

    /// Takes what is on the pasteboard by now as dealt with: it is not sent.
    async fn skip(&mut self) {
        self.epoch += 1;
        self.unwritten = None;
        match self.count().await {
            Count::Open(count) => self.seen = Some(count),
            Count::Closed(at) => self.seen = at,
            // Whatever the next look finds may be from before now.
            Count::Unknown => self.seen = None,
        }
    }

    fn say(&mut self, frame: Frame<'_>) {
        self.outbox.push(frame.encode());
    }

    fn explain(&mut self, reason: Reason) {
        match reason {
            Reason::TooBig => (self.events)(Event::TooBig),
            Reason::Failed => (self.events)(Event::Failed),
            Reason::Stopped => {}
        }
    }

    /// Removes what was written down to be sent.
    fn discard(&mut self) {
        if let Some(dir) = self.written.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// What has been copied by `count` was copied knowing of the last offer, if that came first.
    fn learn(&mut self, count: i64) {
        if let Some((id, Some(at))) = self.arrived
            && count != at
        {
            self.known = id;
        }
    }

    fn stop_sending(&mut self) {
        if let Some(cancel) = self.sender.cancel() {
            self.outbox.push(cancel);
        }
        self.discard();
    }

    /// Gives up the copy made here, and says why at both ends. It takes a number all the same, so that what the other
    /// side copied without knowing of it is not put over it.
    fn give_up(&mut self, reason: Reason) {
        self.stop_sending();
        self.explain(reason);
        let id = self.sender.pass();
        self.say(Frame::Unsent { id, reason });
    }

    /// Ends what is under way, both ways.
    fn stop(&mut self) {
        self.epoch += 1;
        if let Some(id) = self.receiver.drop_current() {
            self.say(Frame::Reject {
                id,
                reason: Reason::Stopped,
            });
        }
        if let Some(Waiting { id, landed, .. }) = self.waiting.take() {
            self.say(Frame::Reject {
                id,
                reason: Reason::Stopped,
            });
            if let Some(landed) = landed {
                let _ = std::fs::remove_dir_all(landed);
            }
        }
        self.stop_sending();
    }

    /// Whether a read is out, or a copy waits for the pasteboard to be looked at.
    fn busy(&self) -> bool {
        self.look.is_some() || self.waiting.is_some()
    }

    /// Looks for something newly copied here, and starts reading it when it must be offered. The
    /// read runs in a task of its own; [`Self::finish_look`] applies what it finds once it is there.
    async fn start_look(&mut self, for_put: bool) -> Option<Look> {
        let count = match self.count().await {
            Count::Open(count) => count,
            // Not to be touched any more, as on a locked computer: nothing is finished.
            Count::Closed(at) => {
                self.seen = at;
                self.unwritten = None;
                self.stop();
                return None;
            }
            Count::Unknown => return None,
        };
        // The first count to be had since something arrived: what was copied up to now came before.
        if let Some((_, at @ None)) = &mut self.arrived {
            *at = Some(count);
        }
        let before = self.seen.replace(count);
        let newly = before.is_some_and(|seen| seen != count);
        // What has been written since a change that had nothing to read is new as well.
        let late = !newly
            && self
                .unwritten
                .is_some_and(|(at, until)| at == count && Instant::now() < until);
        if !((newly || late) && self.on && self.available) {
            return None;
        }
        self.learn(count);
        let dir = self.dir.join(format!("out-{:016x}", rand::random::<u64>()));
        self.reading = Some(dir.clone());
        let (into, alive) = (dir.clone(), self.alive.clone());
        let asking = self.asking.clone();
        let pasteboard = self.pasteboard.clone();
        let read = tokio::task::spawn_blocking(move || {
            asking.store(pasteboard.asks(), Ordering::Release);
            let read = pasteboard.read(&into);
            asking.store(false, Ordering::Release);
            if !alive.load(Ordering::Acquire) {
                let _ = std::fs::remove_dir_all(&into);
            }
            (read, pasteboard.change_count())
        });
        Some(Look {
            read,
            count,
            before,
            newly,
            late,
            known: self.known,
            dir,
            epoch: self.epoch,
            told_at: Instant::now() + READING_AFTER,
            announced: false,
            for_put,
        })
    }

    /// Applies what a read found, once it is there. A read that was started before a switch or a
    /// lock finds nothing that is sent. The other side is told the read is over after all of it.
    async fn finish_look(
        &mut self,
        look: Look,
        joined: Result<(Result<Option<Clip>, String>, Count), JoinError>,
    ) {
        self.reading = None;
        if look.epoch != self.epoch || !(self.on && self.available) {
            let _ = std::fs::remove_dir_all(&look.dir);
        } else {
            self.decide(&look, joined.ok());
        }
        if look.announced {
            self.outbox.push(Frame::Reading { on: false }.encode());
        }
        if look.for_put {
            self.finish_waiting().await;
        }
    }

    /// Decides what a read found: sends it, tells of a failure, or leaves it be.
    fn decide(&mut self, look: &Look, outcome: Option<(Result<Option<Clip>, String>, Count)>) {
        let (read, after) = match outcome {
            Some((read, after)) => (Some(read), after),
            None => (None, Count::Unknown),
        };
        let count = look.count;
        let dir = &look.dir;
        let moved = match after {
            Count::Open(now) => now != count,
            Count::Closed(_) => true,
            Count::Unknown => false,
        };
        let found = match &read {
            Some(Ok(Some(_))) => after != Count::Unknown,
            Some(Err(_)) => true,
            _ => false,
        };
        if found && !moved {
            self.unwritten = None;
            // It was not there when what is arriving was taken on: it stays.
            if look.late {
                self.offered_at = None;
            }
        }
        let failed = match read {
            // Locked or copied over while it was read: nothing of it is sent or told. What is there
            // now is dealt with at the next look.
            _ if moved => {
                let _ = std::fs::remove_dir_all(dir);
                return;
            }
            // Nobody can say what is there: it is not sent, and read again.
            Some(Ok(Some(_))) if after == Count::Unknown => {
                self.seen = look.before;
                let _ = std::fs::remove_dir_all(dir);
                return;
            }
            Some(Ok(Some(clip))) => {
                // The pasteboard names no file received before, so the sweep may take them.
                let _ = std::fs::remove_file(self.dir.join(PASTED));
                // Whatever was on its way, there is something newer. What is not synced, such as
                // an emptied pasteboard, leaves it be.
                self.stop_sending();
                self.written = Some(dir.clone());
                match self.sender.start(&clip, look.known) {
                    Ok(offer) => return self.outbox.push(offer),
                    Err(e) => {
                        eprintln!("openuu clipboard: {e}");
                        match e {
                            Error::TooBig(_) => Reason::TooBig,
                            _ => Reason::Failed,
                        }
                    }
                }
            }
            Some(Err(e)) => {
                eprintln!("openuu clipboard: could not read the pasteboard: {e}");
                let _ = std::fs::remove_dir_all(dir);
                Reason::Failed
            }
            // Cleared and not written to yet, perhaps: it is looked at again for a while. It counts
            // as dealt with all the same, so that what arrives may still take its place.
            Some(Ok(None)) => {
                let _ = std::fs::remove_dir_all(dir);
                if look.newly {
                    self.unwritten = Some((count, Instant::now() + WRITTEN_WITHIN));
                }
                return;
            }
            None => {
                let _ = std::fs::remove_dir_all(dir);
                return;
            }
        };
        // What is on its way is older.
        self.give_up(failed);
    }

    /// Carries on with what waited, for as long as no read is out: the copy that needs the
    /// pasteboard looked at first, then what was held back, in the order it came.
    async fn settle(&mut self, role: Role, now: Duration) {
        while self.look.is_none() {
            if self.waiting.is_some() {
                self.look = self.start_look(true).await;
                if self.look.is_none() {
                    self.finish_waiting().await;
                }
                continue;
            }
            let Some(bytes) = self.held.pop_front() else {
                return;
            };
            if let Some(frame) = Frame::decode(&bytes) {
                self.apply(role, frame, now).await;
            }
        }
    }

    /// Takes a frame from the other side. While a read is out, an offer made by a side that had not
    /// heard of the copy being read may not be welcome, and that depends on what is sent once the
    /// read is done. Such an offer waits for it, and so does whatever comes after it.
    async fn take(&mut self, role: Role, bytes: &[u8], now: Duration) {
        let Some(frame) = Frame::decode(bytes) else {
            return;
        };
        let wait = !self.held.is_empty()
            || (self.busy()
                && matches!(frame, Frame::Offer { after, .. } if after >= self.sender.offered()));
        if wait {
            self.held.push_back(bytes.to_vec());
            return;
        }
        self.apply(role, frame, now).await;
    }

    async fn apply(&mut self, role: Role, frame: Frame<'_>, now: Duration) {
        match frame {
            Frame::Hello if role == Role::Controller && !self.available => {
                // What was copied while the other side had not said so stays here.
                self.skip().await;
                self.available = true;
                (self.events)(Event::Available);
                self.say(Frame::Enable(self.on));
            }
            Frame::Enable(on) if role == Role::Host => {
                // What was copied while off is not sent when switched on again. The first "on",
                // which every controller says, finds it on: what was copied just now still goes.
                if on && !self.on {
                    self.skip().await;
                }
                self.on = on;
                if !on {
                    self.stop();
                }
            }
            Frame::Ack {
                id,
                received,
                sent_us,
            } => {
                let sending = self.sender.is_sending(id);
                self.sender.ack(id, received, sent_us, now);
                if sending && !self.sender.is_sending(id) {
                    (self.events)(Event::Done { sending: true });
                }
            }
            Frame::Unsent { id, reason } => {
                self.note(id).await;
                // The other side has something newer than what is being sent to it.
                self.stop_sending();
                self.explain(reason);
            }
            Frame::Reading { on } => {
                if on {
                    (self.events)(Event::Waiting);
                } else if self.receiver.progress().is_none() && self.sender.progress().is_none() {
                    // What the read came to, if anything, has been said already.
                    (self.events)(Event::Idle);
                }
            }
            Frame::Reject { id, reason } if self.sender.is_sending(id) => {
                self.sender.cancel();
                self.discard();
                self.explain(reason);
            }
            Frame::Offer { id, .. } | Frame::Chunk { id, .. } | Frame::Cancel { id } => {
                if let Frame::Offer { after, .. } = frame {
                    // Noted even when it is not taken: what is copied here next comes after it.
                    if !self.welcome(id, after).await {
                        self.receiver.drop_current();
                        self.say(Frame::Reject {
                            id,
                            reason: Reason::Stopped,
                        });
                        return;
                    }
                    // The other side has something newer than what is being sent to it.
                    self.stop_sending();
                }
                let step = self.receiver.frame(&frame);
                let Some(clip) = step.done else {
                    self.outbox.extend(step.reply);
                    return;
                };
                // Nothing is said to have arrived before it is on the pasteboard.
                let landed = landing(&self.dir, &clip);
                if self.unwritten.is_some() {
                    // Something may have been written here since the last look, under a count that
                    // shows none: the pasteboard is looked at before the copy is put.
                    self.waiting = Some(Waiting {
                        id,
                        clip,
                        landed,
                        reply: step.reply,
                    });
                } else {
                    self.put_landed(id, clip, landed, step.reply).await;
                }
            }
            _ => {}
        }
    }

    /// Puts the copy that waited for the pasteboard to be looked at, unless it was dropped meanwhile.
    async fn finish_waiting(&mut self) {
        if let Some(Waiting {
            id,
            clip,
            landed,
            reply,
        }) = self.waiting.take()
        {
            self.put_landed(id, clip, landed, reply).await;
        }
    }

    /// Puts a copy that arrived on the pasteboard, and answers the chunk that completed it. Or says
    /// why that was not done.
    async fn put_landed(
        &mut self,
        id: u32,
        clip: Clip,
        landed: Option<PathBuf>,
        reply: Option<Vec<u8>>,
    ) {
        match self.put(clip, landed.as_deref()).await {
            Ok(()) => {
                self.outbox.extend(reply);
                (self.events)(Event::Done { sending: false });
            }
            Err(reason) => {
                if let Some(landed) = landed {
                    let _ = std::fs::remove_dir_all(landed);
                }
                self.explain(reason);
                self.say(Frame::Reject { id, reason });
            }
        }
    }

    /// Notes that the other side's copy numbered `id` has been heard of: what is copied here from
    /// now on comes after it. Returns the change count, unless the pasteboard may not be touched.
    async fn note(&mut self, id: u32) -> Option<i64> {
        match self.count().await {
            Count::Open(now) => {
                self.learn(now);
                self.arrived = Some((id, Some(now)));
                Some(now)
            }
            // What is copied here once it is unlocked comes after this.
            Count::Closed(_) => {
                self.known = id;
                self.arrived = None;
                None
            }
            Count::Unknown => {
                // A change since the one before shows even now.
                if let Some(seen) = self.seen {
                    self.learn(seen);
                }
                self.arrived = Some((id, None));
                // Writing asks again, and replaces only what was there at the last look.
                self.seen
            }
        }
    }

    /// Whether what is offered may take the place of what is here: not while switched off, not on
    /// a locked computer, and not over something copied here that the other side had not heard of
    /// when it copied.
    async fn welcome(&mut self, id: u32, after: u32) -> bool {
        let count = self.note(id).await;
        let welcome =
            self.on && count.is_some() && count == self.seen && after >= self.sender.offered();
        if welcome {
            self.offered_at = count;
        }
        welcome
    }

    /// Puts what arrived, written to `landed`, on the pasteboard. Otherwise why that was not done.
    async fn put(&mut self, clip: Clip, landed: Option<&Path>) -> Result<(), Reason> {
        // What was written here meanwhile is newer, and stays.
        let Some(count) = self.offered_at else {
            return Err(Reason::Stopped);
        };
        // The markers and the directory are settled in the write itself, so that they are right even if
        // this is dropped while the write runs.
        let files = !clip.files.is_empty();
        let landed = landed.map(Path::to_path_buf);
        let named = landed
            .as_deref()
            .and_then(Path::file_name)
            .map(ToOwned::to_owned)
            .filter(|_| files);
        let dir = self.dir.clone();
        let written = blocking(&self.pasteboard, move |p| {
            let result = p.write(&clip, count);
            let took = matches!(result, Ok(Some(_)));
            if took {
                let _ = std::fs::remove_file(dir.join(EARLIER_PASTED));
                match &named {
                    Some(name) => {
                        let _ = std::fs::write(dir.join(PASTED), name.as_encoded_bytes());
                    }
                    None => {
                        let _ = std::fs::remove_file(dir.join(PASTED));
                    }
                }
            }
            // Text is on the pasteboard once it is written, and nothing there refers to its directory.
            // Copied files that did not take are not kept either.
            if let Some(landed) = landed.filter(|_| !took || !files) {
                let _ = std::fs::remove_dir_all(landed);
            }
            result
        })
        .await;
        match written {
            Some(Ok(Some(written))) => {
                self.seen = Some(written);
                Ok(())
            }
            // Something was copied meanwhile, which stays, or it may not be touched now.
            Some(Ok(None)) => Err(Reason::Stopped),
            other => {
                eprintln!("openuu clipboard: could not write the pasteboard: {other:?}");
                Err(Reason::Failed)
            }
        }
    }

    fn report(&mut self) {
        let percent = |done: u64, total: u64| done.saturating_mul(100) / total.max(1);
        let (event, told) = match (self.receiver.progress(), self.sender.progress()) {
            (Some((done, total)), _) => (
                Event::Receiving { done, total },
                Some((false, percent(done, total))),
            ),
            (None, Some((done, total))) => (
                Event::Sending { done, total },
                Some((true, percent(done, total))),
            ),
            (None, None) => (Event::Idle, None),
        };
        if told != self.told {
            self.told = told;
            (self.events)(event);
        }
    }
}

impl<E> Drop for State<E> {
    /// What was written down to be sent, or kept for a copy that waits, does not outlast the sync.
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        let waiting = self.waiting.take().and_then(|waiting| waiting.landed);
        for dir in [self.written.take(), self.reading.take(), waiting]
            .into_iter()
            .flatten()
        {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// The directory below `dir` that a received `clip` was written to.
fn landing(dir: &Path, clip: &Clip) -> Option<PathBuf> {
    let first = clip
        .reps
        .first()
        .map(|rep| &rep.path)
        .or(clip.files.first())?;
    Some(dir.join(first.strip_prefix(dir).ok()?.components().next()?))
}

/// Removes transfers old enough that no pasteboard is likely to name them any more. The files that
/// the pasteboard names stay, however old: it may still be there.
fn sweep(dir: &Path) {
    let earlier = dir.join(EARLIER_PASTED);
    if let Ok(name) = std::fs::read_to_string(&earlier) {
        let copy = dir.join(&name);
        if !is_transfer_name(&name) || !copy.is_dir() {
            let _ = std::fs::remove_file(&earlier);
        } else if only_forms(&copy) {
            let _ = std::fs::remove_dir_all(&copy);
            let _ = std::fs::remove_file(&earlier);
        } else {
            let _ = std::fs::rename(&earlier, dir.join(PASTED));
        }
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let pasted = std::fs::read_to_string(dir.join(PASTED)).unwrap_or_default();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > KEPT));
        if old && name != PASTED && name != EARLIER_PASTED && name != *pasted {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// What a transfer's directory is called: 16 hex digits.
fn is_transfer_name(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `dir` holds exactly the plain files named `0`, `1` and so on up to their number: the forms
/// that an earlier version wrote for a copy of text or of a picture.
fn only_forms(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut names = HashSet::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            return false;
        }
        names.insert(entry.file_name());
    }
    (0..names.len()).all(|index| names.contains(OsStr::new(&index.to_string())))
}

/// Waits until `queued` says that the channel has no more than `most` waiting or on the way, so
/// that another frame can go: sending into a full send queue blocks. False: it is not open.
pub async fn room<Q: Future<Output = usize>>(
    open: impl Fn() -> bool,
    mut queued: impl FnMut() -> Q,
    most: usize,
) -> bool {
    while open() {
        if queued().await <= most {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
}

/// A sync on a thread of its own, where reading and writing files holds up nothing else. It ends
/// when this is dropped, even in the middle of a frame: drop it once its channel is done for.
pub struct Running(#[allow(dead_code)] oneshot::Sender<()>);

/// [`sync`], on a thread of its own.
pub fn spawn<S, F>(
    config: Config,
    pasteboard: Arc<dyn Pasteboard>,
    incoming: mpsc::Receiver<Vec<u8>>,
    enabled: watch::Receiver<bool>,
    send: S,
    events: impl FnMut(Event) + Send + 'static,
) -> Running
where
    S: FnMut(Vec<u8>) -> F + Send + 'static,
    F: Future<Output = bool> + Send + 'static,
{
    let (stop, stopped) = oneshot::channel::<()>();
    let runtime = tokio::runtime::Handle::current();
    runtime.clone().spawn_blocking(move || {
        runtime.block_on(async {
            tokio::select! {
                _ = sync(config, pasteboard, incoming, enabled, send, events) => {}
                _ = stopped => {}
            }
        })
    });
    Running(stop)
}

/// Runs until `incoming` closes or `send` reports that it can no longer send.
pub async fn sync<S, F>(
    config: Config,
    pasteboard: Arc<dyn Pasteboard>,
    mut incoming: mpsc::Receiver<Vec<u8>>,
    mut enabled: watch::Receiver<bool>,
    mut send: S,
    events: impl FnMut(Event) + Send,
) where
    S: FnMut(Vec<u8>) -> F + Send,
    F: Future<Output = bool> + Send,
{
    let role = config.role;
    let dir = config.dir.clone();
    let _ = tokio::task::spawn_blocking(move || {
        // Created private when it is missing, and made private when something else made it.
        let _ = make_private(&dir);
        let _ = restrict(&dir);
        sweep(&dir);
    })
    .await;
    let mut state = State {
        pasteboard,
        dir: config.dir.clone(),
        sender: Sender::new(config.window),
        receiver: Receiver::new(config.dir),
        available: role == Role::Host,
        on: role == Role::Host || *enabled.borrow_and_update(),
        seen: None,
        unwritten: None,
        offered_at: None,
        known: 0,
        arrived: None,
        written: None,
        reading: None,
        asking: Arc::default(),
        alive: Arc::new(AtomicBool::new(true)),
        look: None,
        waiting: None,
        held: VecDeque::new(),
        epoch: 0,
        outbox: Vec::new(),
        events,
        told: None,
    };
    state.skip().await;
    if role == Role::Host {
        state.say(Frame::Hello);
    }
    let started = Instant::now();
    let mut poll = tokio::time::interval(config.poll);
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut sweeps = tokio::time::interval_at(Instant::now() + SWEEP_EVERY, SWEEP_EVERY);
    sweeps.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut switch = role == Role::Controller;
    loop {
        state.settle(role, started.elapsed()).await;
        for frame in std::mem::take(&mut state.outbox) {
            if !send(frame).await {
                return;
            }
        }
        loop {
            match state.sender.next(started.elapsed()) {
                Ok(Some(chunk)) => {
                    if !send(chunk).await {
                        return;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    eprintln!("openuu clipboard: {e}");
                    state.give_up(Reason::Failed);
                    break;
                }
            }
        }
        if state.sender.progress().is_none() {
            state.discard();
        }
        state.report();
        // When the read under way is to be told to the other side as a slow one.
        let announce = state
            .look
            .as_ref()
            .filter(|look| !look.announced)
            .map(|look| look.told_at);
        tokio::select! {
            _ = poll.tick(), if state.look.is_none() => {
                state.look = state.start_look(false).await;
            }
            _ = sweeps.tick() => {
                let dir = state.dir.clone();
                // Not awaited: a sweep walks the directory, and the frames must not wait for it.
                drop(tokio::task::spawn_blocking(move || sweep(&dir)));
            }
            joined = async {
                (&mut state.look.as_mut().expect("the branch waits for a read").read).await
            }, if state.look.is_some() => {
                if let Some(look) = state.look.take() {
                    state.finish_look(look, joined).await;
                }
            }
            _ = tokio::time::sleep_until(announce.unwrap_or_else(Instant::now)),
                if announce.is_some() => {
                if let Some(look) = state.look.as_mut() {
                    if state.asking.load(Ordering::Acquire) {
                        look.announced = true;
                        state.outbox.push(Frame::Reading { on: true }.encode());
                    } else {
                        look.told_at = Instant::now() + READING_AFTER;
                    }
                }
            }
            frame = incoming.recv() => match frame {
                Some(bytes) => state.take(role, &bytes, started.elapsed()).await,
                None => return,
            },
            changed = enabled.changed(), if switch => {
                if changed.is_err() {
                    switch = false;
                    continue;
                }
                let on = *enabled.borrow_and_update();
                state.on = on;
                if !on {
                    state.stop();
                }
                // What was copied while off is not sent when switched on again.
                state.skip().await;
                if state.available {
                    state.say(Frame::Enable(on));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Rep;
    use super::super::tree::tests::Scratch;
    use super::*;
    use std::sync::Mutex;

    /// A pasteboard holding one text, written into the clip as a form of it, or copied files.
    #[derive(Default)]
    struct Board {
        count: Mutex<(i64, String, bool)>,
        files: Mutex<Vec<PathBuf>>,
        /// Someone copies this here just before what arrived is put on.
        copied_first: Mutex<Option<String>>,
        /// Reading waits for this.
        gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        /// Reading fails, once it is no longer waiting.
        unreadable: Mutex<bool>,
        /// The change count asked for after a read waits for this.
        check_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        read: Mutex<bool>,
        /// It cannot be asked for its change count.
        broken: Mutex<bool>,
        /// It takes nothing.
        refuses: Mutex<bool>,
        /// It locks just before what arrived is put on.
        locks_on_write: Mutex<bool>,
        /// It takes nothing while it says it is open, as one locked and unlocked meanwhile.
        closed_on_write: Mutex<bool>,
        /// Cleared under a new count and not written to yet.
        empty: Mutex<bool>,
        reads: Mutex<usize>,
        /// The person is asked before it is read.
        asks: Mutex<bool>,
        /// What is copied is marked as concealed, as a password manager marks it.
        concealed: Mutex<bool>,
        /// A write waits for this.
        write_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        /// What is copied carries the mark of a synced copy, as another app of this computer leaves it.
        synced: Mutex<bool>,
    }

    impl Board {
        fn copy(&self, text: &str) {
            *self.empty.lock().unwrap() = false;
            *self.synced.lock().unwrap() = false;
            self.files.lock().unwrap().clear();
            let mut board = self.count.lock().unwrap();
            *board = (board.0 + 1, text.into(), board.2);
        }
        /// The first half of a copy as apps make it: the count moves here, not when [`fill`] does.
        fn clear(&self) {
            *self.empty.lock().unwrap() = true;
            *self.synced.lock().unwrap() = false;
            self.files.lock().unwrap().clear();
            self.count.lock().unwrap().0 += 1;
        }
        fn fill(&self, text: &str) {
            self.count.lock().unwrap().1 = text.into();
            *self.empty.lock().unwrap() = false;
        }
        fn copy_file(&self, path: PathBuf) {
            *self.synced.lock().unwrap() = false;
            *self.files.lock().unwrap() = vec![path];
            self.count.lock().unwrap().0 += 1;
        }
        fn copy_synced(&self) {
            *self.synced.lock().unwrap() = true;
            self.count.lock().unwrap().0 += 1;
        }
        fn lock(&self, locked: bool) {
            self.count.lock().unwrap().2 = locked;
        }
        fn text(&self) -> String {
            self.count.lock().unwrap().1.clone()
        }
    }

    impl Pasteboard for Board {
        fn change_count(&self) -> Count {
            if *self.read.lock().unwrap()
                && let Some(gate) = self.check_gate.lock().unwrap().take()
            {
                let _ = gate.recv();
            }
            if *self.broken.lock().unwrap() {
                return Count::Unknown;
            }
            let board = self.count.lock().unwrap();
            if board.2 {
                Count::Closed(Some(board.0))
            } else {
                Count::Open(board.0)
            }
        }
        fn asks(&self) -> bool {
            *self.asks.lock().unwrap()
        }
        fn read(&self, dir: &Path) -> Result<Option<Clip>, String> {
            *self.reads.lock().unwrap() += 1;
            if *self.empty.lock().unwrap() || *self.synced.lock().unwrap() {
                return Ok(None);
            }
            let files = self.files.lock().unwrap().clone();
            if !files.is_empty() {
                return Ok(Some(Clip {
                    files,
                    ..Clip::default()
                }));
            }
            // Taken off the board at once, like a real one.
            let text = self.text();
            *self.read.lock().unwrap() = true;
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            if *self.unreadable.lock().unwrap() {
                return Err("it cannot be read".into());
            }
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            let path = dir.join("text");
            std::fs::write(&path, text).map_err(|e| e.to_string())?;
            let reps = vec![Rep {
                uti: "public.utf8-plain-text".into(),
                path,
            }];
            Ok(Some(Clip {
                reps,
                concealed: *self.concealed.lock().unwrap(),
                ..Clip::default()
            }))
        }
        fn write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, String> {
            let gate = self.write_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            if *self.refuses.lock().unwrap() {
                return Err("it takes nothing".into());
            }
            if *self.closed_on_write.lock().unwrap() {
                return Ok(None);
            }
            if *self.locks_on_write.lock().unwrap() {
                self.lock(true);
                return Ok(None);
            }
            if let Some(text) = self.copied_first.lock().unwrap().take() {
                self.copy(&text);
            }
            if self.count.lock().unwrap().0 != count {
                return Ok(None);
            }
            let Some(rep) = clip.reps.first() else {
                self.copy_file(clip.files[0].clone());
                return Ok(Some(self.count.lock().unwrap().0));
            };
            let text = std::fs::read_to_string(&rep.path).map_err(|e| e.to_string())?;
            self.copy(&text);
            Ok(Some(self.count.lock().unwrap().0))
        }
    }

    struct Pair {
        host: Arc<Board>,
        controller: Arc<Board>,
        switch: watch::Sender<bool>,
        events: Arc<Mutex<Vec<Event>>>,
        fake_host: Option<tokio::task::JoinHandle<()>>,
        _dirs: (Scratch, Scratch),
    }

    const POLL: Duration = Duration::from_millis(10);
    const MOST: usize = 96 * 1024;

    fn pair(host_syncs: bool) -> Pair {
        pair_over(host_syncs, Duration::ZERO)
    }

    fn pair_over(host_syncs: bool, delay: Duration) -> Pair {
        joined(host_syncs, [delay, Duration::ZERO], [POLL, POLL])
    }

    /// Both ends joined by channels. Each frame takes the first of `delay` to leave the host and
    /// the second to leave the controller, and each end looks at its pasteboard as often as
    /// `poll` says for it. `host_syncs` false is a host from before the sync.
    fn joined(host_syncs: bool, delay: [Duration; 2], poll: [Duration; 2]) -> Pair {
        let (host, controller) = (Arc::new(Board::default()), Arc::new(Board::default()));
        let (to_host, host_in) = mpsc::channel::<Vec<u8>>(1024);
        let (to_controller, controller_in) = mpsc::channel::<Vec<u8>>(1024);
        let (switch, enabled) = watch::channel(true);
        let events = Arc::new(Mutex::new(Vec::new()));
        let dirs = (Scratch::new(), Scratch::new());
        let config = |role, dir: &Scratch, poll| Config {
            role,
            dir: dir.0.clone(),
            poll,
            window: super::super::window(super::super::PROTOCOL),
        };
        let [from_host, from_controller] = delay;
        let mut fake_host = None;
        if host_syncs {
            let (always, on) = watch::channel(true);
            let board = host.clone();
            tokio::spawn(sync(
                config(Role::Host, &dirs.0, poll[0]),
                board,
                host_in,
                on,
                move |frame| {
                    let to = to_controller.clone();
                    let _keep = &always;
                    async move {
                        if !from_host.is_zero() {
                            tokio::time::sleep(from_host).await;
                        }
                        to.send(frame).await.is_ok()
                    }
                },
                |_| {},
            ));
        } else {
            fake_host = Some(tokio::spawn(async move {
                let _keep = to_controller;
                let mut host_in = host_in;
                if host_in.recv().await.is_some() {
                    panic!("a host that said nothing was sent a frame");
                }
            }));
        }
        let seen = events.clone();
        let board = controller.clone();
        tokio::spawn(sync(
            config(Role::Controller, &dirs.1, poll[1]),
            board,
            controller_in,
            enabled,
            move |frame| {
                let to = to_host.clone();
                async move {
                    if !from_controller.is_zero() {
                        tokio::time::sleep(from_controller).await;
                    }
                    to.send(frame).await.is_ok()
                }
            },
            move |event| seen.lock().unwrap().push(event),
        ));
        Pair {
            host,
            controller,
            switch,
            events,
            fake_host,
            _dirs: dirs,
        }
    }

    async fn settle() {
        tokio::time::sleep(POLL * 20).await;
    }

    #[tokio::test]
    async fn what_is_copied_on_either_side_appears_on_the_other_once() {
        let p = pair(true);
        p.host.copy("before the session");
        settle().await;
        assert_eq!(p.controller.text(), "");
        assert!(p.events.lock().unwrap().contains(&Event::Available));

        p.host.copy("from the host");
        settle().await;
        assert_eq!(p.controller.text(), "from the host");
        // Text is on the pasteboard now, and nothing of it is kept.
        assert_eq!(std::fs::read_dir(&p._dirs.1.0).unwrap().count(), 0);
        p.controller.copy("from the controller");
        settle().await;
        assert_eq!(p.host.text(), "from the controller");
        // What was written down to be sent is gone once it has arrived.
        for dir in [&p._dirs.0, &p._dirs.1] {
            let left: Vec<_> = std::fs::read_dir(&dir.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with("out-"))
                .collect();
            assert_eq!(left, Vec::<String>::new());
        }
        // Neither took what it was given for a new copy.
        let counts = (p.host.change_count(), p.controller.change_count());
        settle().await;
        assert_eq!((p.host.change_count(), p.controller.change_count()), counts);
        assert_eq!(p.controller.text(), "from the controller");
    }

    #[tokio::test]
    async fn a_copy_written_a_moment_after_the_pasteboard_was_cleared_still_arrives() {
        let p = pair(true);
        settle().await;
        for (from, to, text) in [
            (&p.host, &p.controller, "from the host"),
            (&p.controller, &p.host, "from the controller"),
        ] {
            from.clear();
            tokio::time::sleep(POLL * 5).await;
            from.fill(text);
            settle().await;
            assert_eq!(to.text(), text);
        }
    }

    #[tokio::test]
    async fn what_is_written_after_the_sync_was_off_or_the_host_locked_is_not_sent() {
        let p = pair(true);
        settle().await;
        p.controller.clear();
        tokio::time::sleep(POLL * 5).await;
        p.switch.send(false).unwrap();
        settle().await;
        p.switch.send(true).unwrap();
        p.controller.fill("written after a switch off and on");
        settle().await;
        assert_eq!(p.host.text(), "");

        p.host.clear();
        tokio::time::sleep(POLL * 5).await;
        p.host.lock(true);
        settle().await;
        p.host.fill("written while locked");
        p.host.lock(false);
        settle().await;
        assert_eq!(p.controller.text(), "written after a switch off and on");
    }

    #[tokio::test]
    async fn what_arrives_at_a_pasteboard_with_nothing_to_send_is_taken() {
        let p = pair(true);
        settle().await;
        // Cleared, or given something that is not synced, as a password manager does.
        p.controller.clear();
        tokio::time::sleep(POLL * 5).await;
        p.host.copy("from the host");
        settle().await;
        assert_eq!(p.controller.text(), "from the host");
    }

    #[tokio::test]
    async fn a_copy_still_being_written_is_not_overwritten_by_what_is_arriving() {
        let p = pair_over(true, Duration::from_millis(100));
        settle().await;
        p.controller.clear();
        tokio::time::sleep(POLL * 5).await;
        p.host.copy("from the host");
        // The offer is here, its data still on the way.
        tokio::time::sleep(Duration::from_millis(150)).await;
        p.controller.fill("from the controller");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(p.controller.text(), "from the controller");
        assert_eq!(p.host.text(), "from the host");
    }

    #[tokio::test]
    async fn what_was_written_since_the_last_look_is_not_overwritten() {
        // The controller looks rarely.
        let p = joined(true, [Duration::ZERO; 2], [POLL, Duration::from_secs(1)]);
        settle().await;
        p.controller.clear();
        // It has looked once since, and will not again for a while.
        tokio::time::sleep(Duration::from_secs(1)).await;
        p.controller.fill("from the controller");
        p.host.copy("from the host");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(p.controller.text(), "from the controller");
    }

    #[tokio::test]
    async fn an_emptied_pasteboard_is_not_read_for_ever() {
        let p = pair(true);
        settle().await;
        p.host.clear();
        tokio::time::sleep(WRITTEN_WITHIN + POLL * 20).await;
        let reads = *p.host.reads.lock().unwrap();
        assert!(reads > 1, "{reads}");
        settle().await;
        assert_eq!(*p.host.reads.lock().unwrap(), reads);
    }

    #[tokio::test]
    async fn the_switch_off_on_the_controller_stops_both_directions() {
        let p = pair(true);
        settle().await;
        p.switch.send(false).unwrap();
        settle().await;
        p.host.copy("held on the host");
        p.controller.copy("held on the controller");
        settle().await;
        assert_eq!(p.host.text(), "held on the host");
        assert_eq!(p.controller.text(), "held on the controller");

        // Only what is copied from then on is sent.
        p.switch.send(true).unwrap();
        settle().await;
        assert_eq!(p.controller.text(), "held on the controller");
        p.host.copy("new");
        settle().await;
        assert_eq!(p.controller.text(), "new");
    }

    #[tokio::test]
    async fn what_was_copied_before_a_switch_on_that_could_not_look_is_not_sent() {
        let p = pair(true);
        settle().await;
        p.switch.send(false).unwrap();
        settle().await;
        *p.controller.broken.lock().unwrap() = true;
        p.controller.copy("copied while off");
        p.switch.send(true).unwrap();
        settle().await;
        *p.controller.broken.lock().unwrap() = false;
        settle().await;
        assert_eq!(p.host.text(), "");
        p.controller.copy("new");
        settle().await;
        assert_eq!(p.host.text(), "new");
    }

    #[tokio::test]
    async fn a_locked_host_gives_and_takes_nothing() {
        let p = pair(true);
        settle().await;
        p.host.lock(true);
        p.host.copy("copied while locked");
        p.controller.copy("meant for a locked Mac");
        settle().await;
        assert_eq!(p.controller.text(), "meant for a locked Mac");
        assert_eq!(p.host.text(), "copied while locked");
        p.host.lock(false);
        settle().await;
        assert_eq!(p.controller.text(), "meant for a locked Mac");
        p.host.copy("copied after unlocking");
        settle().await;
        assert_eq!(p.controller.text(), "copied after unlocking");
    }

    #[tokio::test]
    async fn a_copy_the_host_has_not_seen_yet_is_not_written_over() {
        let seldom = Duration::from_millis(300);
        let p = joined(true, [Duration::ZERO; 2], [seldom, POLL]);
        settle().await;
        // The host looks at its board only later: the controller's copy gets there first.
        p.host.copy("copied on the host");
        p.controller.copy("copied on the controller");
        tokio::time::sleep(seldom * 3).await;
        assert_eq!(p.host.text(), "copied on the host");
    }

    #[tokio::test]
    async fn copies_that_cross_on_the_way_each_stay_where_they_were_made() {
        let way = Duration::from_millis(50);
        let p = joined(true, [way; 2], [POLL; 2]);
        tokio::time::sleep(way * 6).await;
        p.host.copy("copied on the host");
        p.controller.copy("copied on the controller");
        tokio::time::sleep(way * 10).await;
        assert_eq!(p.host.text(), "copied on the host");
        assert_eq!(p.controller.text(), "copied on the controller");
        // What is copied next goes over as usual.
        p.controller.copy("later");
        tokio::time::sleep(way * 6).await;
        assert_eq!(p.host.text(), "later");
    }

    #[tokio::test]
    async fn a_copy_made_before_the_other_sides_offer_was_heard_of_does_not_replace_it() {
        let way = Duration::from_millis(100);
        let seldom = Duration::from_millis(300);
        let p = joined(true, [way; 2], [seldom, POLL]);
        // The host has just looked, and will not again until the controller's offer is there.
        tokio::time::sleep(seldom * 2 + POLL * 2).await;
        p.host.copy("copied on the host");
        p.controller.copy("copied on the controller");
        tokio::time::sleep(seldom * 4).await;
        assert_eq!(p.host.text(), "copied on the host");
        assert_eq!(p.controller.text(), "copied on the controller");
    }

    #[tokio::test]
    async fn a_copy_that_could_not_be_read_is_not_written_over_by_one_made_before() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.controller.gate.lock().unwrap() = Some(gate);
        *p.controller.unreadable.lock().unwrap() = true;
        p.controller.copy("cannot be read");
        settle().await;
        // While the controller still reads, so without the host knowing of its copy.
        p.host.copy("copied on the host meanwhile");
        settle().await;
        release.send(()).unwrap();
        settle().await;
        assert!(told(&p, Event::Failed));
        assert_eq!(p.controller.text(), "cannot be read");
        // The host has heard of it by now: what it copies next goes over.
        p.host.copy("copied after");
        settle().await;
        assert_eq!(p.controller.text(), "copied after");
    }

    #[tokio::test]
    async fn a_copy_that_cannot_be_read_ends_the_sending_of_the_one_before() {
        let p = pair_over(true, Duration::from_millis(2));
        settle().await;
        p.host.copy(&"x".repeat(4 << 20));
        some_arrived(&p).await;
        *p.host.unreadable.lock().unwrap() = true;
        p.host.copy("cannot be read");
        for _ in 0..300 {
            tokio::time::sleep(POLL).await;
        }
        assert_eq!(p.controller.text(), "");
        let (done, total, _) = received(&p);
        assert!(done < total / 2, "not stopped: {done} of {total}");
    }

    #[tokio::test]
    async fn a_copy_that_cannot_be_sent_stops_what_was_coming() {
        let p = pair_over(true, Duration::from_millis(2));
        settle().await;
        p.host.copy(&"x".repeat(4 << 20));
        tokio::time::sleep(POLL * 20).await;
        let from = Scratch::new();
        p.controller.copy_file(too_big(&from));
        for _ in 0..300 {
            tokio::time::sleep(POLL).await;
        }
        let (done, total, _) = received(&p);
        assert!(done < total / 2, "not stopped: {done} of {total}");
    }

    #[tokio::test]
    async fn what_was_copied_while_nobody_could_say_counts_as_before_what_arrived_meanwhile() {
        let p = pair(true);
        settle().await;
        *p.controller.broken.lock().unwrap() = true;
        p.controller.copy("during the gap");
        let from = Scratch::new();
        p.host.copy_file(too_big(&from));
        settle().await;
        *p.controller.broken.lock().unwrap() = false;
        settle().await;
        // What the host could not send stays on it.
        assert_eq!(p.host.text(), "");
        p.controller.copy("after");
        settle().await;
        assert_eq!(p.host.text(), "after");
    }

    #[tokio::test]
    async fn a_read_that_fails_as_the_host_locks_says_nothing() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        *p.host.unreadable.lock().unwrap() = true;
        p.host.copy("read as it locks");
        settle().await;
        p.host.lock(true);
        release.send(()).unwrap();
        settle().await;
        assert!(!told(&p, Event::Failed), "{:?}", p.events.lock().unwrap());
    }

    #[tokio::test]
    async fn a_host_that_cannot_be_asked_is_not_said_to_wait_for_anyone() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        p.host.copy("a large picture");
        tokio::time::sleep(READING_AFTER + POLL * 5).await;
        release.send(()).unwrap();
        settle().await;
        assert_eq!(p.controller.text(), "a large picture");
        assert!(!told(&p, Event::Waiting), "{:?}", p.events.lock().unwrap());
    }

    #[tokio::test]
    async fn a_slow_read_on_a_host_that_may_be_asked_is_said_to_maybe_wait() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        *p.host.asks.lock().unwrap() = true;
        p.host.copy("a large picture");
        tokio::time::sleep(READING_AFTER + POLL * 5).await;
        assert!(told(&p, Event::Waiting), "{:?}", p.events.lock().unwrap());
        release.send(()).unwrap();
        settle().await;
        assert_eq!(p.controller.text(), "a large picture");
    }

    #[tokio::test]
    async fn a_transfer_left_too_long_is_swept_while_the_channel_stays_open() {
        let p = pair(true);
        settle().await;
        let old = p._dirs.0.0.join("0123456789abcdef");
        std::fs::create_dir(&old).unwrap();
        let two_days_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 3600);
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(two_days_ago)
            .unwrap();
        tokio::time::sleep(POLL * 30).await;
        assert!(
            !old.exists(),
            "a transfer of two days ago is still on the disk"
        );
    }

    #[tokio::test]
    async fn a_paste_that_is_not_allowed_is_told_as_the_end_of_the_wait() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        *p.host.asks.lock().unwrap() = true;
        *p.host.unreadable.lock().unwrap() = true;
        p.host.copy("not for you");
        tokio::time::sleep(READING_AFTER + POLL * 5).await;
        assert_eq!(p.events.lock().unwrap().last(), Some(&Event::Waiting));
        release.send(()).unwrap();
        settle().await;
        let events = p.events.lock().unwrap().clone();
        let waiting = events.iter().position(|e| *e == Event::Waiting).unwrap();
        assert_eq!(events[waiting + 1..], [Event::Failed, Event::Idle]);
        assert_eq!(p.controller.text(), "");
        assert_eq!(
            *p.host.reads.lock().unwrap(),
            1,
            "the person was asked again"
        );
    }

    #[tokio::test]
    async fn a_host_read_that_takes_long_is_told_and_its_copy_still_arrives() {
        let p = pair(true);
        settle().await;
        *p.host.asks.lock().unwrap() = true;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        p.host.copy("slow to allow");
        // The read is held, as by the prompt that lets the pasteboard be read.
        tokio::time::sleep(READING_AFTER + POLL * 5).await;
        assert_eq!(p.events.lock().unwrap().last(), Some(&Event::Waiting));
        release.send(()).unwrap();
        settle().await;
        assert_eq!(p.controller.text(), "slow to allow");
        let events = p.events.lock().unwrap();
        let waiting = events.iter().position(|e| *e == Event::Waiting).unwrap();
        // What was copied comes after the wait, and its coming is the end of it.
        assert!(
            events[waiting + 1..]
                .iter()
                .any(|e| matches!(e, Event::Receiving { .. })),
            "{events:?}"
        );
    }

    /// The frames that the other side sends for a copy of the text in `from`.
    fn frames_of(from: PathBuf) -> Vec<Vec<u8>> {
        frames_clip(Clip {
            reps: vec![Rep {
                uti: "public.utf8-plain-text".into(),
                path: from,
            }],
            ..Clip::default()
        })
    }

    /// The frames that carry `clip`, as a sender makes them.
    fn frames_clip(clip: Clip) -> Vec<Vec<u8>> {
        let mut sender = Sender::default();
        let mut frames = vec![sender.start(&clip, 0).unwrap()];
        while let Some(chunk) = sender.next(Duration::ZERO).unwrap() {
            frames.push(chunk);
        }
        frames
    }

    /// A file in `dir` over what is synced.
    fn too_big(dir: &Scratch) -> PathBuf {
        let big = dir.0.join("big.iso");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(super::super::MAX_FILE_BYTES + 1)
            .unwrap();
        big
    }

    #[tokio::test]
    async fn a_locked_host_writes_down_nothing_of_what_it_is_offered() {
        let p = pair(true);
        settle().await;
        p.host.lock(true);
        p.controller.copy("meant for a locked Mac");
        settle().await;
        let written = std::fs::read_dir(&p._dirs.0.0).map_or(0, |d| d.count());
        assert_eq!(written, 0);
    }

    #[tokio::test]
    async fn progress_is_told_at_most_once_a_percent() {
        let p = pair(true);
        settle().await;
        p.host.copy(&"x".repeat(4 << 20));
        for _ in 0..500 {
            if p.controller.text().len() == 4 << 20 {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        assert_eq!(p.controller.text().len(), 4 << 20);
        settle().await;
        let events = p.events.lock().unwrap();
        let told = events
            .iter()
            .filter(|e| matches!(e, Event::Receiving { .. }))
            .count();
        assert!((1..=101).contains(&told), "{told}");
        assert_eq!(events.last(), Some(&Event::Idle));
    }

    /// The most of a transfer the controller was told it had, and the last thing it was told.
    fn received(p: &Pair) -> (u64, u64, Option<Event>) {
        let events = p.events.lock().unwrap();
        let most = events.iter().filter_map(|e| match *e {
            Event::Receiving { done, total } => Some((done, total)),
            _ => None,
        });
        let (done, total) = most.max().unwrap_or_default();
        (done, total, events.last().copied())
    }

    /// Waits for some percent of a large transfer to reach the controller, long before all of it.
    async fn some_arrived(p: &Pair) {
        for _ in 0..1000 {
            if received(p).0 > 0 {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
        panic!("nothing arrived");
    }

    fn told(p: &Pair, event: Event) -> bool {
        p.events.lock().unwrap().contains(&event)
    }

    #[tokio::test]
    async fn a_copy_that_fails_on_the_way_is_said_to_have_failed_where_it_was_going() {
        let p = pair_over(true, Duration::from_millis(2));
        settle().await;
        let from = Scratch::new();
        let file = from.0.join("log");
        std::fs::write(&file, vec![1u8; 4 << 20]).unwrap();
        p.host.copy_file(file.clone());
        some_arrived(&p).await;
        // It grows while it is on its way.
        std::fs::write(&file, vec![1u8; (4 << 20) + 1]).unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !told(&p, Event::Failed) {
                settle().await;
            }
        })
        .await
        .expect("nothing said that the copy failed");
        assert!(p.controller.files.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_newer_copy_on_the_receiving_side_stops_what_was_coming() {
        let p = pair_over(true, Duration::from_millis(2));
        settle().await;
        p.host.copy(&"x".repeat(4 << 20));
        some_arrived(&p).await;
        p.controller.copy("newer");
        for _ in 0..300 {
            tokio::time::sleep(POLL).await;
        }
        assert_eq!(p.host.text(), "newer");
        assert_eq!(p.controller.text(), "newer");
        let (done, total, last) = received(&p);
        assert!(done < total / 2, "not stopped: {done} of {total}");
        assert_eq!(last, Some(Event::Idle));
    }

    #[tokio::test]
    async fn a_host_that_locks_stops_what_it_was_sending() {
        let p = pair_over(true, Duration::from_millis(2));
        settle().await;
        p.host.copy(&"x".repeat(4 << 20));
        some_arrived(&p).await;
        p.host.lock(true);
        for _ in 0..300 {
            tokio::time::sleep(POLL).await;
        }
        assert_eq!(p.controller.text(), "");
        let (done, total, last) = received(&p);
        assert!(done > 0 && done < total, "{done} of {total}");
        assert_eq!(last, Some(Event::Idle));
    }

    #[tokio::test]
    async fn more_than_is_synced_is_told_to_both_sides() {
        let p = pair(true);
        settle().await;
        let from = Scratch::new();
        let big = too_big(&from);
        p.host.copy_file(big.clone());
        settle().await;
        assert!(told(&p, Event::TooBig), "{:?}", p.events.lock().unwrap());
        p.events.lock().unwrap().clear();
        p.controller.copy_file(big);
        settle().await;
        assert!(told(&p, Event::TooBig), "{:?}", p.events.lock().unwrap());
    }

    #[tokio::test]
    async fn a_copy_is_told_as_done_once_it_is_on_the_other_pasteboard() {
        let p = pair(true);
        settle().await;
        p.host.copy("to the controller");
        settle().await;
        let ends = |events: &[Event]| events[events.len().saturating_sub(2)..].to_vec();
        assert_eq!(
            ends(&p.events.lock().unwrap()),
            [Event::Done { sending: false }, Event::Idle]
        );
        p.controller.copy("to the host");
        settle().await;
        assert_eq!(
            ends(&p.events.lock().unwrap()),
            [Event::Done { sending: true }, Event::Idle]
        );
    }

    #[tokio::test]
    async fn something_copied_as_the_clip_lands_stays_and_nobody_is_told_that_it_landed() {
        let p = pair(true);
        settle().await;
        *p.controller.copied_first.lock().unwrap() = Some("copied here just now".into());
        p.host.copy("from the host");
        settle().await;
        assert_eq!(p.controller.text(), "copied here just now");
        let landed = Event::Done { sending: false };
        assert!(!told(&p, landed), "{:?}", p.events.lock().unwrap());

        let p = pair(true);
        settle().await;
        *p.host.copied_first.lock().unwrap() = Some("copied there just now".into());
        p.controller.copy("from the controller");
        settle().await;
        assert_eq!(p.host.text(), "copied there just now");
        let landed = Event::Done { sending: true };
        assert!(!told(&p, landed), "{:?}", p.events.lock().unwrap());
    }

    #[tokio::test]
    async fn a_concealed_copy_without_files_leaves_nothing_on_disk_once_it_is_on_the_pasteboard() {
        let p = pair(true);
        settle().await;
        *p.host.concealed.lock().unwrap() = true;
        p.host.copy("a password");
        settle().await;
        assert_eq!(p.controller.text(), "a password");
        assert_eq!(std::fs::read_dir(&p._dirs.1.0).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_copy_of_files_stays_where_the_marker_names_it() {
        let p = pair(true);
        settle().await;
        let from = Scratch::new();
        let file = from.0.join("note.txt");
        std::fs::write(&file, "hello").unwrap();
        p.host.copy_file(file);
        settle().await;
        let landed = p.controller.files.lock().unwrap()[0].clone();
        assert_eq!(std::fs::read_to_string(&landed).unwrap(), "hello");
        let folder = landed.parent().unwrap();
        let named = std::fs::read_to_string(p._dirs.1.0.join("pasted-files")).unwrap();
        assert_eq!(folder.file_name().unwrap(), named.as_str());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(folder).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[tokio::test]
    async fn a_copy_of_text_takes_the_marker_off_the_files_it_replaced() {
        let p = pair(true);
        settle().await;
        let from = Scratch::new();
        let file = from.0.join("note.txt");
        std::fs::write(&file, "hello").unwrap();
        p.host.copy_file(file);
        settle().await;
        assert!(p._dirs.1.0.join("pasted-files").exists());
        p.host.copy("text");
        settle().await;
        assert_eq!(p.controller.text(), "text");
        assert!(!p._dirs.1.0.join("pasted-files").exists());
        assert!(!p._dirs.1.0.join("pasted").exists());
    }

    #[tokio::test]
    async fn a_copy_made_here_takes_the_marker_off_the_files_received_before() {
        let p = pair(true);
        settle().await;
        let from = Scratch::new();
        let file = from.0.join("note.txt");
        std::fs::write(&file, "hello").unwrap();
        p.host.copy_file(file);
        settle().await;
        assert!(p._dirs.1.0.join("pasted-files").exists());
        p.controller.copy("typed here");
        settle().await;
        assert_eq!(p.host.text(), "typed here");
        assert!(!p._dirs.1.0.join("pasted-files").exists());
    }

    #[tokio::test]
    async fn a_copy_of_another_app_here_leaves_the_marker_of_the_files_received_before() {
        let p = pair(true);
        settle().await;
        let from = Scratch::new();
        let file = from.0.join("note.txt");
        std::fs::write(&file, "hello").unwrap();
        p.host.copy_file(file);
        settle().await;
        assert!(p._dirs.1.0.join("pasted-files").exists());
        let looked = *p.controller.reads.lock().unwrap();
        // The other app's copy moves the count, and is not read: it carries the mark of a synced copy.
        p.controller.copy_synced();
        settle().await;
        assert!(
            *p.controller.reads.lock().unwrap() > looked,
            "the copy was not looked at"
        );
        assert_eq!(p.host.text(), "");
        assert!(p._dirs.1.0.join("pasted-files").exists());
    }

    #[tokio::test]
    async fn a_copy_put_on_the_pasteboard_takes_over_from_what_an_earlier_version_named() {
        let p = pair(true);
        settle().await;
        let old = p._dirs.1.0.join("fedcba9876543210");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("photo.jpg"), "picture").unwrap();
        std::fs::write(p._dirs.1.0.join("pasted"), "fedcba9876543210").unwrap();
        p.host.copy("text");
        settle().await;
        assert_eq!(p.controller.text(), "text");
        assert!(!p._dirs.1.0.join("pasted").exists());
    }

    #[tokio::test]
    async fn a_text_copy_that_lands_as_the_sync_ends_leaves_nothing_behind() {
        let dir = Scratch::new();
        let from = Scratch::new();
        let text = from.0.join("text");
        std::fs::write(&text, "landing").unwrap();
        let board = Arc::new(Board::default());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        *board.write_gate.lock().unwrap() = Some(gate);
        let (incoming_tx, incoming) = mpsc::channel::<Vec<u8>>(1024);
        let (sent_tx, mut sent) = mpsc::channel::<Vec<u8>>(1024);
        let (_switch, enabled) = watch::channel(true);
        let config = Config {
            role: Role::Host,
            dir: dir.0.clone(),
            poll: POLL,
            window: MOST,
        };
        let running = spawn(
            config,
            board.clone(),
            incoming,
            enabled,
            move |frame| {
                let to = sent_tx.clone();
                async move { to.send(frame).await.is_ok() }
            },
            |_| {},
        );
        assert_eq!(sent.recv().await, Some(Frame::Hello.encode()));
        settle().await;
        for frame in frames_of(text) {
            assert!(incoming_tx.send(frame).await.is_ok());
        }
        // The copy is held in the write, which takes it only when released.
        settle().await;
        drop(running);
        release.send(()).unwrap();
        settle().await;
        assert_eq!(board.text(), "landing");
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    /// Puts a copy of a file on the pasteboard, by a sync that ends while that write is held. The
    /// write is refused when `refuses`. Returns the directory that received the copy, and the board.
    async fn a_sync_ends_while_a_copy_of_files_is_written(refuses: bool) -> (Scratch, Arc<Board>) {
        let dir = Scratch::new();
        let from = Scratch::new();
        let file = from.0.join("landing.txt");
        std::fs::write(&file, "landing").unwrap();
        let board = Arc::new(Board::default());
        *board.refuses.lock().unwrap() = refuses;
        let (release, gate) = std::sync::mpsc::channel::<()>();
        *board.write_gate.lock().unwrap() = Some(gate);
        let (incoming_tx, incoming) = mpsc::channel::<Vec<u8>>(1024);
        let (sent_tx, mut sent) = mpsc::channel::<Vec<u8>>(1024);
        let (_switch, enabled) = watch::channel(true);
        let config = Config {
            role: Role::Host,
            dir: dir.0.clone(),
            poll: POLL,
            window: MOST,
        };
        let running = spawn(
            config,
            board.clone(),
            incoming,
            enabled,
            move |frame| {
                let to = sent_tx.clone();
                async move { to.send(frame).await.is_ok() }
            },
            |_| {},
        );
        assert_eq!(sent.recv().await, Some(Frame::Hello.encode()));
        settle().await;
        let frames = frames_clip(Clip {
            files: vec![file],
            ..Clip::default()
        });
        for frame in frames {
            assert!(incoming_tx.send(frame).await.is_ok());
        }
        // The copy is held in the write, which takes it only when released.
        settle().await;
        assert!(
            board.write_gate.lock().unwrap().is_none(),
            "the copy did not reach the write"
        );
        drop(running);
        release.send(()).unwrap();
        settle().await;
        (dir, board)
    }

    #[tokio::test]
    async fn a_copy_of_files_that_lands_as_the_sync_ends_keeps_the_marker_that_names_it() {
        let (dir, board) = a_sync_ends_while_a_copy_of_files_is_written(false).await;
        let landed = board.files.lock().unwrap().first().cloned();
        let landed = landed.expect("the copy did not reach the pasteboard");
        let folder = landed
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let marker = std::fs::read_to_string(dir.0.join("pasted-files")).unwrap_or_default();
        assert_eq!(
            marker, folder,
            "the files on the pasteboard are not named by their marker"
        );
    }

    #[tokio::test]
    async fn a_copy_of_files_refused_as_the_sync_ends_leaves_nothing_behind() {
        let (dir, board) = a_sync_ends_while_a_copy_of_files_is_written(true).await;
        assert!(board.files.lock().unwrap().is_empty());
        let left = std::fs::read_dir(&dir.0).unwrap().count();
        assert_eq!(left, 0, "what was refused is still on the disk");
    }

    #[tokio::test]
    async fn a_copy_that_is_refused_keeps_none_of_it() {
        let p = pair(true);
        settle().await;
        *p.host.refuses.lock().unwrap() = true;
        p.controller.copy("refused over there");
        settle().await;
        assert!(told(&p, Event::Failed));
        assert_eq!(std::fs::read_dir(&p._dirs.0.0).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_cache_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let p = pair(true);
        // As a cache left by an earlier version might be.
        for dir in [&p._dirs.0.0, &p._dirs.1.0] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        settle().await;
        for dir in [&p._dirs.0.0, &p._dirs.1.0] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }
    }

    #[tokio::test]
    async fn a_first_run_makes_the_directory_private() {
        let base = Scratch::new();
        let dir = base.0.join("clipboard");
        let (_incoming_tx, incoming) = mpsc::channel::<Vec<u8>>(1024);
        let (_switch, enabled) = watch::channel(true);
        let config = Config {
            role: Role::Host,
            dir: dir.clone(),
            poll: POLL,
            window: MOST,
        };
        let running = spawn(
            config,
            Arc::new(Board::default()),
            incoming,
            enabled,
            |_| async { true },
            |_| {},
        );
        settle().await;
        drop(running);
        assert!(dir.is_dir(), "the directory was not made");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn what_was_last_put_on_the_pasteboard_as_files_is_never_swept() {
        let scratch = Scratch::new();
        let made = |name: &str, hours: u64| {
            let dir = scratch.0.join(name);
            std::fs::create_dir(&dir).unwrap();
            let at = std::time::SystemTime::now() - Duration::from_secs(hours * 3600);
            std::fs::File::open(&dir).unwrap().set_modified(at).unwrap();
            dir
        };
        // The pasteboard may still name the files put on it, however long ago that was. What came
        // later and was never put on it is nobody's.
        let (put, later, sent) = (made("a", 72), made("b", 48), made("out-c", 30));
        std::fs::write(scratch.0.join("pasted-files"), "a").unwrap();
        sweep(&scratch.0);
        assert!(put.exists() && !later.exists() && !sent.exists());
    }

    #[test]
    fn what_an_earlier_version_put_on_the_pasteboard_as_text_is_swept() {
        let scratch = Scratch::new();
        let text = scratch.0.join("0123456789abcdef");
        std::fs::create_dir(&text).unwrap();
        std::fs::write(text.join("0"), "a password").unwrap();
        std::fs::write(scratch.0.join("pasted"), "0123456789abcdef").unwrap();
        sweep(&scratch.0);
        assert!(!text.exists() && !scratch.0.join("pasted").exists());
    }

    #[test]
    fn what_an_earlier_version_put_as_files_stays_for_the_pasteboard_to_name() {
        let scratch = Scratch::new();
        let files = scratch.0.join("fedcba9876543210");
        std::fs::create_dir(&files).unwrap();
        std::fs::write(files.join("photo.jpg"), "picture").unwrap();
        std::fs::write(scratch.0.join("pasted"), "fedcba9876543210").unwrap();
        sweep(&scratch.0);
        assert!(files.exists());
        assert_eq!(
            std::fs::read_to_string(scratch.0.join("pasted-files")).unwrap(),
            "fedcba9876543210"
        );
        assert!(!scratch.0.join("pasted").exists());
    }

    #[test]
    fn only_transfer_names_are_followed() {
        assert!(is_transfer_name("0123456789abcdef"));
        for name in [
            "..",
            ".",
            "../0123456789abc",
            "0123456789abcdeg",
            "0123456789abcde",
        ] {
            assert!(!is_transfer_name(name), "{name}");
        }
    }

    #[test]
    fn a_single_file_named_by_digits_is_no_earlier_copy_of_text_or_pictures() {
        let scratch = Scratch::new();
        let copy = scratch.0.join("fedcba9876543210");
        std::fs::create_dir(&copy).unwrap();
        std::fs::write(copy.join("2026"), "a file of its own").unwrap();
        std::fs::write(scratch.0.join("pasted"), "fedcba9876543210").unwrap();
        sweep(&scratch.0);
        assert!(
            copy.join("2026").exists(),
            "a file named 2026 was taken for the forms of a copy"
        );
    }

    #[test]
    fn the_forms_of_an_earlier_version_are_named_from_zero_up_to_their_count() {
        let scratch = Scratch::new();
        let copy = scratch.0.join("fedcba9876543210");
        std::fs::create_dir(&copy).unwrap();
        std::fs::write(copy.join("0"), "a").unwrap();
        std::fs::write(copy.join("2"), "b").unwrap();
        std::fs::write(scratch.0.join("pasted"), "fedcba9876543210").unwrap();
        sweep(&scratch.0);
        assert!(
            copy.exists(),
            "the files 0 and 2 were taken for the forms of a copy"
        );
    }

    #[test]
    fn the_forms_of_an_earlier_version_named_zero_and_one_are_taken() {
        let scratch = Scratch::new();
        let text = scratch.0.join("fedcba9876543210");
        std::fs::create_dir(&text).unwrap();
        std::fs::write(text.join("0"), "a password").unwrap();
        std::fs::write(text.join("1"), "its formatting").unwrap();
        std::fs::write(scratch.0.join("pasted"), "fedcba9876543210").unwrap();
        sweep(&scratch.0);
        assert!(!text.exists() && !scratch.0.join("pasted").exists());
    }

    #[tokio::test]
    async fn a_read_under_way_when_the_sync_ends_leaves_nothing_behind() {
        let dir = Scratch::new();
        let board = Arc::new(Board::default());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        *board.gate.lock().unwrap() = Some(gate);
        let (_incoming_tx, incoming) = mpsc::channel::<Vec<u8>>(8);
        let (sent_tx, mut sent) = mpsc::channel::<Vec<u8>>(8);
        let (_switch, enabled) = watch::channel(true);
        let config = Config {
            role: Role::Host,
            dir: dir.0.clone(),
            poll: POLL,
            window: MOST,
        };
        let running = spawn(
            config,
            board.clone(),
            incoming,
            enabled,
            move |frame| {
                let to = sent_tx.clone();
                async move { to.send(frame).await.is_ok() }
            },
            |_| {},
        );
        assert_eq!(sent.recv().await, Some(Frame::Hello.encode()));
        settle().await;
        board.copy("slow to read");
        settle().await;
        drop(running);
        assert_eq!(
            tokio::time::timeout(POLL * 100, sent.recv()).await,
            Ok(None)
        );
        release.send(()).unwrap();
        settle().await;
        assert_eq!(std::fs::read_dir(&dir.0).map_or(0, |d| d.count()), 0);
    }

    #[tokio::test]
    async fn what_was_changed_while_it_was_read_is_not_sent() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        p.host.copy("read slowly");
        settle().await;
        // Something that does not go over, so that only the old could arrive.
        let from = Scratch::new();
        p.host.copy_file(too_big(&from));
        release.send(()).unwrap();
        settle().await;
        assert!(told(&p, Event::TooBig), "{:?}", p.events.lock().unwrap());
        assert_eq!(p.controller.text(), "");
    }

    #[tokio::test]
    async fn what_was_read_while_nobody_could_say_what_is_there_is_read_again() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.check_gate.lock().unwrap() = Some(gate);
        p.host.copy("checked while busy");
        settle().await;
        *p.host.broken.lock().unwrap() = true;
        release.send(()).unwrap();
        settle().await;
        assert_eq!(p.controller.text(), "");
        *p.host.broken.lock().unwrap() = false;
        settle().await;
        assert_eq!(p.controller.text(), "checked while busy");
    }

    #[tokio::test]
    async fn a_sync_that_ends_as_a_read_is_checked_leaves_nothing_behind() {
        let dir = Scratch::new();
        let board = Arc::new(Board::default());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        *board.check_gate.lock().unwrap() = Some(gate);
        let (_incoming_tx, incoming) = mpsc::channel::<Vec<u8>>(8);
        let (sent_tx, mut sent) = mpsc::channel::<Vec<u8>>(8);
        let (_switch, enabled) = watch::channel(true);
        let config = Config {
            role: Role::Host,
            dir: dir.0.clone(),
            poll: POLL,
            window: MOST,
        };
        let running = spawn(
            config,
            board.clone(),
            incoming,
            enabled,
            move |frame| {
                let to = sent_tx.clone();
                async move { to.send(frame).await.is_ok() }
            },
            |_| {},
        );
        assert_eq!(sent.recv().await, Some(Frame::Hello.encode()));
        settle().await;
        board.copy("checked slowly");
        settle().await;
        drop(running);
        assert_eq!(
            tokio::time::timeout(POLL * 100, sent.recv()).await,
            Ok(None)
        );
        release.send(()).unwrap();
        settle().await;
        assert_eq!(std::fs::read_dir(&dir.0).map_or(0, |d| d.count()), 0);
    }

    #[tokio::test]
    async fn what_is_copied_after_unlocking_arrives_whatever_was_offered_before() {
        let p = pair(true);
        settle().await;
        p.controller.copy("before the lock");
        settle().await;
        p.host.lock(true);
        p.controller.copy("meant for a locked Mac");
        settle().await;
        p.host.lock(false);
        settle().await;
        p.host.copy("copied after unlocking");
        settle().await;
        assert_eq!(p.controller.text(), "copied after unlocking");
    }

    #[tokio::test]
    async fn switching_on_sends_nothing_that_was_copied_while_off() {
        // The host looks rarely, so the switch is back on before it has looked again.
        let p = joined(true, [Duration::ZERO; 2], [Duration::from_secs(1), POLL]);
        settle().await;
        p.switch.send(false).unwrap();
        settle().await;
        p.host.copy("while switched off");
        p.switch.send(true).unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(p.controller.text(), "");
        p.host.copy("after switching on");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(p.controller.text(), "after switching on");
    }

    #[tokio::test]
    async fn what_the_host_copies_as_the_controller_joins_still_arrives() {
        // The controller's "on" is a while under way, and the host looks rarely.
        let slow_on = [Duration::ZERO, Duration::from_millis(300)];
        let p = joined(true, slow_on, [Duration::from_secs(1), POLL]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        p.host.copy("as the controller joined");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(p.controller.text(), "as the controller joined");
    }

    #[tokio::test]
    async fn what_was_copied_before_the_host_said_hello_is_not_sent() {
        // Hello is a while under way, and the controller looks rarely.
        let slow_hello = [Duration::from_millis(500), Duration::ZERO];
        let p = joined(true, slow_hello, [POLL, Duration::from_secs(1)]);
        settle().await;
        p.controller.copy("before the host said that it syncs");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(p.host.text(), "");
        p.controller.copy("after the host said that it syncs");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(p.host.text(), "after the host said that it syncs");
    }

    #[tokio::test]
    async fn what_is_copied_the_moment_the_host_unlocks_arrives() {
        let p = joined(
            true,
            [Duration::ZERO; 2],
            [Duration::from_millis(500), POLL],
        );
        settle().await;
        p.host.lock(true);
        // It has looked at least once while locked.
        tokio::time::sleep(Duration::from_millis(700)).await;
        p.host.lock(false);
        p.host.copy("right after unlocking");
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(p.controller.text(), "right after unlocking");
    }

    #[tokio::test]
    async fn a_pasteboard_that_cannot_be_asked_for_a_while_stops_nothing() {
        let p = pair(true);
        settle().await;
        *p.host.broken.lock().unwrap() = true;
        p.host.copy("while it could not be asked");
        settle().await;
        *p.host.broken.lock().unwrap() = false;
        settle().await;
        assert_eq!(p.controller.text(), "while it could not be asked");
    }

    #[tokio::test]
    async fn a_clip_that_could_not_be_put_on_is_not_reported_as_delivered() {
        let p = pair(true);
        settle().await;
        *p.host.refuses.lock().unwrap() = true;
        p.controller.copy("refused over there");
        settle().await;
        assert!(told(&p, Event::Failed), "{:?}", p.events.lock().unwrap());
    }

    #[tokio::test]
    async fn a_host_that_locks_as_a_clip_lands_keeps_none_of_it() {
        let p = pair(true);
        settle().await;
        *p.host.locks_on_write.lock().unwrap() = true;
        p.controller.copy("as it locks");
        settle().await;
        let kept: Vec<_> = std::fs::read_dir(&p._dirs.0.0)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(kept, Vec::<std::ffi::OsString>::new());
    }

    #[tokio::test]
    async fn what_was_not_put_on_although_nothing_was_copied_keeps_none_of_it() {
        let p = pair(true);
        settle().await;
        *p.host.closed_on_write.lock().unwrap() = true;
        p.controller.copy("locked just as it landed");
        settle().await;
        let kept: Vec<_> = std::fs::read_dir(&p._dirs.0.0)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(kept, Vec::<std::ffi::OsString>::new());
    }

    #[tokio::test]
    async fn what_was_read_as_the_host_locked_is_not_sent() {
        let p = pair(true);
        settle().await;
        let (go, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        p.host.copy("read slowly");
        settle().await;
        p.host.lock(true);
        go.send(()).unwrap();
        settle().await;
        assert_eq!(p.controller.text(), "");
    }

    #[tokio::test]
    async fn an_offer_heard_while_switched_off_does_not_hold_back_what_is_copied_later() {
        let way = Duration::from_millis(100);
        let p = joined(true, [way, Duration::ZERO], [POLL; 2]);
        tokio::time::sleep(way * 3).await;
        p.host.copy("copied as the switch went off");
        // The offer has left, and is still on the way.
        tokio::time::sleep(POLL * 3).await;
        p.switch.send(false).unwrap();
        tokio::time::sleep(way * 4).await;
        p.switch.send(true).unwrap();
        tokio::time::sleep(way * 3).await;
        p.controller.copy("copied after switching on again");
        tokio::time::sleep(way * 4).await;
        assert_eq!(p.host.text(), "copied after switching on again");
    }

    #[tokio::test]
    async fn a_sync_on_its_own_thread_ends_when_it_is_dropped() {
        let dir = Scratch::new();
        let board = Arc::new(Board::default());
        let (incoming_tx, incoming) = mpsc::channel::<Vec<u8>>(8);
        let (sent_tx, mut sent) = mpsc::channel::<Vec<u8>>(8);
        let (_switch, enabled) = watch::channel(true);
        let config = Config {
            role: Role::Host,
            dir: dir.0.clone(),
            poll: POLL,
            window: MOST,
        };
        let running = spawn(
            config,
            board.clone(),
            incoming,
            enabled,
            move |frame| {
                let to = sent_tx.clone();
                async move { to.send(frame).await.is_ok() }
            },
            |_| {},
        );
        assert_eq!(sent.recv().await, Some(Frame::Hello.encode()));
        drop(running);
        // Gone with it are the ends of its channels.
        assert_eq!(
            tokio::time::timeout(POLL * 100, sent.recv()).await,
            Ok(None)
        );
        tokio::time::timeout(POLL * 100, incoming_tx.closed())
            .await
            .expect("still held");
    }

    #[tokio::test]
    async fn what_was_written_down_to_be_sent_goes_with_the_sync() {
        let dir = Scratch::new();
        let board = Arc::new(Board::default());
        let (_incoming_tx, incoming) = mpsc::channel::<Vec<u8>>(8);
        let (sent_tx, mut sent) = mpsc::channel::<Vec<u8>>(64);
        let (_switch, enabled) = watch::channel(true);
        let config = Config {
            role: Role::Host,
            dir: dir.0.clone(),
            poll: POLL,
            window: MOST,
        };
        let running = spawn(
            config,
            board.clone(),
            incoming,
            enabled,
            move |frame| {
                let to = sent_tx.clone();
                async move { to.send(frame).await.is_ok() }
            },
            |_| {},
        );
        assert_eq!(sent.recv().await, Some(Frame::Hello.encode()));
        settle().await;
        board.copy("secret");
        // The offer and its first chunk: nothing answers, so it is still being sent.
        sent.recv().await.unwrap();
        sent.recv().await.unwrap();
        let written = || std::fs::read_dir(&dir.0).map_or(0, |d| d.count());
        assert_eq!(written(), 1);
        drop(running);
        tokio::time::timeout(POLL * 100, async {
            while written() > 0 {
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .expect("left behind");
    }

    #[tokio::test]
    async fn a_frame_waits_while_its_channel_holds_much() {
        let mut queued = [MOST * 2, MOST + 1, MOST].into_iter();
        let waited = room(
            || true,
            || {
                let now = queued.next().unwrap();
                async move { now }
            },
            MOST,
        );
        assert!(waited.await);
        assert_eq!(queued.next(), None, "it did not look until there was room");
        // A channel that closed is not waited on.
        assert!(!room(|| false, || async { MOST * 2 }, MOST).await);
    }

    #[tokio::test]
    async fn a_host_from_before_the_sync_is_sent_nothing() {
        let p = pair(false);
        settle().await;
        p.controller.copy("kept here");
        settle().await;
        assert!(p.events.lock().unwrap().is_empty());
        // The fake host's task panics when it is sent a frame, and then it has finished.
        assert!(!p.fake_host.as_ref().unwrap().is_finished());
    }

    /// The most sent so far of the controller's transfer, and its whole size.
    fn sending(p: &Pair) -> (u64, u64) {
        let events = p.events.lock().unwrap();
        events
            .iter()
            .fold((0, 0), |(done, total), event| match *event {
                Event::Sending { done: now, total } => (done.max(now), total),
                _ => (done, total),
            })
    }

    #[tokio::test]
    async fn a_transfer_keeps_being_acknowledged_while_a_read_is_out() {
        let p = pair_over(true, Duration::from_millis(2));
        settle().await;
        p.controller.copy(&"x".repeat(16 << 20));
        for _ in 0..1000 {
            if sending(&p).0 > 0 {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        p.host.copy("copied on the host");
        tokio::time::sleep(POLL * 5).await;
        let (before, total) = sending(&p);
        assert!(
            before < total,
            "over before the read was out: {before} of {total}"
        );
        // The read stays held until it is released, so the progress must come from acknowledgements
        // alone. How long that takes depends on the machine, so the wait is for growth, not a time.
        let until = Instant::now() + Duration::from_secs(10);
        let mut after = before;
        while after <= before && Instant::now() < until {
            tokio::time::sleep(POLL).await;
            after = sending(&p).0;
        }
        assert!(
            after > before,
            "no acknowledgement in 10 s while the read is out: {before} of {total}"
        );
        release.send(()).unwrap();
        settle().await;
    }

    #[tokio::test]
    async fn a_read_that_a_switch_went_over_sends_nothing() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        p.host.copy("read as the switch goes off and on");
        tokio::time::sleep(POLL * 5).await;
        p.switch.send(false).unwrap();
        settle().await;
        p.switch.send(true).unwrap();
        settle().await;
        release.send(()).unwrap();
        settle().await;
        assert_eq!(
            p.controller.text(),
            "",
            "a read that a switch went over was sent"
        );
        p.host.copy("copied after switching on");
        settle().await;
        assert_eq!(p.controller.text(), "copied after switching on");
    }

    /// A copy made on the controller without knowing of the one the host is reading: it waits for
    /// the read, and is then refused, because the copy that was read goes first.
    #[tokio::test]
    async fn a_copy_made_without_knowing_of_one_being_read_is_refused_after_it() {
        let p = pair(true);
        settle().await;
        let (release, gate) = std::sync::mpsc::channel();
        *p.host.gate.lock().unwrap() = Some(gate);
        p.host.copy("copied on the host");
        tokio::time::sleep(POLL * 5).await;
        p.controller.copy("copied on the controller");
        tokio::time::sleep(POLL * 5).await;
        release.send(()).unwrap();
        settle().await;
        assert_eq!(p.host.text(), "copied on the host");
        assert_eq!(p.controller.text(), "copied on the controller");
    }
}
