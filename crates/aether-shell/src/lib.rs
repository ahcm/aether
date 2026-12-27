#![forbid(unsafe_code)]

//! Aether Trusted Shell and Master-Stack Tiling Window Manager.
//!
//! Renders UI chrome (status bar, consent/lock prompts) strictly client-side with a built-in
//! 5x7 bitmap font so font/layout engines remain outside the Compositor TCB.

use aether_wire::{Rect, Stratum, SurfaceInfo};

pub const STATUS_BAR_HEIGHT: u32 = 24;
pub const STATUS_BAR_BG: u32 = 0xFF1A_202C;
pub const STATUS_BAR_ACCENT: u32 = 0xFF38_BDF8;
pub const STATUS_BAR_FG: u32 = 0xFFE2_E8F0;

/// Computes deterministic master-stack tiled rectangles for all root `Normal` surfaces
/// below the top status bar.
pub struct MasterStackTiler {
    pub output_width: u32,
    pub output_height: u32,
    pub bar_height: u32,
    pub gap: u32,
}

impl MasterStackTiler {
    pub fn new(output_width: u32, output_height: u32) -> Self {
        Self {
            output_width,
            output_height,
            bar_height: STATUS_BAR_HEIGHT.min(output_height / 4),
            gap: 4,
        }
    }

    pub fn compute_layout(&self, surfaces: &[SurfaceInfo]) -> Vec<(u64, Rect)> {
        let mut windows: Vec<u64> = surfaces
            .iter()
            .filter(|s| s.stratum == Stratum::Normal && s.parent_id.is_none())
            .map(|s| s.surface_id)
            .collect();
        windows.sort_unstable();

        if windows.is_empty() {
            return Vec::new();
        }

        let work_x = self.gap as i32;
        let work_y = (self.bar_height + self.gap) as i32;
        let work_w = self.output_width.saturating_sub(self.gap * 2).max(1);
        let work_h = self
            .output_height
            .saturating_sub(self.bar_height + self.gap * 2)
            .max(1);

        if windows.len() == 1 {
            return vec![(
                windows[0],
                Rect {
                    x: work_x,
                    y: work_y,
                    width: work_w,
                    height: work_h,
                },
            )];
        }

        let mut out = Vec::with_capacity(windows.len());
        let master_w = (work_w.saturating_sub(self.gap)) / 2;
        let stack_x = work_x + (master_w + self.gap) as i32;
        let stack_w = work_w.saturating_sub(master_w + self.gap).max(1);

        out.push((
            windows[0],
            Rect {
                x: work_x,
                y: work_y,
                width: master_w.max(1),
                height: work_h,
            },
        ));

        let stack_count = (windows.len() - 1) as u32;
        let total_gaps = self.gap.saturating_mul(stack_count.saturating_sub(1));
        let slot_h = (work_h.saturating_sub(total_gaps) / stack_count).max(1);

        for (i, &sid) in windows[1..].iter().enumerate() {
            let y = work_y + (i as u32 * (slot_h + self.gap)) as i32;
            let h = if i + 1 == windows.len() - 1 {
                (work_y + work_h as i32 - y).max(1) as u32
            } else {
                slot_h
            };
            out.push((
                sid,
                Rect {
                    x: stack_x,
                    y,
                    width: stack_w,
                    height: h,
                },
            ));
        }
        out
    }
}

/// Renders the top desktop status bar into an ARGB8888 byte buffer (`width * height * 4`).
pub fn render_status_bar(width: u32, height: u32, label: &str, out_bytes: &mut [u8]) {
    let w = width as usize;
    let h = height as usize;
    assert!(out_bytes.len() >= w * h * 4);

    for y in 0..h {
        let color = if y + 1 == h {
            STATUS_BAR_ACCENT
        } else {
            STATUS_BAR_BG
        };
        let px = color.to_le_bytes();
        for x in 0..w {
            let off = (y * w + x) * 4;
            out_bytes[off..off + 4].copy_from_slice(&px);
        }
    }

    let text_y = h.saturating_sub(7) / 2;
    draw_text_5x7(out_bytes, width, height, 6, text_y as u32, label, STATUS_BAR_FG);
}

fn draw_text_5x7(
    buf: &mut [u8],
    fb_w: u32,
    fb_h: u32,
    mut x: u32,
    y: u32,
    text: &str,
    color: u32,
) {
    let px = color.to_le_bytes();
    for ch in text.bytes() {
        let glyph = glyph_5x7(ch.to_ascii_uppercase());
        for (row, &bits) in glyph.iter().enumerate() {
            let py = y + row as u32;
            if py >= fb_h {
                continue;
            }
            for col in 0..5u32 {
                if (bits & (1 << (4 - col))) != 0 {
                    let gx = x + col;
                    if gx < fb_w {
                        let off = ((py as usize) * (fb_w as usize) + (gx as usize)) * 4;
                        buf[off..off + 4].copy_from_slice(&px);
                    }
                }
            }
        }
        x += 6;
    }
}

fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        _ => [0x00; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_stack_tiler_splits_windows_below_bar() {
        let tiler = MasterStackTiler::new(800, 600);
        let surfaces = vec![
            SurfaceInfo {
                surface_id: 1,
                stratum: Stratum::Overlay, // status bar ignored by tiler
                parent_id: None,
                width: 800,
                height: 24,
                pos_x: 0,
                pos_y: 0,
            },
            SurfaceInfo {
                surface_id: 2,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 100,
                height: 100,
                pos_x: 0,
                pos_y: 0,
            },
            SurfaceInfo {
                surface_id: 3,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 100,
                height: 100,
                pos_x: 0,
                pos_y: 0,
            },
            SurfaceInfo {
                surface_id: 4,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 100,
                height: 100,
                pos_x: 0,
                pos_y: 0,
            },
        ];

        let plan = tiler.compute_layout(&surfaces);
        assert_eq!(plan.len(), 3);
        // Master on left half below bar (y = 28).
        assert_eq!(plan[0].0, 2);
        assert_eq!(plan[0].1.x, 4);
        assert_eq!(plan[0].1.y, 28);
        assert_eq!(plan[0].1.width, 394);
        // Two stack windows on right half, non-overlapping vertically.
        assert_eq!(plan[1].0, 3);
        assert_eq!(plan[2].0, 4);
        assert_eq!(plan[1].1.x, 402);
        assert!(plan[2].1.y > plan[1].1.y + plan[1].1.height as i32);
    }
}
