//! Pure-Rust zero-dependency `org.freedesktop.Notifications` D-Bus daemon + HiDPI toast renderer.
//!
//! Claims `org.freedesktop.Notifications` on the session D-Bus without external crates or
//! `wlr-layer-shell`, handles `GetServerInformation`, `GetCapabilities`, `Notify`,
//! `CloseNotification`, and `NotificationClosed` signals, and renders urgency-coded toast cards
//! for `aether-shelld`'s `Overlay` stratum with automatic fullscreen deferral for non-critical toasts.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::mpris::{
    align_up, current_uid_string, encode_method_call, hex_encode_ascii, pad_to, put_dbus_str,
    put_header_field_sig, put_header_field_str, read_u32_endian, resolve_session_bus_path,
};
use crate::{draw_text_5x7_clipped, fill_bar_rect};

const DBUS_DEST: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";

const NOTIF_BUS_NAME: &str = "org.freedesktop.Notifications";
const NOTIF_PATH: &str = "/org/freedesktop/Notifications";
const NOTIF_IFACE: &str = "org.freedesktop.Notifications";
const INTROSPECT_IFACE: &str = "org.freedesktop.DBus.Introspectable";
const PEER_IFACE: &str = "org.freedesktop.DBus.Peer";

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;

const FLAG_NO_REPLY_EXPECTED: u8 = 1;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;

const NOTIF_BG: u32 = 0xFF14_1923;
const NOTIF_BORDER: u32 = 0xFF33_4155;
const NOTIF_FG_TITLE: u32 = 0xFFF8_FAFC;
const NOTIF_FG_BODY: u32 = 0xFFCB_D5E1;
const NOTIF_FG_APP: u32 = 0xFF7B_8FA6;
const STRIPE_LOW: u32 = 0xFF64_748B;
const STRIPE_NORMAL: u32 = 0xFF47_6A8A;
const STRIPE_CRITICAL: u32 = 0xFFEF_4444;

const MAX_VISIBLE_TOASTS: usize = 4;
const DEFAULT_EXPIRE_MS: u64 = 5_000;

const INTROSPECT_XML: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.Notifications">
    <method name="GetCapabilities"><arg direction="out" type="as"/></method>
    <method name="Notify">
      <arg direction="in" type="s"/><arg direction="in" type="u"/><arg direction="in" type="s"/>
      <arg direction="in" type="s"/><arg direction="in" type="s"/><arg direction="in" type="as"/>
      <arg direction="in" type="a{sv}"/><arg direction="in" type="i"/>
      <arg direction="out" type="u"/>
    </method>
    <method name="CloseNotification"><arg direction="in" type="u"/></method>
    <method name="GetServerInformation">
      <arg direction="out" type="s"/><arg direction="out" type="s"/>
      <arg direction="out" type="s"/><arg direction="out" type="s"/>
    </method>
    <signal name="NotificationClosed"><arg type="u"/><arg type="u"/></signal>
  </interface>
</node>"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    Low,
    Normal,
    Critical,
}

