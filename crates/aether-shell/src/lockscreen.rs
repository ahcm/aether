#![forbid(unsafe_code)]

//! Native `SessionLock` screenlock state, HiDPI renderer, zero-dependency Linux password
//! verification (`unix_chkpwd`), and optional `systemd-logind` D-Bus lock/suspend monitor.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use crate::draw_text_5x7_clipped;
use crate::mpris::{
    align_up, current_uid_string, hex_encode_ascii, pad_to, put_dbus_str, put_header_field_str,
    put_header_field_sig, read_u32_endian,
};

const LOCK_BG: u32 = 0xFF0A_0E14;
const CARD_BG: u32 = 0xFF13_1A24;
const CARD_BORDER: u32 = 0xFF33_4155;
const CARD_BORDER_VERIFY: u32 = 0xFF38_BDF8;
const CARD_BORDER_ERROR: u32 = 0xFFEF_4444;
const INPUT_BG: u32 = 0xFF0B_1018;
const INPUT_BORDER: u32 = 0xFF47_5569;
const TEXT_PRIMARY: u32 = 0xFFE2_E8F0;
const TEXT_ACCENT: u32 = 0xFF38_BDF8;
const TEXT_MUTED: u32 = 0xFF64_748B;
const TEXT_ERROR: u32 = 0xFFF8_7171;
const DOT_COLOR: u32 = 0xFF38_BDF8;
const CARET_COLOR: u32 = 0xFFE2_E8F0;

const MAX_PASSWORD_BYTES: usize = 256;
const SYSTEM_DBUS_SOCKET: &str = "/run/dbus/system_bus_socket";

const UNIX_CHKPWD_PATHS: &[&str] = &[
    "/usr/bin/unix_chkpwd",
    "/sbin/unix_chkpwd",
    "/usr/sbin/unix_chkpwd",
    "/usr/lib/security/unix_chkpwd",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockStatus {
    Idle,
    Verifying,
    Failed { message: String, until: Instant },
}

/// Interactive state for the `Stratum::SessionLock` screenlock.
pub struct LockScreenState {
    pub username: String,
    password: Vec<u8>,
    pub status: LockStatus,
    pub clock_hm: String,
    pub date_str: String,
    pub dirty: bool,
    auth_rx: Option<Receiver<Result<bool, String>>>,
}

impl Drop for LockScreenState {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.password);
    }
}

fn zeroize_bytes(buf: &mut Vec<u8>) {
    for b in buf.iter_mut() {
        *b = 0;
    }
    buf.clear();
}

impl LockScreenState {
    pub fn new(username: String, clock_hm: String, date_str: String) -> Self {
        Self {
            username,
            password: Vec::new(),
            status: LockStatus::Idle,
            clock_hm,
            date_str,
            dirty: true,
            auth_rx: None,
        }
    }

    pub fn is_verifying(&self) -> bool {
        matches!(self.status, LockStatus::Verifying)
    }

    /// Number of UTF-8 characters currently buffered in the password input.
    pub fn password_char_len(&self) -> usize {
        std::str::from_utf8(&self.password)
            .map(|s| s.chars().count())
            .unwrap_or(self.password.len())
    }

    /// Appends printable UTF-8 text from an evdev/XKB key event to the password buffer.
    pub fn push_str(&mut self, text: &str) {
        if self.is_verifying() {
            return;
        }
        let mut added = false;
        for ch in text.chars() {
            if ch.is_control() {
                continue;
            }
            let mut tmp = [0u8; 4];
            let encoded = ch.encode_utf8(&mut tmp).as_bytes();
            if self.password.len() + encoded.len() <= MAX_PASSWORD_BYTES {
                self.password.extend_from_slice(encoded);
                added = true;
            }
        }
        if added {
            if matches!(self.status, LockStatus::Failed { .. }) {
                self.status = LockStatus::Idle;
            }
            self.dirty = true;
        }
    }

