#![forbid(unsafe_code)]

//! `aether-shelld`: Trusted Shell HiDPI status bar + Interactive Master-Stack/Monocle Tiling WM + Builtin Runner.
//!
//! Global capability-gated hotkeys (`Alt`, `Super`, or both via `--mod-key`):
//! - `Mod+R` / `Mod+Space`: open builtin application/command runner
//! - `Mod+Enter`: launch native `aether-term` (fallbacks: `$TERMINAL`, `foot`, `aether-demo-app`)
//! - `Mod+J` / `Mod+K` / `Mod+Tab`: cycle window focus
//! - `Mod+H` / `Mod+L`: shrink / grow master pane (5%)
//! - `Mod+M`: swap/promote focused window to master (or next in monocle)
//! - `Mod+F`: toggle monocle layout
//! - `Mod+Shift+F`: toggle true borderless fullscreen (hides top bar)
//! - `Mod+Shift+H`: toggle live KMS HDR10 output
//! - `Mod+Shift+L` / `XF86ScreenSaver`: lock session (`Stratum::SessionLock`, PAM `unix_chkpwd`)
//! - `Mod+1..9` / `Mod+Left/Right`: switch workspace (+Shift moves focused window)
//! - `Mod+Q`: close focused window
//! - `PrintScreen` / `Mod+P`: capture capability-gated PNG screenshot
//! - `VolumeUp/Down/Mute/MicMute`: PipeWire (`wpctl`) / PulseAudio (`pactl`) volume control
//! - `PlayPause/Next/Prev/Stop`: built-in D-Bus MPRIS2 media player control

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_client::{BrokerClient, CommitParams, CompositorClient};
use aether_input::{
    BTN_LEFT, KEY_BACKSPACE, KEY_MICMUTE, KEY_MUTE, KEY_NEXTSONG, KEY_PAUSE, KEY_PLAY,
    KEY_PLAYPAUSE, KEY_PREVIOUSSONG, KEY_SCREENLOCK, KEY_STOP, KEY_STOPCD, KEY_VOLUMEDOWN,
    KEY_VOLUMEUP, MOD_ALT, MOD_ANY, MOD_CTRL, MOD_SHIFT, MOD_SUPER,
};
use aether_shell::{
    LauncherState, LockScreenState, LogindLockMonitor, MasterStackTiler, MprisCommand, NotifEvent,
    NotificationQueue, NotificationServer, ToastStackLayout, VolumeAction, WORKSPACE_COUNT,
    apply_volume_action, compute_toast_layout, discover_entries, encode_argb8888_png,
    format_lock_clock_and_date, hit_test_launcher_row, hit_test_toast, launcher_geometry,
    query_volume_status, render_launcher, render_lock_screen, render_notifications,
    render_status_bar_full, resolve_current_username, send_mpris_command,
};
use aether_term::{KeyboardLayout, evdev_key_to_ansi_layout};
use aether_wire::{
    CapabilityScope, ColorMeta, Handle, InputEvent, ProtectionFlags, Rect, ShmMemfd, Stratum,
    Transform2D, install_termination_handler,
};

const KEY_ESC: u32 = 1;
const KEY_1: u32 = 2;
const KEY_9: u32 = 10;
const KEY_TAB: u32 = 15;
const KEY_Q: u32 = 16;
const KEY_W: u32 = 17;
const KEY_R: u32 = 19;
const KEY_U: u32 = 22;
const KEY_P: u32 = 25;
const KEY_ENTER: u32 = 28;
const KEY_F: u32 = 33;
const KEY_H: u32 = 35;
const KEY_J: u32 = 36;
const KEY_K: u32 = 37;
const KEY_L: u32 = 38;
const KEY_M: u32 = 50;
const KEY_SPACE: u32 = 57;
const KEY_KPENTER: u32 = 96;
const KEY_SYSRQ: u32 = 99;
const KEY_UP: u32 = 103;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_DOWN: u32 = 108;
const KEY_PRINT: u32 = 210;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModKeyMode {
    Both,
    Super,
    Alt,
}