impl Urgency {
    pub fn from_byte(v: u8) -> Self {
        match v {
            0 => Self::Low,
            2 => Self::Critical,
            _ => Self::Normal,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    /// `None` means persistent until clicked/closed; `Some(ms)` starts ticking once visible.
    pub timeout_ms: Option<u64>,
    pub expires_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub enum NotifEvent {
    Show(Notification),
    Close(u32),
}

enum OutboundCmd {
    Closed { id: u32, reason: u32 },
}

/// Background D-Bus listener serving `org.freedesktop.Notifications`.
pub struct NotificationServer {
    rx: mpsc::Receiver<NotifEvent>,
    cmd_tx: mpsc::Sender<OutboundCmd>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl NotificationServer {
    /// Connects to the session D-Bus and claims `org.freedesktop.Notifications`.
    pub fn start() -> io::Result<Self> {
        let path = resolve_session_bus_path().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "session dbus socket not found")
        })?;
        Self::start_on_socket(&path)
    }

    /// Connects to an explicit D-Bus Unix socket path (also used by tests).
    pub fn start_on_socket(sock_path: &Path) -> io::Result<Self> {
        let mut conn = NotifDbusConn::connect(sock_path)?;
        conn.request_name(NOTIF_BUS_NAME)?;

        let (ev_tx, ev_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let worker = thread::Builder::new()
            .name("aether-notif".to_owned())
            .spawn(move || {
                conn.run_loop(&ev_tx, &cmd_rx, &stop_bg);
            })?;

        Ok(Self {
            rx: ev_rx,
            cmd_tx,
            stop,
            worker: Some(worker),
        })
    }

    pub fn poll_events(&self) -> Vec<NotifEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Emits `NotificationClosed(id, reason)` (`1` = expired, `2` = dismissed by user).
    pub fn notify_closed(&self, id: u32, reason: u32) {
        let _ = self.cmd_tx.send(OutboundCmd::Closed { id, reason });
    }
}

impl Drop for NotificationServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// Manages active visible toasts and fullscreen-deferred notifications.
#[derive(Debug, Default)]
pub struct NotificationQueue {
    visible: Vec<Notification>,
    deferred: Vec<Notification>,
    pub dirty: bool,
}

impl NotificationQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    pub fn visible(&self) -> &[Notification] {
        &self.visible
    }

    pub fn deferred_count(&self) -> usize {
        self.deferred.len()
    }

    /// Inserts or replaces a notification. Non-critical notifications are deferred while
    /// `fullscreen` is true so games/movies are never interrupted.
    pub fn push(&mut self, mut notif: Notification, fullscreen: bool, now: Instant) {
        self.visible.retain(|n| n.id != notif.id);
        self.deferred.retain(|n| n.id != notif.id);
        if fullscreen && notif.urgency != Urgency::Critical {
            notif.expires_at = None;
            if self.deferred.len() >= 16 {
                self.deferred.remove(0);
            }
            self.deferred.push(notif);
            return;
        }
        notif.expires_at = notif
            .timeout_ms
            .map(|ms| now + Duration::from_millis(ms));
        self.visible.push(notif);
        while self.visible.len() > MAX_VISIBLE_TOASTS {
            self.visible.remove(0);
        }
        self.dirty = true;
    }

    /// Flushes any deferred notifications once fullscreen ends.
    pub fn set_fullscreen(&mut self, fullscreen: bool, now: Instant) {
        if !fullscreen && !self.deferred.is_empty() {
            let pending = std::mem::take(&mut self.deferred);
            for mut n in pending {
                n.expires_at = n.timeout_ms.map(|ms| now + Duration::from_millis(ms));
                self.visible.push(n);
            }
            while self.visible.len() > MAX_VISIBLE_TOASTS {
                self.visible.remove(0);
            }
            self.dirty = true;
        }
    }

    pub fn close_by_id(&mut self, id: u32) -> bool {
        let before_v = self.visible.len();
        self.visible.retain(|n| n.id != id);
        let before_d = self.deferred.len();
        self.deferred.retain(|n| n.id != id);
        let changed = self.visible.len() != before_v;
        if changed {
            self.dirty = true;
        }
        changed || self.deferred.len() != before_d
    }

    /// Removes expired visible toasts and returns their IDs for `NotificationClosed(id, 1)`.
    pub fn expire(&mut self, now: Instant) -> Vec<u32> {
        let mut expired = Vec::new();
        self.visible.retain(|n| {
            if n.expires_at.is_some_and(|t| now >= t) {
                expired.push(n.id);
                false
            } else {
                true
            }
        });
        if !expired.is_empty() {
            self.dirty = true;
        }
        expired
    }

    /// Dismisses the toast at visible stack index `idx` (e.g. user click) and returns its ID.
    pub fn dismiss_index(&mut self, idx: usize) -> Option<u32> {
        if idx < self.visible.len() {
            let n = self.visible.remove(idx);
            self.dirty = true;
            Some(n.id)
        } else {
            None
        }
    }
}

/// Strips simple Pango/HTML markup tags (`<b>`, `<i>`, `<br>`) and decodes basic XML entities.
pub fn sanitize_markup(raw: &str) -> String {
    let mut no_tags = String::with_capacity(raw.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();
    for ch in raw.chars() {
        match ch {
            '<' if !in_tag => {
                in_tag = true;
                tag_buf.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let t = tag_buf.trim().to_ascii_lowercase();
                if t == "br" || t == "br/" || t == "br /" {
                    no_tags.push(' ');
                }
            }
            _ if in_tag => tag_buf.push(ch),
            '\r' | '\n' | '\t' => no_tags.push(' '),
            _ => no_tags.push(ch),
        }
    }
    no_tags
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn wrap_lines(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    if text.is_empty() || max_chars == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        if cur.is_empty() {
            if word.chars().count() <= max_chars {
                cur.push_str(word);
            } else {
                cur.extend(word.chars().take(max_chars));
            }
        } else if cur.chars().count() + 1 + word.chars().count() <= max_chars {
            cur.push(' ');
            cur.push_str(word);
        } else {
            lines.push(std::mem::take(&mut cur));
            if lines.len() >= max_lines {
                return lines;
            }
            if word.chars().count() <= max_chars {
                cur.push_str(word);
            } else {
                cur.extend(word.chars().take(max_chars));
            }
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    lines
}

/// Layout geometry for a stack of visible notification toasts anchored at top-right.
#[derive(Debug, Clone)]
pub struct ToastStackLayout {
    pub width: u32,
    pub height: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    /// `(y0, y1)` in surface-local pixels for each visible toast card.
    pub card_spans: Vec<(u32, u32)>,
}

/// Computes the bounding overlay geometry and per-card vertical spans for `toasts`.
pub fn compute_toast_layout(
    toasts: &[Notification],
    out_w: u32,
    out_h: u32,
    bar_h: u32,
    scale: u32,
) -> Option<ToastStackLayout> {
    if toasts.is_empty() {
        return None;
    }
    let s = scale.max(1);
    let glyph_scale = if s >= 2 { 3 } else { 2 };
    let width = (400 * s).min(out_w.saturating_sub(24 * s)).max(220);
    let pad_x = 14 * s;
    let stripe_w = 4 * s;
    let char_w = 6 * glyph_scale;
    let max_chars = width
        .saturating_sub(stripe_w + pad_x * 2)
        .checked_div(char_w)
        .unwrap_or(16)
        .max(10) as usize;
    let line_h = 7 * glyph_scale + 5 * s;
    let card_pad_y = 10 * s;
    let card_gap = 8 * s;

    let mut y = 0u32;
    let mut spans = Vec::with_capacity(toasts.len());
    for n in toasts {
        let sum_lines = wrap_lines(&n.summary, max_chars, 2).len().max(1);
        let body_lines = wrap_lines(&n.body, max_chars, 3).len();
        let has_app = !n.app_name.is_empty();
        let total_lines = usize::from(has_app) + sum_lines + body_lines;
        let card_h = card_pad_y * 2 + (total_lines as u32) * line_h;
        let y0 = y;
        let y1 = y0 + card_h;
        if y1 > out_h.saturating_sub(bar_h + 16 * s) && !spans.is_empty() {
            break;
        }
        spans.push((y0, y1));
        y = y1 + card_gap;
    }
    if spans.is_empty() {
        return None;
    }
    let total_h = spans.last().unwrap().1.max(1);
    let margin = 10 * s;
    let pos_x = out_w.saturating_sub(width + margin) as i32;
    let pos_y = (bar_h + margin) as i32;
    Some(ToastStackLayout {
        width,
        height: total_h,
        pos_x,
        pos_y,
        card_spans: spans,
    })
}

/// Hit-tests a surface-local Y coordinate against rendered toast cards.
pub fn hit_test_toast(layout: &ToastStackLayout, local_y: i32) -> Option<usize> {
    if local_y < 0 {
        return None;
    }
    let y = local_y as u32;
    layout
        .card_spans
        .iter()
        .position(|&(y0, y1)| y >= y0 && y < y1)
}

/// Renders the notification toast stack into an ARGB8888 buffer (`layout.width * layout.height * 4`).
pub fn render_notifications(
    toasts: &[Notification],
    layout: &ToastStackLayout,
    scale: u32,
    out_bytes: &mut [u8],
) {
    out_bytes.fill(0);
    let s = scale.max(1);
    let glyph_scale = if s >= 2 { 3 } else { 2 };
    let w = layout.width;
    let h = layout.height;
    let pad_x = 14 * s;
    let stripe_w = 4 * s;
    let bw = s;
    let char_w = 6 * glyph_scale;
    let max_chars = w
        .saturating_sub(stripe_w + pad_x * 2)
        .checked_div(char_w)
        .unwrap_or(16)
        .max(10) as usize;
    let line_h = 7 * glyph_scale + 5 * s;
    let card_pad_y = 10 * s;

    for (n, &(y0, y1)) in toasts.iter().zip(layout.card_spans.iter()) {
        // Card background + 1px border + urgency left stripe.
        fill_bar_rect(out_bytes, w, h, 0, y0, w, y1, NOTIF_BG);
        fill_bar_rect(out_bytes, w, h, 0, y0, w, y0 + bw, NOTIF_BORDER);
        fill_bar_rect(
            out_bytes,
            w,
            h,
            0,
            y1.saturating_sub(bw),
            w,
            y1,
            NOTIF_BORDER,
        );
        fill_bar_rect(
            out_bytes,
            w,
            h,
            w.saturating_sub(bw),
            y0,
            w,
            y1,
            NOTIF_BORDER,
        );
        let stripe_color = match n.urgency {
            Urgency::Low => STRIPE_LOW,
            Urgency::Normal => STRIPE_NORMAL,
            Urgency::Critical => STRIPE_CRITICAL,
        };
        fill_bar_rect(out_bytes, w, h, 0, y0, stripe_w, y1, stripe_color);

        let text_x = stripe_w + pad_x;
        let max_x = w.saturating_sub(pad_x);
        let mut ty = y0 + card_pad_y;

        if !n.app_name.is_empty() {
            draw_text_5x7_clipped(
                out_bytes,
                w,
                h,
                text_x,
                ty,
                glyph_scale,
                &n.app_name,
                NOTIF_FG_APP,
                max_x,
            );
            ty += line_h;
        }
        let sum_lines = wrap_lines(&n.summary, max_chars, 2);
        for line in &sum_lines {
            draw_text_5x7_clipped(
                out_bytes,
                w,
                h,
                text_x,
                ty,
                glyph_scale,
                line,
                NOTIF_FG_TITLE,
                max_x,
            );
            ty += line_h;
        }
        for line in wrap_lines(&n.body, max_chars, 3) {
            draw_text_5x7_clipped(
                out_bytes,
                w,
                h,
                text_x,
                ty,
                glyph_scale,
                &line,
                NOTIF_FG_BODY,
                max_x,
            );
            ty += line_h;
        }
    }
}

// --- Pure-Rust D-Bus v1 notification service wire layer ---

struct IncomingMsg {
    little_endian: bool,
    msg_type: u8,
    flags: u8,
    serial: u32,
    path: Option<String>,
    interface: Option<String>,
    member: Option<String>,
    sender: Option<String>,
    reply_serial: Option<u32>,
    body: Vec<u8>,
}

struct NotifDbusConn {
    reader: BufReader<UnixStream>,
    serial: u32,
    next_notif_id: u32,
}

impl NotifDbusConn {
    fn connect(path: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
        let mut conn = Self {
            reader: BufReader::new(stream),
            serial: 0,
            next_notif_id: 1,
        };
        conn.sasl_auth()?;
        let _ = conn.call_with_reply(DBUS_DEST, DBUS_PATH, DBUS_IFACE, "Hello", None, &[])?;
        Ok(conn)
    }

    fn sasl_auth(&mut self) -> io::Result<()> {
        let uid = current_uid_string().unwrap_or_else(|| "1000".to_owned());
        let auth_cmd = format!("AUTH EXTERNAL {}\r\n", hex_encode_ascii(&uid));
        {
            let w = self.reader.get_mut();
            w.write_all(b"\0")?;
            w.write_all(auth_cmd.as_bytes())?;
            w.flush()?;
        }
        let mut line = String::new();
        self.reader.read_line(&mut line)?;
        if line.starts_with("REJECTED") {
            line.clear();
            {
                let w = self.reader.get_mut();
                w.write_all(b"AUTH EXTERNAL\r\n")?;
                w.flush()?;
            }
            self.reader.read_line(&mut line)?;
            if line.starts_with("DATA") {
                line.clear();
                {
                    let w = self.reader.get_mut();
                    w.write_all(b"DATA\r\n")?;
                    w.flush()?;
                }
                self.reader.read_line(&mut line)?;
            }
        }
        if !line.starts_with("OK ") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("dbus sasl rejected: {}", line.trim()),
            ));
        }
        let w = self.reader.get_mut();
        w.write_all(b"BEGIN\r\n")?;
        w.flush()
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    fn call_with_reply(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: Option<&str>,
        body: &[u8],
    ) -> io::Result<(bool, Vec<u8>)> {
        let serial = self.next_serial();
        let pkt = encode_method_call(serial, 0, dest, path, iface, member, sig, body);
        {
            let w = self.reader.get_mut();
            w.write_all(&pkt)?;
            w.flush()?;
        }
        for _ in 0..32 {
            let msg = read_incoming_message(&mut self.reader)?;
            if msg.reply_serial == Some(serial) {
                return match msg.msg_type {
                    MSG_METHOD_RETURN => Ok((msg.little_endian, msg.body)),
                    MSG_ERROR => Err(io::Error::other("dbus error reply")),
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected dbus reply",
                    )),
                };
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "no dbus reply"))
    }

