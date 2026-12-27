#![forbid(unsafe_code)]

//! `aether-shelld`: Trusted Shell HiDPI status bar + Interactive Master-Stack/Monocle Tiling WM.
//!
//! Global capability-gated hotkeys (`Alt` or `Super`):
//! - `Alt+Enter` / `Super+Enter`: launch native `aether-term` (fallbacks: `$TERMINAL`, `foot`, `aether-demo-app`)
//! - `Alt+J` / `Super+J`: focus next window
//! - `Alt+K` / `Super+K`: focus previous window
//! - `Alt+H` / `Super+H`: shrink master pane (-5%)
//! - `Alt+L` / `Super+L`: grow master pane (+5%)
//! - `Alt+M` / `Super+M`: swap/promote focused window to master
//! - `Alt+F` / `Super+F`: toggle monocle (fullscreen) layout
//! - `Alt+Q` / `Super+Q`: close focused window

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

const KEY_Q: u32 = 16;
const KEY_ENTER: u32 = 28;
const KEY_F: u32 = 33;
const KEY_H: u32 = 35;
const KEY_J: u32 = 36;
const KEY_K: u32 = 37;
const KEY_L: u32 = 38;
const KEY_M: u32 = 50;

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

fn launch_terminal(args: &ShellArgs) {
    let mut candidates: Vec<String> = vec![sibling_bin("aether-term").to_string_lossy().into_owned()];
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
    eprintln!("aether-shelld: no terminal binary found");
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

    // Register scoped global WM hotkeys (Alt + key and Super + key).
    let wm_keys = [KEY_ENTER, KEY_J, KEY_K, KEY_H, KEY_L, KEY_M, KEY_F, KEY_Q];
    let mut hotkey_tokens = Vec::new();
    for kc in wm_keys {
        for mods in [MOD_ALT, MOD_SUPER] {
            if let Ok((_, _, tok)) = bc.request_capability(
                CapabilityScope::RegisterHotkey {
                    keycode: kc,
                    modifiers: mods,
                },
                0,
            ) {
                hotkey_tokens.push(tok);
            }
        }
    }

    thread::sleep(Duration::from_millis(15));
    let (_, out_w, out_h) = cc.hello(session_token).expect("shell hello");
    let surf_cap_h = cc.activate_capability(bar_stratum.1).expect("activate bar cap");
    let lay_cap_h = cc.activate_capability(lay_tok).expect("activate layout cap");
    for tok in hotkey_tokens {
        let _ = cc.activate_capability(tok);
    }

    let (bar_handle, _bar_sid) = cc
        .create_surface(surf_cap_h, bar_stratum.0)
        .expect("create status bar");

    let mut tiler = MasterStackTiler::new(out_w, out_h);
    let bar_h = tiler.bar_height.max(1);
    let mut last_applied: HashMap<u64, Rect> = HashMap::new();
    let mut last_bar_label = String::new();

    while !terminate.load(Ordering::Acquire) {
        let mut layout_dirty = false;
        while let Ok(Some(deliv)) = cc.poll_input() {
            if deliv.hotkey_cap_handle.is_none() {
                continue;
            }
            if let InputEvent::Key {
                keycode,
                pressed: true,
                ..
            } = deliv.event
            {
                match keycode {
                    KEY_ENTER => launch_terminal(&args),
                    KEY_J => {
                        if let Some(sid) = tiler.focus_next() {
                            let _ = cc.focus_surface(lay_cap_h, sid);
                            layout_dirty = true;
                        }
                    }
                    KEY_K => {
                        if let Some(sid) = tiler.focus_prev() {
                            let _ = cc.focus_surface(lay_cap_h, sid);
                            layout_dirty = true;
                        }
                    }
                    KEY_H => {
                        tiler.adjust_master_ratio(-5);
                        layout_dirty = true;
                    }
                    KEY_L => {
                        tiler.adjust_master_ratio(5);
                        layout_dirty = true;
                    }
                    KEY_M => {
                        tiler.promote_focused_to_master();
                        layout_dirty = true;
                    }
                    KEY_F => {
                        tiler.toggle_monocle();
                        layout_dirty = true;
                    }
                    KEY_Q => {
                        if let Some(sid) = tiler.focused {
                            let _ = cc.close_surface(lay_cap_h, sid);
                            last_applied.remove(&sid);
                            layout_dirty = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Ok(surfaces) = cc.list_surfaces(lay_cap_h) {
            let prev_focused = tiler.focused;
            tiler.sync_windows(&surfaces);
            if tiler.focused != prev_focused {
                if let Some(sid) = tiler.focused {
                    let _ = cc.focus_surface(lay_cap_h, sid);
                }
            }

            let plan = tiler.compute_layout(&surfaces);
            let mode = if tiler.monocle { "MONO" } else { "TILE" };
            let bar_label = if out_w >= 1000 {
                format!(
                    "AETHER | W:{} | {} {}% | ALT+RET:TERM  J/K:FOC  H/L:SIZE  M:SWAP  F:FULL  Q:CLOSE",
                    plan.len(),
                    mode,
                    tiler.master_ratio_pct
                )
            } else {
                format!("AETHER W:{} {}", plan.len(), mode)
            };

            if bar_label != last_bar_label {
                let shm = ShmMemfd::create((out_w as usize) * (bar_h as usize) * 4)?;
                {
                    let mut map = shm.map_mut()?;
                    render_status_bar(out_w, bar_h, &bar_label, map.as_mut_slice());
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
                last_bar_label = bar_label;
            }

            for (sid, rect) in plan {
                if layout_dirty || last_applied.get(&sid) != Some(&rect) {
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
