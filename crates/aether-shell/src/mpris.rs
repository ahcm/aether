//! Pure-Rust zero-dependency D-Bus v1 MPRIS2 media controller (`org.mpris.MediaPlayer2.Player`).
//!
//! Speaks D-Bus SASL `EXTERNAL` authentication and little-endian D-Bus wire framing directly over
//! the session bus Unix socket (`$DBUS_SESSION_BUS_ADDRESS` or `$XDG_RUNTIME_DIR/bus`), requiring
//! no `playerctl` binary or external D-Bus crate.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DBUS_DEST: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";
const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;

const FLAG_NO_REPLY_EXPECTED: u8 = 1;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SIGNATURE: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MprisCommand {
    PlayPause,
    Play,
    Pause,
    Next,
    Previous,
    Stop,
}

impl MprisCommand {
    pub fn member(self) -> &'static str {
        match self {
            Self::PlayPause => "PlayPause",
            Self::Play => "Play",
            Self::Pause => "Pause",
            Self::Next => "Next",
            Self::Previous => "Previous",
            Self::Stop => "Stop",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PlayPause => "PLAY/PAUSE",
            Self::Play => "PLAY",
            Self::Pause => "PAUSE",
            Self::Next => "NEXT",
            Self::Previous => "PREV",
            Self::Stop => "STOP",
        }
    }
}

/// Discovers active MPRIS2 players on the session D-Bus, picks the best target (`Playing` >
/// `Paused` > first available), sends `cmd`, and returns the player's short name.
pub fn send_mpris_command(cmd: MprisCommand) -> Result<String, String> {
    let sock_path = resolve_session_bus_path()
        .ok_or_else(|| "no session dbus socket".to_owned())?;
    send_mpris_command_on_socket(&sock_path, cmd)
}

/// Sends an MPRIS2 command against an explicit D-Bus Unix socket path (also used by tests).
pub fn send_mpris_command_on_socket(sock_path: &Path, cmd: MprisCommand) -> Result<String, String> {
    let mut conn = DbusConn::connect(sock_path).map_err(|e| format!("dbus connect: {e}"))?;
    let names = conn
        .list_names()
        .map_err(|e| format!("dbus list_names: {e}"))?;
    let players: Vec<String> = names
        .into_iter()
        .filter(|n| n.starts_with(MPRIS_PREFIX))
        .collect();
    if players.is_empty() {
        return Err("no mpris player".to_owned());
    }

    let target = pick_best_player(&mut conn, &players);
    conn.call_no_reply(&target, MPRIS_PATH, MPRIS_PLAYER_IFACE, cmd.member())
        .map_err(|e| format!("mpris {}: {e}", cmd.member()))?;
    Ok(short_player_name(&target))
}

fn pick_best_player(conn: &mut DbusConn, players: &[String]) -> String {
    if players.len() == 1 {
        return players[0].clone();
    }
    let mut paused_candidate: Option<&str> = None;
    for name in players {
        if let Ok(status) = conn.get_string_property(name, MPRIS_PATH, MPRIS_PLAYER_IFACE, "PlaybackStatus") {
            if status == "Playing" {
                return name.clone();
            }
            if status == "Paused" && paused_candidate.is_none() {
                paused_candidate = Some(name.as_str());
            }
        }
    }
    paused_candidate
        .map(str::to_owned)
        .unwrap_or_else(|| players[0].clone())
}

/// Extracts a concise uppercase display name from `org.mpris.MediaPlayer2.<name>[.instance...]`.
pub fn short_player_name(bus_name: &str) -> String {
    let tail = bus_name.strip_prefix(MPRIS_PREFIX).unwrap_or(bus_name);
    let head = tail.split('.').next().unwrap_or(tail);
    let mut out = String::new();
    for ch in head.chars().take(16) {
        let up = ch.to_ascii_uppercase();
        if up.is_ascii_alphanumeric() || matches!(up, '-' | '_') {
            out.push(up);
        }
    }
    if out.is_empty() {
        "PLAYER".to_owned()
    } else {
        out
    }
}

