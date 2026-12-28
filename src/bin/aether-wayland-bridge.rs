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

fn parse_args() -> (PathBuf, PathBuf, PathBuf, String, String, String, Option<u32>) {
    let mut wl_sock = PathBuf::from("/tmp/aether-wayland-0");
    let mut broker_sock = PathBuf::from("/tmp/aether-broker.sock");
    let mut comp_sock = PathBuf::from("/tmp/aether-compositor.sock");
    let mut kb_layout = env::var("XKB_DEFAULT_LAYOUT").unwrap_or_else(|_| "us".to_owned());
    let mut kb_variant = env::var("XKB_DEFAULT_VARIANT").unwrap_or_default();
    let mut kb_options = env::var("XKB_DEFAULT_OPTIONS").unwrap_or_default();
    let mut wl_scale: Option<u32> = None;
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
            "--kb-layout" => {
                if let Some(v) = args.next() {
                    kb_layout = v;
                }
            }
            "--kb-variant" => {
                if let Some(v) = args.next() {
                    kb_variant = v;
                }
            }
            "--kb-options" => {
                if let Some(v) = args.next() {
                    kb_options = v;
                }
            }
            "--wl-scale" => {
                if let Some(v) = args.next() {
                    wl_scale = v.parse::<u32>().ok().filter(|&s| s == 1 || s == 2);
                }
            }
            _ => {}
        }
    }
    (
        wl_sock,
        broker_sock,
        comp_sock,
        kb_layout,
        kb_variant,
        kb_options,
        wl_scale,
    )
}

fn main() -> std::io::Result<()> {
    let (wl_sock, broker_sock, comp_sock, kb_layout, kb_variant, kb_options, wl_scale) =
        parse_args();
    let terminate = install_termination_handler();

    let mut server = loop {
        if terminate.load(Ordering::Acquire) {
            return Ok(());
        }
        match WaylandBridgeServer::bind_with_options(
            &wl_sock,
            &broker_sock,
            &comp_sock,
            &kb_layout,
            &kb_variant,
            &kb_options,
            wl_scale,
        ) {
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