    fn request_name(&mut self, name: &str) -> io::Result<()> {
        let mut body = Vec::new();
        put_dbus_str(&mut body, name);
        pad_to(&mut body, 4);
        // DBUS_NAME_FLAG_ALLOW_REPLACEMENT (0x1) | DBUS_NAME_FLAG_DO_NOT_QUEUE (0x4)
        body.extend_from_slice(&5u32.to_le_bytes());
        let (le, reply) = self.call_with_reply(
            DBUS_DEST,
            DBUS_PATH,
            DBUS_IFACE,
            "RequestName",
            Some("su"),
            &body,
        )?;
        let code = read_u32_endian(&reply, 0, le)?;
        if code == 1 || code == 4 {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("org.freedesktop.Notifications already owned (reply={code})"),
            ))
        }
    }

    fn send_method_return(
        &mut self,
        dest: Option<&str>,
        reply_serial: u32,
        sig: Option<&str>,
        body: &[u8],
    ) -> io::Result<()> {
        let serial = self.next_serial();
        let pkt = encode_reply(
            MSG_METHOD_RETURN,
            serial,
            dest,
            reply_serial,
            None,
            sig,
            body,
        );
        let w = self.reader.get_mut();
        w.write_all(&pkt)?;
        w.flush()
    }

    fn send_error(
        &mut self,
        dest: Option<&str>,
        reply_serial: u32,
        err_name: &str,
        err_msg: &str,
    ) -> io::Result<()> {
        let serial = self.next_serial();
        let mut body = Vec::new();
        put_dbus_str(&mut body, err_msg);
        let pkt = encode_reply(
            MSG_ERROR,
            serial,
            dest,
            reply_serial,
            Some(err_name),
            Some("s"),
            &body,
        );
        let w = self.reader.get_mut();
        w.write_all(&pkt)?;
        w.flush()
    }

    fn send_closed_signal(&mut self, id: u32, reason: u32) -> io::Result<()> {
        let serial = self.next_serial();
        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&reason.to_le_bytes());
        let pkt = encode_signal(
            serial,
            NOTIF_PATH,
            NOTIF_IFACE,
            "NotificationClosed",
            Some("uu"),
            &body,
        );
        let w = self.reader.get_mut();
        w.write_all(&pkt)?;
        w.flush()
    }

    fn run_loop(
        &mut self,
        ev_tx: &mpsc::Sender<NotifEvent>,
        cmd_rx: &mpsc::Receiver<OutboundCmd>,
        stop: &AtomicBool,
    ) {
        while !stop.load(Ordering::Acquire) {
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    OutboundCmd::Closed { id, reason } => {
                        let _ = self.send_closed_signal(id, reason);
                    }
                }
            }
            match read_incoming_message(&mut self.reader) {
                Ok(msg) => {
                    if msg.msg_type == MSG_METHOD_CALL {
                        self.handle_method_call(msg, ev_tx);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    }

    fn handle_method_call(&mut self, msg: IncomingMsg, ev_tx: &mpsc::Sender<NotifEvent>) {
        let no_reply = (msg.flags & FLAG_NO_REPLY_EXPECTED) != 0;
        let dest = msg.sender.as_deref();
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");

        match (iface, member) {
            (NOTIF_IFACE | "", "GetServerInformation") => {
                if !no_reply {
                    let mut body = Vec::new();
                    put_dbus_str(&mut body, "aether-shelld");
                    put_dbus_str(&mut body, "Aether");
                    put_dbus_str(&mut body, env!("CARGO_PKG_VERSION"));
                    put_dbus_str(&mut body, "1.2");
                    let _ = self.send_method_return(dest, msg.serial, Some("ssss"), &body);
                }
            }
            (NOTIF_IFACE | "", "GetCapabilities") => {
                if !no_reply {
                    let mut arr = Vec::new();
                    for cap in ["body", "body-markup", "persistence"] {
                        put_dbus_str(&mut arr, cap);
                    }
                    let mut body = Vec::with_capacity(4 + arr.len());
                    body.extend_from_slice(&(arr.len() as u32).to_le_bytes());
                    body.extend_from_slice(&arr);
                    let _ = self.send_method_return(dest, msg.serial, Some("as"), &body);
                }
            }
            (NOTIF_IFACE | "", "Notify") => match parse_notify_body(&msg.body, msg.little_endian) {
                Ok(parsed) => {
                    let id = if parsed.replaces_id != 0 {
                        parsed.replaces_id
                    } else {
                        let id = self.next_notif_id;
                        self.next_notif_id = self.next_notif_id.wrapping_add(1).max(1);
                        id
                    };
                    let timeout_ms = if parsed.expire_timeout == 0 {
                        None
                    } else if parsed.expire_timeout < 0 {
                        Some(DEFAULT_EXPIRE_MS)
                    } else {
                        Some((parsed.expire_timeout as u64).clamp(1_000, 30_000))
                    };
                    let notif = Notification {
                        id,
                        app_name: sanitize_markup(&parsed.app_name),
                        summary: sanitize_markup(&parsed.summary),
                        body: sanitize_markup(&parsed.body),
                        urgency: parsed.urgency,
                        timeout_ms,
                        expires_at: None,
                    };
                    let _ = ev_tx.send(NotifEvent::Show(notif));
                    if !no_reply {
                        let _ = self.send_method_return(
                            dest,
                            msg.serial,
                            Some("u"),
                            &id.to_le_bytes(),
                        );
                    }
                }
                Err(e) => {
                    if !no_reply {
                        let _ = self.send_error(
                            dest,
                            msg.serial,
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            &format!("invalid Notify args: {e}"),
                        );
                    }
                }
            },
            (NOTIF_IFACE | "", "CloseNotification") => {
                let id = read_u32_endian(&msg.body, 0, msg.little_endian).unwrap_or(0);
                if id != 0 {
                    let _ = ev_tx.send(NotifEvent::Close(id));
                    let _ = self.send_closed_signal(id, 3);
                }
                if !no_reply {
                    let _ = self.send_method_return(dest, msg.serial, None, &[]);
                }
            }
            (INTROSPECT_IFACE, "Introspect") => {
                if !no_reply {
                    let mut body = Vec::new();
                    put_dbus_str(&mut body, INTROSPECT_XML);
                    let _ = self.send_method_return(dest, msg.serial, Some("s"), &body);
                }
            }
            (PEER_IFACE, "Ping") => {
                if !no_reply {
                    let _ = self.send_method_return(dest, msg.serial, None, &[]);
                }
            }
            (PEER_IFACE, "GetMachineId") => {
                if !no_reply {
                    let mut body = Vec::new();
                    put_dbus_str(&mut body, "aether00000000000000000000000000");
                    let _ = self.send_method_return(dest, msg.serial, Some("s"), &body);
                }
            }
            _ => {
                if !no_reply {
                    let _ = self.send_error(
                        dest,
                        msg.serial,
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        &format!(
                            "unknown method {iface}.{member} on {}",
                            msg.path.as_deref().unwrap_or("")
                        ),
                    );
                }
            }
        }
    }
}

fn encode_reply(
    msg_type: u8,
    serial: u32,
    dest: Option<&str>,
    reply_serial: u32,
    err_name: Option<&str>,
    sig: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(96 + body.len());
    buf.push(b'l');
    buf.push(msg_type);
    buf.push(FLAG_NO_REPLY_EXPECTED);
    buf.push(1);
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&serial.to_le_bytes());
    let fl_pos = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());
    let fstart = buf.len();

    // FIELD_REPLY_SERIAL (5, 'u')
    pad_to(&mut buf, 8);
    buf.push(FIELD_REPLY_SERIAL);
    buf.push(1);
    buf.push(b'u');
    buf.push(0);
    pad_to(&mut buf, 4);
    buf.extend_from_slice(&reply_serial.to_le_bytes());

    if let Some(d) = dest {
        put_header_field_str(&mut buf, FIELD_DESTINATION, b's', d);
    }
    if let Some(en) = err_name {
        put_header_field_str(&mut buf, FIELD_ERROR_NAME, b's', en);
    }
    if let Some(s) = sig {
        put_header_field_sig(&mut buf, s);
    }
    let flen = (buf.len() - fstart) as u32;
    buf[fl_pos..fl_pos + 4].copy_from_slice(&flen.to_le_bytes());
    pad_to(&mut buf, 8);
    buf.extend_from_slice(body);
    buf
}

