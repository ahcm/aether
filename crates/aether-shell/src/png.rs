#![forbid(unsafe_code)]

//! Minimal zero-dependency PNG encoder (RFC 2083 + RFC 1950/1951 stored-block zlib)
//! converting ARGB8888 framebuffers into standard 24-bit RGB PNG files.

const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for chunk in data.chunks(5552) {
        for &b in chunk {
            s1 += u32::from(b);
            s2 += s1;
        }
        s1 %= MOD;
        s2 %= MOD;
    }
    (s2 << 16) | s1
}

fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Encodes a row-major little-endian ARGB8888 byte slice (`[B, G, R, A]` per pixel)
/// into a spec-compliant 8-bit RGB PNG image.
pub fn encode_argb8888_png(width: u32, height: u32, stride: u32, argb_bytes: &[u8]) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let row_stride = stride as usize;
    let raw_row_len = 1 + w * 3;
    let mut raw = Vec::with_capacity(raw_row_len * h);

    for y in 0..h {
        raw.push(0); // PNG filter type 0 (None)
        let row_off = y * row_stride;
        for x in 0..w {
            let off = row_off + x * 4;
            if off + 4 <= argb_bytes.len() {
                // Little-endian ARGB8888 layout in memory: [B, G, R, A].
                raw.push(argb_bytes[off + 2]); // R
                raw.push(argb_bytes[off + 1]); // G
                raw.push(argb_bytes[off]); // B
            } else {
                raw.extend_from_slice(&[0, 0, 0]);
            }
        }
    }

    // Wrap raw filtered scanlines in a valid RFC 1950 zlib stream using DEFLATE stored blocks.
    let block_count = raw.len().div_ceil(65_535).max(1);
    let mut zlib = Vec::with_capacity(2 + raw.len() + block_count * 5 + 4);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: no preset dict, check bits valid ((0x78*256+0x01) % 31 == 0)

    if raw.is_empty() {
        zlib.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    } else {
        let mut pos = 0usize;
        while pos < raw.len() {
            let rem = raw.len() - pos;
            let len = rem.min(65_535);
            let is_final = pos + len == raw.len();
            zlib.push(u8::from(is_final));
            let len16 = len as u16;
            zlib.extend_from_slice(&len16.to_le_bytes());
            zlib.extend_from_slice(&(!len16).to_le_bytes());
            zlib.extend_from_slice(&raw[pos..pos + len]);
            pos += len;
        }
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = Vec::with_capacity(64 + zlib.len());
    out.extend_from_slice(&PNG_SIG);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // color type: Truecolor RGB
    ihdr[10] = 0; // compression: deflate
    ihdr[11] = 0; // filter: adaptive
    ihdr[12] = 0; // interlace: none
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(&mut out, b"IDAT", &zlib);
    push_chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_png_chunks_crc_and_rgb_pixels() {
        // 2x1 image: pixel 0 = red (0xFFFF0000), pixel 1 = cyan (0xFF00CCFF).
        let mut argb = Vec::new();
        argb.extend_from_slice(&0xFFFF_0000u32.to_le_bytes());
        argb.extend_from_slice(&0xFF00_CCFFu32.to_le_bytes());
        let png = encode_argb8888_png(2, 1, 8, &argb);

        assert_eq!(&png[..8], &PNG_SIG);
        assert_eq!(&png[12..16], b"IHDR");
        let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert_eq!((w, h), (2, 1));

        // Verify all chunk CRCs and locate IDAT/IEND.
        let mut off = 8usize;
        let mut saw_idat = false;
        let mut saw_iend = false;
        while off < png.len() {
            let len = u32::from_be_bytes(png[off..off + 4].try_into().unwrap()) as usize;
            let ty = &png[off + 4..off + 8];
            let data = &png[off + 8..off + 8 + len];
            let got_crc = u32::from_be_bytes(png[off + 8 + len..off + 12 + len].try_into().unwrap());
            assert_eq!(got_crc, crc32(&png[off + 4..off + 8 + len]));
            if ty == b"IDAT" {
                saw_idat = true;
                assert_eq!(((u16::from(data[0]) << 8) | u16::from(data[1])) % 31, 0);
                // Stored block header (5 bytes) starts at data[2..7], scanline at data[7..14].
                assert_eq!(&data[7..14], &[0, 0xFF, 0x00, 0x00, 0x00, 0xCC, 0xFF]);
            }
            if ty == b"IEND" {
                saw_iend = true;
            }
            off += 12 + len;
        }
        assert!(saw_idat && saw_iend);
    }
}
