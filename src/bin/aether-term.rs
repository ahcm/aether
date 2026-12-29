#![forbid(unsafe_code)]

//! `aether-term`: Native Aether HiDPI PTY Terminal Emulator.
//!
//! Features:
//! - Direct Aether OCap connection (zero Wayland overhead).
//! - Real Linux PTY spawning `$SHELL` (`TERM=xterm-256color`, `COLORTERM=truecolor`).
//! - Dynamic FreeType2 TrueType/OpenType font rendering (`--font <name|path|bitmap>`,
//!   `--font-size <px>`, `--list-fonts`, or `AETHER_TERM_FONT` / `AETHER_TERM_FONT_SIZE`),
//!   runtime font cycling (`Ctrl+Shift+F` / `Ctrl+Shift+B`), and smooth HiDPI zoom
//!   (`Ctrl++`/`Ctrl+=`, `Ctrl+-`, `Ctrl+0`, numpad & German layout aware).
//! - Mouse drag selection + double-click word selection, `Ctrl+Shift+C`/`Ctrl+Shift+V` &
//!   middle-click paste via Aether capability-gated clipboard, and mouse wheel scrollback.
//! - Dynamic tile resize tracking via `CompositorClient::get_surface_layout` + `TIOCSWINSZ`.

use std::env;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use aether_client::{BrokerClient, ClientError, CommitParams, CompositorClient};
use aether_input::{MOD_CTRL, MOD_SHIFT};
use aether_term::{
    FontRenderer, KeyboardLayout, PtyShell, TerminalGrid, discover_monospace_fonts,
    evdev_key_to_ansi_layout,
};
use aether_wire::{
    BufferFormatMeta, CapabilityScope, ColorMeta, Epoll, ErrorCode, InputEvent, ProtectionFlags,
    Rect, ShmMemfd, Stratum, Transform2D, install_termination_handler,
};

const KEY_0: u32 = 11;
const KEY_MINUS: u32 = 12;
const KEY_EQUAL: u32 = 13;
const KEY_RIGHTBRACE: u32 = 27; // '+' on German QWERTZ
const KEY_F: u32 = 33;
const KEY_C: u32 = 46;
const KEY_V: u32 = 47;
const KEY_B: u32 = 48;
const KEY_SLASH: u32 = 53; // '-' on German QWERTZ
const KEY_KPMINUS: u32 = 74;
const KEY_KPPLUS: u32 = 78;
const KEY_KP0: u32 = 82;
const KEY_PAGEUP: u32 = 104;
const KEY_PAGEDOWN: u32 = 109;
const BTN_LEFT: u32 = 0x110;
const BTN_MIDDLE: u32 = 0x112;
const REPEAT_DELAY: Duration = Duration::from_millis(400);
const REPEAT_INTERVAL: Duration = Duration::from_millis(40);

fn is_modifier_keycode(kc: u32) -> bool {
    matches!(kc, 29 | 42 | 54 | 56 | 58 | 97 | 100 | 125 | 126)
}

fn pixel_to_cell(
    x: i32,
    y: i32,
    cell_w: u32,
    cell_h: u32,
    pad: u32,
    cols: usize,
    rows: usize,
) -> (usize, usize) {
    let cw = cell_w.max(1) as i32;
    let ch = cell_h.max(1) as i32;
    let col = ((x - pad as i32).max(0) / cw) as usize;
    let row = ((y - pad as i32).max(0) / ch) as usize;
    (col.min(cols.saturating_sub(1)), row.min(rows.saturating_sub(1)))
}

fn default_font_size(out_w: u32, out_h: u32) -> u32 {
    if out_w >= 2560 || out_h >= 1600 {
        28
    } else if out_w >= 1600 {
        20
    } else if out_w >= 1280 {
        16
    } else {
        14
    }
}

fn grid_dims_for(width: u32, height: u32, cell_w: u32, cell_h: u32, pad: u32) -> (usize, usize) {
    let cw = cell_w.max(1);
    let ch = cell_h.max(1);
    let cols = (width.saturating_sub(pad * 2) / cw).max(10) as usize;
    let rows = (height.saturating_sub(pad * 2) / ch).max(4) as usize;
    (cols, rows)
}