    /// Removes the last UTF-8 character from the password buffer.
    pub fn pop_char(&mut self) {
        if self.is_verifying() || self.password.is_empty() {
            return;
        }
        while let Some(b) = self.password.pop() {
            // Stop after popping the leading byte of a UTF-8 codepoint.
            if (b & 0xC0) != 0x80 {
                break;
            }
        }
        self.dirty = true;
    }

    /// Zeroizes and clears the current password input.
    pub fn clear_password(&mut self) {
        if self.is_verifying() {
            return;
        }
        if !self.password.is_empty() || matches!(self.status, LockStatus::Failed { .. }) {
            zeroize_bytes(&mut self.password);
            self.status = LockStatus::Idle;
            self.dirty = true;
        }
    }

    /// Updates displayed clock/date strings and marks dirty only when changed.
    pub fn update_clock(&mut self, clock_hm: String, date_str: String) {
        if self.clock_hm != clock_hm || self.date_str != date_str {
            self.clock_hm = clock_hm;
            self.date_str = date_str;
            self.dirty = true;
        }
    }

    /// Starts asynchronous password verification via `unix_chkpwd` on a worker thread.
    pub fn submit(&mut self) {
        if self.is_verifying() {
            return;
        }
        let mut pw = std::mem::take(&mut self.password);
        let user = self.username.clone();
        let (tx, rx) = mpsc::channel();
        self.auth_rx = Some(rx);
        self.status = LockStatus::Verifying;
        self.dirty = true;

        let _ = thread::Builder::new()
            .name("aether-lock-auth".to_owned())
            .spawn(move || {
                let res = verify_user_password(&user, &pw);
                zeroize_bytes(&mut pw);
                let _ = tx.send(res);
            });
    }

    /// Polls the background verification job and clears expired error banners.
    /// Returns `Some(true)` on successful authentication, `Some(false)` on failure.
    pub fn poll(&mut self, now: Instant) -> Option<bool> {
        if let LockStatus::Failed { until, .. } = self.status {
            if now >= until {
                self.status = LockStatus::Idle;
                self.dirty = true;
            }
        }
        let rx = self.auth_rx.as_ref()?;
        match rx.try_recv() {
            Ok(Ok(true)) => {
                self.auth_rx = None;
                zeroize_bytes(&mut self.password);
                self.status = LockStatus::Idle;
                self.dirty = true;
                Some(true)
            }
            Ok(Ok(false)) => {
                self.auth_rx = None;
                self.status = LockStatus::Failed {
                    message: "INCORRECT PASSWORD".to_owned(),
                    until: now + Duration::from_secs(3),
                };
                self.dirty = true;
                Some(false)
            }
            Ok(Err(err)) => {
                self.auth_rx = None;
                self.status = LockStatus::Failed {
                    message: err.to_ascii_uppercase(),
                    until: now + Duration::from_secs(4),
                };
                self.dirty = true;
                Some(false)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.auth_rx = None;
                self.status = LockStatus::Failed {
                    message: "AUTH WORKER FAILED".to_owned(),
                    until: now + Duration::from_secs(4),
                };
                self.dirty = true;
                Some(false)
            }
        }
    }
}

/// Resolves the current real UID's login username from `/proc/self/status` + `/etc/passwd`,
/// falling back to `$USER`/`$LOGNAME`.
pub fn resolve_current_username() -> String {
    if let Some(uid) = current_real_uid() {
        if let Ok(passwd) = fs::read_to_string("/etc/passwd") {
            if let Some(name) = lookup_passwd_username(&passwd, uid) {
                return name;
            }
        }
    }
    env::var("USER")
        .or_else(|_| env::var("LOGNAME"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "user".to_owned())
}

fn current_real_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
    }
    None
}

