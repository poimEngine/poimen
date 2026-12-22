//! Bounded, readiness-driven fair PTY output draining across concurrent sessions (#25).

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

/// Default block size read per PTY chunk (16 KiB).
pub const OUTPUT_BLOCK_BYTES: usize = 16 * 1024;

/// Maximum queued blocks per session before oldest bytes are dropped to bound memory.
pub const MAX_QUEUED_BLOCKS: usize = 32;

/// Default byte budget drained per scheduler turn across sessions (256 KiB).
pub const TURN_BUDGET_BYTES: usize = 256 * 1024;

/// Default wall-clock budget per scheduler turn (2 ms).
pub const TURN_BUDGET_DURATION: Duration = Duration::from_millis(2);

/// Bounded FIFO output queue for one PTY session. Never grows past `max_blocks` chunks and
/// never reorders accepted bytes.
#[derive(Debug, Clone)]
pub struct BoundedOutputQueue {
    blocks: VecDeque<Vec<u8>>,
    max_blocks: usize,
    block_bytes: usize,
    queued_bytes: usize,
    dropped_bytes: u64,
}

impl Default for BoundedOutputQueue {
    fn default() -> Self {
        Self::new(MAX_QUEUED_BLOCKS, OUTPUT_BLOCK_BYTES)
    }
}

impl BoundedOutputQueue {
    pub fn new(max_blocks: usize, block_bytes: usize) -> Self {
        Self {
            blocks: VecDeque::with_capacity(max_blocks.max(1)),
            max_blocks: max_blocks.max(1),
            block_bytes: block_bytes.max(1),
            queued_bytes: 0,
            dropped_bytes: 0,
        }
    }

    /// Push raw PTY bytes, splitting into at most `block_bytes` chunks. If a slow consumer lets
    /// the queue fill, the oldest blocks are evicted so memory stays strictly bounded.
    pub fn push(&mut self, data: &[u8]) {
        for chunk in data.chunks(self.block_bytes) {
            if self.blocks.len() >= self.max_blocks
                && let Some(evicted) = self.blocks.pop_front()
            {
                self.queued_bytes = self.queued_bytes.saturating_sub(evicted.len());
                self.dropped_bytes += evicted.len() as u64;
            }
            self.queued_bytes += chunk.len();
            self.blocks.push_back(chunk.to_vec());
        }
    }

    /// Stream consumers need a contiguous offset range. Pack small reads
    /// into the last block and refuse overflow without discarding a prefix.
    pub(crate) fn try_append(&mut self, data: &[u8]) -> bool {
        let room = self.blocks.back().map_or(0, |b| self.block_bytes - b.len());
        let tail = room.min(data.len());
        let needed = (data.len() - tail).div_ceil(self.block_bytes);
        if needed > self.max_blocks - self.blocks.len() {
            return false;
        }
        if let Some(last) = self.blocks.back_mut() {
            if last.len() + tail > last.capacity() {
                let target = (last.capacity() * 2)
                    .max(last.len() + tail)
                    .min(self.block_bytes);
                last.reserve_exact(target - last.len());
            }
            last.extend_from_slice(&data[..tail]);
            self.queued_bytes += tail;
        }
        self.push(&data[tail..]);
        true
    }

    pub fn pop_block(&mut self) -> Option<Vec<u8>> {
        let block = self.blocks.pop_front()?;
        self.queued_bytes = self.queued_bytes.saturating_sub(block.len());
        Some(block)
    }

    pub fn block_len(&self) -> usize {
        self.blocks.len()
    }

    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

/// Round-robin fair drainer across multiple concurrent session output queues with a bounded
/// per-turn byte and time budget so one saturated PTY never starves an interactive sibling.
#[derive(Debug)]
pub struct FairOutputDrainer<K: Ord + Copy> {
    queues: BTreeMap<K, BoundedOutputQueue>,
    order: VecDeque<K>,
    turn_budget_bytes: usize,
    turn_budget_time: Duration,
}

impl<K: Ord + Copy> Default for FairOutputDrainer<K> {
    fn default() -> Self {
        Self::new(TURN_BUDGET_BYTES, TURN_BUDGET_DURATION)
    }
}

impl<K: Ord + Copy> FairOutputDrainer<K> {
    pub fn new(turn_budget_bytes: usize, turn_budget_time: Duration) -> Self {
        Self {
            queues: BTreeMap::new(),
            order: VecDeque::new(),
            turn_budget_bytes: turn_budget_bytes.max(1),
            turn_budget_time,
        }
    }

    pub fn register(&mut self, key: K) {
        if let std::collections::btree_map::Entry::Vacant(slot) = self.queues.entry(key) {
            slot.insert(BoundedOutputQueue::default());
            self.order.push_back(key);
        }
    }

    pub fn unregister(&mut self, key: K) {
        self.queues.remove(&key);
        self.order.retain(|k| *k != key);
    }

    pub fn push(&mut self, key: K, data: &[u8]) {
        self.register(key);
        if let Some(q) = self.queues.get_mut(&key) {
            q.push(data);
        }
    }

    pub fn queue(&self, key: K) -> Option<&BoundedOutputQueue> {
        self.queues.get(&key)
    }

    /// Drain at most one block per session per round until the per-turn byte or wall-clock budget
    /// is exhausted (or all queues are empty).
    pub fn drain_turn(&mut self) -> Vec<(K, Vec<u8>)> {
        let start = Instant::now();
        let mut drained = Vec::new();
        let mut bytes_used = 0usize;

        while bytes_used < self.turn_budget_bytes && start.elapsed() < self.turn_budget_time {
            let n = self.order.len();
            if n == 0 {
                break;
            }
            let mut progressed = false;
            for _ in 0..n {
                let Some(key) = self.order.pop_front() else {
                    break;
                };
                self.order.push_back(key);
                if let Some(q) = self.queues.get_mut(&key)
                    && let Some(block) = q.pop_block()
                {
                    bytes_used += block.len();
                    drained.push((key, block));
                    progressed = true;
                    if bytes_used >= self.turn_budget_bytes
                        || start.elapsed() >= self.turn_budget_time
                    {
                        break;
                    }
                }
            }
            if !progressed {
                break;
            }
        }
        drained
    }
}

#[test]
fn contiguous_backlog_never_evicts_or_exceeds_its_budget() {
    let mut q = BoundedOutputQueue::new(2, 4);
    for b in 0..8 {
        assert!(q.try_append(&[b]));
    }
    assert!(!q.try_append(&[9]));
    assert_eq!(
        (q.queued_bytes(), q.block_len(), q.dropped_bytes()),
        (8, 2, 0)
    );
    assert_eq!(q.pop_block().unwrap(), [0, 1, 2, 3]);
    assert!(q.try_append(&[8, 9]));
    assert_eq!(q.pop_block().unwrap(), [4, 5, 6, 7]);
    assert_eq!(q.pop_block().unwrap(), [8, 9]);
}

#[test]
fn subscriber_backlog_stays_bounded_under_sustained_pressure() {
    let mut q = BoundedOutputQueue::default();
    for _ in 0..MAX_QUEUED_BLOCKS {
        assert!(q.try_append(&[0; 12000]));
        assert!(q.try_append(&[0; OUTPUT_BLOCK_BYTES - 12000]));
    }
    for _ in 0..1024 {
        assert!(!q.try_append(&[0; OUTPUT_BLOCK_BYTES]));
    }
    assert_eq!(q.queued_bytes(), 512 * 1024);
    assert_eq!(
        q.blocks.iter().map(Vec::capacity).sum::<usize>(),
        512 * 1024
    );
    assert_eq!(q.dropped_bytes(), 0);
}