/// Parses a `DBUS_SESSION_BUS_ADDRESS` string (e.g. `unix:path=/run/user/1000/bus`) for a
/// filesystem Unix socket path.
pub fn parse_dbus_unix_path(addr: &str) -> Option<PathBuf> {
    for entry in addr.split(';') {
        let Some(rest) = entry.trim().strip_prefix("unix:") else {
            continue;
        };
        for kv in rest.split(',') {
            if let Some(raw) = kv.strip_prefix("path=") {
                let decoded = percent_decode(raw);
                if !decoded.is_empty() {
                    return Some(PathBuf::from(decoded));
                }
            }
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn hex_encode_ascii(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub(crate) fn current_uid_string() -> Option<String> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let uid = rest.split_whitespace().next()?;
            if !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()) {
                return Some(uid.to_owned());
            }
        }
    }
    None
}

pub(crate) fn resolve_session_bus_path() -> Option<PathBuf> {
    if let Ok(addr) = env::var("DBUS_SESSION_BUS_ADDRESS") {
        if let Some(p) = parse_dbus_unix_path(&addr) {
            if p.exists() {
                return Some(p);
            }
        }
    }
    if let Ok(rt) = env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(rt).join("bus");
        if p.exists() {
            return Some(p);
        }
    }
    if let Some(uid) = current_uid_string() {
        let p = PathBuf::from(format!("/run/user/{uid}/bus"));
        if p.exists() {
            return Some(p);
        }
    }
    None
}

struct DbusConn {
    reader: BufReader<UnixStream>,
    serial: u32,
}

impl DbusConn {
    fn connect(path: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        let timeout = Duration::from_millis(250);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let mut conn = Self {
            reader: BufReader::new(stream),
            serial: 0,
        };
        conn.sasl_auth()?;
        // Mandatory initial org.freedesktop.DBus.Hello() handshake on every connection.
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
        {
            let w = self.reader.get_mut();
            w.write_all(b"BEGIN\r\n")?;
            w.flush()?;
        }
        Ok(())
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
            let msg = read_message(&mut self.reader)?;
            if msg.reply_serial == Some(serial) {
                return match msg.msg_type {
                    MSG_METHOD_RETURN => Ok((msg.little_endian, msg.body)),
                    MSG_ERROR => Err(io::Error::other("dbus error reply")),
                    _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply type")),
                };
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "no dbus reply"))
    }

    fn call_no_reply(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
    ) -> io::Result<()> {
        let serial = self.next_serial();
        let pkt = encode_method_call(
            serial,
            FLAG_NO_REPLY_EXPECTED,
            dest,
            path,
            iface,
            member,
            None,
            &[],
        );
        let w = self.reader.get_mut();
        w.write_all(&pkt)?;
        w.flush()
    }

    fn list_names(&mut self) -> io::Result<Vec<String>> {
        let (le, body) =
            self.call_with_reply(DBUS_DEST, DBUS_PATH, DBUS_IFACE, "ListNames", None, &[])?;
        decode_string_array(&body, le)
    }

    fn get_string_property(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        prop: &str,
    ) -> io::Result<String> {
        let mut body = Vec::new();
        put_dbus_str(&mut body, iface);
        put_dbus_str(&mut body, prop);
        let (le, reply) = self.call_with_reply(
            dest,
            path,
            DBUS_PROPS_IFACE,
            "Get",
            Some("ss"),
            &body,
        )?;
        decode_variant_string(&reply, le)
    }
}

pub(crate) fn pad_to(buf: &mut Vec<u8>, align: usize) {
    let rem = buf.len() % align;
    if rem != 0 {
        buf.resize(buf.len() + (align - rem), 0);
    }
}

pub(crate) fn align_up(off: usize, align: usize) -> usize {
    let rem = off % align;
    if rem == 0 { off } else { off + (align - rem) }
}

