use std::collections::VecDeque;
use std::sync::atomic::Ordering;

use portable_atomic::{AtomicBool, AtomicUsize};
use tokio::sync::{Mutex, Semaphore};
use util::sync::RwLock;

use crate::chunk::chunk_payload_data::ChunkPayloadData;
use crate::error::{Error, Result};

// TODO: benchmark performance between multiple Atomic+Mutex vs one Mutex<PendingQueueInternal>

// Some tests push a lot of data before starting to process any data...
#[cfg(test)]
const QUEUE_BYTES_LIMIT: usize = 128 * 1024 * 1024;
/// Maximum size of the pending queue, in bytes.
#[cfg(not(test))]
const QUEUE_BYTES_LIMIT: usize = 128 * 1024;
/// Bulk waits in a queue of its own, this large. A bulk sender keeping less than this on its way
/// never waits for room, and never holds up anyone sending something else.
const BULK_BYTES_LIMIT: usize = 1024 * 1024;

/// Basic queue for either ordered or unordered chunks.
pub(crate) type PendingBaseQueue = VecDeque<ChunkPayloadData>;

/// The chunks of one class that wait to be sent, and the room for them.
#[derive(Debug)]
struct Lane {
    // These two fields limit appending bytes to the queue
    // This two step process is necessary because
    // A) We need backpressure which the semaphore applies by limiting the total amount of bytes via the permits
    // B) The chunks of one fragmented message need to be put in direct sequence into the queue which the lock guarantees
    //
    // The semaphore is not inside the lock because the permits need to be returned without needing a lock on the semaphore
    semaphore_lock: Mutex<()>,
    semaphore: Semaphore,
    limit: usize,

    unordered_queue: RwLock<PendingBaseQueue>,
    ordered_queue: RwLock<PendingBaseQueue>,
}

impl Lane {
    fn new(limit: usize) -> Self {
        Self {
            semaphore_lock: Mutex::default(),
            semaphore: Semaphore::new(limit),
            limit,
            unordered_queue: Default::default(),
            ordered_queue: Default::default(),
        }
    }

    fn queue(&self, unordered: bool) -> &RwLock<PendingBaseQueue> {
        if unordered {
            &self.unordered_queue
        } else {
            &self.ordered_queue
        }
    }

    fn front(&self) -> Option<ChunkPayloadData> {
        let c = self.unordered_queue.read().front().cloned();
        c.or_else(|| self.ordered_queue.read().front().cloned())
    }

    /// Waits for room for `len` bytes, which the caller then has. Fails once the queue is closed.
    async fn room_for(&self, len: usize) -> Result<()> {
        let permits = self
            .semaphore
            .acquire_many(len as u32)
            .await
            .map_err(|_| Error::ErrPendingQueueClosed)?;
        permits.forget();
        Ok(())
    }
}

/// A queue for both ordered and unordered chunks, bulk apart from the rest, which goes first.
#[derive(Debug)]
pub(crate) struct PendingQueue {
    /// Everything but bulk, then bulk.
    lanes: [Lane; 2],
    queue_len: AtomicUsize,
    n_bytes: AtomicUsize,
    /// Set while a fragmented message is half way out: its fragments go before anything else.
    selected: AtomicBool,
    unordered_is_selected: AtomicBool,
    bulk_is_selected: AtomicBool,
}

impl Default for PendingQueue {
    fn default() -> Self {
        PendingQueue::new()
    }
}

impl PendingQueue {
    pub(crate) fn new() -> Self {
        Self {
            lanes: [Lane::new(QUEUE_BYTES_LIMIT), Lane::new(BULK_BYTES_LIMIT)],
            queue_len: Default::default(),
            n_bytes: Default::default(),
            selected: Default::default(),
            unordered_is_selected: Default::default(),
            bulk_is_selected: Default::default(),
        }
    }

