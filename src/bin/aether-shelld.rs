#![forbid(unsafe_code)]

//! `aether-shelld`: Trusted Shell status bar + Master-Stack Tiling Window Manager daemon.
//!
//! Usage:
//!   aether-shelld --broker-socket <path> --compositor-socket <path>

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use aether_client::{BrokerClient, CommitParams, CompositorClient};
use aether_shell::{MasterStackTiler, render_status_bar};
use aether_wire::{
    CapabilityScope, ColorMeta, ProtectionFlags, Rect, ShmMemfd, Stratum, Transform2D,
    install_termination_handler,
};

fn parse_args() -> (PathBuf, PathBuf) {
    let mut broker_sock = PathBuf::from("/tmp/aether-trusted.sock");
    let mut comp_sock = PathBuf::from("/tmp/aether-compositor.sock");
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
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
    (broker_sock, comp_sock)
}

fn main() -> std::io::Result<()> {
    let (broker_sock, comp_sock) = parse_args();
    let terminate = install_termination_handler();

    let mut bc = loop {
        if terminate.load(Ordering::Acquire) {
            return Ok(());
        }
        match BrokerClient::connect(&broker_sock) {
            Ok(c) => break c,
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    };
    let mut cc = loop {
        if terminate.load(Ordering::Acquire) {
            return Ok(());
        }
        match CompositorClient::connect(&comp_sock) {
            Ok(c) => break c,
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    };

    let (_, session_token) = bc.authenticate().expect("shell auth");
    // Request Overlay for status bar (works on both trusted and elevated policy) + LayoutControl.
    let bar_stratum = match bc.request_capability(
        CapabilityScope::CreateSurface {
            max_stratum: Stratum::Overlay,
        },
        0,
    ) {
        Ok((_, _, tok)) => (Stratum::Overlay, tok),
        Err(_) => {
            let (_, _, tok) = bc
                .request_capability(
                    CapabilityScope::CreateSurface {
                        max_stratum: Stratum::Floating,
                    },
                    0,
                )
                .expect("shell fallback surface cap");
            (Stratum::Floating, tok)
        }
    };
    let (_, _, lay_tok) = bc
        .request_capability(CapabilityScope::LayoutControl, 0)
        .expect("shell layout cap");

    thread::sleep(Duration::from_millis(15));
    let (_, out_w, out_h) = cc.hello(session_token).expect("shell hello");
    let surf_cap_h = cc.activate_capability(bar_stratum.1).expect("activate bar cap");
    let lay_cap_h = cc.activate_capability(lay_tok).expect("activate layout cap");
    let (bar_handle, _bar_sid) = cc
        .create_surface(surf_cap_h, bar_stratum.0)
        .expect("create status bar");

    let tiler = MasterStackTiler::new(out_w, out_h);
    let bar_h = tiler.bar_height.max(1);
    let mut last_applied: HashMap<u64, Rect> = HashMap::new();
    let mut last_win_count: usize = usize::MAX;

    while !terminate.load(Ordering::Acquire) {
        if let Ok(surfaces) = cc.list_surfaces(lay_cap_h) {
            let plan = tiler.compute_layout(&surfaces);
            if plan.len() != last_win_count {
                let shm = ShmMemfd::create((out_w as usize) * (bar_h as usize) * 4)?;
                {
                    let mut map = shm.map_mut()?;
                    let title = format!("AETHER W:{}", plan.len());
                    render_status_bar(out_w, bar_h, &title, map.as_mut_slice());
                }
                let _ = cc.commit_surface(CommitParams {
                    surface_handle: bar_handle,
                    width: out_w,
                    height: bar_h,
                    stride: out_w * 4,
                    pos_x: 0,
                    pos_y: 0,
                    damage: Rect {
                        x: 0,
                        y: 0,
                        width: out_w,
                        height: bar_h,
                    },
                    clip: None,
                    transform: Transform2D::default(),
                    color: ColorMeta::default(),
                    protection: ProtectionFlags::default(),
                    semantics: Vec::new(),
                    buffer: Some(&shm),
                    acquire_fence: None,
                    release_fence: None,
                });
                last_win_count = plan.len();
            }

            for (sid, rect) in plan {
                if last_applied.get(&sid) != Some(&rect) {
                    if let Ok((_, true, _)) = cc.set_layout(lay_cap_h, sid, rect, true) {
                        if let Ok((true, true, _)) = cc.set_layout(lay_cap_h, sid, rect, false) {
                            last_applied.insert(sid, rect);
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    }

    Ok(())
}
