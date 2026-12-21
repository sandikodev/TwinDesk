// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure mesh dedupe pool and deterministic peer dialer tie-break.

use std::collections::VecDeque;

use crate::v2::PoolStamp;
use crate::{POOL_MAX_HOPS, POOL_SEEN_LIMIT};

/// Deterministic tie-break when two computers hold each other as hosts: smaller ID dials.
pub fn should_dial(my_id: &str, peer_id: &str) -> bool {
    my_id < peer_id
}

#[derive(Clone, Debug, Default)]
pub struct PoolDedupe {
    seen: VecDeque<(String, u64)>,
}

impl PoolDedupe {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `(origin, seq)` is fresh and within hop budget, recording it.
    pub fn accept(&mut self, stamp: &PoolStamp) -> bool {
        if stamp.hops > POOL_MAX_HOPS {
            return false;
        }
        if self
            .seen
            .iter()
            .any(|(o, s)| *s == stamp.seq && o == &stamp.origin)
        {
            return false;
        }
        if self.seen.len() >= POOL_SEEN_LIMIT {
            self.seen.pop_front();
        }
        self.seen.push_back((stamp.origin.clone(), stamp.seq));
        true
    }

    /// Returns the next hop stamp for relay, or `None` if hop budget is exhausted.
    pub fn next_hop(stamp: &PoolStamp) -> Option<PoolStamp> {
        if stamp.hops >= POOL_MAX_HOPS {
            return None;
        }
        Some(PoolStamp {
            origin: stamp.origin.clone(),
            seq: stamp.seq,
            hops: stamp.hops + 1,
        })
    }
}
