//! Deterministic little-endian binary framing and primitive encoders/decoders.
//!
//! Frame layout (16-byte header + payload):
//!   [0..4]   magic = b"AETH"
//!   [4..6]   version = 1 (u16 LE)
//!   [6..8]   msg_type (u16 LE)
//!   [8..12]  payload_len (u32 LE, <= MAX_PAYLOAD_BYTES)
//!   [12..14] fd_count (u16 LE, <= MAX_FDS_PER_MSG)
//!   [14..16] reserved = 0 (u16 LE)

use std::fmt;

pub const FRAME_MAGIC: [u8; 4] = *b"AETH";
pub const FRAME_VERSION: u16 = 1;
pub const FRAME_HEADER_LEN: usize = 16;
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_FDS_PER_MSG: usize = 8;
pub const MAX_STRING_BYTES: usize = 1024;
pub const MAX_VEC_ITEMS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    InvalidMagic,
    UnsupportedVersion(u16),
    PayloadTooLarge(usize),
    TooManyFds(usize),
    LengthMismatch { expected: usize, actual: usize },
    FdCountMismatch { expected: usize, actual: usize },
    UnexpectedEof,
    TrailingBytes(usize),
    InvalidDiscriminant(&'static str, u32),
    InvalidUtf8,
    StringTooLong(usize),
    VecTooLong(usize),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for WireError {}

pub fn encode_frame(msg_type: u16, payload: &[u8], fd_count: usize) -> Result<Vec<u8>, WireError> {
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(WireError::PayloadTooLarge(payload.len()));
    }
    if fd_count > MAX_FDS_PER_MSG {
        return Err(WireError::TooManyFds(fd_count));
    }
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&FRAME_MAGIC);
    out.extend_from_slice(&FRAME_VERSION.to_le_bytes());
    out.extend_from_slice(&msg_type.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&(fd_count as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

pub fn decode_frame<'a>(
    bytes: &'a [u8],
    actual_fds: usize,
) -> Result<(u16, &'a [u8]), WireError> {
    if bytes.len() < FRAME_HEADER_LEN {
        return Err(WireError::UnexpectedEof);
    }
    if bytes[0..4] != FRAME_MAGIC {
        return Err(WireError::InvalidMagic);
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != FRAME_VERSION {
        return Err(WireError::UnsupportedVersion(version));
    }
    let msg_type = u16::from_le_bytes([bytes[6], bytes[7]]);
    let payload_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let fd_count = u16::from_le_bytes([bytes[12], bytes[13]]) as usize;
    if payload_len > MAX_PAYLOAD_BYTES {
        return Err(WireError::PayloadTooLarge(payload_len));
    }
    if fd_count > MAX_FDS_PER_MSG {
        return Err(WireError::TooManyFds(fd_count));
    }
    if bytes.len() - FRAME_HEADER_LEN != payload_len {
        return Err(WireError::LengthMismatch {
            expected: payload_len,
            actual: bytes.len() - FRAME_HEADER_LEN,
        });
    }
    if actual_fds != fd_count {
        return Err(WireError::FdCountMismatch {
            expected: fd_count,
            actual: actual_fds,
        });
    }
    Ok((msg_type, &bytes[FRAME_HEADER_LEN..]))
}

pub struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn put_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn put_bool(&mut self, v: bool) {
        self.put_u8(u8::from(v));
    }

    pub fn put_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_fixed<const N: usize>(&mut self, bytes: &[u8; N]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn put_str(&mut self, s: &str) -> Result<(), WireError> {
        if s.len() > MAX_STRING_BYTES {
            return Err(WireError::StringTooLong(s.len()));
        }
        self.put_u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn finish(&self) -> Result<(), WireError> {
        if self.pos != self.buf.len() {
            return Err(WireError::TrailingBytes(self.buf.len() - self.pos));
        }
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        if self.buf.len().saturating_sub(self.pos) < n {
            return Err(WireError::UnexpectedEof);
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    pub fn get_u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }

    pub fn get_bool(&mut self) -> Result<bool, WireError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(WireError::InvalidDiscriminant("bool", u32::from(other))),
        }
    }

    pub fn get_u16(&mut self) -> Result<u16, WireError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn get_u32(&mut self) -> Result<u32, WireError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn get_i32(&mut self) -> Result<i32, WireError> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn get_u64(&mut self) -> Result<u64, WireError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub fn get_fixed<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let b = self.take(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(b);
        Ok(out)
    }

    pub fn get_str(&mut self) -> Result<String, WireError> {
        let len = self.get_u32()? as usize;
        if len > MAX_STRING_BYTES {
            return Err(WireError::StringTooLong(len));
        }
        let b = self.take(len)?;
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|_| WireError::InvalidUtf8)
    }
}
