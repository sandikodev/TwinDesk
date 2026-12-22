// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-copy lock-free SPSC shared-memory ring buffer backed by Linux `memfd_create` + `mmap`.
//! Keeps encoded video/audio frames out of stdio/IPC copies while preserving process fault isolation.

use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

use crate::ShmRingHeader;

pub const SHM_RING_MAGIC: u32 = 0x5444_344D; // "TD4M"
const HEADER_SIZE: usize = std::mem::size_of::<ShmRingHeader>();

#[derive(Debug, Error)]
pub enum ShmError {
    #[error("ring capacity must be at least 64 bytes")]
    TooSmall,
    #[error("frame ({0} bytes) exceeds ring capacity ({1} bytes)")]
    FrameTooLarge(usize, usize),
    #[error("ring buffer full")]
    Full,
    #[error("OS shared-memory error: {0}")]
    Os(String),
}

#[cfg(target_os = "linux")]
pub struct ShmRing {
    fd: std::os::fd::OwnedFd,
    base: *mut u8,
    total_len: usize,
    capacity: usize,
}

#[cfg(target_os = "linux")]
// SAFETY: `ShmRing` owns the `mmap` region exclusively (SPSC access coordinated via atomics).
unsafe impl Send for ShmRing {}

#[cfg(target_os = "linux")]
impl ShmRing {
    /// Creates a new anonymous `memfd` shared-memory ring buffer of `capacity` payload bytes.
    pub fn create(capacity: usize) -> Result<Self, ShmError> {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        if capacity < 64 {
            return Err(ShmError::TooSmall);
        }
        let total_len = HEADER_SIZE + capacity;
        let name = CString::new("td4-media-ring").map_err(|e| ShmError::Os(e.to_string()))?;

        // SAFETY: `memfd_create` with a valid NUL-terminated name and `MFD_CLOEXEC`.
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(ShmError::Os(std::io::Error::last_os_error().to_string()));
        }
        // SAFETY: `raw_fd` is a newly created valid file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // SAFETY: `ftruncate` sizes the newly created `memfd` to `total_len`.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), total_len as libc::off_t) } < 0 {
            return Err(ShmError::Os(std::io::Error::last_os_error().to_string()));
        }

        // SAFETY: `mmap` maps `total_len` bytes read/write shared from `fd`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(ShmError::Os(std::io::Error::last_os_error().to_string()));
        }

        let mut ring = Self {
            fd,
            base: ptr.cast::<u8>(),
            total_len,
            capacity,
        };
        // Initialize header in place.
        let hdr = ring.header_mut();
        hdr.magic = SHM_RING_MAGIC;
        hdr.capacity = capacity as u32;
        hdr.write_pos = 0;
        hdr.read_pos = 0;
        Ok(ring)
    }

    pub fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.fd.as_raw_fd()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    fn header_mut(&mut self) -> &mut ShmRingHeader {
        // SAFETY: `base` is page-aligned (>= 64B) and sized `>= HEADER_SIZE`.
        unsafe { &mut *(self.base.cast::<ShmRingHeader>()) }
    }

    fn write_pos_atomic(&self) -> &AtomicU64 {
        // SAFETY: `write_pos` in `ShmRingHeader` is 8-byte aligned inside valid mapped memory.
        unsafe { &*((&raw const (*self.base.cast::<ShmRingHeader>()).write_pos).cast::<AtomicU64>()) }
    }

    fn read_pos_atomic(&self) -> &AtomicU64 {
        // SAFETY: `read_pos` in `ShmRingHeader` is 8-byte aligned inside valid mapped memory.
        unsafe { &*((&raw const (*self.base.cast::<ShmRingHeader>()).read_pos).cast::<AtomicU64>()) }
    }

    fn data_ptr(&self) -> *mut u8 {
        // SAFETY: `HEADER_SIZE < total_len`.
        unsafe { self.base.add(HEADER_SIZE) }
    }

    /// Writes one length-prefixed frame into the ring buffer without heap allocation.
    pub fn try_write_frame(&self, payload: &[u8]) -> Result<(), ShmError> {
        let needed = 4 + payload.len();
        if needed > self.capacity {
            return Err(ShmError::FrameTooLarge(needed, self.capacity));
        }
        let w = self.write_pos_atomic().load(Ordering::Relaxed);
        let r = self.read_pos_atomic().load(Ordering::Acquire);
        let used = (w.wrapping_sub(r)) as usize;
        if self.capacity - used < needed {
            return Err(ShmError::Full);
        }

        let len_bytes = (payload.len() as u32).to_le_bytes();
        self.write_wrapped(w, &len_bytes);
        self.write_wrapped(w.wrapping_add(4), payload);
        self.write_pos_atomic()
            .store(w.wrapping_add(needed as u64), Ordering::Release);
        Ok(())
    }

    /// Reads the next length-prefixed frame into `out`, returning `Ok(false)` when empty.
    pub fn try_read_frame(&self, out: &mut Vec<u8>) -> Result<bool, ShmError> {
        let r = self.read_pos_atomic().load(Ordering::Relaxed);
        let w = self.write_pos_atomic().load(Ordering::Acquire);
        let avail = (w.wrapping_sub(r)) as usize;
        if avail < 4 {
            return Ok(false);
        }
        let mut len_bytes = [0u8; 4];
        self.read_wrapped(r, &mut len_bytes);
        let len = u32::from_le_bytes(len_bytes) as usize;
        if len > self.capacity || avail < 4 + len {
            return Err(ShmError::Os("corrupt ring frame length".into()));
        }
        out.resize(len, 0);
        self.read_wrapped(r.wrapping_add(4), out);
        self.read_pos_atomic()
            .store(r.wrapping_add((4 + len) as u64), Ordering::Release);
        Ok(true)
    }

    fn write_wrapped(&self, pos: u64, src: &[u8]) {
        let off = (pos as usize) % self.capacity;
        let first = (self.capacity - off).min(src.len());
        // SAFETY: `off + first <= capacity` and `second <= capacity` within mapped data buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), self.data_ptr().add(off), first);
            if first < src.len() {
                std::ptr::copy_nonoverlapping(
                    src.as_ptr().add(first),
                    self.data_ptr(),
                    src.len() - first,
                );
            }
        }
    }

    fn read_wrapped(&self, pos: u64, dst: &mut [u8]) {
        let off = (pos as usize) % self.capacity;
        let first = (self.capacity - off).min(dst.len());
        // SAFETY: `off + first <= capacity` and `second <= capacity` within mapped data buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(self.data_ptr().add(off), dst.as_mut_ptr(), first);
            if first < dst.len() {
                std::ptr::copy_nonoverlapping(
                    self.data_ptr(),
                    dst.as_mut_ptr().add(first),
                    dst.len() - first,
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ShmRing {
    fn drop(&mut self) {
        // SAFETY: Unmaps the exact region created by `mmap` in `Self::create`.
        unsafe {
            libc::munmap(self.base.cast(), self.total_len);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn shm_ring_zero_copy_wraparound_roundtrip() {
        let ring = ShmRing::create(1024).expect("memfd ring");
        assert!(ring.raw_fd() >= 0);

        let mut out = Vec::new();
        assert!(!ring.try_read_frame(&mut out).unwrap());

        for i in 0u32..40 {
            let payload: Vec<u8> = (0..(180 + (i % 37) as usize))
                .map(|j| ((i as usize + j) & 0xff) as u8)
                .collect();
            ring.try_write_frame(&payload).unwrap();
            assert!(ring.try_read_frame(&mut out).unwrap());
            assert_eq!(out, payload);
        }

        // Fill ring until backpressure triggers `ShmError::Full`.
        let block = vec![0xAB; 300];
        ring.try_write_frame(&block).unwrap();
        ring.try_write_frame(&block).unwrap();
        ring.try_write_frame(&block).unwrap();
        assert!(matches!(ring.try_write_frame(&block), Err(ShmError::Full)));
    }
}