struct TermArgs {
    font_spec: String,
    font_size: Option<u32>,
    list_fonts: bool,
}

fn print_help() {
    print!(
        "\
aether-term - Native Aether HiDPI PTY terminal emulator

USAGE:
    aether-term [OPTIONS]

OPTIONS:
    -f, --font <SPEC>         Font family name, TTF/OTF path, or 'bitmap' (env: AETHER_TERM_FONT)
    -s, --font-size <PX>      Font size in pixels (env: AETHER_TERM_FONT_SIZE; default: auto)
    --list-fonts              List discovered system monospace fonts and exit
    -h, --help                Print this help text and exit

SHORTCUTS:
    Ctrl++ / Ctrl+- / Ctrl+0  Zoom font in / out / reset
    Ctrl+Shift+F / B          Cycle system monospace fonts forward / backward
    Ctrl+Shift+C / V          Copy selection / paste clipboard
    Middle click              Paste selection
    Shift+PgUp / PgDn / Wheel Scrollback history
"
    );
}

fn parse_term_args() -> TermArgs {
    for arg in env::args().skip(1) {
        if matches!(arg.as_str(), "-h" | "--help") {
            print_help();
            std::process::exit(0);
        }
    }
    let mut font_spec = env::var("AETHER_TERM_FONT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "monospace".to_owned());
    let mut font_size = env::var("AETHER_TERM_FONT_SIZE")
        .ok()
        .and_then(|s| s.parse::<u32>().ok());
    let mut list_fonts = false;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--font" | "-f" => {
                if let Some(v) = args.next() {
                    font_spec = v;
                }
            }
            "--font-size" | "-s" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u32>().ok()) {
                    font_size = Some(v);
                }
            }
            "--list-fonts" => list_fonts = true,
            _ => {}
        }
    }
    TermArgs {
        font_spec,
        font_size,
        list_fonts,
    }
}

