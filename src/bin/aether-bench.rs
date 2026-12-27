#![forbid(unsafe_code)]

//! Reproducible micro-benchmarks for Aether Core subsystems.

use std::os::fd::AsFd;
use std::time::Instant;

use aether_wire::{
    CompositorMsg, Handle, Rect, SeqPacketStream, ShmRingConsumer, ShmRingProducer,
};

fn bench_shm_ring_vs_seqpacket(iters: usize) {
    let msg = CompositorMsg::SetLayout {
        cap_handle: Handle(1),
        target_surface_id: 1,
        rect: Rect {
            x: 10,
            y: 20,
            width: 640,
            height: 480,
        },
        dry_run: true,
    };
    let encoded = msg.encode().unwrap();

    // 1. ShmRing push + pop + decode (zero syscall).
    let mut prod = ShmRingProducer::create(64 * 1024).unwrap();
    let fd = prod.as_fd().try_clone_to_owned().unwrap();
    let mut cons = ShmRingConsumer::attach(fd, 64 * 1024).unwrap();
    let mut out = Vec::with_capacity(256);

    let t0 = Instant::now();
    for _ in 0..iters {
        prod.try_push(&encoded).unwrap();
        cons.try_pop(&mut out).unwrap();
        let _ = CompositorMsg::decode(&out, 0).unwrap();
    }
    let ring_ns = t0.elapsed().as_nanos() as f64;

    // 2. SOCK_SEQPACKET send + recv + decode.
    let (a, b) = SeqPacketStream::pair().unwrap();
    let mut rx = [0u8; 256];
    let mut fds = Vec::new();
    let t1 = Instant::now();
    for _ in 0..iters {
        a.send_packet(&encoded, &[]).unwrap();
        let n = b.recv_packet(&mut rx, &mut fds).unwrap();
        let _ = CompositorMsg::decode(&rx[..n], fds.len()).unwrap();
    }
    let sock_ns = t1.elapsed().as_nanos() as f64;

    let ring_per_op = ring_ns / iters as f64;
    let sock_per_op = sock_ns / iters as f64;
    println!(
        "[bench] ipc_transport ({iters} iters): shm_ring={ring_per_op:.1} ns/op ({:.2} Mops/s) | seqpacket={sock_per_op:.1} ns/op ({:.2} Mops/s) | speedup={:.2}x",
        1e3 / ring_per_op,
        1e3 / sock_per_op,
        sock_per_op / ring_per_op
    );
}

fn main() {
    bench_shm_ring_vs_seqpacket(50_000);
}
