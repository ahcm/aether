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
//! - `Alt+F` / `Super+F`: toggle monocle layout
//! - `Alt+Shift+F` / `Super+Shift+F`: toggle true borderless fullscreen (hides top bar)
//! - `Alt+1..9` / `Super+1..9`: switch to workspace 1..9
//! - `Alt+Shift+1..9` / `Super+Shift+1..9`: move focused window to workspace 1..9
//! - `Alt+Left/Right` / `Super+Left/Right`: previous/next workspace (+Shift moves window & follows)
//! - `Alt+Q` / `Super+Q`: close focused window
//! - `PrintScreen` / `Alt+P` / `Super+P`: capture capability-gated PNG screenshot
//! - `VolumeUp/Down/Mute/MicMute`: PipeWire (`wpctl`) / PulseAudio (`pactl`) volume control
//! - `PlayPause/Next/Prev/Stop`: built-in D-Bus MPRIS2 media player control

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_client::{BrokerClient, CommitParams, CompositorClient};
use aether_input::{
    KEY_MICMUTE, KEY_MUTE, KEY_NEXTSONG, KEY_PAUSE, KEY_PLAY, KEY_PLAYPAUSE, KEY_PREVIOUSSONG,
    KEY_STOP, KEY_STOPCD, KEY_VOLUMEDOWN, KEY_VOLUMEUP, MOD_ALT, MOD_ANY, MOD_SHIFT, MOD_SUPER,
};
use aether_shell::{
    MasterStackTiler, MprisCommand, VolumeAction, WORKSPACE_COUNT, apply_volume_action,
    encode_argb8888_png, render_status_bar_with_workspaces, send_mpris_command,
};
use aether_wire::{
    CapabilityScope, ColorMeta, InputEvent, ProtectionFlags, Rect, ShmMemfd, Stratum, Transform2D,
    install_termination_handler,
};

const KEY_1: u32 = 2;
const KEY_9: u32 = 10;
const KEY_TAB: u32 = 15;
const KEY_Q: u32 = 16;
const KEY_P: u32 = 25;
const KEY_ENTER: u32 = 28;
const KEY_F: u32 = 33;
const KEY_H: u32 = 35;
const KEY_J: u32 = 36;
const KEY_K: u32 = 37;
const KEY_L: u32 = 38;
const KEY_M: u32 = 50;
const KEY_SYSRQ: u32 = 99;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_PRINT: u32 = 210;

struct ShellArgs {
    broker_sock: PathBuf,
    client_broker_sock: PathBuf,
    comp_sock: PathBuf,
    runtime_dir: PathBuf,
}

fn print_help() {
    print!(
        "\
aether-shelld - Aether trusted shell status bar and master-stack/monocle tiling WM

USAGE:
    aether-shelld [OPTIONS]

OPTIONS:
    --broker-socket <PATH>         Privileged broker socket (default: /tmp/aether-trusted.sock)
    --client-broker-socket <PATH>  Standard client broker socket passed to launched apps
    --compositor-socket <PATH>     Compositor socket path (default: /tmp/aether-compositor.sock)
    --runtime-dir <DIR>            XDG_RUNTIME_DIR exported to launched apps
    -h, --help                     Print this help text and exit
"
    );
}

