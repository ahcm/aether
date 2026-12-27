//! Profile A: Low-latency capture stream framing, hardware-encoder hook,
//! and lossless damage-rect XOR+RLE delta encoding.

use aether_wire::Rect;

pub const PACKET_MAGIC: [u8; 4] = *b"AECA";
pub const PACKET_HEADER_LEN: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CodecId {
    DeltaXorRle = 1,
    H264Hw = 2,
    Av1Hw = 3,
}

impl CodecId {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::DeltaXorRle),
            2 => Some(Self::H264Hw),
            3 => Some(Self::Av1Hw),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileAError {
    DimensionMismatch,
    CorruptPacket,
    HardwareReadbackForbidden,
}

pub struct CaptureInput<'a> {
    pub frame_seq: u64,
    pub pts_ns: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: &'a [u32],
    pub damage: &'a [Rect],
    pub redacted: bool,
    pub force_keyframe: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPacket {
    pub frame_seq: u64,
    pub pts_ns: u64,
    pub width: u32,
    pub height: u32,
    pub codec: CodecId,
    pub keyframe: bool,
    pub redacted: bool,
    pub damage_rects: Vec<Rect>,
    pub payload: Vec<u8>,
}

impl EncodedPacket {
    /// Serializes packet into QUIC/WebRTC-compatible binary datagram framing.
    pub fn to_bytes(&self) -> Vec<u8> {
        let dmg_bytes = self.damage_rects.len() * 16;
        let mut out = Vec::with_capacity(PACKET_HEADER_LEN + dmg_bytes + self.payload.len());
        out.extend_from_slice(&PACKET_MAGIC);
        out.push(self.codec as u8);
        let flags = (u8::from(self.keyframe)) | (u8::from(self.redacted) << 1);
        out.push(flags);
        out.extend_from_slice(&(self.damage_rects.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.frame_seq.to_le_bytes());
        out.extend_from_slice(&self.pts_ns.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        for r in &self.damage_rects {
            out.extend_from_slice(&r.x.to_le_bytes());
            out.extend_from_slice(&r.y.to_le_bytes());
            out.extend_from_slice(&r.width.to_le_bytes());
            out.extend_from_slice(&r.height.to_le_bytes());
        }
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ProfileAError> {
        if bytes.len() < PACKET_HEADER_LEN || bytes[0..4] != PACKET_MAGIC {
            return Err(ProfileAError::CorruptPacket);
        }
        let codec = CodecId::from_u8(bytes[4]).ok_or(ProfileAError::CorruptPacket)?;
        let flags = bytes[5];
        let keyframe = (flags & 1) != 0;
        let redacted = (flags & 2) != 0;
        let dmg_count = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
        let frame_seq = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let pts_ns = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let width = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let height = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        let dmg_end = PACKET_HEADER_LEN + dmg_count * 16;
        if bytes.len() < dmg_end {
            return Err(ProfileAError::CorruptPacket);
        }
        let mut damage_rects = Vec::with_capacity(dmg_count);
        for i in 0..dmg_count {
            let o = PACKET_HEADER_LEN + i * 16;
            damage_rects.push(Rect {
                x: i32::from_le_bytes(bytes[o..o + 4].try_into().unwrap()),
                y: i32::from_le_bytes(bytes[o + 4..o + 8].try_into().unwrap()),
                width: u32::from_le_bytes(bytes[o + 8..o + 12].try_into().unwrap()),
                height: u32::from_le_bytes(bytes[o + 12..o + 16].try_into().unwrap()),
            });
        }
        Ok(Self {
            frame_seq,
            pts_ns,
            width,
            height,
            codec,
            keyframe,
            redacted,
            damage_rects,
            payload: bytes[dmg_end..].to_vec(),
        })
    }
}

pub trait VideoEncoder {
    fn encode_frame(&mut self, input: &CaptureInput<'_>) -> Result<EncodedPacket, ProfileAError>;
}

/// Clamps damage rects to output bounds and coalesces overlapping/adjacent regions.
pub fn coalesce_damage_rects(rects: &[Rect], width: u32, height: u32, max_rects: usize) -> Vec<Rect> {
    let mut clamped: Vec<Rect> = rects
        .iter()
        .filter_map(|r| {
            let x0 = r.x.clamp(0, width as i32);
            let y0 = r.y.clamp(0, height as i32);
            let x1 = r.x.saturating_add(r.width as i32).clamp(0, width as i32);
            let y1 = r.y.saturating_add(r.height as i32).clamp(0, height as i32);
            if x1 > x0 && y1 > y0 {
                Some(Rect {
                    x: x0,
                    y: y0,
                    width: (x1 - x0) as u32,
                    height: (y1 - y0) as u32,
                })
            } else {
                None
            }
        })
        .collect();

    if clamped.is_empty() {
        return Vec::new();
    }

    // Merge overlapping or touching rectangles.
    let mut merged: Vec<Rect> = Vec::with_capacity(clamped.len());
    'outer: for r in clamped.drain(..) {
        for existing in &mut merged {
            if rects_touch_or_overlap(*existing, r) {
                *existing = rect_union(*existing, r);
                continue 'outer;
            }
        }
        merged.push(r);
    }

    if merged.len() > max_rects && max_rects > 0 {
        let mut union = merged[0];
        for r in &merged[1..] {
            union = rect_union(union, *r);
        }
        return vec![union];
    }
    merged
}

fn rects_touch_or_overlap(a: Rect, b: Rect) -> bool {
    let ax1 = a.x + a.width as i32;
    let ay1 = a.y + a.height as i32;
    let bx1 = b.x + b.width as i32;
    let by1 = b.y + b.height as i32;
    a.x <= bx1 && ax1 >= b.x && a.y <= by1 && ay1 >= b.y
}

fn rect_union(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (a.x + a.width as i32).max(b.x + b.width as i32);
    let y1 = (a.y + a.height as i32).max(b.y + b.height as i32);
    Rect {
        x: x0,
        y: y0,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    }
}

/// Lossless damage-rect XOR + RLE delta encoder for low-bandwidth desktop/UI capture.
pub struct DeltaStreamEncoder {
    width: u32,
    height: u32,
    reference: Vec<u32>,
    has_reference: bool,
}

impl DeltaStreamEncoder {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            reference: vec![0u32; (width as usize) * (height as usize)],
            has_reference: false,
        }
    }
}

impl VideoEncoder for DeltaStreamEncoder {
    fn encode_frame(&mut self, input: &CaptureInput<'_>) -> Result<EncodedPacket, ProfileAError> {
        if input.width != self.width
            || input.height != self.height
            || input.pixels.len() != (self.width as usize) * (self.height as usize)
        {
            return Err(ProfileAError::DimensionMismatch);
        }
        let keyframe = input.force_keyframe || !self.has_reference;
        if keyframe {
            self.reference.fill(0);
        }

        let rects = if keyframe {
            vec![Rect {
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            }]
        } else {
            coalesce_damage_rects(input.damage, self.width, self.height, 16)
        };

        let mut payload = Vec::new();
        let w = self.width as usize;

        for r in &rects {
            let x0 = r.x as usize;
            let y0 = r.y as usize;
            let rw = r.width as usize;
            let rh = r.height as usize;

            let mut run_val = 0u32;
            let mut run_len = 0u16;

            for y in y0..y0 + rh {
                let row = y * w;
                for x in x0..x0 + rw {
                    let idx = row + x;
                    let cur = input.pixels[idx];
                    let delta = cur ^ self.reference[idx];
                    self.reference[idx] = cur;

                    if run_len == 0 {
                        run_val = delta;
                        run_len = 1;
                    } else if delta == run_val && run_len < u16::MAX {
                        run_len += 1;
                    } else {
                        payload.extend_from_slice(&run_len.to_le_bytes());
                        payload.extend_from_slice(&run_val.to_le_bytes());
                        run_val = delta;
                        run_len = 1;
                    }
                }
            }
            if run_len > 0 {
                payload.extend_from_slice(&run_len.to_le_bytes());
                payload.extend_from_slice(&run_val.to_le_bytes());
            }
        }

        self.has_reference = true;
        Ok(EncodedPacket {
            frame_seq: input.frame_seq,
            pts_ns: input.pts_ns,
            width: self.width,
            height: self.height,
            codec: CodecId::DeltaXorRle,
            keyframe,
            redacted: input.redacted,
            damage_rects: rects,
            payload,
        })
    }
}

pub struct DeltaStreamDecoder {
    width: u32,
    height: u32,
    framebuffer: Vec<u32>,
}

impl DeltaStreamDecoder {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            framebuffer: vec![0u32; (width as usize) * (height as usize)],
        }
    }

    pub fn framebuffer(&self) -> &[u32] {
        &self.framebuffer
    }

    pub fn decode_packet(&mut self, pkt: &EncodedPacket) -> Result<(), ProfileAError> {
        if pkt.codec != CodecId::DeltaXorRle
            || pkt.width != self.width
            || pkt.height != self.height
        {
            return Err(ProfileAError::DimensionMismatch);
        }
        if pkt.keyframe {
            self.framebuffer.fill(0);
        }
        if pkt.payload.len() % 6 != 0 {
            return Err(ProfileAError::CorruptPacket);
        }

        let mut cursor = 0usize;
        let w = self.width as usize;

        for r in &pkt.damage_rects {
            let x0 = r.x.max(0) as usize;
            let y0 = r.y.max(0) as usize;
            let rw = r.width as usize;
            let rh = r.height as usize;
            if x0 + rw > self.width as usize || y0 + rh > self.height as usize {
                return Err(ProfileAError::CorruptPacket);
            }
            let total_pixels = rw * rh;
            let mut decoded = 0usize;

            while decoded < total_pixels {
                if cursor + 6 > pkt.payload.len() {
                    return Err(ProfileAError::CorruptPacket);
                }
                let run_len = u16::from_le_bytes([pkt.payload[cursor], pkt.payload[cursor + 1]]) as usize;
                let xor_val = u32::from_le_bytes([
                    pkt.payload[cursor + 2],
                    pkt.payload[cursor + 3],
                    pkt.payload[cursor + 4],
                    pkt.payload[cursor + 5],
                ]);
                cursor += 6;
                if run_len == 0 || decoded + run_len > total_pixels {
                    return Err(ProfileAError::CorruptPacket);
                }
                for _ in 0..run_len {
                    let ly = decoded / rw;
                    let lx = decoded % rw;
                    self.framebuffer[(y0 + ly) * w + (x0 + lx)] ^= xor_val;
                    decoded += 1;
                }
            }
        }
        if cursor != pkt.payload.len() {
            return Err(ProfileAError::CorruptPacket);
        }
        Ok(())
    }
}

