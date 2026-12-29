#![forbid(unsafe_code)]

//! `aether-wayland-bridge`: Isolated rootless Wayland compatibility daemon.
//!
//! Usage:
//!   aether-wayland-bridge --wayland-socket <path> --broker-socket <path> --compositor-socket <path>

use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use aether_wayland_bridge::WaylandBridgeServer;
use aether_wire::{Epoll, install_termination_handler};

struct BridgeArgs {
    wl_sock: PathBuf,
    broker_sock: PathBuf,
    comp_sock: PathBuf,
    kb_layout: String,
    kb_variant: String,
    kb_options: String,
    wl_scale: Option<u32>,
    x11_display: Option<String>,
    hdr_preferred: bool,
    hdr_max_nits: u32,
}

fn print_help() {
    print!(
        "\
aether-wayland-bridge - Isolated rootless Wayland and Xwayland compatibility daemon

USAGE:
    aether-wayland-bridge [OPTIONS]

OPTIONS:
    --wayland-socket <PATH>     Wayland UNIX socket path (default: /tmp/aether-wayland-0)
    --broker-socket <PATH>      Broker socket path (default: /tmp/aether-broker.sock)
    --compositor-socket <PATH>  Compositor socket path (default: /tmp/aether-compositor.sock)
    --kb-layout <LAYOUT>        XKB layout (default: $XKB_DEFAULT_LAYOUT or us)
    --kb-variant <VARIANT>      XKB variant (default: $XKB_DEFAULT_VARIANT)
    --kb-options <OPTIONS>      XKB options (default: $XKB_DEFAULT_OPTIONS)
    --wl-scale <1|2>            Override integer HiDPI output scale (default: auto)
    --x11-display <DISP>        Spawn rootless Xwayland with built-in XWM (e.g. :1)
    --hdr-preferred             Advertise BT.2020 PQ as preferred wp_color_manager_v1 output
    --hdr-max-nits <NITS>       Advertised HDR peak luminance in nits (default: 1000)
    -h, --help                  Print this help text and exit
"
    );
}

fn parse_args() -> BridgeArgs {
    for arg in env::args().skip(1) {
        if matches!(arg.as_str(), "-h" | "--help") {
            print_help();
            std::process::exit(0);
        }
    }
    let mut wl_sock = PathBuf::from("/tmp/aether-wayland-0");
    let mut broker_sock = PathBuf::from("/tmp/aether-broker.sock");
    let mut comp_sock = PathBuf::from("/tmp/aether-compositor.sock");
    let mut kb_layout = env::var("XKB_DEFAULT_LAYOUT").unwrap_or_else(|_| "us".to_owned());
    let mut kb_variant = env::var("XKB_DEFAULT_VARIANT").unwrap_or_default();
    let mut kb_options = env::var("XKB_DEFAULT_OPTIONS").unwrap_or_default();
    let mut wl_scale: Option<u32> = None;
    let mut x11_display: Option<String> = None;
    let mut hdr_preferred = false;
    let mut hdr_max_nits = 1000u32;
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
            "--x11-display" => {
                x11_display = args.next();
            }
            "--hdr-preferred" => {
                hdr_preferred = true;
            }
            "--hdr-max-nits" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u32>().ok()) {
                    hdr_max_nits = v.clamp(400, 10_000);
                }
            }
            _ => {}
        }
    }
    BridgeArgs {
        wl_sock,
        broker_sock,
        comp_sock,
        kb_layout,
        kb_variant,
        kb_options,
        wl_scale,
        x11_display,
        hdr_preferred,
        hdr_max_nits,
    }
}

fn main() -> std::io::Result<()> {
    let args = parse_args();
    let terminate = install_termination_handler();

    let mut server = loop {
        if terminate.load(Ordering::Acquire) {
            return Ok(());
        }
        match WaylandBridgeServer::bind_with_options(
            &args.wl_sock,
            &args.broker_sock,
            &args.comp_sock,
            &args.kb_layout,
            &args.kb_variant,
            &args.kb_options,
            args.wl_scale,
        ) {
            Ok(s) => break s,
            Err(_) => thread::sleep(Duration::from_millis(15)),
        }
    };
    server.set_hdr_preferred(args.hdr_preferred, args.hdr_max_nits);

    if let Some(ref disp) = args.x11_display {
        if let Err(e) = server.spawn_rootless_xwayland(disp) {
            eprintln!("aether-wayland-bridge: rootless Xwayland ({disp}) unavailable: {e}");
        }
    }

    let mut epoll = Epoll::create()?;
    let mut last_watched_fds: Vec<i32> = Vec::new();
    while !terminate.load(Ordering::Acquire) {
        {
            let watched = server.watched_fds();
            let raw_changed = watched.len() != last_watched_fds.len()
                || watched
                    .iter()
                    .zip(last_watched_fds.iter())
                    .any(|(fd, &prev)| fd.as_raw_fd() != prev);
            if raw_changed {
                if let Err(e) = epoll.sync_fds(&watched) {
                    eprintln!("aether-wayland-bridge: epoll sync_fds error: {e}");
                } else {
                    last_watched_fds.clear();
                    last_watched_fds.extend(watched.iter().map(|fd| fd.as_raw_fd()));
                }
            }
        }
        let wait_ms = if server.has_inflight_frames() { 1 } else { 4 };
        let _ = epoll.wait(wait_ms);
        if let Err(e) = server.poll_once() {
            eprintln!("aether-wayland-bridge: poll_once error: {e}");
        }
    }

    let _ = fs::remove_file(&args.wl_sock);
    Ok(())
}
