//! Lock-free bounded SPSC shared-memory ring buffer backed by `memfd_create`.
//!
//! Layout (`64 + capacity` bytes, `capacity` is a power of two >= 1024):
//!   [0..4]   magic = 0x5249_4E47 ("RING")
//!   [4..8]   capacity (u32 LE)
//!   [8..12]  write_pos (AtomicU32, monotonic wrapping byte offset, Release/Acquire)
//!   [12..16] read_pos  (AtomicU32, monotonic wrapping byte offset, Release/Acquire)
//!   [16..64] reserved zero padding
//!   [64..]   data ring containing 4-byte-aligned records: [len: u32 LE][payload][pad]
//!
//! Security invariant (single-fetch TOCTOU defense):
//!   The consumer snapshots `write_pos` (Acquire), reads the 4-byte record length once
//!   into a local register, validates `len <= MAX_RING_RECORD` and `4 + aligned(len) <= avail`,
//!   copies bytes into private memory, then publishes `read_pos` (Release).

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::sys::{MmapMut, ShmMemfd};

pub const RING_MAGIC: u32 = 0x5249_4E47;
pub const RING_HEADER_LEN: usize = 64;
pub const MIN_RING_CAPACITY: usize = 1024;
pub const MAX_RING_CAPACITY: usize = 16 * 1024 * 1024;
pub const MAX_RING_RECORD: usize = crate::MAX_PAYLOAD_BYTES + crate::FRAME_HEADER_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingError {
    Full,
    Empty,
    RecordTooLarge(usize),
    CorruptHeader,
    CorruptRecord,
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

struct ShmRingInner {
    shm: ShmMemfd,
    map: MmapMut,
    capacity: usize,
    mask: usize,
}

// Safety: SPSC protocol synchronizes cross-thread access to the mmap via AtomicU32
// Acquire/Release ordering on header offsets; the ShmMemfd and MmapMut are uniquely owned
// by one endpoint handle.
unsafe impl Send for ShmRingInner {}

impl ShmRingInner {
    fn create(capacity: usize) -> io::Result<Self> {
        if !capacity.is_power_of_two()
            || !(MIN_RING_CAPACITY..=MAX_RING_CAPACITY).contains(&capacity)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ring capacity must be power of two in [1024, 16MiB]",
            ));
        }
        let total = RING_HEADER_LEN + capacity;
        let shm = ShmMemfd::create(total)?;
        let mut map = shm.map_mut()?;
        {
            let slice = map.as_mut_slice();
            slice[..RING_HEADER_LEN].fill(0);
            slice[0..4].copy_from_slice(&RING_MAGIC.to_le_bytes());
            slice[4..8].copy_from_slice(&(capacity as u32).to_le_bytes());
        }
        Ok(Self {
            shm,
            map,
            capacity,
            mask: capacity - 1,
        })
    }

    fn attach(fd: OwnedFd, expected_capacity: usize) -> io::Result<Self> {
        if !expected_capacity.is_power_of_two()
            || !(MIN_RING_CAPACITY..=MAX_RING_CAPACITY).contains(&expected_capacity)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid expected ring capacity",
            ));
        }
        let total = RING_HEADER_LEN + expected_capacity;
        let shm = ShmMemfd::from_owned_fd(fd, total)?;
        let map = shm.map_mut()?;
        {
            let slice = map.as_slice();
            let magic = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
            let cap = u32::from_le_bytes([slice[4], slice[5], slice[6], slice[7]]) as usize;
            if magic != RING_MAGIC || cap != expected_capacity {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "corrupt shm ring header",
                ));
            }
        }
        Ok(Self {
            shm,
            map,
            capacity: expected_capacity,
            mask: expected_capacity - 1,
        })
    }

    #[inline]
    fn write_pos_atomic(&self) -> &AtomicU32 {
        // Safety: mmap base is page-aligned (>= 4096); offset 8 is 4-byte aligned within header.
        unsafe { &*(self.map.as_slice().as_ptr().add(8).cast::<AtomicU32>()) }
    }

    #[inline]
    fn read_pos_atomic(&self) -> &AtomicU32 {
        // Safety: mmap base is page-aligned (>= 4096); offset 12 is 4-byte aligned within header.
        unsafe { &*(self.map.as_slice().as_ptr().add(12).cast::<AtomicU32>()) }
    }

    #[inline]
    fn data_slice(&self) -> &[u8] {
        &self.map.as_slice()[RING_HEADER_LEN..RING_HEADER_LEN + self.capacity]
    }

    #[inline]
    fn data_slice_mut(&mut self) -> &mut [u8] {
        let cap = self.capacity;
        &mut self.map.as_mut_slice()[RING_HEADER_LEN..RING_HEADER_LEN + cap]
    }
}

pub struct ShmRingProducer {
    inner: ShmRingInner,
}

impl ShmRingProducer {
    pub fn create(capacity: usize) -> io::Result<Self> {
        Ok(Self {
            inner: ShmRingInner::create(capacity)?,
        })
    }

