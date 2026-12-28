#![forbid(unsafe_code)]

//! `aether-term`: Native Aether HiDPI PTY Terminal Emulator.
//!
//! Features:
//! - Direct Aether OCap connection (zero Wayland overhead).
//! - Real Linux PTY spawning `$SHELL` (`TERM=xterm-256color`, `COLORTERM=truecolor`).
//! - Automatic 4K HiDPI scaling (`scale = 3` on >=2560px displays, `2` on 1080p) plus
//!   runtime zoom (`Ctrl+=` zoom in, `Ctrl+-` zoom out, `Ctrl+0` reset).
//! - Dynamic tile resize tracking via `CompositorClient::get_surface_layout` + `TIOCSWINSZ`.

use std::env;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use aether_client::{BrokerClient, ClientError, CommitParams, CompositorClient};
use aether_input::MOD_CTRL;
use aether_term::font::{GLYPH_H, GLYPH_W};
use aether_term::{KeyboardLayout, PtyShell, TerminalGrid, evdev_key_to_ansi_layout};
use aether_wire::{
    CapabilityScope, ColorMeta, Epoll, ErrorCode, InputEvent, ProtectionFlags, Rect, ShmMemfd,
    Stratum, Transform2D, install_termination_handler,
};

const KEY_0: u32 = 11;
const KEY_MINUS: u32 = 12;
const KEY_EQUAL: u32 = 13;

fn default_scale(out_w: u32, out_h: u32) -> u32 {
    if out_w >= 2560 || out_h >= 1600 {
        3
    } else if out_w >= 1280 {
        2
    } else {
        1
    }
}

fn grid_dims_for(width: u32, height: u32, scale: u32, pad: u32) -> (usize, usize) {
    let cw = (GLYPH_W * scale).max(1);
    let ch = (GLYPH_H * scale).max(1);
    let cols = (width.saturating_sub(pad * 2) / cw).max(10) as usize;
    let rows = (height.saturating_sub(pad * 2) / ch).max(4) as usize;
    (cols, rows)
}

