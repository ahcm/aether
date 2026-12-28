#![forbid(unsafe_code)]

//! Aether Trusted Shell and Master-Stack Tiling Window Manager.
//!
//! Renders UI chrome (HiDPI status bar, consent/lock prompts) strictly client-side with a built-in
//! scaled 5x7 bitmap font so font/layout engines remain outside the Compositor TCB.

use aether_wire::{Rect, Stratum, SurfaceInfo};

pub mod png;
pub use png::encode_argb8888_png;

pub const STATUS_BAR_HEIGHT: u32 = 24;
pub const STATUS_BAR_BG: u32 = 0xFF1A_202C;
pub const STATUS_BAR_ACCENT: u32 = 0xFF38_BDF8;
pub const STATUS_BAR_FG: u32 = 0xFFE2_E8F0;

/// Returns integer HiDPI scale factor (`2` for >=2560x1600 displays, `1` otherwise).
pub fn display_scale(width: u32, height: u32) -> u32 {
    if width >= 2560 || height >= 1600 {
        2
    } else {
        1
    }
}

/// Interactive Master-Stack / Monocle / Borderless-Fullscreen tiling window manager state.
pub struct MasterStackTiler {
    pub output_width: u32,
    pub output_height: u32,
    pub scale: u32,
    pub bar_height: u32,
    pub gap: u32,
    pub master_ratio_pct: u32,
    pub monocle: bool,
    pub fullscreen: bool,
    pub order: Vec<u64>,
    pub focused: Option<u64>,
}

impl MasterStackTiler {
    pub fn new(output_width: u32, output_height: u32) -> Self {
        let scale = display_scale(output_width, output_height);
        Self {
            output_width,
            output_height,
            scale,
            bar_height: (STATUS_BAR_HEIGHT * scale).min(output_height / 4),
            gap: 4 * scale,
            master_ratio_pct: 50,
            monocle: false,
            fullscreen: false,
            order: Vec::new(),
            focused: None,
        }
    }

    /// Reconciles managed `Normal` root windows while preserving custom master/stack order.
    pub fn sync_windows(&mut self, surfaces: &[SurfaceInfo]) {
        let mut live: Vec<u64> = surfaces
            .iter()
            .filter(|s| s.stratum == Stratum::Normal && s.parent_id.is_none())
            .map(|s| s.surface_id)
            .collect();
        live.sort_unstable();

        let compositor_focused = surfaces
            .iter()
            .find(|s| s.stratum == Stratum::Normal && s.parent_id.is_none() && s.focused)
            .map(|s| s.surface_id);

        self.order.retain(|id| live.contains(id));
        let mut newly_added = None;
        for id in live {
            if !self.order.contains(&id) {
                self.order.push(id);
                newly_added = Some(id);
            }
        }
        if let Some(new_id) = newly_added {
            self.focused = Some(new_id);
        } else if let Some(comp_f) = compositor_focused {
            if self.order.contains(&comp_f) {
                self.focused = Some(comp_f);
            }
        } else if self.focused.is_none_or(|f| !self.order.contains(&f)) {
            self.focused = self.order.first().copied();
        }
        if self.order.is_empty() {
            self.fullscreen = false;
        }
    }

    /// Returns 1-based `(active_index, total_windows)` for status bar display.
    pub fn focused_position(&self) -> Option<(usize, usize)> {
        if self.order.is_empty() {
            return None;
        }
        let idx = self
            .focused
            .and_then(|f| self.order.iter().position(|&id| id == f))
            .unwrap_or(0);
        Some((idx + 1, self.order.len()))
    }

    pub fn focus_next(&mut self) -> Option<u64> {
        if self.order.is_empty() {
            self.focused = None;
            return None;
        }
        let idx = self
            .focused
            .and_then(|f| self.order.iter().position(|&id| id == f))
            .map(|i| (i + 1) % self.order.len())
            .unwrap_or(0);
        self.focused = Some(self.order[idx]);
        self.focused
    }

    pub fn focus_prev(&mut self) -> Option<u64> {
        if self.order.is_empty() {
            self.focused = None;
            return None;
        }
        let idx = self
            .focused
            .and_then(|f| self.order.iter().position(|&id| id == f))
            .map(|i| (i + self.order.len() - 1) % self.order.len())
            .unwrap_or(0);
        self.focused = Some(self.order[idx]);
        self.focused
    }