impl ModKeyMode {
    fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "super" | "meta" | "logo" | "win" => Self::Super,
            "alt" => Self::Alt,
            _ => Self::Both,
        }
    }

    fn base_mods(self) -> &'static [u16] {
        match self {
            Self::Both => &[MOD_ALT, MOD_SUPER],
            Self::Super => &[MOD_SUPER],
            Self::Alt => &[MOD_ALT],
        }
    }

    fn shift_mods(self) -> &'static [u16] {
        match self {
            Self::Both => &[MOD_ALT | MOD_SHIFT, MOD_SUPER | MOD_SHIFT],
            Self::Super => &[MOD_SUPER | MOD_SHIFT],
            Self::Alt => &[MOD_ALT | MOD_SHIFT],
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::Super => "SUP",
            Self::Alt | Self::Both => "ALT",
        }
    }
}

struct ShellArgs {
    broker_sock: PathBuf,
    client_broker_sock: PathBuf,
    comp_sock: PathBuf,
    runtime_dir: PathBuf,
    mod_key: ModKeyMode,
}

fn print_help() {
    print!(
        "\
aether-shelld - Aether trusted shell status bar, tiling WM, and builtin app runner

USAGE:
    aether-shelld [OPTIONS]

OPTIONS:
    --broker-socket <PATH>         Privileged broker socket (default: /tmp/aether-trusted.sock)
    --client-broker-socket <PATH>  Standard client broker socket passed to launched apps
    --compositor-socket <PATH>     Compositor socket path (default: /tmp/aether-compositor.sock)
    --runtime-dir <DIR>            XDG_RUNTIME_DIR exported to launched apps
    --mod-key <both|super|alt>     WM hotkey modifier (default: $AETHER_MOD_KEY or both)
    --super-only                   Shorthand for --mod-key super (disables Alt WM hotkeys)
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
    let mut mod_key = env::var("AETHER_MOD_KEY")
        .map(|v| ModKeyMode::parse(&v))
        .unwrap_or(ModKeyMode::Both);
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
            "--mod-key" => {
                if let Some(v) = args.next() {
                    mod_key = ModKeyMode::parse(&v);
                }
            }
            "--super-only" => {
                mod_key = ModKeyMode::Super;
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
        mod_key,
    }
}

fn format_local_datetime() -> String {
    Command::new("date")
        .env("LC_TIME", "C")
        .arg("+%d %b %H:%M")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_ascii_uppercase())
        .unwrap_or_default()
}

fn launch_command(args: &ShellArgs, cmd: &str) -> Result<(), String> {
    let wl_display = env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".to_owned());
    Command::new("sh")
        .args(["-c", cmd])
        .stdin(Stdio::null())
        .env("XDG_RUNTIME_DIR", &args.runtime_dir)
        .env("WAYLAND_DISPLAY", &wl_display)
        .env("AETHER_BROKER_SOCKET", &args.client_broker_sock)
        .env("AETHER_COMPOSITOR_SOCKET", &args.comp_sock)
        .spawn()
        .map(|_| {
            eprintln!("aether-shelld: runner launched `{cmd}`");
        })
        .map_err(|e| format!("spawn failed: {e}"))
}

struct ActiveLockScreen {
    handle: Handle,
    surface_id: u64,
    state: LockScreenState,
    last_clock_refresh: Instant,
}