fn main() -> std::io::Result<()> {
    let terminate = install_termination_handler();
    let default_dir = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join("aether"))
        .unwrap_or_else(|| PathBuf::from("/tmp/aether-session"));

    let broker_sock = env::var_os("AETHER_BROKER_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_dir.join("broker.sock"));
    let comp_sock = env::var_os("AETHER_COMPOSITOR_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_dir.join("compositor.sock"));

    let mut bc = BrokerClient::connect(&broker_sock)?;
    let mut cc = CompositorClient::connect(&comp_sock)?;

    let (_, session_token) = bc
        .authenticate()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{e:?}")))?;
    let (_, _, surf_tok) = bc
        .request_capability(
            CapabilityScope::CreateSurface {
                max_stratum: Stratum::Normal,
            },
            0,
        )
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{e:?}")))?;

    let mut welcome = None;
    for _ in 0..40 {
        if let Ok(w) = cc.hello(session_token) {
            welcome = Some(w);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let (_, out_w, out_h) = welcome.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "compositor hello failed")
    })?;

    let mut cap_h = None;
    for _ in 0..40 {
        if let Ok(h) = cc.activate_capability(surf_tok) {
            cap_h = Some(h);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let surf_cap = cap_h.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "capability activation failed")
    })?;
    let (surf_h, _sid) = cc
        .create_surface(surf_cap, Stratum::Normal)
        .map_err(|e| std::io::Error::other(format!("{e:?}")))?;

    let kb_layout = KeyboardLayout::from_env();
    let base_scale = default_scale(out_w, out_h);
    let mut font_scale = base_scale;
    let pad = 6 * base_scale.min(2);
    let mut surf_w = out_w.saturating_sub(32).min(out_w).max(320);
    let mut surf_h_px = out_h.saturating_sub(80).min(out_h).max(200);
    let (init_cols, init_rows) = grid_dims_for(surf_w, surf_h_px, font_scale, pad);

    let mut grid = TerminalGrid::new(init_cols, init_rows);
    let mut pty = PtyShell::spawn(init_cols as u16, init_rows as u16)?;
    let mut epoll = Epoll::create()?;
    epoll.sync_fds(&[pty.as_fd()])?;

    let mut shm = ShmMemfd::create((surf_w as usize) * (surf_h_px as usize) * 4)?;
    let mut focused = true;
    let mut dirty = true;
    let mut last_layout_check = Instant::now() - Duration::from_secs(1);
    let mut read_buf = [0u8; 8192];

    while !terminate.load(Ordering::Acquire) {
        let _ = epoll.wait(8);

        // 1. Drain PTY output into VT100 grid.
        loop {
            match pty.read_output(&mut read_buf) {
                Ok(0) => break,
                Ok(n) => {
                    grid.feed(&read_buf[..n]);
                    dirty = true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        let replies = grid.take_replies();
        if !replies.is_empty() {
            let _ = pty.write_input(&replies);
        }
        if pty.child_exited() {
            break;
        }

        // 2. Poll Aether keyboard/pointer input.
        let mut scale_changed = false;
        while let Ok(Some(deliv)) = cc.poll_input() {
            if let InputEvent::Key {
                keycode,
                modifiers,
                pressed: true,
            } = deliv.event
            {
                if (modifiers & MOD_CTRL) != 0 {
                    match keycode {
                        KEY_EQUAL => {
                            font_scale = (font_scale + 1).min(5);
                            scale_changed = true;
                            continue;
                        }
                        KEY_MINUS => {
                            font_scale = font_scale.saturating_sub(1).max(1);
                            scale_changed = true;
                            continue;
                        }
                        KEY_0 => {
                            font_scale = base_scale;
                            scale_changed = true;
                            continue;
                        }
                        _ => {}
                    }
                }
                if let Some(seq) =
                    evdev_key_to_ansi_layout(keycode, modifiers, grid.app_cursor_keys, kb_layout)
                {
                    let _ = pty.write_input(&seq);
                }
            }
        }

        // 3. Query compositor layout override / focus state / close status.
        if scale_changed || last_layout_check.elapsed() >= Duration::from_millis(25) {
            last_layout_check = Instant::now();
            match cc.get_surface_layout(surf_h) {
                Ok((rect_opt, is_focused)) => {
                    if is_focused != focused {
                        focused = is_focused;
                        dirty = true;
                    }
                    let mut resized = scale_changed;
                    if let Some(r) = rect_opt {
                        if r.width >= 64
                            && r.height >= 64
                            && (r.width != surf_w || r.height != surf_h_px)
                        {
                            surf_w = r.width;
                            surf_h_px = r.height;
                            shm = ShmMemfd::create((surf_w as usize) * (surf_h_px as usize) * 4)?;
                            resized = true;
                        }
                    }
                    if resized {
                        let (cols, rows) = grid_dims_for(surf_w, surf_h_px, font_scale, pad);
                        grid.resize(cols, rows);
                        pty.resize(cols as u16, rows as u16);
                        dirty = true;
                    }
                }
                Err(ClientError::Denied {
                    code: ErrorCode::NotFound,
                    ..
                }) => {
                    // Window closed by WM (Alt+Q).
                    break;
                }
                Err(ClientError::Io(_)) => break,
                _ => {}
            }
        }

        // 4. Render & commit when dirty.
        if dirty {
            {
                let mut map = shm.map_mut()?;
                grid.render_argb8888(
                    map.as_mut_slice(),
                    surf_w,
                    surf_h_px,
                    font_scale,
                    pad,
                    focused,
                );
            }
            match cc.commit_surface(CommitParams {
                surface_handle: surf_h,
                width: surf_w,
                height: surf_h_px,
                stride: surf_w * 4,
                pos_x: 0,
                pos_y: 0,
                damage: Rect {
                    x: 0,
                    y: 0,
                    width: surf_w,
                    height: surf_h_px,
                },
                clip: None,
                transform: Transform2D::default(),
                color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                buffer: Some(&shm),
                acquire_fence: None,
                release_fence: None,
            }) {
                Ok(_) => dirty = false,
                Err(ClientError::Denied {
                    code: ErrorCode::NotFound,
                    ..
                })
                | Err(ClientError::Io(_)) => break,
                Err(_) => {}
            }
        }
    }

    let _ = cc.destroy_surface(surf_h);
    Ok(())
}
