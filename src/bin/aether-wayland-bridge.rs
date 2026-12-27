#![forbid(unsafe_code)]

//! `aether-wayland-bridge`: Isolated rootless Wayland compatibility daemon.
//!
//! Usage:
//!   aether-wayland-bridge --wayland-socket <path> --broker-socket <path> --compositor-socket <path>

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use aether_wayland_bridge::WaylandBridgeServer;
use aether_wire::{Epoll, install_termination_handler};

fn parse_args() -> (PathBuf, PathBuf, PathBuf) {
    let mut wl_sock = PathBuf::from("/tmp/aether-wayland-0");
    let mut broker_sock = PathBuf::from("/tmp/aether-broker.sock");
    let mut comp_sock = PathBuf::from("/tmp/aether-compositor.sock");
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--wayland-socket" => {
                if let Some(v) = args.next() {
                    wl_sock = PathBuf::from(v);
                }
            }
            "--broker-socket" => {
                if let Some(v) = args.next() {
                    broker_sock = PathBuf::from(v);
                }
            }
            "--compositor-socket" => {
                if let Some(v) = args.next() {
                    comp_sock = PathBuf::from(v);
                }
            }
            _ => {}
        }
    }
    (wl_sock, broker_sock, comp_sock)
}

fn main() -> std::io::Result<()> {
    let (wl_sock, broker_sock, comp_sock) = parse_args();
    let terminate = install_termination_handler();

    let mut server = loop {
        if terminate.load(Ordering::Acquire) {
            return Ok(());
        }
        match WaylandBridgeServer::bind(&wl_sock, &broker_sock, &comp_sock) {
            Ok(s) => break s,
            Err(_) => thread::sleep(Duration::from_millis(15)),
        }
    };

    let mut epoll = Epoll::create()?;
    while !terminate.load(Ordering::Acquire) {
        {
            let watched = server.watched_fds();
            if let Err(e) = epoll.sync_fds(&watched) {
                eprintln!("aether-wayland-bridge: epoll sync_fds error: {e}");
            }
        }
        let _ = epoll.wait(4);
        if let Err(e) = server.poll_once() {
            eprintln!("aether-wayland-bridge: poll_once error: {e}");
        }
    }

    let _ = fs::remove_file(&wl_sock);
    Ok(())
}