fn lookup_passwd_username(passwd: &str, target_uid: u32) -> Option<String> {
    for line in passwd.lines() {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _pw = fields.next()?;
        let uid = fields.next()?.parse::<u32>().ok()?;
        if uid == target_uid && !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    None
}

/// Finds the setuid `unix_chkpwd` PAM helper binary on the host.
pub fn find_unix_chkpwd() -> Option<PathBuf> {
    UNIX_CHKPWD_PATHS
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

/// Verifies `password` for `username` using the host's `unix_chkpwd` PAM helper.
pub fn verify_user_password(username: &str, password: &[u8]) -> Result<bool, String> {
    let bin = find_unix_chkpwd().ok_or_else(|| "unix_chkpwd not found".to_owned())?;
    verify_password_with_binary(&bin, username, password)
}

pub fn verify_password_with_binary(
    bin: &Path,
    username: &str,
    password: &[u8],
) -> Result<bool, String> {
    let mut child = Command::new(bin)
        .args([username, "nullok"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("auth spawn failed: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(password);
        let _ = stdin.write_all(&[0u8]);
        let _ = stdin.flush();
    }
    let status = child
        .wait()
        .map_err(|e| format!("auth wait failed: {e}"))?;
    Ok(status.success())
}

/// Formats `(HH:MM, DD MON YYYY)` using the local system clock.
pub fn format_lock_clock_and_date() -> (String, String) {
    let hm = Command::new("date")
        .env("LC_TIME", "C")
        .arg("+%H:%M")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|| "--:--".to_owned());
    let date = Command::new("date")
        .env("LC_TIME", "C")
        .arg("+%a %d %b %Y")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_ascii_uppercase())
        .unwrap_or_default();
    (hm, date)
}

fn fill_rect(buf: &mut [u8], fb_w: u32, fb_h: u32, x: u32, y: u32, w: u32, h: u32, color: u32) {
    let px = color.to_le_bytes();
    let x1 = x.saturating_add(w).min(fb_w);
    let y1 = y.saturating_add(h).min(fb_h);
    for py in y.min(fb_h)..y1 {
        let row = (py as usize) * (fb_w as usize);
        for px_i in x.min(fb_w)..x1 {
            let off = (row + px_i as usize) * 4;
            buf[off..off + 4].copy_from_slice(&px);
        }
    }
}

fn stroke_rect(
    buf: &mut [u8],
    fb_w: u32,
    fb_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    t: u32,
    color: u32,
) {
    let t = t.max(1);
    fill_rect(buf, fb_w, fb_h, x, y, w, t, color);
    fill_rect(buf, fb_w, fb_h, x, y.saturating_add(h).saturating_sub(t), w, t, color);
    fill_rect(buf, fb_w, fb_h, x, y, t, h, color);
    fill_rect(buf, fb_w, fb_h, x.saturating_add(w).saturating_sub(t), y, t, h, color);
}

#[allow(clippy::too_many_arguments)]
fn draw_centered_text(
    buf: &mut [u8],
    fb_w: u32,
    fb_h: u32,
    center_x: u32,
    y: u32,
    scale: u32,
    text: &str,
    color: u32,
    min_x: u32,
    max_x: u32,
) {
    let s = scale.max(1);
    let text_w = (text.len() as u32)
        .saturating_mul(6 * s)
        .saturating_sub(s);
    let x = center_x.saturating_sub(text_w / 2).max(min_x);
    draw_text_5x7_clipped(buf, fb_w, fb_h, x, y, s, text, color, max_x);
}

/// Renders the full-output HiDPI `SessionLock` screen into an ARGB8888 pixel buffer.
pub fn render_lock_screen(
    state: &LockScreenState,
    fb_w: u32,
    fb_h: u32,
    scale: u32,
    buf: &mut [u8],
) {
    let s = scale.max(1);
    let bg_px = LOCK_BG.to_le_bytes();
    for chunk in buf.chunks_exact_mut(4) {
        chunk.copy_from_slice(&bg_px);
    }
    if fb_w < 160 || fb_h < 120 {
        return;
    }

    let card_w = (440 * s).min(fb_w.saturating_sub(24 * s));
    let card_h = (256 * s).min(fb_h.saturating_sub(24 * s));
    let card_x = (fb_w - card_w) / 2;
    let card_y = (fb_h - card_h) / 2;
    let center_x = card_x + card_w / 2;
    let inner_min_x = card_x + 16 * s;
    let inner_max_x = card_x + card_w.saturating_sub(16 * s);

    let border_col = match state.status {
        LockStatus::Idle => CARD_BORDER,
        LockStatus::Verifying => CARD_BORDER_VERIFY,
        LockStatus::Failed { .. } => CARD_BORDER_ERROR,
    };
    fill_rect(buf, fb_w, fb_h, card_x, card_y, card_w, card_h, CARD_BG);
    stroke_rect(buf, fb_w, fb_h, card_x, card_y, card_w, card_h, 2 * s, border_col);
    // Top accent bar inside the lock card.
    fill_rect(
        buf,
        fb_w,
        fb_h,
        card_x + 2 * s,
        card_y + 2 * s,
        card_w.saturating_sub(4 * s),
        3 * s,
        if matches!(state.status, LockStatus::Failed { .. }) {
            CARD_BORDER_ERROR
        } else {
            TEXT_ACCENT
        },
    );

    // Large clock (HH:MM).
    let clock_scale = 5 * s;
    let clock_y = card_y + 26 * s;
    draw_centered_text(
        buf,
        fb_w,
        fb_h,
        center_x,
        clock_y,
        clock_scale,
        &state.clock_hm,
        TEXT_PRIMARY,
        inner_min_x,
        inner_max_x,
    );

    // Date subtitle.
    let date_y = clock_y + 7 * clock_scale + 12 * s;
    if !state.date_str.is_empty() {
        draw_centered_text(
            buf,
            fb_w,
            fb_h,
            center_x,
            date_y,
            2 * s,
            &state.date_str,
            TEXT_MUTED,
            inner_min_x,
            inner_max_x,
        );
    }

    // Lock status + username.
    let user_y = date_y + 24 * s;
    let header = format!("SESSION LOCKED  |  {}", state.username);
    draw_centered_text(
        buf,
        fb_w,
        fb_h,
        center_x,
        user_y,
        2 * s,
        &header,
        TEXT_ACCENT,
        inner_min_x,
        inner_max_x,
    );

    // Recessed password input box.
    let box_w = card_w.saturating_sub(48 * s);
    let box_h = 36 * s;
    let box_x = card_x + (card_w - box_w) / 2;
    let box_y = user_y + 28 * s;
    fill_rect(buf, fb_w, fb_h, box_x, box_y, box_w, box_h, INPUT_BG);
    let box_border = match state.status {
        LockStatus::Idle => INPUT_BORDER,
        LockStatus::Verifying => CARD_BORDER_VERIFY,
        LockStatus::Failed { .. } => CARD_BORDER_ERROR,
    };
    stroke_rect(buf, fb_w, fb_h, box_x, box_y, box_w, box_h, s, box_border);

    let pw_len = state.password_char_len();
    if pw_len == 0 && !state.is_verifying() {
        let placeholder_y = box_y + (box_h.saturating_sub(14 * s)) / 2;
        draw_centered_text(
            buf,
            fb_w,
            fb_h,
            center_x,
            placeholder_y,
            2 * s,
            "ENTER PASSWORD",
            TEXT_MUTED,
            box_x + 8 * s,
            box_x + box_w.saturating_sub(8 * s),
        );
    } else {
        let dot_sz = 8 * s;
        let dot_step = 13 * s;
        let max_dots = ((box_w.saturating_sub(28 * s)) / dot_step).max(1) as usize;
        let visible_dots = pw_len.min(max_dots);
        let total_w = (visible_dots as u32) * dot_step;
        let start_x = center_x
            .saturating_sub(total_w / 2)
            .max(box_x + 12 * s);
        let dot_y = box_y + (box_h.saturating_sub(dot_sz)) / 2;
        let dot_col = if state.is_verifying() {
            TEXT_MUTED
        } else {
            DOT_COLOR
        };
        for i in 0..visible_dots {
            let dx = start_x + (i as u32) * dot_step;
            // Draw a rounded-corner 8x8 dot (trim 1px corners).
            fill_rect(
                buf,
                fb_w,
                fb_h,
                dx + s,
                dot_y,
                dot_sz.saturating_sub(2 * s),
                dot_sz,
                dot_col,
            );
            fill_rect(
                buf,
                fb_w,
                fb_h,
                dx,
                dot_y + s,
                dot_sz,
                dot_sz.saturating_sub(2 * s),
                dot_col,
            );
        }
        if !state.is_verifying() {
            let caret_x = (start_x + (visible_dots as u32) * dot_step)
                .min(box_x + box_w.saturating_sub(10 * s));
            fill_rect(
                buf,
                fb_w,
                fb_h,
                caret_x,
                box_y + 8 * s,
                2 * s,
                box_h.saturating_sub(16 * s),
                CARET_COLOR,
            );
        }
    }

    // Bottom status / hint text.
    let status_y = box_y + box_h + 18 * s;
    let (status_text, status_color) = match &state.status {
        LockStatus::Idle => ("ENTER TO UNLOCK  |  ESC TO CLEAR", TEXT_MUTED),
        LockStatus::Verifying => ("VERIFYING...", TEXT_ACCENT),
        LockStatus::Failed { message, .. } => (message.as_str(), TEXT_ERROR),
    };
    draw_centered_text(
        buf,
        fb_w,
        fb_h,
        center_x,
        status_y,
        2 * s,
        status_text,
        status_color,
        inner_min_x,
        inner_max_x,
    );
}

/// Non-blocking D-Bus system-bus listener for `systemd-logind` `Lock` and `PrepareForSleep(true)`
/// signals so `loginctl lock-session` and system suspend automatically engage `SessionLock`.
pub struct LogindLockMonitor {
    stream: UnixStream,
    rx_buf: Vec<u8>,
}

impl LogindLockMonitor {
    pub fn connect() -> Option<Self> {
        Self::connect_on_socket(Path::new(SYSTEM_DBUS_SOCKET))
    }

    pub fn connect_on_socket(path: &Path) -> Option<Self> {
        let mut stream = UnixStream::connect(path).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));

        // D-Bus SASL EXTERNAL authentication.
        let uid_str = current_uid_string()?;
        let uid_hex = hex_encode_ascii(&uid_str);
        let auth = format!("\0AUTH EXTERNAL {uid_hex}\r\n");
        stream.write_all(auth.as_bytes()).ok()?;
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while !line.ends_with(b"\r\n") && line.len() < 256 {
            if stream.read(&mut b).ok()? == 0 {
                return None;
            }
            line.push(b[0]);
        }
        if !line.starts_with(b"OK ") {
            return None;
        }
        stream.write_all(b"BEGIN\r\n").ok()?;

        // Send Hello + AddMatch rules for logind Lock and PrepareForSleep signals.
        let mut serial = 1u32;
        send_dbus_call(
            &mut stream,
            serial,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            None,
            &[],
        )
        .ok()?;
        serial += 1;

        for rule in [
            "type='signal',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'",
            "type='signal',interface='org.freedesktop.login1.Session',member='Lock'",
        ] {
            let mut body = Vec::new();
            put_dbus_str(&mut body, rule);
            send_dbus_call(
                &mut stream,
                serial,
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "AddMatch",
                Some("s"),
                &body,
            )
            .ok()?;
            serial += 1;
        }

        stream.set_nonblocking(true).ok()?;
        Some(Self {
            stream,
            rx_buf: Vec::new(),
        })
    }

    /// Drains any pending system D-Bus messages and returns `true` if `logind` requested a lock
    /// (`Session.Lock` or `Manager.PrepareForSleep(true)`).
    pub fn poll_lock_requested(&mut self) -> bool {
        let mut tmp = [0u8; 2048];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => self.rx_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        let mut should_lock = false;
        while self.rx_buf.len() >= 16 {
            let le = self.rx_buf[0] == b'l';
            let msg_type = self.rx_buf[1];
            let body_len = read_u32_endian(&self.rx_buf, 4, le).unwrap_or(0) as usize;
            let fields_len = read_u32_endian(&self.rx_buf, 12, le).unwrap_or(0) as usize;
            let header_end = align_up(16 + fields_len, 8);
            let total_len = header_end + body_len;
            if self.rx_buf.len() < total_len {
                break;
            }
            if msg_type == 4 {
                // DBUS_MESSAGE_TYPE_SIGNAL
                let (iface, member) = parse_signal_iface_member(&self.rx_buf[16..16 + fields_len], le);
                let body = &self.rx_buf[header_end..total_len];
                match (iface.as_deref(), member.as_deref()) {
                    (Some("org.freedesktop.login1.Session"), Some("Lock")) => {
                        should_lock = true;
                    }
                    (Some("org.freedesktop.login1.Manager"), Some("PrepareForSleep")) => {
                        // First argument is boolean `start` (u32: 1 = going to sleep, 0 = waking).
                        if read_u32_endian(body, 0, le).unwrap_or(0) != 0 {
                            should_lock = true;
                        }
                    }
                    _ => {}
                }
            }
            self.rx_buf.drain(..total_len);
        }
        should_lock
    }
}