/// Hardware encoder adapter stub (VA-API / NVENC / V4L2 M2M DMA-BUF submission contract).
pub struct HwEncoderStub {
    pub codec: CodecId,
    pub bitrate_kbps: u32,
    pub encoded_frames: u64,
}

impl HwEncoderStub {
    pub fn new(codec: CodecId, bitrate_kbps: u32) -> Self {
        Self {
            codec,
            bitrate_kbps,
            encoded_frames: 0,
        }
    }
}

impl VideoEncoder for HwEncoderStub {
    fn encode_frame(&mut self, input: &CaptureInput<'_>) -> Result<EncodedPacket, ProfileAError> {
        let rects = coalesce_damage_rects(input.damage, input.width, input.height, 8);
        self.encoded_frames += 1;
        // Emit deterministic NAL/OBU header placeholder representing hardware bitstream handoff.
        let mut payload = Vec::with_capacity(16);
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        payload.extend_from_slice(&self.bitrate_kbps.to_le_bytes());
        payload.extend_from_slice(&input.frame_seq.to_le_bytes());
        Ok(EncodedPacket {
            frame_seq: input.frame_seq,
            pts_ns: input.pts_ns,
            width: input.width,
            height: input.height,
            codec: self.codec,
            keyframe: input.force_keyframe || self.encoded_frames == 1,
            redacted: input.redacted,
            damage_rects: rects,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_encoder_roundtrip_and_bandwidth_reduction() {
        let (w, h) = (128u32, 128u32);
        let mut enc = DeltaStreamEncoder::new(w, h);
        let mut dec = DeltaStreamDecoder::new(w, h);

        let mut frame = vec![0xFF10_2030u32; (w * h) as usize];
        let pkt1 = enc
            .encode_frame(&CaptureInput {
                frame_seq: 1,
                pts_ns: 16_666_666,
                width: w,
                height: h,
                pixels: &frame,
                damage: &[],
                redacted: false,
                force_keyframe: true,
            })
            .unwrap();
        let wire1 = pkt1.to_bytes();
        let parsed1 = EncodedPacket::from_bytes(&wire1).unwrap();
        dec.decode_packet(&parsed1).unwrap();
        assert_eq!(dec.framebuffer(), frame.as_slice());

        // Modify only a 16x16 cursor/button patch and encode with damage rect.
        for y in 20..36 {
            for x in 30..46 {
                frame[y * w as usize + x] = 0xFFFF_AA00;
            }
        }
        let dmg = [
            Rect {
                x: 30,
                y: 20,
                width: 8,
                height: 16,
            },
            Rect {
                x: 38,
                y: 20,
                width: 8,
                height: 16,
            },
        ];
        let pkt2 = enc
            .encode_frame(&CaptureInput {
                frame_seq: 2,
                pts_ns: 33_333_332,
                width: w,
                height: h,
                pixels: &frame,
                damage: &dmg,
                redacted: false,
                force_keyframe: false,
            })
            .unwrap();
        // Adjacent rects coalesced into 1 rect and compressed to < 64 bytes vs 64 KiB raw frame.
        assert_eq!(pkt2.damage_rects.len(), 1);
        assert!(pkt2.payload.len() < 64);

        let wire2 = pkt2.to_bytes();
        let parsed2 = EncodedPacket::from_bytes(&wire2).unwrap();
        dec.decode_packet(&parsed2).unwrap();
        assert_eq!(dec.framebuffer(), frame.as_slice());
    }
}