    /// Appends a chunk to the back of the pending queue.
    pub(crate) async fn push(&self, c: ChunkPayloadData) -> Result<()> {
        let user_data_len = c.user_data.len();
        let lane = &self.lanes[usize::from(c.bulk)];

        {
            let _sem_lock = lane.semaphore_lock.lock().await;
            lane.room_for(user_data_len).await?;

            lane.queue(c.unordered).write().push_back(c);
        }

        self.n_bytes.fetch_add(user_data_len, Ordering::SeqCst);
        self.queue_len.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Ends the queue: what waits for room, and every later append or push, fails.
    pub(crate) fn close(&self) {
        for lane in &self.lanes {
            lane.semaphore.close();
        }
    }

    /// Appends chunks to the back of the pending queue.
    ///
    /// # Panics
    ///
    /// If it's a mix of unordered and ordered chunks.
    pub(crate) async fn append(&self, chunks: Vec<ChunkPayloadData>) -> Result<()> {
        let Some(first) = chunks.first() else {
            return Ok(());
        };
        let lane = &self.lanes[usize::from(first.bulk)];

        let total_user_data_len = chunks.iter().fold(0, |acc, c| acc + c.user_data.len());

        // Total user data size, beyond which the packet will be split into chunks. The chunks will
        // be added to the pending queue one by one.
        if total_user_data_len >= (lane.limit * 2) / 3 {
            self.append_large(lane, chunks).await
        } else {
            let _sem_lock = lane.semaphore_lock.lock().await;
            lane.room_for(total_user_data_len).await?;
            self.append_unlimited(lane, chunks, total_user_data_len);
            Ok(())
        }
    }

    // If this is a very large message we append chunks one by one to allow progress while we are appending
    async fn append_large(&self, lane: &Lane, chunks: Vec<ChunkPayloadData>) -> Result<()> {
        // lock this for the whole duration
        let _sem_lock = lane.semaphore_lock.lock().await;

        for chunk in chunks.into_iter() {
            let user_data_len = chunk.user_data.len();
            lane.room_for(user_data_len).await?;

            lane.queue(chunk.unordered).write().push_back(chunk);
            self.n_bytes.fetch_add(user_data_len, Ordering::SeqCst);
            self.queue_len.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Assumes that A) enough permits have been acquired and forget from the semaphore and that the semaphore_lock is held
    fn append_unlimited(
        &self,
        lane: &Lane,
        chunks: Vec<ChunkPayloadData>,
        total_user_data_len: usize,
    ) {
        let chunks_len = chunks.len();
        let unordered = chunks
            .first()
            .expect("chunks to not be empty because of the above check")
            .unordered;
        assert!(
            chunks.iter().all(|c| c.unordered == unordered),
            "expected chunks to be all ordered or all unordered"
        );
        lane.queue(unordered).write().extend(chunks);

        self.n_bytes
            .fetch_add(total_user_data_len, Ordering::SeqCst);
        self.queue_len.fetch_add(chunks_len, Ordering::SeqCst);
    }

    /// The chunk to send next: the rest of a message under way, else whatever is not bulk, else
    /// bulk.
    pub(crate) fn peek(&self) -> Option<ChunkPayloadData> {
        if self.selected.load(Ordering::SeqCst) {
            let lane = &self.lanes[usize::from(self.bulk_is_selected.load(Ordering::SeqCst))];
            let unordered = self.unordered_is_selected.load(Ordering::SeqCst);
            return lane.queue(unordered).read().front().cloned();
        }

        self.lanes[0].front().or_else(|| self.lanes[1].front())
    }

    /// Whether something other than bulk is waiting.
    pub(crate) fn has_urgent(&self) -> bool {
        !self.lanes[0].unordered_queue.read().is_empty()
            || !self.lanes[0].ordered_queue.read().is_empty()
    }

    /// Takes the chunk last peeked, given by what kind it is.
    pub(crate) fn pop(
        &self,
        beginning_fragment: bool,
        unordered: bool,
        bulk: bool,
    ) -> Option<ChunkPayloadData> {
        let (popped, lane) = if self.selected.load(Ordering::SeqCst) {
            let lane = &self.lanes[usize::from(self.bulk_is_selected.load(Ordering::SeqCst))];
            let unordered = self.unordered_is_selected.load(Ordering::SeqCst);
            let popped = lane.queue(unordered).write().pop_front();
            if let Some(p) = &popped {
                if p.ending_fragment {
                    self.selected.store(false, Ordering::SeqCst);
                }
            }
            (popped, lane)
        } else {
            if !beginning_fragment {
                return None;
            }
            let lane = &self.lanes[usize::from(bulk)];
            let popped = lane.queue(unordered).write().pop_front();
            if let Some(p) = &popped {
                if !p.ending_fragment {
                    self.selected.store(true, Ordering::SeqCst);
                    self.unordered_is_selected
                        .store(unordered, Ordering::SeqCst);
                    self.bulk_is_selected.store(bulk, Ordering::SeqCst);
                }
            }
            (popped, lane)
        };

        if let Some(p) = &popped {
            let user_data_len = p.user_data.len();
            self.n_bytes.fetch_sub(user_data_len, Ordering::SeqCst);
            self.queue_len.fetch_sub(1, Ordering::SeqCst);
            lane.semaphore.add_permits(user_data_len);
        }

        popped
    }

    pub(crate) fn get_num_bytes(&self) -> usize {
        self.n_bytes.load(Ordering::SeqCst)
    }

    pub(crate) fn len(&self) -> usize {
        self.queue_len.load(Ordering::SeqCst)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
