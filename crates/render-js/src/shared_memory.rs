//! Realm-independent shared byte storage. Only this data block crosses agent
//! boundaries; objects and JS heaps never do. Naturally aligned integer accesses
//! use a single sequentially consistent atomic word, including subword RMWs.
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const WORD_BYTES: usize = 8;
const CHUNK_WORDS: usize = 512;
const CHUNK_BYTES: usize = WORD_BYTES * CHUNK_WORDS;

type Chunk = Box<[AtomicU64]>;

/// An opaque `SharedArrayBuffer` data block, safe to move to a separate runtime.
#[derive(Clone, Debug)]
pub struct SharedBufferHandle(Arc<SharedMemory>);

#[derive(Debug)]
struct SharedMemory {
    max_byte_length: Option<usize>,
    capacity: usize,
    length: AtomicUsize,
    chunks: Box<[OnceLock<Chunk>]>,
    waiters: Mutex<Vec<(usize, Arc<WaitSignal>)>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitStatus {
    Pending,
    Notified,
    TimedOut,
}

#[derive(Clone, Copy, Debug)]
struct WaitState {
    status: WaitStatus,
    order: Option<(Instant, u64)>,
}

impl WaitState {
    fn finish(&mut self, status: WaitStatus, at: Instant) {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        self.status = status;
        self.order = Some((at, SERIAL.fetch_add(1, Ordering::SeqCst)));
    }
}

#[derive(Debug)]
struct WaitSignal {
    status: Mutex<WaitState>,
    wake: Condvar,
    deadline: Option<Instant>,
}

#[derive(Debug)]
pub(crate) struct SharedWaiter {
    buffer: SharedBufferHandle,
    signal: Arc<WaitSignal>,
}

pub(crate) enum WaitRegistration {
    NotEqual,
    TimedOut,
    Waiting(SharedWaiter),
}

impl SharedBufferHandle {
    pub(crate) fn zeroed(length: usize, max_byte_length: Option<usize>) -> Self {
        let cap = max_byte_length.unwrap_or(length);
        let chunks = (0..cap.div_ceil(CHUNK_BYTES))
            .map(|_| OnceLock::new())
            .collect();
        let memory = Self(Arc::new(SharedMemory {
            max_byte_length,
            capacity: cap,
            length: AtomicUsize::new(0),
            chunks,
            waiters: Mutex::new(Vec::new()),
        }));
        assert!(memory.grow(length));
        memory
    }

    #[cfg(test)]
    fn new(bytes: &[u8], max_byte_length: Option<usize>) -> Self {
        let memory = Self::zeroed(bytes.len(), max_byte_length);
        memory.write(0, bytes);
        memory
    }

    pub(crate) fn max_byte_length(&self) -> Option<usize> {
        self.0.max_byte_length
    }
    pub(crate) fn len(&self) -> usize {
        self.0.length.load(Ordering::SeqCst)
    }

    pub(crate) fn grow(&self, requested: usize) -> bool {
        if requested > self.0.capacity {
            return false;
        }
        let mut current = self.len();
        loop {
            if requested < current {
                return false;
            }
            if requested == current {
                return true;
            }
            for index in current.div_ceil(CHUNK_BYTES)..requested.div_ceil(CHUNK_BYTES) {
                let words = (self.0.capacity - index * CHUNK_BYTES)
                    .min(CHUNK_BYTES)
                    .div_ceil(WORD_BYTES);
                self.0.chunks[index]
                    .get_or_init(|| (0..words).map(|_| AtomicU64::new(0)).collect());
            }
            match self.0.length.compare_exchange(
                current,
                requested,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(length) => current = length,
            }
        }
    }

    fn word(&self, byte: usize) -> &AtomicU64 {
        &self.0.chunks[byte / CHUNK_BYTES]
            .get()
            .expect("published chunk")[(byte % CHUNK_BYTES) / WORD_BYTES]
    }

    /// Read one naturally aligned element without allocating a temporary byte
    /// buffer. Typed arrays and Atomics never span an atomic word.
    pub(crate) fn load_aligned(&self, at: usize, count: usize) -> Option<u64> {
        if count == 0 || at % WORD_BYTES + count > WORD_BYTES || at.checked_add(count)? > self.len()
        {
            return None;
        }
        let full = self.word(at).load(Ordering::SeqCst);
        Some((full >> (at % WORD_BYTES * 8)) & (u64::MAX >> (64 - count * 8)))
    }

