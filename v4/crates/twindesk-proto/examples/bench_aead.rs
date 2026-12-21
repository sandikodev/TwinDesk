// TwinDesk v4 — GPL-3.0-only, see LICENSE.
// Micro-benchmark for zero-alloc ring in-place AEAD seal+open (v1-compat tdfast MOVE packet).
// Run: cargo run --release -p twindesk-proto --example bench_aead

use std::hint::black_box;
use std::time::Instant;

use twindesk_proto::lane::{LaneKeys, MAX_PACKET, MOVE, Move, Role, encode_move};

fn main() {
    let key = [0x42u8; 32];
    let host = LaneKeys::derive(&key, Role::Host);
    let guest = LaneKeys::derive(&key, Role::Guest);
    let mv = Move {
        route: 1,
        mn: 100,
        es: 7,
        cx: 123.5,
        cy: -45.25,
    };
    let body = encode_move(&mv);
    let mut buf = [0u8; MAX_PACKET];

    let iters: u64 = 500_000;
    let start = Instant::now();
    for seq in 1..=iters {
        let n = host.seal_into(MOVE, seq, &body, &mut buf).unwrap();
        let (_, _, plain) = guest.open_in_place(&mut buf[..n]).unwrap();
        black_box(plain);
    }
    let elapsed = start.elapsed();
    let ns_per_rt = elapsed.as_nanos() as f64 / iters as f64;
    let kpps = (iters as f64 / elapsed.as_secs_f64()) / 1_000.0;
    println!(
        "v4 zero-alloc ring AEAD (seal+open 28B MOVE): {iters} iters in {:.2} ms | {:.1} ns/pkt | {:.1}k pkt/s",
        elapsed.as_secs_f64() * 1000.0,
        ns_per_rt,
        kpps
    );
}