fn main() -> std::io::Result<()> {
    let term_args = parse_term_args();
    if term_args.list_fonts {
        for family in discover_monospace_fonts() {
            println!("{family}");
        }
        return Ok(());
    }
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
    let clip_read_tok = bc
        .request_capability(CapabilityScope::ClipboardRead, 0)
        .ok()
        .map(|(_, _, t)| t);
    let clip_write_tok = bc
        .request_capability(CapabilityScope::ClipboardWrite, 0)
        .ok()
        .map(|(_, _, t)| t);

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

    let mut activate_retry = |tok| {
        for _ in 0..40 {
            if let Ok(h) = cc.activate_capability(tok) {
                return Some(h);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    };
    let surf_cap = activate_retry(surf_tok).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "capability activation failed")
    })?;
    let clip_read_h = clip_read_tok.and_then(&mut activate_retry);
    let clip_write_h = clip_write_tok.and_then(&mut activate_retry);
    let (surf_h, _sid) = cc
        .create_surface(surf_cap, Stratum::Normal)
        .map_err(|e| std::io::Error::other(format!("{e:?}")))?;

    let kb_layout = KeyboardLayout::from_env();
    let is_de_layout = matches!(kb_layout, KeyboardLayout::DeNodeadkeys);
    let base_font_size = term_args
        .font_size
        .unwrap_or_else(|| default_font_size(out_w, out_h));
    let mut font = FontRenderer::open(&term_args.font_spec, base_font_size);
    let available_fonts = discover_monospace_fonts();
    let mut font_cycle_idx = available_fonts
        .iter()
        .position(|f| f.eq_ignore_ascii_case(font.name()))
        .unwrap_or(0);
    let pad = if out_w >= 2560 || out_h >= 1600 { 12 } else { 8 };
    let mut surf_w = out_w.saturating_sub(32).min(out_w).max(320);
    let mut surf_h_px = out_h.saturating_sub(80).min(out_h).max(200);
    let (cw, ch) = font.cell_size();
    let (init_cols, init_rows) = grid_dims_for(surf_w, surf_h_px, cw, ch, pad);
    eprintln!(
        "aether-term: font='{}' size={}px cell={}x{} ({})",
        font.name(),
        font.pixel_size(),
        cw,
        ch,
        if font.is_freetype() { "freetype" } else { "bitmap" }
    );

    let mut grid = TerminalGrid::new(init_cols, init_rows);
    let mut pty = PtyShell::spawn(init_cols as u16, init_rows as u16)?;
    let mut epoll = Epoll::create()?;
    epoll.sync_fds(&[pty.as_fd()])?;

    let mut shm = ShmMemfd::create((surf_w as usize) * (surf_h_px as usize) * 4)?;
    let mut focused = true;
    let mut dirty = true;
    let mut last_layout_check = Instant::now() - Duration::from_secs(1);
    let mut read_buf = [0u8; 8192];
    let mut pointer_px: (i32, i32) = (0, 0);
    let mut selecting = false;
    let mut sel_anchor: (usize, usize) = (0, 0);
    let mut sel_dragged = false;
    let mut last_click: Option<(Instant, (usize, usize))> = None;
    let mut local_clipboard = String::new();
    let mut held_key: Option<(u32, u16, Instant)> = None;

    while !terminate.load(Ordering::Acquire) {
        let wait_ms = match held_key {
            Some((_, _, next_at)) => next_at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 8) as i32,
            None => 8,
        };
        let _ = epoll.wait(wait_ms);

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
            match deliv.event {
                InputEvent::PointerMove { x, y } => {
                    pointer_px = (x, y);
                    if selecting {
                        let (cw, ch) = font.cell_size();
                        let cell = pixel_to_cell(x, y, cw, ch, pad, grid.cols, grid.rows);
                        if cell != sel_anchor {
                            sel_dragged = true;
                        }
                        grid.set_selection(sel_anchor, cell);
                        dirty = true;
                    }
                }
                InputEvent::PointerButton { button, pressed } => match (button, pressed) {
                    (BTN_LEFT, true) => {
                        let (cw, ch) = font.cell_size();
                        let cell = pixel_to_cell(
                            pointer_px.0,
                            pointer_px.1,
                            cw,
                            ch,
                            pad,
                            grid.cols,
                            grid.rows,
                        );
                        let now = Instant::now();
                        let is_double = last_click.is_some_and(|(t, c)| {
                            c == cell && now.duration_since(t) <= Duration::from_millis(400)
                        });
                        last_click = Some((now, cell));
                        if is_double {
                            selecting = false;
                            sel_dragged = false;
                            grid.select_word_at(cell.0, cell.1);
                            if let Some(text) = grid.selected_text() {
                                local_clipboard = text.clone();
                                if let Some(cw_h) = clip_write_h {
                                    let _ = cc.set_clipboard(
                                        cw_h,
                                        "text/plain;charset=utf-8".to_owned(),
                                        text.into_bytes(),
                                    );
                                }
                            }
                            dirty = true;
                        } else {
                            selecting = true;
                            sel_anchor = cell;
                            sel_dragged = false;
                            grid.clear_selection();
                            dirty = true;
                        }
                    }
                    (BTN_LEFT, false) => {
                        if selecting {
                            selecting = false;
                            if sel_dragged {
                                if let Some(text) = grid.selected_text() {
                                    local_clipboard = text.clone();
                                    if let Some(cw_h) = clip_write_h {
                                        let _ = cc.set_clipboard(
                                            cw_h,
                                            "text/plain;charset=utf-8".to_owned(),
                                            text.into_bytes(),
                                        );
                                    }
                                }
                            } else {
                                grid.clear_selection();
                                dirty = true;
                            }
                        }
                    }
                    (BTN_MIDDLE, true) => {
                        let pasted = clip_read_h
                            .and_then(|cr_h| cc.get_clipboard(cr_h).ok().flatten())
                            .map(|(_, data)| data)
                            .filter(|d| !d.is_empty())
                            .unwrap_or_else(|| local_clipboard.as_bytes().to_vec());
                        if !pasted.is_empty() {
                            grid.reset_scroll();
                            let _ = pty.write_input(&pasted);
                            dirty = true;
                        }
                    }
                    _ => {}
                },
                InputEvent::PointerAxis { vertical, .. } => {
                    if vertical != 0 {
                        let notches = if vertical.abs() >= 120 {
                            vertical / 120
                        } else {
                            vertical.signum()
                        };
                        if grid.is_alt_screen() {
                            let seq: &[u8] = if notches < 0 { b"\x1b[A" } else { b"\x1b[B" };
                            for _ in 0..notches.unsigned_abs().min(6) * 3 {
                                let _ = pty.write_input(seq);
                            }
                        } else {
                            // Wayland vertical < 0 = scroll up into history.
                            grid.scroll_view(-notches * 3);
                            dirty = true;
                        }
                    }
                }
                InputEvent::Key {
                    keycode,
                    modifiers: _,
                    pressed: false,
                } => {
                    if held_key.is_some_and(|(kc, _, _)| kc == keycode) {
                        held_key = None;
                    }
                }
                InputEvent::Key {
                    keycode,
                    modifiers,
                    pressed: true,
                } => {
                    if (modifiers & MOD_CTRL) != 0 && (modifiers & MOD_SHIFT) != 0 {
                        match keycode {
                            KEY_C => {
                                held_key = None;
                                if let Some(text) = grid.selected_text() {
                                    local_clipboard = text.clone();
                                    if let Some(cw_h) = clip_write_h {
                                        let _ = cc.set_clipboard(
                                            cw_h,
                                            "text/plain;charset=utf-8".to_owned(),
                                            text.into_bytes(),
                                        );
                                    }
                                }
                                continue;
                            }
                            KEY_V => {
                                held_key = None;
                                let pasted = clip_read_h
                                    .and_then(|cr_h| cc.get_clipboard(cr_h).ok().flatten())
                                    .map(|(_, data)| data)
                                    .filter(|d| !d.is_empty())
                                    .unwrap_or_else(|| local_clipboard.as_bytes().to_vec());
                                if !pasted.is_empty() {
                                    grid.reset_scroll();
                                    let _ = pty.write_input(&pasted);
                                    dirty = true;
                                }
                                continue;
                            }
                            KEY_F | KEY_B => {
                                held_key = None;
                                if !available_fonts.is_empty() {
                                    font_cycle_idx = if keycode == KEY_F {
                                        (font_cycle_idx + 1) % available_fonts.len()
                                    } else {
                                        (font_cycle_idx + available_fonts.len() - 1)
                                            % available_fonts.len()
                                    };
                                    let spec = &available_fonts[font_cycle_idx];
                                    font.switch_font(spec);
                                    let (cw, ch) = font.cell_size();
                                    eprintln!(
                                        "aether-term: font='{}' size={}px cell={}x{}",
                                        font.name(),
                                        font.pixel_size(),
                                        cw,
                                        ch
                                    );
                                    scale_changed = true;
                                    dirty = true;
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if !is_modifier_keycode(keycode) {
                        held_key = Some((keycode, modifiers, Instant::now() + REPEAT_DELAY));
                    }
                    if (modifiers & MOD_CTRL) != 0 {
                        let is_zoom_in = keycode == KEY_EQUAL
                            || keycode == KEY_KPPLUS
                            || (is_de_layout && keycode == KEY_RIGHTBRACE);
                        let is_zoom_out = keycode == KEY_MINUS
                            || keycode == KEY_KPMINUS
                            || (is_de_layout && keycode == KEY_SLASH);
                        let is_zoom_reset = keycode == KEY_0 || keycode == KEY_KP0;
                        if is_zoom_in {
                            if font.zoom_in() {
                                scale_changed = true;
                            }
                            continue;
                        } else if is_zoom_out {
                            if font.zoom_out() {
                                scale_changed = true;
                            }
                            continue;
                        } else if is_zoom_reset {
                            if font.set_pixel_size(base_font_size) {
                                scale_changed = true;
                            }
                            continue;
                        }
                    }
                    if (modifiers & MOD_SHIFT) != 0 && (modifiers & MOD_CTRL) == 0 {
                        match keycode {
                            KEY_PAGEUP => {
                                grid.scroll_view((grid.rows / 2).max(1) as i32);
                                dirty = true;
                                continue;
                            }
                            KEY_PAGEDOWN => {
                                grid.scroll_view(-((grid.rows / 2).max(1) as i32));
                                dirty = true;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if let Some(seq) =
                        evdev_key_to_ansi_layout(keycode, modifiers, grid.app_cursor_keys, kb_layout)
                    {
                        if grid.scroll_offset > 0 {
                            grid.reset_scroll();
                            dirty = true;
                        }
                        if grid.selection.is_some() {
                            grid.clear_selection();
                            dirty = true;
                        }
                        let _ = pty.write_input(&seq);
                    }
                }
            }
        }

        // 2b. Client-side key repeat (25 Hz after 400 ms delay) while a key is held and focused.
        if focused {
            if let Some((keycode, modifiers, mut next_at)) = held_key {
                let now = Instant::now();
                let mut repeated = 0u32;
                while now >= next_at && repeated < 4 {
                    repeated += 1;
                    next_at += REPEAT_INTERVAL;
                    if (modifiers & MOD_CTRL) != 0 {
                        let is_zoom_in = keycode == KEY_EQUAL
                            || keycode == KEY_KPPLUS
                            || (is_de_layout && keycode == KEY_RIGHTBRACE);
                        let is_zoom_out = keycode == KEY_MINUS
                            || keycode == KEY_KPMINUS
                            || (is_de_layout && keycode == KEY_SLASH);
                        if is_zoom_in {
                            if font.zoom_in() {
                                scale_changed = true;
                            }
                            continue;
                        } else if is_zoom_out {
                            if font.zoom_out() {
                                scale_changed = true;
                            }
                            continue;
                        }
                    }
                    if (modifiers & MOD_SHIFT) != 0 && (modifiers & MOD_CTRL) == 0 {
                        match keycode {
                            KEY_PAGEUP => {
                                grid.scroll_view((grid.rows / 2).max(1) as i32);
                                dirty = true;
                                continue;
                            }
                            KEY_PAGEDOWN => {
                                grid.scroll_view(-((grid.rows / 2).max(1) as i32));
                                dirty = true;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if let Some(seq) =
                        evdev_key_to_ansi_layout(keycode, modifiers, grid.app_cursor_keys, kb_layout)
                    {
                        if grid.scroll_offset > 0 {
                            grid.reset_scroll();
                            dirty = true;
                        }
                        if grid.selection.is_some() {
                            grid.clear_selection();
                            dirty = true;
                        }
                        let _ = pty.write_input(&seq);
                    }
                }
                if next_at <= now {
                    next_at = now + REPEAT_INTERVAL;
                }
                held_key = Some((keycode, modifiers, next_at));
            }
        } else {
            held_key = None;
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
                        let (cw, ch) = font.cell_size();
                        let (cols, rows) = grid_dims_for(surf_w, surf_h_px, cw, ch, pad);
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

        // 4. Render & commit incrementally when dirty (opaque XRGB8888 + exact cell damage rect).
        if dirty {
            let dmg_opt = {
                let mut map = shm.map_mut()?;
                grid.render_argb8888_incremental_with_font(
                    map.as_mut_slice(),
                    surf_w,
                    surf_h_px,
                    &mut font,
                    pad,
                    focused,
                )
            };
            let Some((dx, dy, dw, dh)) = dmg_opt else {
                dirty = false;
                continue;
            };
            match cc.commit_surface_with_format(
                CommitParams {
                    surface_handle: surf_h,
                    width: surf_w,
                    height: surf_h_px,
                    stride: surf_w * 4,
                    pos_x: 0,
                    pos_y: 0,
                    damage: Rect {
                        x: dx,
                        y: dy,
                        width: dw,
                        height: dh,
                    },
                    clip: None,
                    transform: Transform2D::default(),
                    color: ColorMeta::default(),
                    protection: ProtectionFlags::default(),
                    semantics: Vec::new(),
                    buffer: Some(&shm),
                    acquire_fence: None,
                    release_fence: None,
                },
                BufferFormatMeta {
                    // DRM_FORMAT_XRGB8888 ('X','R','2','4'), LINEAR
                    fourcc: 0x3432_5258,
                    modifier: 0,
                    offset: 0,
                },
            ) {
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