fn commit_lock_screen(
    cc: &mut CompositorClient,
    lock: &mut ActiveLockScreen,
    out_w: u32,
    out_h: u32,
    scale: u32,
) -> std::io::Result<()> {
    let shm = ShmMemfd::create((out_w as usize) * (out_h as usize) * 4)?;
    {
        let mut map = shm.map_mut()?;
        render_lock_screen(&lock.state, out_w, out_h, scale, map.as_mut_slice());
    }
    let _ = cc.commit_surface(CommitParams {
        surface_handle: lock.handle,
        width: out_w,
        height: out_h,
        stride: out_w * 4,
        pos_x: 0,
        pos_y: 0,
        damage: Rect {
            x: 0,
            y: 0,
            width: out_w,
            height: out_h,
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
    lock.state.dirty = false;
    Ok(())
}

struct ActiveLauncher {
    handle: Handle,
    surface_id: u64,
    width: u32,
    height: u32,
    pos_x: i32,
    pos_y: i32,
    state: LauncherState,
    dirty: bool,
    last_pointer_y: i32,
}

fn commit_launcher(
    cc: &mut CompositorClient,
    launcher: &mut ActiveLauncher,
    scale: u32,
) -> std::io::Result<()> {
    let shm = ShmMemfd::create((launcher.width as usize) * (launcher.height as usize) * 4)?;
    {
        let mut map = shm.map_mut()?;
        render_launcher(
            &launcher.state,
            launcher.width,
            launcher.height,
            scale,
            map.as_mut_slice(),
        );
    }
    let _ = cc.commit_surface(CommitParams {
        surface_handle: launcher.handle,
        width: launcher.width,
        height: launcher.height,
        stride: launcher.width * 4,
        pos_x: launcher.pos_x,
        pos_y: launcher.pos_y,
        damage: Rect {
            x: 0,
            y: 0,
            width: launcher.width,
            height: launcher.height,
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
    launcher.dirty = false;
    Ok(())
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
    let (max_stratum, bar_stratum, surf_cap_tok) = match bc.request_capability(
        CapabilityScope::CreateSurface {
            max_stratum: Stratum::SessionLock,
        },
        0,
    ) {
        Ok((_, _, tok)) => (Stratum::SessionLock, Stratum::Overlay, tok),
        Err(_) => match bc.request_capability(
            CapabilityScope::CreateSurface {
                max_stratum: Stratum::Overlay,
            },
            0,
        ) {
            Ok((_, _, tok)) => (Stratum::Overlay, Stratum::Overlay, tok),
            Err(_) => {
                let (_, _, tok) = bc
                    .request_capability(
                        CapabilityScope::CreateSurface {
                            max_stratum: Stratum::Floating,
                        },
                        0,
                    )
                    .expect("shell fallback surface cap");
                (Stratum::Floating, Stratum::Floating, tok)
            }
        },
    };
    let can_lock = max_stratum >= Stratum::SessionLock;
    let (_, _, lay_tok) = bc
        .request_capability(CapabilityScope::LayoutControl, 0)
        .expect("shell layout cap");

    // Register scoped global WM hotkeys using configured modifier mode (both, super-only, or alt-only).
    let wm_keys = [
        KEY_TAB, KEY_ENTER, KEY_R, KEY_SPACE, KEY_J, KEY_K, KEY_H, KEY_L, KEY_M, KEY_F, KEY_Q,
        KEY_P,
    ];
    let base_mods = args.mod_key.base_mods();
    let shift_mods = args.mod_key.shift_mods();
    let mut hotkey_tokens = Vec::new();
    for kc in wm_keys {
        for &mods in base_mods {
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
    for kc in [KEY_F, KEY_H, KEY_L, KEY_TAB] {
        for &mods in shift_mods {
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
    // Register workspace switching (Mod + 1..9, Left/Right) and move-window (+Shift).
    let mut ws_keys: Vec<u32> = (KEY_1..=KEY_9).collect();
    ws_keys.push(KEY_LEFT);
    ws_keys.push(KEY_RIGHT);
    for kc in ws_keys {
        for &mods in base_mods.iter().chain(shift_mods.iter()) {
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
        KEY_SCREENLOCK,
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
    let surf_cap_h = activate_retry(surf_cap_tok).expect("activate surface cap");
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
        .create_surface(surf_cap_h, bar_stratum)
        .expect("create status bar");

    let mut tiler = MasterStackTiler::new(out_w, out_h);
    let bar_h = tiler.bar_height.max(1);
    let kb_layout = KeyboardLayout::from_env();
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let mut last_applied: HashMap<u64, Rect> = HashMap::new();
    let mut last_bar_state: Option<(usize, [usize; WORKSPACE_COUNT], String, String, bool)> = None;
    let mut status_notice: Option<(String, Instant)> = None;
    let mut held_vol_key: Option<(u32, Instant)> = None;
    let mut launcher: Option<ActiveLauncher> = None;
    let mut lock_screen: Option<ActiveLockScreen> = None;
    let lock_username = resolve_current_username();
    let mut logind_monitor = if can_lock {
        LogindLockMonitor::connect()
    } else {
        None
    };
    let notif_server = match NotificationServer::start() {
        Ok(srv) => {
            eprintln!("aether-shelld: notifications service active (org.freedesktop.Notifications)");
            Some(srv)
        }
        Err(e) => {
            eprintln!("aether-shelld: notifications service unavailable ({e})");
            None
        }
    };
    let mut notif_queue = NotificationQueue::new();
    let mut toast_surface: Option<(Handle, u64, ToastStackLayout, i32)> = None;
    let mut cached_vol = query_volume_status();
    let mut cached_clock = format_local_datetime();
    let mut last_vol_poll = Instant::now();
    let mut last_clock_poll = Instant::now();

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
    const SCREENLOCK_KC: u32 = KEY_SCREENLOCK as u32;
    const BS_KC: u32 = KEY_BACKSPACE as u32;

    while !terminate.load(Ordering::Acquire) {
        let mut layout_dirty = false;
        let mut trigger_lock = false;
        if let Some(ref mut mon) = logind_monitor {
            if mon.poll_lock_requested() {
                trigger_lock = true;
            }
        }
        while let Ok(Some(deliv)) = cc.poll_input() {
            if let Some(ref mut lock) = lock_screen {
                if deliv.target_surface_id == lock.surface_id {
                    if let InputEvent::Key {
                        keycode,
                        modifiers,
                        pressed: true,
                    } = deliv.event
                    {
                        match keycode {
                            KEY_ENTER | KEY_KPENTER => lock.state.submit(),
                            KEY_ESC => lock.state.clear_password(),
                            BS_KC => lock.state.pop_char(),
                            KEY_U | KEY_W if (modifiers & MOD_CTRL) != 0 => {
                                lock.state.clear_password();
                            }
                            _ => {
                                if (modifiers & (MOD_CTRL | MOD_ALT | MOD_SUPER)) == 0 {
                                    if let Some(bytes) = evdev_key_to_ansi_layout(
                                        keycode, modifiers, false, kb_layout,
                                    ) {
                                        if let Ok(text) = std::str::from_utf8(&bytes) {
                                            if !text.starts_with('\x1b') {
                                                lock.state.push_str(text);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
            if deliv.hotkey_cap_handle.is_none() {
                // Click on a visible notification toast card dismisses it immediately.
                if let Some((_, toast_sid, ref layout, ref mut last_ty)) = toast_surface {
                    if deliv.target_surface_id == toast_sid {
                        match deliv.event {
                            InputEvent::PointerMove { y, .. } => {
                                *last_ty = y;
                            }
                            InputEvent::PointerButton {
                                button,
                                pressed: true,
                            } if button == u32::from(BTN_LEFT) => {
                                if let Some(idx) = hit_test_toast(layout, *last_ty) {
                                    if let Some(id) = notif_queue.dismiss_index(idx) {
                                        if let Some(ref srv) = notif_server {
                                            srv.notify_closed(id, 2);
                                        }
                                        if launcher.is_none() {
                                            let _ = cc.focus_surface(
                                                lay_cap_h,
                                                tiler.focused.unwrap_or(0),
                                            );
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                }
                // Direct input delivered to the active builtin launcher overlay.
                let mut close_launcher = false;
                let mut run_cmd: Option<(String, String)> = None;
                if let Some(ref mut l) = launcher {
                    if deliv.target_surface_id == l.surface_id {
                        match deliv.event {
                            InputEvent::Key {
                                keycode,
                                modifiers,
                                pressed: true,
                            } => match keycode {
                                KEY_ESC => close_launcher = true,
                                KEY_ENTER | KEY_KPENTER => {
                                    run_cmd = l.state.resolve_command();
                                    close_launcher = true;
                                }
                                KEY_UP => {
                                    l.state.move_up();
                                    l.dirty = true;
                                }
                                KEY_DOWN => {
                                    l.state.move_down();
                                    l.dirty = true;
                                }
                                KEY_TAB => {
                                    if (modifiers & MOD_SHIFT) != 0 {
                                        l.state.move_up();
                                    } else {
                                        l.state.move_down();
                                    }
                                    l.dirty = true;
                                }
                                BS_KC => {
                                    l.state.backspace();
                                    l.dirty = true;
                                }
                                KEY_U if (modifiers & MOD_CTRL) != 0 => {
                                    l.state.clear();
                                    l.dirty = true;
                                }
                                _ => {
                                    if (modifiers & (MOD_CTRL | MOD_ALT | MOD_SUPER)) == 0 {
                                        if let Some(bytes) = evdev_key_to_ansi_layout(
                                            keycode, modifiers, false, kb_layout,
                                        ) {
                                            if let Ok(text) = std::str::from_utf8(&bytes) {
                                                if !text.starts_with('\x1b') {
                                                    for ch in text.chars() {
                                                        if !ch.is_control() {
                                                            l.state.push_char(ch);
                                                            l.dirty = true;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            },
                            InputEvent::PointerMove { y, .. } => {
                                l.last_pointer_y = y;
                                if let Some(row) = hit_test_launcher_row(y, tiler.scale) {
                                    if l.state.select_visible_row(row) {
                                        l.dirty = true;
                                    }
                                }
                            }
                            InputEvent::PointerButton {
                                button,
                                pressed: true,
                            } if button == u32::from(BTN_LEFT) => {
                                if let Some(row) =
                                    hit_test_launcher_row(l.last_pointer_y, tiler.scale)
                                {
                                    if l.state.select_visible_row(row) {
                                        run_cmd = l.state.resolve_command();
                                        close_launcher = true;
                                    }
                                }
                            }
                            InputEvent::PointerAxis { vertical, .. } => {
                                if vertical > 0 {
                                    l.state.move_down();
                                    l.dirty = true;
                                } else if vertical < 0 {
                                    l.state.move_up();
                                    l.dirty = true;
                                }
                            }
                            _ => {}
                        }
                    } else if matches!(
                        deliv.event,
                        InputEvent::PointerButton { pressed: true, .. }
                    ) {
                        close_launcher = true;
                    }
                }
                if close_launcher {
                    if let Some(l) = launcher.take() {
                        let _ = cc.destroy_surface(l.handle);
                        let _ = cc.focus_surface(lay_cap_h, tiler.focused.unwrap_or(0));
                    }
                    if let Some((name, cmd)) = run_cmd {
                        match launch_command(&args, &cmd) {
                            Ok(()) => {
                                status_notice = Some((
                                    format!("RUN {}", name.to_ascii_uppercase()),
                                    Instant::now() + Duration::from_secs(2),
                                ));
                            }
                            Err(e) => {
                                status_notice = Some((
                                    format!("RUN ERR: {e}"),
                                    Instant::now() + Duration::from_secs(3),
                                ));
                            }
                        }
                    }
                }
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
                if matches!(
                    keycode,
                    KEY_ENTER
                        | KEY_TAB
                        | KEY_J
                        | KEY_K
                        | KEY_F
                        | KEY_Q
                        | KEY_1..=KEY_9
                        | KEY_LEFT
                        | KEY_RIGHT
                ) {
                    if let Some(l) = launcher.take() {
                        let _ = cc.destroy_surface(l.handle);
                    }
                }
                match keycode {
                    KEY_R | KEY_SPACE => {
                        if let Some(l) = launcher.take() {
                            let _ = cc.destroy_surface(l.handle);
                            let _ = cc.focus_surface(lay_cap_h, tiler.focused.unwrap_or(0));
                        } else if let Ok((lh, lsid)) = cc.create_surface(surf_cap_h, bar_stratum)
                        {
                            let entries = discover_entries(exe_dir.as_deref());
                            let (lw, lh_px, lx, ly) =
                                launcher_geometry(out_w, out_h, tiler.scale);
                            let mut active = ActiveLauncher {
                                handle: lh,
                                surface_id: lsid,
                                width: lw,
                                height: lh_px,
                                pos_x: lx,
                                pos_y: ly,
                                state: LauncherState::new(entries),
                                dirty: true,
                                last_pointer_y: -1,
                            };
                            let _ = commit_launcher(&mut cc, &mut active, tiler.scale);
                            let _ = cc.focus_surface(lay_cap_h, lsid);
                            launcher = Some(active);
                        }
                    }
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
                        if (modifiers & MOD_SHIFT) != 0 {
                            trigger_lock = true;
                        } else {
                            tiler.adjust_master_ratio(5);
                            layout_dirty = true;
                        }
                    }
                    SCREENLOCK_KC => {
                        trigger_lock = true;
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
                        match apply_volume_action(action) {
                            Ok(s) => {
                                if keycode == MIC_MUTE_KC {
                                    status_notice =
                                        Some((s, Instant::now() + Duration::from_secs(2)));
                                } else {
                                    cached_vol = Some(s);
                                    last_vol_poll = Instant::now();
                                }
                            }
                            Err(e) => {
                                status_notice = Some((e, Instant::now() + Duration::from_secs(2)));
                            }
                        }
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
                match apply_volume_action(action) {
                    Ok(s) => {
                        cached_vol = Some(s);
                        last_vol_poll = now;
                    }
                    Err(e) => {
                        status_notice = Some((e, now + Duration::from_secs(2)));
                    }
                }
                held_vol_key = Some((kc, now + Duration::from_millis(75)));
            }
        }

        if trigger_lock && lock_screen.is_none() {
            if can_lock {
                if let Some(l) = launcher.take() {
                    let _ = cc.destroy_surface(l.handle);
                }
                if let Some((th, _, _, _)) = toast_surface.take() {
                    let _ = cc.destroy_surface(th);
                }
                held_vol_key = None;
                if let Ok((lh, lsid)) = cc.create_surface(surf_cap_h, Stratum::SessionLock) {
                    let (hm, date) = format_lock_clock_and_date();
                    let mut active = ActiveLockScreen {
                        handle: lh,
                        surface_id: lsid,
                        state: LockScreenState::new(lock_username.clone(), hm, date),
                        last_clock_refresh: Instant::now(),
                    };
                    let _ = commit_lock_screen(&mut cc, &mut active, out_w, out_h, tiler.scale);
                    lock_screen = Some(active);
                    eprintln!("aether-shelld: session locked ({lock_username})");
                }
            } else {
                status_notice = Some((
                    "LOCK UNAVAILABLE".to_owned(),
                    Instant::now() + Duration::from_secs(3),
                ));
            }
        }

        if let Some(ref mut lock) = lock_screen {
            let now_lock = Instant::now();
            if lock.state.poll(now_lock) == Some(true) {
                let unlocked = lock_screen.take().unwrap();
                let _ = cc.destroy_surface(unlocked.handle);
                let _ = cc.focus_surface(lay_cap_h, tiler.focused.unwrap_or(0));
                notif_queue.dirty = true;
                eprintln!("aether-shelld: session unlocked ({lock_username})");
            } else {
                if lock.last_clock_refresh.elapsed() >= Duration::from_secs(5) {
                    let (hm, date) = format_lock_clock_and_date();
                    lock.state.update_clock(hm, date);
                    lock.last_clock_refresh = now_lock;
                }
                if lock.state.dirty {
                    let _ = commit_lock_screen(&mut cc, lock, out_w, out_h, tiler.scale);
                }
            }
        }

        if let Some(ref mut l) = launcher {
            if l.dirty {
                let _ = commit_launcher(&mut cc, l, tiler.scale);
            }
        }

        // Poll org.freedesktop.Notifications D-Bus events, expire old toasts, and update overlay.
        let now_notif = Instant::now();
        notif_queue.set_fullscreen(tiler.fullscreen || lock_screen.is_some(), now_notif);
        if let Some(ref srv) = notif_server {
            for ev in srv.poll_events() {
                match ev {
                    NotifEvent::Show(n) => {
                        notif_queue.push(n, tiler.fullscreen || lock_screen.is_some(), now_notif)
                    }
                    NotifEvent::Close(id) => {
                        notif_queue.close_by_id(id);
                    }
                }
            }
            for expired_id in notif_queue.expire(now_notif) {
                srv.notify_closed(expired_id, 1);
            }
        }
        if lock_screen.is_none() && notif_queue.dirty {
            notif_queue.dirty = false;
            if let Some(layout) =
                compute_toast_layout(notif_queue.visible(), out_w, out_h, bar_h, tiler.scale)
            {
                let created = if let Some((h, sid, ref mut prev_lay, _)) = toast_surface {
                    *prev_lay = layout.clone();
                    Some((h, sid))
                } else if let Ok((h, sid)) = cc.create_surface(surf_cap_h, bar_stratum) {
                    toast_surface = Some((h, sid, layout.clone(), -1));
                    Some((h, sid))
                } else {
                    None
                };
                if let Some((th, _)) = created {
                    if let Ok(shm) =
                        ShmMemfd::create((layout.width as usize) * (layout.height as usize) * 4)
                    {
                        if let Ok(mut map) = shm.map_mut() {
                            render_notifications(
                                notif_queue.visible(),
                                &layout,
                                tiler.scale,
                                map.as_mut_slice(),
                            );
                        }
                        let _ = cc.commit_surface(CommitParams {
                            surface_handle: th,
                            width: layout.width,
                            height: layout.height,
                            stride: layout.width * 4,
                            pos_x: layout.pos_x,
                            pos_y: layout.pos_y,
                            damage: Rect {
                                x: 0,
                                y: 0,
                                width: layout.width,
                                height: layout.height,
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
                    }
                }
            } else if let Some((th, _, _, _)) = toast_surface.take() {
                let _ = cc.destroy_surface(th);
            }
        }

        if last_vol_poll.elapsed() >= Duration::from_secs(2) {
            cached_vol = query_volume_status();
            last_vol_poll = Instant::now();
        }
        if last_clock_poll.elapsed() >= Duration::from_secs(5) {
            cached_clock = format_local_datetime();
            last_clock_poll = Instant::now();
        }

        if let Ok(surfaces) = cc.list_surfaces(lay_cap_h) {
            let prev_focused = tiler.focused;
            tiler.sync_windows(&surfaces);
            if launcher.is_none() && lock_screen.is_none() && tiler.focused != prev_focused {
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
            let mod_tag = args.mod_key.short_label();
            let bar_label = if let Some((ref msg, _)) = status_notice {
                format!("| W:{}{} | {} | {}", pos_tag, hdr_tag, mode, msg)
            } else if out_w >= 1200 {
                format!(
                    "| W:{}{} | {} {}% | {}+R:RUN  RET:TERM  1-9:WS  TAB/J/K:FOC  H/L:SIZE  M:SWAP  F:MONO  SHFT+F:FULL  SHFT+H:HDR  Q:CLOSE",
                    pos_tag,
                    hdr_tag,
                    mode,
                    tiler.master_ratio_pct,
                    mod_tag
                )
            } else if out_w >= 640 {
                format!("| W:{}{} | {} {}%", pos_tag, hdr_tag, mode, tiler.master_ratio_pct)
            } else {
                format!("W:{}{} {}", pos_tag, hdr_tag, mode)
            };
            let right_label = match (&cached_vol, cached_clock.is_empty()) {
                (Some(v), false) => format!("{v} | {cached_clock}"),
                (Some(v), true) => v.clone(),
                (None, false) => cached_clock.clone(),
                (None, true) => String::new(),
            };

            let ws_counts = tiler.workspace_window_counts();
            let bar_hidden = tiler.fullscreen;
            let cur_bar_state = (
                tiler.active_workspace,
                ws_counts,
                bar_label.clone(),
                right_label.clone(),
                bar_hidden,
            );
            if last_bar_state.as_ref() != Some(&cur_bar_state) {
                let shm = ShmMemfd::create((out_w as usize) * (bar_h as usize) * 4)?;
                {
                    let mut map = shm.map_mut()?;
                    render_status_bar_full(
                        out_w,
                        bar_h,
                        tiler.active_workspace,
                        &ws_counts,
                        &bar_label,
                        &right_label,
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
        thread::sleep(Duration::from_millis(10));
    }

    Ok(())
}