    pub(crate) fn read(&self, at: usize, count: usize) -> Option<Vec<u8>> {
        if at.checked_add(count)? > self.len() {
            return None;
        }
        let mut bytes = Vec::with_capacity(count);
        let mut pos = at;
        while pos < at + count {
            let offset = pos % WORD_BYTES;
            let take = (WORD_BYTES - offset).min(at + count - pos);
            let word = self.word(pos).load(Ordering::SeqCst).to_le_bytes();
            bytes.extend_from_slice(&word[offset..offset + take]);
            pos += take;
        }
        Some(bytes)
    }

    pub(crate) fn write(&self, at: usize, bytes: &[u8]) {
        if at
            .checked_add(bytes.len())
            .is_none_or(|end| end > self.len())
        {
            return;
        }
        let mut written = 0;
        while written < bytes.len() {
            let pos = at + written;
            let count = (WORD_BYTES - pos % WORD_BYTES).min(bytes.len() - written);
            let mut value = [0; 8];
            value[..count].copy_from_slice(&bytes[written..written + count]);
            if count == WORD_BYTES {
                self.word(pos)
                    .store(u64::from_le_bytes(value), Ordering::SeqCst);
            } else {
                self.update(pos, count, |_| u64::from_le_bytes(value));
            }
            written += count;
        }
    }

    /// An aligned indivisible RMW within one atomic word. Neighbor bytes are
    /// protected by the same CAS, so mixed-size overlapping views cannot lose writes.
    pub(crate) fn update(&self, at: usize, count: usize, operation: impl Fn(u64) -> u64) -> u64 {
        assert!(count > 0 && at % 8 + count <= 8 && at + count <= self.len());
        let shift = (at % 8) * 8;
        let mask = u64::MAX >> (64 - 8 * count);
        let word = self.word(at);
        let mut full = word.load(Ordering::SeqCst);
        loop {
            let old = (full >> shift) & mask;
            let replacement = (full & !(mask << shift)) | ((operation(old) & mask) << shift);
            match word.compare_exchange(full, replacement, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return old,
                Err(observed) => full = observed,
            }
        }
    }

    pub(crate) fn register_wait(
        &self,
        at: usize,
        count: usize,
        expected: u64,
        timeout: f64,
    ) -> WaitRegistration {
        // Both the condition check and registration run within the waiter-list
        // critical section. Notifiers cannot slip between them.
        let mut queue = self.0.waiters.lock().expect("wait list poisoned");
        let bits = self
            .load_aligned(at, count)
            .expect("validated shared wait range");
        if bits != expected {
            return WaitRegistration::NotEqual;
        }
        if timeout <= 0.0 {
            return WaitRegistration::TimedOut;
        }
        let deadline = Duration::try_from_secs_f64(timeout / 1000.)
            .ok()
            .and_then(|duration| Instant::now().checked_add(duration));
        let signal = Arc::new(WaitSignal {
            status: Mutex::new(WaitState {
                status: WaitStatus::Pending,
                order: None,
            }),
            wake: Condvar::new(),
            deadline,
        });
        queue.push((at, signal.clone()));
        WaitRegistration::Waiting(SharedWaiter {
            buffer: self.clone(),
            signal,
        })
    }

    pub(crate) fn notify(&self, at: usize, count: usize) -> usize {
        let mut queue = self.0.waiters.lock().expect("wait list poisoned");
        let mut woken = 0usize;
        queue.retain(|(location, signal)| {
            if let Some(deadline) = signal.deadline
                && Instant::now() >= deadline
            {
                signal
                    .status
                    .lock()
                    .expect("wait signal poisoned")
                    .finish(WaitStatus::TimedOut, deadline);
                signal.wake.notify_one();
                false
            } else if *location == at && woken < count {
                signal
                    .status
                    .lock()
                    .expect("wait signal poisoned")
                    .finish(WaitStatus::Notified, Instant::now());
                signal.wake.notify_one();
                woken += 1;
                false
            } else {
                true
            }
        });
        woken
    }

    pub(crate) fn same_block(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl SharedWaiter {
    #[cfg(test)]
    fn status(&self) -> WaitStatus {
        self.completion()
            .map_or(WaitStatus::Pending, |(status, _)| status)
    }

    /// Completion event ordering is independent of registration order across
    /// different locations; delayed agent checkpoints must not reorder outcomes.
    pub(crate) fn completion(&self) -> Option<(WaitStatus, (Instant, u64))> {
        if self
            .signal
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.timeout();
        }
        let status = self.signal.status.lock().expect("wait signal poisoned");
        status.order.map(|order| (status.status, order))
    }

    pub(crate) fn remaining_timeout_ms(&self) -> f64 {
        self.signal.deadline.map_or(f64::INFINITY, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64()
                * 1000.
        })
    }

