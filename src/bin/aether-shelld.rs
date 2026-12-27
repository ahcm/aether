#![forbid(unsafe_code)]

//! `aether-shelld`: Trusted Shell status bar + Master-Stack Tiling WM + scoped hotkey launcher.
//!
//! Hotkeys (registered via `CapabilityScope::RegisterHotkey`):
//! - `Alt+Enter` or `Super+Enter`: launches terminal (`$TERMINAL`, `foot`, `alacritty`, `kitty`,
//!   `weston-terminal`) or falls back to native `aether-demo-app`.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use aether_client::{BrokerClient, CommitParams, CompositorClient};
use aether_input::{MOD_ALT, MOD_SUPER};
use aether_shell::{MasterStackTiler, render_status_bar};
use aether_wire::{
    CapabilityScope, ColorMeta, InputEvent, ProtectionFlags, Rect, ShmMemfd, Stratum, Transform2D,
    install_termination_handler,
};

const KEY_ENTER: u32 = 28;

struct ShellArgs {
    broker_sock: PathBuf,
    client_broker_sock: PathBuf,
    comp_sock: PathBuf,
    runtime_dir: PathBuf,
}

fn parse_args() -> ShellArgs {
    let mut broker_sock = PathBuf::from("/tmp/aether-trusted.sock");
    let mut client_broker_sock: Option<PathBuf> = None;
    let mut comp_sock = PathBuf::from("/tmp/aether-compositor.sock");
    let mut runtime_dir: Option<PathBuf> = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--broker-socket" => {
                if let Some(v) = args.next() {
                    broker_sock = PathBuf::from(v);
                }
            }
            "--client-broker-socket" => {
                if let Some(v) = args.next() {
                    client_broker_sock = Some(PathBuf::from(v));
                }
            }
            "--compositor-socket" => {
                if let Some(v) = args.next() {
                    comp_sock = PathBuf::from(v);
                }
            }
            "--runtime-dir" => {
                if let Some(v) = args.next() {
                    runtime_dir = Some(PathBuf::from(v));
                }
            }
            _ => {}
        }
    }
    let runtime_dir = runtime_dir.unwrap_or_else(|| {
        comp_sock
            .parent()
            .unwrap_or_else(|| Path::new("/tmp"))
            .to_path_buf()
    });
    let client_broker_sock = client_broker_sock.unwrap_or_else(|| broker_sock.clone());
    ShellArgs {
        broker_sock,
        client_broker_sock,
        comp_sock,
        runtime_dir,
    }
}

fn sibling_bin(name: &str) -> PathBuf {
    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from(name));
    exe.parent()
        .map(|d| d.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

fn launch_app_from_shell(args: &ShellArgs) {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(term) = env::var("TERMINAL") {
        if !term.is_empty() {
            candidates.push(term);
        }
    }
    for bin in ["foot", "alacritty", "kitty", "weston-terminal"] {
        candidates.push(bin.to_owned());
    }
    candidates.push(sibling_bin("aether-demo-app").to_string_lossy().into_owned());

    for bin in candidates {
        let res = Command::new(&bin)
            .env("XDG_RUNTIME_DIR", &args.runtime_dir)
            .env("WAYLAND_DISPLAY", "wayland-0")
            .env("AETHER_BROKER_SOCKET", &args.client_broker_sock)
            .env("AETHER_COMPOSITOR_SOCKET", &args.comp_sock)
            .spawn();
        if res.is_ok() {
            eprintln!("aether-shelld: launched {bin}");
            return;
        }
    }
    eprintln!("aether-shelld: no terminal or aether-demo-app binary found");
}

fn main() -> std::io::Result<()> {
    let args = parse_args();
    let terminate = install_termination_handler();

    let mut bc = loop {
        if terminate.load(Ordering::Acquire) {
            return Ok(());
        }
        match BrokerClient::connect(&args.broker_sock) {
            Ok(c) => break c,
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    };
    let mut cc = loop {
        if terminate.load(Ordering::Acquire) {
            return Ok(());
        }
        match CompositorClient::connect(&args.comp_sock) {
            Ok(c) => break c,
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    };

    let (_, session_token) = bc.authenticate().expect("shell auth");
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
    // Register scoped global launcher hotkeys: Alt+Enter and Super+Enter.
    let hk_alt = bc
        .request_capability(
            CapabilityScope::RegisterHotkey {
                keycode: KEY_ENTER,
                modifiers: MOD_ALT,
            },
            0,
        )
        .ok()
        .map(|(_, _, t)| t);
    let hk_super = bc
        .request_capability(
            CapabilityScope::RegisterHotkey {
                keycode: KEY_ENTER,
                modifiers: MOD_SUPER,
            },
            0,
        )
        .ok()
        .map(|(_, _, t)| t);

    thread::sleep(Duration::from_millis(15));
    let (_, out_w, out_h) = cc.hello(session_token).expect("shell hello");
    let surf_cap_h = cc.activate_capability(bar_stratum.1).expect("activate bar cap");
    let lay_cap_h = cc.activate_capability(lay_tok).expect("activate layout cap");
    if let Some(t) = hk_alt {
        let _ = cc.activate_capability(t);
    }
    if let Some(t) = hk_super {
        let _ = cc.activate_capability(t);
    }

    let (bar_handle, _bar_sid) = cc
        .create_surface(surf_cap_h, bar_stratum.0)
        .expect("create status bar");

    let tiler = MasterStackTiler::new(out_w, out_h);
    let bar_h = tiler.bar_height.max(1);
    let mut last_applied: HashMap<u64, Rect> = HashMap::new();
    let mut last_win_count: usize = usize::MAX;

    while !terminate.load(Ordering::Acquire) {
        // Poll scoped launcher hotkeys.
        while let Ok(Some(deliv)) = cc.poll_input() {
            if deliv.hotkey_cap_handle.is_some() {
                if let InputEvent::Key {
                    keycode: KEY_ENTER,
                    pressed: true,
                    ..
                } = deliv.event
                {
                    launch_app_from_shell(&args);
                }
            }
        }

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