#[allow(clippy::too_many_arguments)]
fn send_dbus_call(
    stream: &mut UnixStream,
    serial: u32,
    dest: &str,
    path: &str,
    iface: &str,
    member: &str,
    sig: Option<&str>,
    body: &[u8],
) -> std::io::Result<()> {
    let mut fields = Vec::new();
    put_header_field_str(&mut fields, 1, b'o', path);
    put_header_field_str(&mut fields, 2, b's', iface);
    put_header_field_str(&mut fields, 3, b's', member);
    put_header_field_str(&mut fields, 6, b's', dest);
    if let Some(s) = sig {
        put_header_field_sig(&mut fields, s);
    }
    let mut msg = Vec::with_capacity(16 + fields.len() + 8 + body.len());
    msg.push(b'l');
    msg.push(1); // METHOD_CALL
    msg.push(1); // NO_REPLY_EXPECTED
    msg.push(1); // protocol v1
    msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
    msg.extend_from_slice(&serial.to_le_bytes());
    msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    msg.extend_from_slice(&fields);
    pad_to(&mut msg, 8);
    msg.extend_from_slice(body);
    stream.write_all(&msg)
}

fn parse_signal_iface_member(fields: &[u8], le: bool) -> (Option<String>, Option<String>) {
    let mut iface = None;
    let mut member = None;
    let mut pos = 0usize;
    while pos < fields.len() {
        pos = align_up(pos, 8);
        if pos + 2 > fields.len() {
            break;
        }
        let code = fields[pos];
        pos += 1;
        let sig_len = fields[pos] as usize;
        pos += 1;
        if pos + sig_len + 1 > fields.len() {
            break;
        }
        let sig = &fields[pos..pos + sig_len];
        pos += sig_len + 1;
        match sig {
            b"s" | b"o" => {
                pos = align_up(pos, 4);
                if pos + 4 > fields.len() {
                    break;
                }
                let Ok(slen_u32) = read_u32_endian(fields, pos, le) else {
                    break;
                };
                let slen = slen_u32 as usize;
                pos += 4;
                if pos + slen + 1 > fields.len() {
                    break;
                }
                if let Ok(val) = std::str::from_utf8(&fields[pos..pos + slen]) {
                    if code == 2 {
                        iface = Some(val.to_owned());
                    } else if code == 3 {
                        member = Some(val.to_owned());
                    }
                }
                pos += slen + 1;
            }
            b"g" => {
                if pos >= fields.len() {
                    break;
                }
                let glen = fields[pos] as usize;
                pos += 1 + glen + 1;
            }
            b"u" | b"i" | b"b" => {
                pos = align_up(pos, 4) + 4;
            }
            _ => break,
        }
    }
    (iface, member)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_state_edits_masks_renders_and_zeroizes_password() {
        let mut st = LockScreenState::new(
            "andy".to_owned(),
            "21:45".to_owned(),
            "FRI 01 JAN 2027".to_owned(),
        );
        st.push_str("s3cr€t");
        assert_eq!(st.password_char_len(), 6);
        st.pop_char();
        assert_eq!(st.password_char_len(), 5);
        st.push_str("\n\x1b!");
        assert_eq!(st.password_char_len(), 6, "control chars must be ignored");

        let mut fb = vec![0u8; 640 * 480 * 4];
        render_lock_screen(&st, 640, 480, 1, &mut fb);
        // Background corner uses LOCK_BG, card center has rendered non-background pixels.
        assert_eq!(&fb[0..4], &LOCK_BG.to_le_bytes());
        assert!(
            fb.chunks_exact(4).any(|px| px == DOT_COLOR.to_le_bytes()),
            "password dots must render"
        );

        st.clear_password();
        assert_eq!(st.password_char_len(), 0);
        assert!(st.password.is_empty());
    }

    #[test]
    fn passwd_lookup_and_binary_verifier_work() {
        let sample = "root:x:0:0:root:/root:/bin/bash\nandy:x:1000:1000::/home/andy:/bin/zsh\n";
        assert_eq!(lookup_passwd_username(sample, 1000).as_deref(), Some("andy"));
        assert_eq!(lookup_passwd_username(sample, 0).as_deref(), Some("root"));
        assert_eq!(lookup_passwd_username(sample, 999), None);

        let true_bin = Path::new("/bin/true");
        let false_bin = Path::new("/bin/false");
        if true_bin.is_file() && false_bin.is_file() {
            assert_eq!(
                verify_password_with_binary(true_bin, "andy", b"pw").unwrap(),
                true
            );
            assert_eq!(
                verify_password_with_binary(false_bin, "andy", b"pw").unwrap(),
                false
            );
        }
    }

    #[test]
    fn logind_monitor_detects_lock_and_prepare_for_sleep_signals() {
        use std::os::unix::net::UnixListener;

        let dir = env::temp_dir().join(format!("aether-logind-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("sysbus");
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = conn.read(&mut buf);
            let _ = conn.write_all(b"OK deadbeef\r\n");
            let _ = conn.read(&mut buf); // BEGIN + Hello + AddMatch

            // Send PrepareForSleep(false) -> must NOT trigger lock.
            let mut fields_wake = Vec::new();
            put_header_field_str(&mut fields_wake, 1, b'o', "/org/freedesktop/login1");
            put_header_field_str(&mut fields_wake, 2, b's', "org.freedesktop.login1.Manager");
            put_header_field_str(&mut fields_wake, 3, b's', "PrepareForSleep");
            put_header_field_sig(&mut fields_wake, "b");
            let mut sig_wake = Vec::new();
            sig_wake.extend_from_slice(&[b'l', 4, 0, 1]);
            sig_wake.extend_from_slice(&4u32.to_le_bytes());
            sig_wake.extend_from_slice(&1u32.to_le_bytes());
            sig_wake.extend_from_slice(&(fields_wake.len() as u32).to_le_bytes());
            sig_wake.extend_from_slice(&fields_wake);
            pad_to(&mut sig_wake, 8);
            sig_wake.extend_from_slice(&0u32.to_le_bytes());
            let _ = conn.write_all(&sig_wake);

            thread::sleep(Duration::from_millis(30));

            // Send PrepareForSleep(true) -> MUST trigger lock.
            let mut sig_sleep = sig_wake.clone();
            let len = sig_sleep.len();
            sig_sleep[len - 4..].copy_from_slice(&1u32.to_le_bytes());
            let _ = conn.write_all(&sig_sleep);
            thread::sleep(Duration::from_millis(50));
        });

        let mut mon = LogindLockMonitor::connect_on_socket(&sock).expect("connect mock bus");
        thread::sleep(Duration::from_millis(10));
        assert!(
            !mon.poll_lock_requested(),
            "PrepareForSleep(false) must not lock"
        );
        let mut locked = false;
        for _ in 0..20 {
            if mon.poll_lock_requested() {
                locked = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(locked, "PrepareForSleep(true) must trigger lock");

        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