    pub(crate) fn timeout(&self) -> WaitStatus {
        let mut queue = self.buffer.0.waiters.lock().expect("wait list poisoned");
        let mut status = self.signal.status.lock().expect("wait signal poisoned");
        if status.status == WaitStatus::Pending {
            queue.retain(|(_, signal)| !Arc::ptr_eq(signal, &self.signal));
            let now = Instant::now();
            status.finish(
                WaitStatus::TimedOut,
                self.signal.deadline.unwrap_or(now).min(now),
            );
        }
        status.status
    }

    pub(crate) fn wait(&self, stop: Option<&AtomicBool>) -> Option<WaitStatus> {
        let mut status = self.signal.status.lock().expect("wait signal poisoned");
        while status.status == WaitStatus::Pending {
            if stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                drop(status);
                self.timeout();
                return None;
            }
            let remaining = self
                .signal
                .deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if remaining.is_some_and(|time| time.is_zero()) {
                break;
            }
            let interval = if stop.is_some() {
                Duration::from_millis(25)
            } else {
                Duration::from_secs(86_400)
            };
            let (next, _) = self
                .signal
                .wake
                .wait_timeout(status, remaining.unwrap_or(interval).min(interval))
                .expect("wait signal poisoned");
            status = next;
        }
        if status.status != WaitStatus::Pending {
            return Some(status.status);
        }
        drop(status);
        Some(self.timeout())
    }
}

impl Drop for SharedWaiter {
    fn drop(&mut self) {
        self.timeout();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn simultaneous_atomic_subword_updates_do_not_lose_overlapping_word_bytes() {
        let buffer = SharedBufferHandle::new(&[0; 8], None);
        thread::scope(|scope| {
            for lane in 0..4 {
                let buffer = buffer.clone();
                scope.spawn(move || {
                    for _ in 0..10_000 {
                        buffer.update(lane * 2, 2, |old| old.wrapping_add(1));
                    }
                });
            }
        });
        assert_eq!(
            buffer.read(0, 8),
            Some([16, 39, 16, 39, 16, 39, 16, 39].to_vec())
        );
    }

    #[test]
    fn concurrent_grow_never_shrinks_or_exposes_uninitialized_bytes() {
        let buffer = SharedBufferHandle::new(&[42], Some(9000));
        thread::scope(|scope| {
            let other = buffer.clone();
            let first = scope.spawn(move || other.grow(5000));
            let other = buffer.clone();
            let second = scope.spawn(move || other.grow(9000));
            first.join().unwrap();
            assert!(second.join().unwrap());
        });
        assert_eq!(buffer.len(), 9000);
        assert_eq!(buffer.read(0, 1), Some(vec![42]));
        assert!(buffer.read(1, 8999).unwrap().iter().all(|&byte| byte == 0));
        assert!(!buffer.grow(7000));
    }

    #[test]
    fn shared_waiters_are_fifo_by_byte_location_and_expiration_removes_them() {
        let buffer = SharedBufferHandle::new(&[0; 16], None);
        let WaitRegistration::Waiting(first) = buffer.register_wait(0, 4, 0, f64::INFINITY) else {
            panic!("first registration");
        };
        let WaitRegistration::Waiting(second) = buffer.register_wait(0, 8, 0, f64::INFINITY) else {
            panic!("second registration");
        };
        let WaitRegistration::Waiting(other) = buffer.register_wait(8, 8, 0, f64::INFINITY) else {
            panic!("other registration");
        };
        assert_eq!(buffer.notify(0, 1), 1);
        assert_eq!(first.status(), WaitStatus::Notified);
        assert_eq!(second.status(), WaitStatus::Pending);
        assert_eq!(other.status(), WaitStatus::Pending);
        assert_eq!(buffer.notify(0, usize::MAX), 1);
        assert_eq!(second.status(), WaitStatus::Notified);
        let WaitRegistration::Waiting(expired) = buffer.register_wait(0, 4, 0, 5.) else {
            panic!("finite registration");
        };
        thread::sleep(Duration::from_millis(10));
        assert_eq!(buffer.notify(0, 1), 0);
        assert_eq!(expired.status(), WaitStatus::TimedOut);
        assert_eq!(other.status(), WaitStatus::Pending);
        let WaitRegistration::Waiting(later) = buffer.register_wait(0, 4, 0, f64::INFINITY) else {
            panic!("later registration");
        };
        // Notify the newer waiter first, even though another location has an
        // older one. Their events must be harvested in notification order.
        assert_eq!(buffer.notify(0, 1), 1);
        assert_eq!(buffer.notify(8, 1), 1);
        assert!(later.completion().unwrap().1 < other.completion().unwrap().1);
    }
}