fn parse_args() -> ShellArgs {
    for arg in env::args().skip(1) {
        if matches!(arg.as_str(), "-h" | "--help") {
            print_help();
            std::process::exit(0);
        }
    }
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

    let wl_display = env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".to_owned());
    for bin in candidates {
        let res = Command::new(&bin)
            .env("XDG_RUNTIME_DIR", &args.runtime_dir)
            .env("WAYLAND_DISPLAY", &wl_display)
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

fn capture_screenshot(bc: &mut BrokerClient, cc: &mut CompositorClient) -> Result<PathBuf, String> {
    let (cap_id, _, tok) = bc
        .request_capability(CapabilityScope::CaptureOutput, 120)
        .map_err(|e| format!("broker denied: {e:?}"))?;

    let mut cap_h = None;
    for _ in 0..30 {
        if let Ok(h) = cc.activate_capability(tok) {
            cap_h = Some(h);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let Some(cap_h) = cap_h else {
        let _ = bc.revoke_capability(cap_id);
        return Err("activate timeout".to_owned());
    };

    // Wait for compositor to composite capture_framebuffer with CaptureOutput active.
    thread::sleep(Duration::from_millis(40));
    let mut frame_res = cc.poll_capture(cap_h);
    if matches!(frame_res, Ok(None)) {
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(25));
            frame_res = cc.poll_capture(cap_h);
            if !matches!(frame_res, Ok(None)) {
                break;
            }
        }
    }
    // Immediately revoke ephemeral capture lease so the Indicator badge clears cleanly.
    let _ = bc.revoke_capability(cap_id);

    let frame = match frame_res {
        Ok(Some(f)) => f,
        Ok(None) => return Err("no frame".to_owned()),
        Err(e) => return Err(format!("poll: {e:?}")),
    };

    let map = frame
        .shm
        .map_read_only()
        .map_err(|e| format!("mmap capture shm failed: {e}"))?;
    let png = encode_argb8888_png(frame.width, frame.height, frame.stride, map.as_slice());

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let fname = format!("aether-screenshot-{ts}.png");

    let target_dir = env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| {
            let pics = PathBuf::from(&h).join("Pictures");
            if fs::create_dir_all(&pics).is_ok() {
                pics
            } else {
                PathBuf::from(h)
            }
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));

    let path = target_dir.join(fname);
    fs::write(&path, &png).map_err(|e| format!("write {} failed: {e}", path.display()))?;
    Ok(path)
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

    // Register scoped global WM hotkeys (Alt + key, Super + key, Shift+F fullscreen, Shift+Tab reverse, PrintScreen).
    let wm_keys = [
        KEY_TAB, KEY_ENTER, KEY_J, KEY_K, KEY_H, KEY_L, KEY_M, KEY_F, KEY_Q, KEY_P,
    ];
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
    for kc in [KEY_F, KEY_H, KEY_TAB] {
        for mods in [MOD_ALT | MOD_SHIFT, MOD_SUPER | MOD_SHIFT] {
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
    // Register workspace switching (Alt/Super + 1..9, Left/Right) and move-window (+Shift).
    let mut ws_keys: Vec<u32> = (KEY_1..=KEY_9).collect();
    ws_keys.push(KEY_LEFT);
    ws_keys.push(KEY_RIGHT);
    for kc in ws_keys {
        for mods in [
            MOD_ALT,
            MOD_SUPER,
            MOD_ALT | MOD_SHIFT,
            MOD_SUPER | MOD_SHIFT,
        ] {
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
    for prt_kc in [KEY_SYSRQ, KEY_PRINT] {
        if let Ok((_, _, tok)) = bc.request_capability(
            CapabilityScope::RegisterHotkey {
                keycode: prt_kc,
                modifiers: 0,
            },
            0,
        ) {
            hotkey_tokens.push(tok);
        }
    }
    // Register modifier-agnostic audio & media transport keys (work even while holding game keys).
    for media_kc in [
        KEY_MUTE,
        KEY_VOLUMEDOWN,
        KEY_VOLUMEUP,
        KEY_PAUSE,
        KEY_STOP,
        KEY_MICMUTE,
        KEY_PLAYPAUSE,
        KEY_PLAY,
        KEY_NEXTSONG,
        KEY_PREVIOUSSONG,
        KEY_STOPCD,
    ] {
        if let Ok((_, _, tok)) = bc.request_capability(
            CapabilityScope::RegisterHotkey {
                keycode: u32::from(media_kc),
                modifiers: MOD_ANY,
            },
            0,
        ) {
            hotkey_tokens.push(tok);
        }
    }

    thread::sleep(Duration::from_millis(15));
    let (_, out_w, out_h) = cc.hello(session_token).expect("shell hello");
    let mut activate_retry = |tok| -> Result<aether_wire::Handle, _> {
        let mut last_err = None;
        for _ in 0..25 {
            match cc.activate_capability(tok) {
                Ok(h) => return Ok(h),
                Err(e) => {
                    last_err = Some(e);
                    thread::sleep(Duration::from_millis(4));
                }
            }
        }
        Err(last_err.unwrap())
    };
    let surf_cap_h = activate_retry(bar_stratum.1).expect("activate bar cap");
    let lay_cap_h = activate_retry(lay_tok).expect("activate layout cap");
    let mut failed_hotkeys = 0usize;
    for tok in hotkey_tokens {
        if activate_retry(tok).is_err() {
            failed_hotkeys += 1;
        }
    }
    if failed_hotkeys > 0 {
        eprintln!("aether-shelld: warning: {failed_hotkeys} hotkey activations failed");
    }

    let (bar_handle, _bar_sid) = cc
        .create_surface(surf_cap_h, bar_stratum.0)
        .expect("create status bar");

    let mut tiler = MasterStackTiler::new(out_w, out_h);
    let bar_h = tiler.bar_height.max(1);
    let mut last_applied: HashMap<u64, Rect> = HashMap::new();
    let mut last_bar_state: Option<(usize, [usize; WORKSPACE_COUNT], String, bool)> = None;
    let mut status_notice: Option<(String, Instant)> = None;
    let mut held_vol_key: Option<(u32, Instant)> = None;

    const VOL_UP_KC: u32 = KEY_VOLUMEUP as u32;
    const VOL_DN_KC: u32 = KEY_VOLUMEDOWN as u32;
    const VOL_MUTE_KC: u32 = KEY_MUTE as u32;
    const MIC_MUTE_KC: u32 = KEY_MICMUTE as u32;
    const PLAY_PAUSE_KC: u32 = KEY_PLAYPAUSE as u32;
    const PLAY_KC: u32 = KEY_PLAY as u32;
    const PAUSE_KC: u32 = KEY_PAUSE as u32;
    const NEXT_SONG_KC: u32 = KEY_NEXTSONG as u32;
    const PREV_SONG_KC: u32 = KEY_PREVIOUSSONG as u32;
    const STOP_CD_KC: u32 = KEY_STOPCD as u32;
    const STOP_KC: u32 = KEY_STOP as u32;

    while !terminate.load(Ordering::Acquire) {
        let mut layout_dirty = false;
        while let Ok(Some(deliv)) = cc.poll_input() {
            if deliv.hotkey_cap_handle.is_none() {
                continue;
            }
            if let InputEvent::Key {
                keycode,
                pressed: false,
                ..
            } = deliv.event
            {
                if held_vol_key.is_some_and(|(kc, _)| kc == keycode) {
                    held_vol_key = None;
                }
                continue;
            }
            if let InputEvent::Key {
                keycode,
                modifiers,
                pressed: true,
            } = deliv.event
            {
                match keycode {
                    KEY_ENTER => launch_terminal(&args),
                    KEY_TAB => {
                        let next = if (modifiers & MOD_SHIFT) != 0 {
                            tiler.focus_prev()
                        } else {
                            tiler.focus_next()
                        };
                        if let Some(sid) = next {
                            let _ = cc.focus_surface(lay_cap_h, sid);
                            layout_dirty = true;
                        }
                    }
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
                        if (modifiers & MOD_SHIFT) != 0 {
                            let cur = cc.get_hdr_state().map(|(on, _)| on).unwrap_or(false);
                            let next = !cur;
                            if cc.set_hdr_enabled(lay_cap_h, next).is_ok() {
                                status_notice = Some((
                                    if next { "HDR ON" } else { "HDR OFF (SDR)" }.to_owned(),
                                    Instant::now() + Duration::from_secs(3),
                                ));
                            }
                        } else {
                            tiler.adjust_master_ratio(-5);
                            layout_dirty = true;
                        }
                    }
                    KEY_L => {
                        tiler.adjust_master_ratio(5);
                        layout_dirty = true;
                    }
                    KEY_M => {
                        if tiler.monocle || tiler.fullscreen {
                            if let Some(sid) = tiler.focus_next() {
                                let _ = cc.focus_surface(lay_cap_h, sid);
                            }
                        } else {
                            tiler.promote_focused_to_master();
                        }
                        layout_dirty = true;
                    }
                    KEY_F => {
                        if (modifiers & MOD_SHIFT) != 0 {
                            tiler.toggle_fullscreen();
                        } else {
                            tiler.toggle_monocle();
                        }
                        layout_dirty = true;
                    }
                    KEY_1..=KEY_9 => {
                        let target_ws = (keycode - KEY_1) as usize;
                        let next_focus = if (modifiers & MOD_SHIFT) != 0 {
                            tiler.move_focused_to_workspace(target_ws, false)
                        } else {
                            tiler.switch_workspace(target_ws)
                        };
                        let _ = cc.focus_surface(lay_cap_h, next_focus.unwrap_or(0));
                        layout_dirty = true;
                    }
                    KEY_LEFT | KEY_RIGHT => {
                        let delta = if keycode == KEY_LEFT { -1isize } else { 1isize };
                        let next_focus = if (modifiers & MOD_SHIFT) != 0 {
                            let target = ((tiler.active_workspace as isize + delta)
                                .rem_euclid(WORKSPACE_COUNT as isize))
                                as usize;
                            tiler.move_focused_to_workspace(target, true)
                        } else {
                            tiler.switch_workspace_relative(delta)
                        };
                        let _ = cc.focus_surface(lay_cap_h, next_focus.unwrap_or(0));
                        layout_dirty = true;
                    }
                    KEY_Q => {
                        if let Some(sid) = tiler.focused {
                            let _ = cc.close_surface(lay_cap_h, sid);
                            last_applied.remove(&sid);
                            layout_dirty = true;
                        }
                    }
                    KEY_SYSRQ | KEY_PRINT | KEY_P => match capture_screenshot(&mut bc, &mut cc) {
                        Ok(path) => {
                            eprintln!("aether-shelld: saved screenshot to {}", path.display());
                            let name = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("screenshot.png");
                            status_notice = Some((
                                format!("SAVED {name}"),
                                Instant::now() + Duration::from_secs(4),
                            ));
                        }
                        Err(e) => {
                            eprintln!("aether-shelld: screenshot failed: {e}");
                            let brief: String = e.chars().take(28).collect();
                            status_notice = Some((
                                format!("SHOT ERR: {brief}"),
                                Instant::now() + Duration::from_secs(4),
                            ));
                        }
                    },
                    VOL_UP_KC | VOL_DN_KC | VOL_MUTE_KC | MIC_MUTE_KC => {
                        let action = match keycode {
                            VOL_UP_KC => {
                                held_vol_key =
                                    Some((keycode, Instant::now() + Duration::from_millis(250)));
                                VolumeAction::Up(5)
                            }
                            VOL_DN_KC => {
                                held_vol_key =
                                    Some((keycode, Instant::now() + Duration::from_millis(250)));
                                VolumeAction::Down(5)
                            }
                            VOL_MUTE_KC => VolumeAction::ToggleMute,
                            _ => VolumeAction::ToggleMicMute,
                        };
                        let label = match apply_volume_action(action) {
                            Ok(s) => s,
                            Err(e) => e,
                        };
                        status_notice = Some((label, Instant::now() + Duration::from_secs(2)));
                    }
                    PLAY_PAUSE_KC | PLAY_KC | PAUSE_KC | NEXT_SONG_KC | PREV_SONG_KC
                    | STOP_CD_KC | STOP_KC => {
                        let cmd = match keycode {
                            PLAY_PAUSE_KC => MprisCommand::PlayPause,
                            PLAY_KC => MprisCommand::Play,
                            PAUSE_KC => MprisCommand::Pause,
                            NEXT_SONG_KC => MprisCommand::Next,
                            PREV_SONG_KC => MprisCommand::Previous,
                            _ => MprisCommand::Stop,
                        };
                        let label = match send_mpris_command(cmd) {
                            Ok(player) => format!("MEDIA {}: {}", cmd.label(), player),
                            Err(_) => format!("MEDIA {}: NO PLAYER", cmd.label()),
                        };
                        status_notice = Some((label, Instant::now() + Duration::from_secs(2)));
                    }
                    _ => {}
                }
            }
        }
        if let Some((kc, next_at)) = held_vol_key {
            let now = Instant::now();
            if now >= next_at {
                let action = if kc == VOL_UP_KC {
                    VolumeAction::Up(5)
                } else {
                    VolumeAction::Down(5)
                };
                let label = match apply_volume_action(action) {
                    Ok(s) => s,
                    Err(e) => e,
                };
                status_notice = Some((label, now + Duration::from_secs(2)));
                held_vol_key = Some((kc, now + Duration::from_millis(75)));
            }
        }

        if let Ok(surfaces) = cc.list_surfaces(lay_cap_h) {
            let prev_focused = tiler.focused;
            tiler.sync_windows(&surfaces);
            if tiler.focused != prev_focused {
                let _ = cc.focus_surface(lay_cap_h, tiler.focused.unwrap_or(0));
            }

            if status_notice
                .as_ref()
                .is_some_and(|(_, until)| Instant::now() >= *until)
            {
                status_notice = None;
            }
            let plan = tiler.compute_layout(&surfaces);
            let mode = if tiler.fullscreen {
                "FULL"
            } else if tiler.monocle {
                "MONO"
            } else {
                "TILE"
            };
            let pos_tag = match tiler.focused_position() {
                Some((i, n)) => format!("{i}/{n}"),
                None => "0/0".to_owned(),
            };
            let hdr_on = cc.get_hdr_state().map(|(on, _)| on).unwrap_or(false);
            let hdr_tag = if hdr_on { " | HDR" } else { "" };
            let bar_label = if let Some((ref msg, _)) = status_notice {
                format!("| W:{}{} | {} | {}", pos_tag, hdr_tag, mode, msg)
            } else if out_w >= 1200 {
                format!(
                    "| W:{}{} | {} {}% | ALT+1-9:WS  RET:TERM  TAB/J/K:FOC  H/L:SIZE  M:SWAP  F:MONO  SHFT+F:FULL  SHFT+H:HDR  Q:CLOSE  PRTSC:SHOT",
                    pos_tag,
                    hdr_tag,
                    mode,
                    tiler.master_ratio_pct
                )
            } else if out_w >= 640 {
                format!("| W:{}{} | {} {}%", pos_tag, hdr_tag, mode, tiler.master_ratio_pct)
            } else {
                format!("W:{}{} {}", pos_tag, hdr_tag, mode)
            };

            let ws_counts = tiler.workspace_window_counts();
            let bar_hidden = tiler.fullscreen;
            let cur_bar_state = (tiler.active_workspace, ws_counts, bar_label.clone(), bar_hidden);
            if last_bar_state.as_ref() != Some(&cur_bar_state) {
                let shm = ShmMemfd::create((out_w as usize) * (bar_h as usize) * 4)?;
                {
                    let mut map = shm.map_mut()?;
                    render_status_bar_with_workspaces(
                        out_w,
                        bar_h,
                        tiler.active_workspace,
                        &ws_counts,
                        &bar_label,
                        map.as_mut_slice(),
                    );
                }
                let bar_y = if bar_hidden { -(bar_h as i32) } else { 0 };
                let _ = cc.commit_surface(CommitParams {
                    surface_handle: bar_handle,
                    width: out_w,
                    height: bar_h,
                    stride: out_w * 4,
                    pos_x: 0,
                    pos_y: bar_y,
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
                last_bar_state = Some(cur_bar_state);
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
        thread::sleep(Duration::from_millis(25));
    }

    Ok(())
}