fn encode_signal(
    serial: u32,
    path: &str,
    iface: &str,
    member: &str,
    sig: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(112 + body.len());
    buf.push(b'l');
    buf.push(MSG_SIGNAL);
    buf.push(FLAG_NO_REPLY_EXPECTED);
    buf.push(1);
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&serial.to_le_bytes());
    let fl_pos = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());
    let fstart = buf.len();

    put_header_field_str(&mut buf, FIELD_PATH, b'o', path);
    put_header_field_str(&mut buf, FIELD_INTERFACE, b's', iface);
    put_header_field_str(&mut buf, FIELD_MEMBER, b's', member);
    if let Some(s) = sig {
        put_header_field_sig(&mut buf, s);
    }
    let flen = (buf.len() - fstart) as u32;
    buf[fl_pos..fl_pos + 4].copy_from_slice(&flen.to_le_bytes());
    pad_to(&mut buf, 8);
    buf.extend_from_slice(body);
    buf
}

fn read_incoming_message<R: Read>(r: &mut R) -> io::Result<IncomingMsg> {
    let mut hdr = [0u8; 16];
    r.read_exact(&mut hdr)?;
    let le = match hdr[0] {
        b'l' => true,
        b'B' => false,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid dbus endian byte",
            ));
        }
    };
    let msg_type = hdr[1];
    let flags = hdr[2];
    let body_len = read_u32_endian(&hdr, 4, le)? as usize;
    let serial = read_u32_endian(&hdr, 8, le)?;
    let fields_len = read_u32_endian(&hdr, 12, le)? as usize;
    if fields_len > 64 * 1024 || body_len > 4 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dbus message exceeds size limit",
        ));
    }
    let pad = (8 - (fields_len % 8)) % 8;
    let mut fields_buf = vec![0u8; fields_len + pad];
    r.read_exact(&mut fields_buf)?;
    let mut body = vec![0u8; body_len];
    r.read_exact(&mut body)?;

    let mut path = None;
    let mut interface = None;
    let mut member = None;
    let mut sender = None;
    let mut reply_serial = None;

    let fields = &fields_buf[..fields_len];
    let mut off = 0usize;
    while off < fields.len() {
        off = align_up(off, 8);
        if off + 2 > fields.len() {
            break;
        }
        let code = fields[off];
        let slen = fields[off + 1] as usize;
        if off + 2 + slen + 1 > fields.len() {
            break;
        }
        let sig = &fields[off + 2..off + 2 + slen];
        off += 2 + slen + 1;
        match sig {
            b"u" => {
                off = align_up(off, 4);
                let Ok(val) = read_u32_endian(fields, off, le) else {
                    break;
                };
                off += 4;
                if code == FIELD_REPLY_SERIAL {
                    reply_serial = Some(val);
                }
            }
            b"s" | b"o" => {
                off = align_up(off, 4);
                let Ok(len) = read_u32_endian(fields, off, le) else {
                    break;
                };
                let len = len as usize;
                off += 4;
                if off + len > fields.len() {
                    break;
                }
                let val = String::from_utf8_lossy(&fields[off..off + len]).into_owned();
                off += len + 1;
                match code {
                    FIELD_PATH => path = Some(val),
                    FIELD_INTERFACE => interface = Some(val),
                    FIELD_MEMBER => member = Some(val),
                    FIELD_SENDER => sender = Some(val),
                    _ => {}
                }
            }
            b"g" => {
                if off >= fields.len() {
                    break;
                }
                let len = fields[off] as usize;
                off = off.saturating_add(1 + len + 1);
            }
            b"y" => off += 1,
            b"b" | b"i" | b"h" => off = align_up(off, 4) + 4,
            b"n" | b"q" => off = align_up(off, 2) + 2,
            b"x" | b"t" | b"d" => off = align_up(off, 8) + 8,
            _ => break,
        }
    }

    Ok(IncomingMsg {
        little_endian: le,
        msg_type,
        flags,
        serial,
        path,
        interface,
        member,
        sender,
        reply_serial,
        body,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedNotify {
    app_name: String,
    replaces_id: u32,
    summary: String,
    body: String,
    urgency: Urgency,
    expire_timeout: i32,
}

fn read_dbus_str(bytes: &[u8], off: &mut usize, le: bool) -> io::Result<String> {
    *off = align_up(*off, 4);
    let len = read_u32_endian(bytes, *off, le)? as usize;
    *off += 4;
    let slice = bytes
        .get(*off..*off + len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated dbus string"))?;
    let s = String::from_utf8_lossy(slice).into_owned();
    *off = off.saturating_add(len + 1);
    Ok(s)
}

fn parse_notify_body(body: &[u8], le: bool) -> io::Result<ParsedNotify> {
    let mut off = 0usize;
    let app_name = read_dbus_str(body, &mut off, le)?;
    off = align_up(off, 4);
    let replaces_id = read_u32_endian(body, off, le)?;
    off += 4;
    let _app_icon = read_dbus_str(body, &mut off, le)?;
    let summary = read_dbus_str(body, &mut off, le)?;
    let notif_body = read_dbus_str(body, &mut off, le)?;

    // actions: as (u32 byte length, 4-byte aligned elements).
    off = align_up(off, 4);
    let actions_len = read_u32_endian(body, off, le)? as usize;
    off = off.saturating_add(4 + actions_len);

    // hints: a{sv} (u32 byte length followed by 8-byte alignment for dict-entry elements).
    off = align_up(off, 4);
    let hints_len = read_u32_endian(body, off, le)? as usize;
    let hints_start = align_up(off + 4, 8);
    let hints_end = hints_start.saturating_add(hints_len);
    if hints_end > body.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated hints dict",
        ));
    }

    let urgency = extract_urgency_from_hints(body, hints_start, hints_end, le);

    off = align_up(hints_end, 4);
    let expire_timeout = read_u32_endian(body, off, le)? as i32;

    Ok(ParsedNotify {
        app_name,
        replaces_id,
        summary,
        body: notif_body,
        urgency,
        expire_timeout,
    })
}