pub(crate) fn put_dbus_str(buf: &mut Vec<u8>, s: &str) {
    pad_to(buf, 4);
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

pub(crate) fn put_header_field_str(buf: &mut Vec<u8>, code: u8, sig_char: u8, val: &str) {
    pad_to(buf, 8);
    buf.push(code);
    buf.push(1);
    buf.push(sig_char);
    buf.push(0);
    put_dbus_str(buf, val);
}

pub(crate) fn put_header_field_sig(buf: &mut Vec<u8>, val: &str) {
    pad_to(buf, 8);
    buf.push(FIELD_SIGNATURE);
    buf.push(1);
    buf.push(b'g');
    buf.push(0);
    buf.push(val.len() as u8);
    buf.extend_from_slice(val.as_bytes());
    buf.push(0);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_method_call(
    serial: u32,
    flags: u8,
    dest: &str,
    path: &str,
    iface: &str,
    member: &str,
    sig: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128 + body.len());
    buf.push(b'l');
    buf.push(MSG_METHOD_CALL);
    buf.push(flags);
    buf.push(1);
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&serial.to_le_bytes());
    // Placeholder for header-fields array byte length.
    let fields_len_pos = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());
    let fields_start = buf.len();

    put_header_field_str(&mut buf, FIELD_PATH, b'o', path);
    put_header_field_str(&mut buf, FIELD_INTERFACE, b's', iface);
    put_header_field_str(&mut buf, FIELD_MEMBER, b's', member);
    put_header_field_str(&mut buf, FIELD_DESTINATION, b's', dest);
    if let Some(s) = sig {
        put_header_field_sig(&mut buf, s);
    }

    let fields_len = (buf.len() - fields_start) as u32;
    buf[fields_len_pos..fields_len_pos + 4].copy_from_slice(&fields_len.to_le_bytes());
    pad_to(&mut buf, 8);
    buf.extend_from_slice(body);
    buf
}

struct DecodedMsg {
    little_endian: bool,
    msg_type: u8,
    reply_serial: Option<u32>,
    body: Vec<u8>,
}

pub(crate) fn read_u32_endian(bytes: &[u8], off: usize, le: bool) -> io::Result<u32> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u32"))?;
    let arr: [u8; 4] = slice.try_into().unwrap();
    Ok(if le {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    })
}

fn read_message<R: Read>(r: &mut R) -> io::Result<DecodedMsg> {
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
    let body_len = read_u32_endian(&hdr, 4, le)? as usize;
    let fields_len = read_u32_endian(&hdr, 12, le)? as usize;
    if fields_len > 64 * 1024 || body_len > 2 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dbus message exceeds size limit",
        ));
    }
    let pad = (8 - (fields_len % 8)) % 8;
    let mut fields_buf = vec![0u8; fields_len + pad];
    r.read_exact(&mut fields_buf)?;
    let reply_serial = parse_reply_serial(&fields_buf[..fields_len], le);
    let mut body = vec![0u8; body_len];
    r.read_exact(&mut body)?;
    Ok(DecodedMsg {
        little_endian: le,
        msg_type,
        reply_serial,
        body,
    })
}

fn parse_reply_serial(fields: &[u8], le: bool) -> Option<u32> {
    let mut off = 0usize;
    while off < fields.len() {
        off = align_up(off, 8);
        if off + 2 > fields.len() {
            break;
        }
        let code = fields[off];
        let sig_len = fields[off + 1] as usize;
        let sig_start = off + 2;
        if sig_start + sig_len + 1 > fields.len() {
            break;
        }
        let sig = &fields[sig_start..sig_start + sig_len];
        off = sig_start + sig_len + 1;
        match sig {
            b"u" => {
                off = align_up(off, 4);
                let val = read_u32_endian(fields, off, le).ok()?;
                off += 4;
                if code == FIELD_REPLY_SERIAL {
                    return Some(val);
                }
            }
            b"s" | b"o" => {
                off = align_up(off, 4);
                let len = read_u32_endian(fields, off, le).ok()? as usize;
                off = off.checked_add(4)?.checked_add(len)?.checked_add(1)?;
            }
            b"g" => {
                if off >= fields.len() {
                    break;
                }
                let len = fields[off] as usize;
                off = off.checked_add(1)?.checked_add(len)?.checked_add(1)?;
            }
            b"y" => off += 1,
            b"b" | b"i" | b"h" => {
                off = align_up(off, 4) + 4;
            }
            b"n" | b"q" => {
                off = align_up(off, 2) + 2;
            }
            b"x" | b"t" | b"d" => {
                off = align_up(off, 8) + 8;
            }
            _ => break,
        }
    }
    None
}