    pub fn attach(fd: OwnedFd, expected_capacity: usize) -> io::Result<Self> {
        Ok(Self {
            inner: ShmRingInner::attach(fd, expected_capacity)?,
        })
    }

    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    pub fn try_push(&mut self, payload: &[u8]) -> Result<(), RingError> {
        if payload.len() > MAX_RING_RECORD {
            return Err(RingError::RecordTooLarge(payload.len()));
        }
        let rec_bytes = 4 + align4(payload.len());
        if rec_bytes > self.inner.capacity {
            return Err(RingError::RecordTooLarge(payload.len()));
        }

        let w = self.inner.write_pos_atomic().load(Ordering::Relaxed);
        let r = self.inner.read_pos_atomic().load(Ordering::Acquire);
        let used = w.wrapping_sub(r) as usize;
        if used > self.inner.capacity {
            return Err(RingError::CorruptHeader);
        }
        if self.inner.capacity - used < rec_bytes {
            return Err(RingError::Full);
        }

        let mask = self.inner.mask;
        let len_bytes = (payload.len() as u32).to_le_bytes();
        let data = self.inner.data_slice_mut();
        let mut cursor = (w as usize) & mask;

        for b in len_bytes {
            data[cursor] = b;
            cursor = (cursor + 1) & mask;
        }

        let first = payload.len().min(data.len() - cursor);
        data[cursor..cursor + first].copy_from_slice(&payload[..first]);
        if first < payload.len() {
            let rem = payload.len() - first;
            data[..rem].copy_from_slice(&payload[first..]);
        }

        let next_w = w.wrapping_add(rec_bytes as u32);
        self.inner
            .write_pos_atomic()
            .store(next_w, Ordering::Release);
        Ok(())
    }
}

impl AsFd for ShmRingProducer {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.inner.shm.as_fd()
    }
}

pub struct ShmRingConsumer {
    inner: ShmRingInner,
}

impl ShmRingConsumer {
    pub fn create(capacity: usize) -> io::Result<Self> {
        Ok(Self {
            inner: ShmRingInner::create(capacity)?,
        })
    }

    pub fn attach(fd: OwnedFd, expected_capacity: usize) -> io::Result<Self> {
        Ok(Self {
            inner: ShmRingInner::attach(fd, expected_capacity)?,
        })
    }

    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    pub fn try_pop(&mut self, out: &mut Vec<u8>) -> Result<(), RingError> {
        let r = self.inner.read_pos_atomic().load(Ordering::Relaxed);
        let w = self.inner.write_pos_atomic().load(Ordering::Acquire);
        let avail = w.wrapping_sub(r) as usize;
        if avail == 0 {
            return Err(RingError::Empty);
        }
        if avail > self.inner.capacity || avail < 4 {
            return Err(RingError::CorruptRecord);
        }

        let mask = self.inner.mask;
        let data = self.inner.data_slice();
        let mut cursor = (r as usize) & mask;

        let mut len_bytes = [0u8; 4];
        for slot in &mut len_bytes {
            *slot = data[cursor];
            cursor = (cursor + 1) & mask;
        }
        let len = u32::from_le_bytes(len_bytes) as usize;
        if len > MAX_RING_RECORD {
            return Err(RingError::CorruptRecord);
        }
        let rec_bytes = 4 + align4(len);
        if rec_bytes > avail {
            return Err(RingError::CorruptRecord);
        }

        out.clear();
        out.resize(len, 0);
        let first = len.min(data.len() - cursor);
        out[..first].copy_from_slice(&data[cursor..cursor + first]);
        if first < len {
            let rem = len - first;
            out[first..].copy_from_slice(&data[..rem]);
        }

        let next_r = r.wrapping_add(rec_bytes as u32);
        self.inner
            .read_pos_atomic()
            .store(next_r, Ordering::Release);
        Ok(())
    }
}

impl AsFd for ShmRingConsumer {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.inner.shm.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_ring_wraparound_and_backpressure() {
        let mut prod = ShmRingProducer::create(1024).unwrap();
        let fd = prod.as_fd().try_clone_to_owned().unwrap();
        let mut cons = ShmRingConsumer::attach(fd, 1024).unwrap();

        let mut out = Vec::new();
        assert_eq!(cons.try_pop(&mut out), Err(RingError::Empty));

        // Push/pop across many wraparounds with non-4-byte-aligned sizes.
        for i in 0..500u32 {
            let msg = format!("msg-{i:05}-payload");
            prod.try_push(msg.as_bytes()).unwrap();
            cons.try_pop(&mut out).unwrap();
            assert_eq!(out.as_slice(), msg.as_bytes());
        }

        // Fill until Full.
        let chunk = [0xAAu8; 120]; // 124 bytes per record -> 8 records fit in 1024.
        for _ in 0..8 {
            prod.try_push(&chunk).unwrap();
        }
        assert_eq!(prod.try_push(&chunk), Err(RingError::Full));
        cons.try_pop(&mut out).unwrap();
        assert_eq!(out.as_slice(), &chunk);
        prod.try_push(&chunk).unwrap();
    }
}
