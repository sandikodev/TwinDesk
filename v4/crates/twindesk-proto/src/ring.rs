// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Lock-free zero-allocation SPSC ring buffer & atomic pointer-delta coalescer.
//! Replaces `.NET` 500 Hz `BeginInvoke` delegate allocations, double-mutex `tdfast` locks,
//! and V8 GC `KvmMoves` object churn on the 1000 Hz mouse/keyboard hot path.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

/// Wait-free, zero-allocation Single-Producer Single-Consumer ring buffer (power-of-two capacity).
pub struct SpscRing<T, const N: usize> {
    buf: [UnsafeCell<MaybeUninit<T>>; N],
    head: AtomicUsize,
    tail: AtomicUsize,
}

// SAFETY: Only one producer mutates `tail` and writes slots in `[tail, head + N)`,
// and only one consumer mutates `head` and reads slots in `[head, tail)`.
unsafe impl<T: Send, const N: usize> Sync for SpscRing<T, N> {}

pub struct Producer<T, const N: usize> {
    ring: Arc<SpscRing<T, N>>,
}

pub struct Consumer<T, const N: usize> {
    ring: Arc<SpscRing<T, N>>,
}

pub fn spsc_channel<T, const N: usize>() -> (Producer<T, N>, Consumer<T, N>) {
    assert!(N >= 2 && N.is_power_of_two(), "SPSC capacity must be power of two >= 2");
    let ring = Arc::new(SpscRing {
        buf: std::array::from_fn(|_| UnsafeCell::new(MaybeUninit::uninit())),
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    });
    (
        Producer {
            ring: Arc::clone(&ring),
        },
        Consumer { ring },
    )
}

impl<T, const N: usize> Producer<T, N> {
    /// Non-blocking push. Returns `Err(value)` if full (zero heap alloc, zero mutex).
    #[inline]
    pub fn try_push(&mut self, value: T) -> Result<(), T> {
        let tail = self.ring.tail.load(Ordering::Relaxed);
        let head = self.ring.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= N {
            return Err(value);
        }
        let slot = tail & (N - 1);
        // SAFETY: `slot` is exclusively owned by producer until `tail` advances with Release.
        unsafe {
            (*self.ring.buf[slot].get()).write(value);
        }
        self.ring.tail.store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }
}

impl<T, const N: usize> Consumer<T, N> {
    /// Non-blocking pop. Returns `None` if empty (zero heap alloc, zero mutex).
    #[inline]
    pub fn try_pop(&mut self) -> Option<T> {
        let head = self.ring.head.load(Ordering::Relaxed);
        let tail = self.ring.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let slot = head & (N - 1);
        // SAFETY: `slot` was initialized by producer before Release store to `tail`.
        let val = unsafe { (*self.ring.buf[slot].get()).assume_init_read() };
        self.ring.head.store(head.wrapping_add(1), Ordering::Release);
        Some(val)
    }
}

impl<T, const N: usize> Drop for SpscRing<T, N> {
    fn drop(&mut self) {
        let mut head = *self.head.get_mut();
        let tail = *self.tail.get_mut();
        while head != tail {
            let slot = head & (N - 1);
            // SAFETY: Remaining elements in `[head, tail)` are initialized.
            unsafe {
                (*self.buf[slot].get()).assume_init_drop();
            }
            head = head.wrapping_add(1);
        }
    }
}

/// Lock-free atomic pointer-delta accumulator using fixed-point 1/256th pixel units.
/// Input hook threads accumulate sub-pixel deltas with a single atomic `fetch_add`,
/// and the network sender drains them cleanly with `swap(0)`.
#[derive(Default)]
pub struct AtomicMoveCoalescer {
    dx_q8: AtomicI64,
    dy_q8: AtomicI64,
}

impl AtomicMoveCoalescer {
    pub const fn new() -> Self {
        Self {
            dx_q8: AtomicI64::new(0),
            dy_q8: AtomicI64::new(0),
        }
    }

    #[inline]
    pub fn add(&self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let qx = (dx * 256.0).round() as i64;
        let qy = (dy * 256.0).round() as i64;
        if qx != 0 {
            self.dx_q8.fetch_add(qx, Ordering::Relaxed);
        }
        if qy != 0 {
            self.dy_q8.fetch_add(qy, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn drain(&self) -> Option<(f64, f64)> {
        let qx = self.dx_q8.swap(0, Ordering::AcqRel);
        let qy = self.dy_q8.swap(0, Ordering::AcqRel);
        if qx == 0 && qy == 0 {
            return None;
        }
        Some((qx as f64 / 256.0, qy as f64 / 256.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spsc_ring_multithread_zero_loss() {
        let (mut tx, mut rx) = spsc_channel::<u64, 64>();
        let count = 50_000u64;
        let prod = std::thread::spawn(move || {
            for i in 1..=count {
                while tx.try_push(i).is_err() {
                    std::hint::spin_loop();
                }
            }
        });
        let mut expected = 1u64;
        while expected <= count {
            if let Some(v) = rx.try_pop() {
                assert_eq!(v, expected);
                expected += 1;
            } else {
                std::hint::spin_loop();
            }
        }
        prod.join().unwrap();
    }

    #[test]
    fn atomic_coalescer_preserves_subpixel_totals() {
        let c = Arc::new(AtomicMoveCoalescer::new());
        let c2 = Arc::clone(&c);
        let t = std::thread::spawn(move || {
            for _ in 0..1000 {
                c2.add(0.25, -0.5);
            }
        });
        t.join().unwrap();
        let (dx, dy) = c.drain().unwrap();
        assert!((dx - 250.0).abs() < 1e-6);
        assert!((dy + 500.0).abs() < 1e-6);
        assert!(c.drain().is_none());
    }
}
