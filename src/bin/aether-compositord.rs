#![forbid(unsafe_code)]

//! `aether-compositord`: epoll-driven Headless Compositor daemon (Data Plane).
//!
//! Usage:
//!   aether-compositord --compositor-socket <path> --control-socket <path> [--width W] [--height H] [--tick-ms M]

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use aether_compositor::{CompositorConfig, HeadlessCompositor};
use aether_wire::{Epoll, install_termination_handler};

fn parse_args() -> (PathBuf, PathBuf, u32, u32, u64) {
    let mut comp_sock = PathBuf::from("/tmp/aether-compositor.sock");
    let mut control_sock = PathBuf::from("/tmp/aether-control.sock");
    let mut width = 320u32;
    let mut height = 240u32;
    let mut tick_ms = 16u64;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--compositor-socket" => {
                if let Some(v) = args.next() {
                    comp_sock = PathBuf::from(v);
                }
            }
            "--control-socket" => {
                if let Some(v) = args.next() {
                    control_sock = PathBuf::from(v);
                }
            }
            "--width" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    width = v;
                }
            }
            "--height" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    height = v;
                }
            }
            "--tick-ms" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    tick_ms = v;
                }
            }
            _ => {}
        }
    }
    (comp_sock, control_sock, width, height, tick_ms)
}

fn main() -> std::io::Result<()> {
    let (comp_sock, control_sock, width, height, tick_ms) = parse_args();
    let terminate = install_termination_handler();

    let cfg = CompositorConfig::headless(width, height);
    let mut compositor = HeadlessCompositor::bind_daemons(cfg, &comp_sock, &control_sock)?;
    let mut epoll = Epoll::create()?;
    let frame_period = Duration::from_millis(tick_ms.max(1));
    let mut next_frame = Instant::now() + frame_period;

    while !terminate.load(Ordering::Acquire) {
        {
            let watched = compositor.watched_fds();
            epoll.sync_fds(&watched)?;
        }
        // Poll shorter timeout when clients have active zero-syscall shm rings.
        let wait_ms = if compositor.has_registered_shm_rings() {
            1
        } else {
            next_frame
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 50) as i32
        };
        let _ = epoll.wait(wait_ms)?;
        let _ = compositor.poll_once()?;

        let now = Instant::now();
        if now >= next_frame {
            let _ = compositor.step_frame();
            next_frame = now + frame_period;
        }
    }

    let _ = fs::remove_file(&comp_sock);
    let _ = fs::remove_file(&control_sock);
    Ok(())
}