    /// Swaps the focused window into the Master slot (index 0); if already master, swaps with slot 1.
    pub fn promote_focused_to_master(&mut self) {
        if self.order.len() < 2 {
            return;
        }
        let Some(f) = self.focused else { return };
        let Some(pos) = self.order.iter().position(|&id| id == f) else {
            return;
        };
        if pos == 0 {
            self.order.swap(0, 1);
        } else {
            self.order.swap(0, pos);
        }
    }

    pub fn adjust_master_ratio(&mut self, delta_pct: i32) {
        let next = (self.master_ratio_pct as i32 + delta_pct).clamp(25, 80);
        self.master_ratio_pct = next as u32;
    }

    pub fn toggle_monocle(&mut self) {
        if self.fullscreen {
            self.fullscreen = false;
        } else {
            self.monocle = !self.monocle;
        }
    }

    pub fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
    }

    pub fn compute_layout(&self, surfaces: &[SurfaceInfo]) -> Vec<(u64, Rect)> {
        let mut live: Vec<u64> = surfaces
            .iter()
            .filter(|s| s.stratum == Stratum::Normal && s.parent_id.is_none())
            .map(|s| s.surface_id)
            .collect();
        live.sort_unstable();

        // Respect custom managed order when synced, appending any unsynced windows deterministically.
        let mut windows: Vec<u64> = self
            .order
            .iter()
            .copied()
            .filter(|id| live.contains(id))
            .collect();
        for id in live {
            if !windows.contains(&id) {
                windows.push(id);
            }
        }

        if windows.is_empty() {
            return Vec::new();
        }

        if self.fullscreen {
            let active = self
                .focused
                .filter(|f| windows.contains(f))
                .unwrap_or(windows[0]);
            let output_rect = Rect {
                x: 0,
                y: 0,
                width: self.output_width.max(1),
                height: self.output_height.max(1),
            };
            return windows
                .into_iter()
                .map(|sid| {
                    if sid == active {
                        (sid, output_rect)
                    } else {
                        (
                            sid,
                            Rect {
                                x: self.output_width as i32 + 64,
                                y: 0,
                                width: output_rect.width,
                                height: output_rect.height,
                            },
                        )
                    }
                })
                .collect();
        }

        let work_x = self.gap as i32;
        let work_y = (self.bar_height + self.gap) as i32;
        let work_w = self.output_width.saturating_sub(self.gap * 2).max(1);
        let work_h = self
            .output_height
            .saturating_sub(self.bar_height + self.gap * 2)
            .max(1);

        let full_rect = Rect {
            x: work_x,
            y: work_y,
            width: work_w,
            height: work_h,
        };

        if windows.len() == 1 || self.monocle {
            let active = self
                .focused
                .filter(|f| windows.contains(f))
                .unwrap_or(windows[0]);
            // Place non-focused windows off-screen in monocle mode so only active occupies full area.
            return windows
                .into_iter()
                .map(|sid| {
                    if sid == active {
                        (sid, full_rect)
                    } else {
                        (
                            sid,
                            Rect {
                                x: self.output_width as i32 + 64,
                                y: work_y,
                                width: work_w,
                                height: work_h,
                            },
                        )
                    }
                })
                .collect();
        }

        let mut out = Vec::with_capacity(windows.len());
        let avail_w = work_w.saturating_sub(self.gap);
        let master_w = ((u64::from(avail_w) * u64::from(self.master_ratio_pct)) / 100)
            .max(1) as u32;
        let stack_x = work_x + (master_w + self.gap) as i32;
        let stack_w = work_w.saturating_sub(master_w + self.gap).max(1);

        out.push((
            windows[0],
            Rect {
                x: work_x,
                y: work_y,
                width: master_w,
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

    let scale = (height / STATUS_BAR_HEIGHT).max(1);
    let accent_h = scale as usize;

    for y in 0..h {
        let color = if y + accent_h >= h {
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

    let glyph_scale = if scale >= 2 { 3 } else { 2.min((height / 8).max(1)) };
    let text_h = 7 * glyph_scale;
    let text_y = (height.saturating_sub(accent_h as u32)).saturating_sub(text_h) / 2;
    draw_text_5x7_scaled(
        out_bytes,
        width,
        height,
        8 * scale,
        text_y,
        glyph_scale,
        label,
        STATUS_BAR_FG,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_text_5x7_scaled(
    buf: &mut [u8],
    fb_w: u32,
    fb_h: u32,
    mut x: u32,
    y: u32,
    scale: u32,
    text: &str,
    color: u32,
) {
    let px = color.to_le_bytes();
    let s = scale.max(1);
    for ch in text.bytes() {
        let glyph = glyph_5x7(ch.to_ascii_uppercase());
        for (row, &bits) in glyph.iter().enumerate() {
            for sy in 0..s {
                let py = y + (row as u32) * s + sy;
                if py >= fb_h {
                    continue;
                }
                for col in 0..5u32 {
                    if (bits & (1 << (4 - col))) != 0 {
                        for sx in 0..s {
                            let gx = x + col * s + sx;
                            if gx < fb_w {
                                let off = ((py as usize) * (fb_w as usize) + (gx as usize)) * 4;
                                buf[off..off + 4].copy_from_slice(&px);
                            }
                        }
                    }
                }
            }
        }
        x += 6 * s;
    }
}

fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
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
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b'/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        b'|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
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
                focused: false,
            },
            SurfaceInfo {
                surface_id: 2,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 100,
                height: 100,
                pos_x: 0,
                pos_y: 0,
                focused: true,
            },
            SurfaceInfo {
                surface_id: 3,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 100,
                height: 100,
                pos_x: 0,
                pos_y: 0,
                focused: false,
            },
            SurfaceInfo {
                surface_id: 4,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 100,
                height: 100,
                pos_x: 0,
                pos_y: 0,
                focused: false,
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

    #[test]
    fn tiler_focus_swap_ratio_monocle_and_4k_scale() {
        let mut tiler = MasterStackTiler::new(3840, 2160);
        assert_eq!(tiler.scale, 2);
        assert_eq!(tiler.bar_height, 48);

        let surfaces = vec![
            SurfaceInfo {
                surface_id: 10,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 200,
                height: 200,
                pos_x: 0,
                pos_y: 0,
                focused: false,
            },
            SurfaceInfo {
                surface_id: 20,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 200,
                height: 200,
                pos_x: 0,
                pos_y: 0,
                focused: true,
            },
            SurfaceInfo {
                surface_id: 30,
                stratum: Stratum::Normal,
                parent_id: None,
                width: 200,
                height: 200,
                pos_x: 0,
                pos_y: 0,
                focused: false,
            },
        ];
        tiler.sync_windows(&surfaces);
        assert_eq!(tiler.focused, Some(30));

        // Simulate mouse-click focusing tile 3 (id=30) after syncing, then promoting to master.
        let mut clicked_30 = surfaces.clone();
        clicked_30[1].focused = false;
        clicked_30[2].focused = true;
        tiler.sync_windows(&clicked_30);
        assert_eq!(tiler.focused, Some(30));
        tiler.promote_focused_to_master();
        let plan = tiler.compute_layout(&clicked_30);
        assert_eq!(plan[0].0, 30);
        assert_eq!(plan[1].0, 20);
        assert_eq!(plan[2].0, 10);

        // Grow master pane ratio +10% (50 -> 60%).
        tiler.adjust_master_ratio(10);
        let wide = tiler.compute_layout(&clicked_30);
        assert!(wide[0].1.width > plan[0].1.width);

        // Focus next cycles across all 3 windows (30 -> 20 -> 10 -> 30) in monocle mode.
        assert_eq!(tiler.focus_next(), Some(20));
        assert_eq!(tiler.focused_position(), Some((2, 3)));
        tiler.toggle_monocle();
        let mono = tiler.compute_layout(&clicked_30);
        let active_rect = mono.iter().find(|(id, _)| *id == 20).unwrap().1;
        assert_eq!(active_rect.x, tiler.gap as i32);
        assert_eq!(active_rect.width, 3840 - tiler.gap * 2);
        assert_eq!(tiler.focus_next(), Some(10));
        assert_eq!(tiler.focused_position(), Some((3, 3)));

        // Borderless fullscreen gives active window exact 0,0,3840,2160 and parks others off-screen.
        tiler.toggle_fullscreen();
        assert!(tiler.fullscreen);
        let fs = tiler.compute_layout(&clicked_30);
        let fs_active = fs.iter().find(|(id, _)| *id == 10).unwrap().1;
        let fs_other = fs.iter().find(|(id, _)| *id == 20).unwrap().1;
        assert_eq!(
            fs_active,
            Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
            }
        );
        assert!(fs_other.x >= 3840);

        // Clearing all windows exits fullscreen automatically.
        tiler.sync_windows(&[]);
        assert!(!tiler.fullscreen);
    }
}
