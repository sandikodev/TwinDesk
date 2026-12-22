// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Lock-free atomic pointer-delta coalescer using fixed-point 1/256th pixel units.
//! Accumulates sub-pixel pointer deltas with zero heap allocations and zero mutexes.

use std::sync::atomic::{AtomicI64, Ordering};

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
    use std::sync::Arc;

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