pub(crate) fn decode_string_array(body: &[u8], le: bool) -> io::Result<Vec<String>> {
    if body.len() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated string array length",
        ));
    }
    let arr_len = read_u32_endian(body, 0, le)? as usize;
    let end = (4 + arr_len).min(body.len());
    let mut off = 4usize;
    let mut out = Vec::new();
    while off < end {
        off = align_up(off, 4);
        if off + 4 > end {
            break;
        }
        let slen = read_u32_endian(body, off, le)? as usize;
        off += 4;
        if off + slen > end {
            break;
        }
        if let Ok(s) = std::str::from_utf8(&body[off..off + slen]) {
            out.push(s.to_owned());
        }
        off += slen + 1;
    }
    Ok(out)
}

pub(crate) fn decode_variant_string(body: &[u8], le: bool) -> io::Result<String> {
    if body.len() < 3 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated variant",
        ));
    }
    let sig_len = body[0] as usize;
    let sig_end = 1 + sig_len;
    if sig_end >= body.len() || &body[1..sig_end] != b"s" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "variant is not string",
        ));
    }
    let mut off = align_up(sig_end + 1, 4);
    let slen = read_u32_endian(body, off, le)? as usize;
    off += 4;
    let bytes = body
        .get(off..off + slen)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated variant string"))?;
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf8"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;

    fn encode_method_return(reply_serial: u32, sig: Option<&str>, body: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.push(b'l');
        buf.push(MSG_METHOD_RETURN);
        buf.push(0);
        buf.push(1);
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(reply_serial + 100).to_le_bytes());
        let fl_pos = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        let fstart = buf.len();
        // Field 5: REPLY_SERIAL (u32)
        pad_to(&mut buf, 8);
        buf.push(FIELD_REPLY_SERIAL);
        buf.push(1);
        buf.push(b'u');
        buf.push(0);
        pad_to(&mut buf, 4);
        buf.extend_from_slice(&reply_serial.to_le_bytes());
        if let Some(s) = sig {
            put_header_field_sig(&mut buf, s);
        }
        let flen = (buf.len() - fstart) as u32;
        buf[fl_pos..fl_pos + 4].copy_from_slice(&flen.to_le_bytes());
        pad_to(&mut buf, 8);
        buf.extend_from_slice(body);
        buf
    }

    fn encode_string_array_body(items: &[&str]) -> Vec<u8> {
        let mut arr = Vec::new();
        for s in items {
            put_dbus_str(&mut arr, s);
        }
        let mut body = Vec::new();
        body.extend_from_slice(&(arr.len() as u32).to_le_bytes());
        body.extend_from_slice(&arr);
        body
    }

    fn encode_variant_string_body(s: &str) -> Vec<u8> {
        let mut body = vec![1, b's', 0];
        put_dbus_str(&mut body, s);
        body
    }

    fn extract_header_str_field(fields: &[u8], target: u8) -> Option<String> {
        let mut off = 0usize;
        while off < fields.len() {
            off = align_up(off, 8);
            if off + 2 > fields.len() {
                break;
            }
            let code = fields[off];
            let slen = fields[off + 1] as usize;
            let sig = &fields[off + 2..off + 2 + slen];
            off += 2 + slen + 1;
            match sig {
                b"s" | b"o" => {
                    off = align_up(off, 4);
                    let len = read_u32_endian(fields, off, true).ok()? as usize;
                    off += 4;
                    let val = std::str::from_utf8(&fields[off..off + len]).ok()?;
                    off += len + 1;
                    if code == target {
                        return Some(val.to_owned());
                    }
                }
                b"g" => {
                    let len = fields[off] as usize;
                    off += 1 + len + 1;
                }
                b"u" => {
                    off = align_up(off, 4) + 4;
                }
                _ => break,
            }
        }
        None
    }

    #[test]
    fn parses_dbus_address_and_short_player_names() {
        assert_eq!(
            parse_dbus_unix_path("unix:path=/run/user/1000/bus"),
            Some(PathBuf::from("/run/user/1000/bus"))
        );
        assert_eq!(
            parse_dbus_unix_path("unix:abstract=/tmp/x;unix:path=/tmp/my%20bus,guid=abc"),
            Some(PathBuf::from("/tmp/my bus"))
        );
        assert_eq!(
            short_player_name("org.mpris.MediaPlayer2.firefox.instance_1_42"),
            "FIREFOX"
        );
        assert_eq!(short_player_name("org.mpris.MediaPlayer2.mpv"), "MPV");
    }

    #[test]
    fn mpris_client_selects_playing_player_over_paused_via_mock_dbus() {
        let sock_path = std::env::temp_dir().join(format!(
            "aether-mpris-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let received = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let recv_srv = Arc::clone(&received);

        let srv = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut r = BufReader::new(stream);
            // Read leading NUL byte + AUTH line + BEGIN line.
            let mut nul = [0u8; 1];
            r.read_exact(&mut nul).unwrap();
            assert_eq!(nul[0], 0);
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            assert!(line.starts_with("AUTH EXTERNAL"));
            r.get_mut()
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
            line.clear();
            r.read_line(&mut line).unwrap();
            assert_eq!(line, "BEGIN\r\n");

            for _ in 0..5 {
                let mut hdr = [0u8; 16];
                if r.read_exact(&mut hdr).is_err() {
                    break;
                }
                let body_len = read_u32_endian(&hdr, 4, true).unwrap() as usize;
                let serial = read_u32_endian(&hdr, 8, true).unwrap();
                let fields_len = read_u32_endian(&hdr, 12, true).unwrap() as usize;
                let pad = (8 - (fields_len % 8)) % 8;
                let mut fbuf = vec![0u8; fields_len + pad];
                r.read_exact(&mut fbuf).unwrap();
                let mut body = vec![0u8; body_len];
                r.read_exact(&mut body).unwrap();

                let dest = extract_header_str_field(&fbuf[..fields_len], FIELD_DESTINATION)
                    .unwrap_or_default();
                let member =
                    extract_header_str_field(&fbuf[..fields_len], FIELD_MEMBER).unwrap_or_default();
                match member.as_str() {
                    "Hello" => {
                        let mut b = Vec::new();
                        put_dbus_str(&mut b, ":1.42");
                        // Emit an unrelated signal before the reply to verify filtering.
                        let sig_msg = encode_method_call(999, 0, ":1.42", DBUS_PATH, DBUS_IFACE, "NameAcquired", None, &[]);
                        r.get_mut().write_all(&sig_msg).unwrap();
                        let rep = encode_method_return(serial, Some("s"), &b);
                        r.get_mut().write_all(&rep).unwrap();
                    }
                    "ListNames" => {
                        let b = encode_string_array_body(&[
                            "org.freedesktop.DBus",
                            "org.mpris.MediaPlayer2.firefox.instance_1",
                            "org.mpris.MediaPlayer2.mpv",
                        ]);
                        let rep = encode_method_return(serial, Some("as"), &b);
                        r.get_mut().write_all(&rep).unwrap();
                    }
                    "Get" => {
                        let status = if dest.ends_with(".mpv") {
                            "Playing"
                        } else {
                            "Paused"
                        };
                        let b = encode_variant_string_body(status);
                        let rep = encode_method_return(serial, Some("v"), &b);
                        r.get_mut().write_all(&rep).unwrap();
                    }
                    _ => {
                        recv_srv.lock().unwrap().push((dest, member));
                        break;
                    }
                }
            }
        });

        let player = send_mpris_command_on_socket(&sock_path, MprisCommand::PlayPause).unwrap();
        assert_eq!(player, "MPV");
        srv.join().unwrap();
        let _ = fs::remove_file(&sock_path);

        let calls = received.lock().unwrap();
        assert_eq!(
            calls.as_slice(),
            &[("org.mpris.MediaPlayer2.mpv".to_owned(), "PlayPause".to_owned())]
        );
    }
}