fn extract_urgency_from_hints(body: &[u8], start: usize, end: usize, le: bool) -> Urgency {
    let mut off = start;
    while off < end {
        off = align_up(off, 8);
        if off >= end {
            break;
        }
        let Ok(key) = read_dbus_str(body, &mut off, le) else {
            break;
        };
        if off >= end {
            break;
        }
        let slen = body[off] as usize;
        if off + 1 + slen + 1 > end {
            break;
        }
        let sig = &body[off + 1..off + 1 + slen];
        off += 1 + slen + 1;
        match sig {
            b"y" => {
                if off >= end {
                    break;
                }
                let val = body[off];
                off += 1;
                if key == "urgency" {
                    return Urgency::from_byte(val);
                }
            }
            b"b" | b"i" | b"u" | b"h" => {
                off = align_up(off, 4);
                if off + 4 > end {
                    break;
                }
                let val = read_u32_endian(body, off, le).unwrap_or(1);
                off += 4;
                if key == "urgency" {
                    return Urgency::from_byte((val & 0xFF) as u8);
                }
            }
            b"n" | b"q" => {
                off = align_up(off, 2) + 2;
            }
            b"x" | b"t" | b"d" => {
                off = align_up(off, 8) + 8;
            }
            b"s" | b"o" => {
                if read_dbus_str(body, &mut off, le).is_err() {
                    break;
                }
            }
            b"g" => {
                if off >= end {
                    break;
                }
                let len = body[off] as usize;
                off += 1 + len + 1;
            }
            b"ay" | b"as" => {
                off = align_up(off, 4);
                let Ok(len) = read_u32_endian(body, off, le) else {
                    break;
                };
                off = off.saturating_add(4 + len as usize);
            }
            b"(iiibiiay)" => {
                // Freedesktop image-data / icon_data hint struct.
                off = align_up(off, 8) + 24;
                off = align_up(off, 4);
                let Ok(len) = read_u32_endian(body, off, le) else {
                    break;
                };
                off = off.saturating_add(4 + len as usize);
            }
            _ => break,
        }
    }
    Urgency::Normal
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::net::UnixListener;

    use super::*;

    fn encode_notify_body(
        app: &str,
        replaces: u32,
        summary: &str,
        body_txt: &str,
        urgency: Option<u8>,
        timeout: i32,
    ) -> Vec<u8> {
        let mut b = Vec::new();
        put_dbus_str(&mut b, app);
        pad_to(&mut b, 4);
        b.extend_from_slice(&replaces.to_le_bytes());
        put_dbus_str(&mut b, "");
        put_dbus_str(&mut b, summary);
        put_dbus_str(&mut b, body_txt);
        // Empty actions: as
        pad_to(&mut b, 4);
        b.extend_from_slice(&0u32.to_le_bytes());
        // hints: a{sv}
        pad_to(&mut b, 4);
        let len_pos = b.len();
        b.extend_from_slice(&0u32.to_le_bytes());
        pad_to(&mut b, 8);
        let start = b.len();
        if let Some(u) = urgency {
            pad_to(&mut b, 8);
            put_dbus_str(&mut b, "desktop-entry");
            b.extend_from_slice(&[1, b's', 0]);
            put_dbus_str(&mut b, "kitty");

            pad_to(&mut b, 8);
            put_dbus_str(&mut b, "urgency");
            b.extend_from_slice(&[1, b'y', 0, u]);
        }
        let hlen = (b.len() - start) as u32;
        b[len_pos..len_pos + 4].copy_from_slice(&hlen.to_le_bytes());
        pad_to(&mut b, 4);
        b.extend_from_slice(&(timeout as u32).to_le_bytes());
        b
    }

    #[test]
    fn parses_notify_args_urgency_hints_and_fullscreen_deferral() {
        let raw = encode_notify_body(
            "kitty",
            0,
            "<b>Build done</b>",
            "All &amp; <i>green</i>",
            Some(2),
            4000,
        );
        let parsed = parse_notify_body(&raw, true).unwrap();
        assert_eq!(parsed.app_name, "kitty");
        assert_eq!(parsed.urgency, Urgency::Critical);
        assert_eq!(parsed.expire_timeout, 4000);
        assert_eq!(sanitize_markup(&parsed.summary), "Build done");
        assert_eq!(sanitize_markup(&parsed.body), "All & green");

        let now = Instant::now();
        let mut q = NotificationQueue::new();
        q.push(
            Notification {
                id: 1,
                app_name: "steam".to_owned(),
                summary: "Friend online".to_owned(),
                body: String::new(),
                urgency: Urgency::Normal,
                timeout_ms: Some(5000),
                expires_at: None,
            },
            true,
            now,
        );
        assert!(q.is_empty());
        assert_eq!(q.deferred_count(), 1);

        q.push(
            Notification {
                id: 2,
                app_name: "power".to_owned(),
                summary: "Low battery".to_owned(),
                body: String::new(),
                urgency: Urgency::Critical,
                timeout_ms: Some(5000),
                expires_at: None,
            },
            true,
            now,
        );
        assert_eq!(q.visible().len(), 1);
        assert_eq!(q.visible()[0].id, 2);

        q.set_fullscreen(false, now);
        assert_eq!(q.visible().len(), 2);
        assert_eq!(q.deferred_count(), 0);

        let layout = compute_toast_layout(q.visible(), 3840, 2160, 48, 2).unwrap();
        let mut buf = vec![0u8; (layout.width as usize) * (layout.height as usize) * 4];
        render_notifications(q.visible(), &layout, 2, &mut buf);
        assert_eq!(hit_test_toast(&layout, (layout.card_spans[0].0 + 4) as i32), Some(0));
    }

    #[test]
    fn notification_server_claims_bus_name_and_handles_notify_over_unix_socket() {
        let sock_path = std::env::temp_dir().join(format!(
            "aether-notif-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let srv = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut r = BufReader::new(stream);
            let mut nul = [0u8; 1];
            r.read_exact(&mut nul).unwrap();
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            r.get_mut()
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
            line.clear();
            r.read_line(&mut line).unwrap();

            // 1. Hello
            let m1 = read_incoming_message(&mut r).unwrap();
            assert_eq!(m1.member.as_deref(), Some("Hello"));
            let mut hb = Vec::new();
            put_dbus_str(&mut hb, ":1.9");
            let rep1 = encode_reply(MSG_METHOD_RETURN, 1, None, m1.serial, None, Some("s"), &hb);
            r.get_mut().write_all(&rep1).unwrap();

            // 2. RequestName
            let m2 = read_incoming_message(&mut r).unwrap();
            assert_eq!(m2.member.as_deref(), Some("RequestName"));
            let rep2 = encode_reply(
                MSG_METHOD_RETURN,
                2,
                None,
                m2.serial,
                None,
                Some("u"),
                &1u32.to_le_bytes(),
            );
            r.get_mut().write_all(&rep2).unwrap();

            // 3. Send GetCapabilities from a simulated client
            let gc = encode_method_call(
                10,
                0,
                NOTIF_BUS_NAME,
                NOTIF_PATH,
                NOTIF_IFACE,
                "GetCapabilities",
                None,
                &[],
            );
            r.get_mut().write_all(&gc).unwrap();
            let gc_rep = read_incoming_message(&mut r).unwrap();
            assert_eq!(gc_rep.msg_type, MSG_METHOD_RETURN);
            assert_eq!(gc_rep.reply_serial, Some(10));

            // 4. Send Notify
            let nbody = encode_notify_body("dunstify", 0, "Hello", "World", Some(1), 3000);
            let ncall = encode_method_call(
                11,
                0,
                NOTIF_BUS_NAME,
                NOTIF_PATH,
                NOTIF_IFACE,
                "Notify",
                Some("susssasa{sv}i"),
                &nbody,
            );
            r.get_mut().write_all(&ncall).unwrap();
            let nrep = read_incoming_message(&mut r).unwrap();
            assert_eq!(nrep.msg_type, MSG_METHOD_RETURN);
            assert_eq!(nrep.reply_serial, Some(11));
            assert_eq!(read_u32_endian(&nrep.body, 0, true).unwrap(), 1);
        });

        let server = NotificationServer::start_on_socket(&sock_path).unwrap();
        let mut received = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            for ev in server.poll_events() {
                if let NotifEvent::Show(n) = ev {
                    received = Some(n);
                    break;
                }
            }
            if received.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let n = received.expect("expected Notify event");
        assert_eq!(n.id, 1);
        assert_eq!(n.app_name, "dunstify");
        assert_eq!(n.summary, "Hello");
        assert_eq!(n.body, "World");
        drop(server);
        srv.join().unwrap();
        let _ = fs::remove_file(&sock_path);
    }
}
