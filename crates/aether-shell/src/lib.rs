#![forbid(unsafe_code)]

//! Aether Trusted Shell and Master-Stack Tiling Window Manager.
//!
//! Renders UI chrome (HiDPI status bar, consent/lock prompts) strictly client-side with a built-in
//! scaled 5x7 bitmap font so font/layout engines remain outside the Compositor TCB.

use std::collections::HashMap;

use aether_wire::{Rect, Stratum, SurfaceInfo};

pub mod audio;
pub mod launcher;
pub mod lockscreen;
pub mod mpris;
pub mod notifications;
pub mod png;
pub use audio::{VolumeAction, apply_volume_action, query_volume_status};
pub use launcher::{
    LauncherEntry, LauncherState, discover_entries, hit_test_launcher_row, launcher_geometry,
    render_launcher,
};
pub use lockscreen::{
    LockScreenState, LockStatus, LogindLockMonitor, format_lock_clock_and_date,
    render_lock_screen, resolve_current_username,
};
pub use mpris::{MprisCommand, send_mpris_command};
pub use notifications::{
    NotifEvent, Notification, NotificationQueue, NotificationServer, ToastStackLayout, Urgency,
    compute_toast_layout, hit_test_toast, render_notifications,
};
pub use png::encode_argb8888_png;

pub const WORKSPACE_COUNT: usize = 9;
pub const STATUS_BAR_HEIGHT: u32 = 24;
pub const STATUS_BAR_BG: u32 = 0xFF1A_202C;
pub const STATUS_BAR_ACCENT: u32 = 0xFF38_BDF8;
pub const STATUS_BAR_FG: u32 = 0xFFE2_E8F0;
pub const STATUS_BAR_OCCUPIED_BG: u32 = 0xFF33_4155;
pub const STATUS_BAR_MUTED_FG: u32 = 0xFF64_748B;

/// Returns integer HiDPI scale factor (`2` for >=2560x1600 displays, `1` otherwise).
pub fn display_scale(width: u32, height: u32) -> u32 {
    if width >= 2560 || height >= 1600 {
        2
    } else {
        1
    }
}

/// Independent layout and focus state for a single virtual workspace.
#[derive(Debug, Clone)]
pub struct WorkspaceState {
    pub order: Vec<u64>,
    pub focused: Option<u64>,
    pub master_ratio_pct: u32,
    pub monocle: bool,
    pub fullscreen: bool,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            focused: None,
            master_ratio_pct: 50,
            monocle: false,
            fullscreen: false,
        }
    }
}

/// Interactive Master-Stack / Monocle / Borderless-Fullscreen multi-workspace tiling WM state.
pub struct MasterStackTiler {
    pub output_width: u32,
    pub output_height: u32,
    pub scale: u32,
    pub bar_height: u32,
    pub gap: u32,
    pub active_workspace: usize,
    pub workspaces: [WorkspaceState; WORKSPACE_COUNT],
    window_ws: HashMap<u64, usize>,
    last_window_dims: HashMap<u64, (u32, u32)>,
    window_fs_req: HashMap<u64, bool>,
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
            active_workspace: 0,
            workspaces: std::array::from_fn(|_| WorkspaceState::default()),
            window_ws: HashMap::new(),
            last_window_dims: HashMap::new(),
            window_fs_req: HashMap::new(),
            master_ratio_pct: 50,
            monocle: false,
            fullscreen: false,
            order: Vec::new(),
            focused: None,
        }
    }

    fn sync_active_fields(&mut self) {
        let ws = &self.workspaces[self.active_workspace];
        self.master_ratio_pct = ws.master_ratio_pct;
        self.monocle = ws.monocle;
        self.fullscreen = ws.fullscreen;
        self.order = ws.order.clone();
        self.focused = ws.focused;
    }

    /// Reconciles managed `Normal` root windows across all workspaces while preserving custom
    /// master/stack order and per-workspace focus. Newly mapped windows join `active_workspace`.
    pub fn sync_windows(&mut self, surfaces: &[SurfaceInfo]) {
        let mut live: Vec<u64> = surfaces
            .iter()
            .filter(|s| {
                s.stratum == Stratum::Normal
                    && s.parent_id.is_none()
                    && s.width > 0
                    && s.height > 0
            })
            .map(|s| s.surface_id)
            .collect();
        live.sort_unstable();

        for s in surfaces {
            if s.stratum == Stratum::Normal && s.parent_id.is_none() && s.width >= 64 && s.height >= 64 {
                self.last_window_dims.insert(s.surface_id, (s.width, s.height));
            }
        }

        let compositor_focused = surfaces
            .iter()
            .find(|s| s.stratum == Stratum::Normal && s.parent_id.is_none() && s.focused)
            .map(|s| s.surface_id);

        // Remove closed windows from all workspaces and metadata maps.
        let closed_fs_ws: Vec<usize> = self
            .window_fs_req
            .iter()
            .filter(|&(id, &was_fs)| was_fs && !live.contains(id))
            .filter_map(|(id, _)| self.window_ws.get(id).copied())
            .collect();
        self.window_ws.retain(|id, _| live.contains(id));
        self.last_window_dims.retain(|id, _| live.contains(id));
        self.window_fs_req.retain(|id, _| live.contains(id));
        for ws_idx in closed_fs_ws {
            self.workspaces[ws_idx].fullscreen = false;
        }
        for ws in &mut self.workspaces {
            ws.order.retain(|id| live.contains(id));
            if ws.focused.is_some_and(|f| !ws.order.contains(&f)) {
                ws.focused = ws.order.first().copied();
            }
            if ws.order.is_empty() {
                ws.fullscreen = false;
            }
        }

        // Assign any newly mapped windows to the currently active workspace.
        let mut newly_added = None;
        let cur = self.active_workspace;
        for id in live {
            if !self.window_ws.contains_key(&id) {
                self.window_ws.insert(id, cur);
                self.workspaces[cur].order.push(id);
                newly_added = Some(id);
            }
        }

        let ws = &mut self.workspaces[cur];
        if let Some(new_id) = newly_added {
            ws.focused = Some(new_id);
        } else if let Some(comp_f) = compositor_focused {
            if ws.order.contains(&comp_f) {
                ws.focused = Some(comp_f);
            }
        } else if ws.focused.is_none_or(|f| !ws.order.contains(&f)) {
            ws.focused = ws.order.first().copied();
        }
        if ws.order.is_empty() {
            ws.fullscreen = false;
        }

        // Honor client fullscreen requests (e.g., `mpv --fullscreen`, `xdg_toplevel::set_fullscreen`).
        for s in surfaces {
            if s.stratum != Stratum::Normal || s.parent_id.is_some() {
                continue;
            }
            let prev = self.window_fs_req.insert(s.surface_id, s.fullscreen_requested);
            let was_fs = prev.unwrap_or(false);
            if s.fullscreen_requested && !was_fs {
                if let Some(&ws_idx) = self.window_ws.get(&s.surface_id) {
                    self.workspaces[ws_idx].focused = Some(s.surface_id);
                    self.workspaces[ws_idx].fullscreen = true;
                }
            } else if !s.fullscreen_requested && was_fs {
                if let Some(&ws_idx) = self.window_ws.get(&s.surface_id) {
                    if self.workspaces[ws_idx].focused == Some(s.surface_id) {
                        self.workspaces[ws_idx].fullscreen = false;
                    }
                }
            }
        }
        self.sync_active_fields();
    }

    /// Switches to 0-based workspace `ws` (`0..WORKSPACE_COUNT`) and returns its focused window.
    pub fn switch_workspace(&mut self, ws: usize) -> Option<u64> {
        let target = ws.min(WORKSPACE_COUNT - 1);
        if target != self.active_workspace {
            self.active_workspace = target;
            self.sync_active_fields();
        }
        self.focused
    }

    /// Cycles active workspace by `delta` (`-1` = previous, `+1` = next) wrapping `0..WORKSPACE_COUNT`.
    pub fn switch_workspace_relative(&mut self, delta: isize) -> Option<u64> {
        let n = WORKSPACE_COUNT as isize;
        let next = ((self.active_workspace as isize + delta).rem_euclid(n)) as usize;
        self.switch_workspace(next)
    }

    /// Moves the currently focused window to 0-based `target_ws`.
    /// When `follow` is true, switches `active_workspace` to `target_ws` as well.
    /// Returns the focused window on the resulting active workspace (`None` if empty).
    pub fn move_focused_to_workspace(&mut self, target_ws: usize, follow: bool) -> Option<u64> {
        let target = target_ws.min(WORKSPACE_COUNT - 1);
        let cur = self.active_workspace;
        let Some(sid) = self.workspaces[cur].focused else {
            return if follow {
                self.switch_workspace(target)
            } else {
                None
            };
        };
        if target == cur {
            return Some(sid);
        }

        let src = &mut self.workspaces[cur];
        if let Some(pos) = src.order.iter().position(|&id| id == sid) {
            src.order.remove(pos);
            src.focused = if src.order.is_empty() {
                src.fullscreen = false;
                None
            } else {
                Some(src.order[pos.min(src.order.len() - 1)])
            };
        }

        self.window_ws.insert(sid, target);
        let dst = &mut self.workspaces[target];
        if !dst.order.contains(&sid) {
            dst.order.push(sid);
        }
        dst.focused = Some(sid);

        if follow {
            self.active_workspace = target;
        }
        self.sync_active_fields();
        self.focused
    }

    /// Returns per-workspace window counts `[ws0, ws1, ..., ws8]` for status bar pills.
    pub fn workspace_window_counts(&self) -> [usize; WORKSPACE_COUNT] {
        std::array::from_fn(|i| self.workspaces[i].order.len())
    }

    pub fn window_workspace(&self, surface_id: u64) -> Option<usize> {
        self.window_ws.get(&surface_id).copied()
    }

    /// Returns 1-based `(active_index, total_windows)` on the active workspace for status bar display.
    pub fn focused_position(&self) -> Option<(usize, usize)> {
        let ws = &self.workspaces[self.active_workspace];
        if ws.order.is_empty() {
            return None;
        }
        let idx = ws
            .focused
            .and_then(|f| ws.order.iter().position(|&id| id == f))
            .unwrap_or(0);
        Some((idx + 1, ws.order.len()))
    }

    pub fn focus_next(&mut self) -> Option<u64> {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.order.is_empty() {
            ws.focused = None;
            self.sync_active_fields();
            return None;
        }
        let idx = ws
            .focused
            .and_then(|f| ws.order.iter().position(|&id| id == f))
            .map(|i| (i + 1) % ws.order.len())
            .unwrap_or(0);
        ws.focused = Some(ws.order[idx]);
        self.sync_active_fields();
        self.focused
    }

    pub fn focus_prev(&mut self) -> Option<u64> {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.order.is_empty() {
            ws.focused = None;
            self.sync_active_fields();
            return None;
        }
        let idx = ws
            .focused
            .and_then(|f| ws.order.iter().position(|&id| id == f))
            .map(|i| (i + ws.order.len() - 1) % ws.order.len())
            .unwrap_or(0);
        ws.focused = Some(ws.order[idx]);
        self.sync_active_fields();
        self.focused
    }

    /// Swaps the focused window into the Master slot (index 0); if already master, swaps with slot 1.
    pub fn promote_focused_to_master(&mut self) {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.order.len() < 2 {
            return;
        }
        let Some(f) = ws.focused else { return };
        let Some(pos) = ws.order.iter().position(|&id| id == f) else {
            return;
        };
        if pos == 0 {
            ws.order.swap(0, 1);
        } else {
            ws.order.swap(0, pos);
        }
        self.sync_active_fields();
    }

    pub fn adjust_master_ratio(&mut self, delta_pct: i32) {
        let ws = &mut self.workspaces[self.active_workspace];
        let next = (ws.master_ratio_pct as i32 + delta_pct).clamp(25, 80);
        ws.master_ratio_pct = next as u32;
        self.sync_active_fields();
    }

    pub fn toggle_monocle(&mut self) {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.fullscreen {
            ws.fullscreen = false;
        } else {
            ws.monocle = !ws.monocle;
        }
        self.sync_active_fields();
    }

    pub fn toggle_fullscreen(&mut self) {
        let ws = &mut self.workspaces[self.active_workspace];
        ws.fullscreen = !ws.fullscreen;
        self.sync_active_fields();
    }

    fn parked_rect(&self, sid: u64, fallback_w: u32, fallback_h: u32, y: i32) -> Rect {
        let (pw, ph) = self
            .last_window_dims
            .get(&sid)
            .copied()
            .unwrap_or((fallback_w, fallback_h));
        Rect {
            x: self.output_width as i32 + 64,
            y,
            width: pw.max(64),
            height: ph.max(64),
        }
    }

    pub fn compute_layout(&self, surfaces: &[SurfaceInfo]) -> Vec<(u64, Rect)> {
        let mut live: Vec<u64> = surfaces
            .iter()
            .filter(|s| {
                s.stratum == Stratum::Normal
                    && s.parent_id.is_none()
                    && s.width > 0
                    && s.height > 0
            })
            .map(|s| s.surface_id)
            .collect();
        live.sort_unstable();

        if live.is_empty() {
            return Vec::new();
        }

        let ws = &self.workspaces[self.active_workspace];
        // Active workspace windows in managed order, plus any newly-live unsynced windows.
        let mut active_windows: Vec<u64> = ws
            .order
            .iter()
            .copied()
            .filter(|id| live.contains(id))
            .collect();
        let mut inactive_windows: Vec<u64> = Vec::new();
        for id in live {
            if active_windows.contains(&id) {
                continue;
            }
            match self.window_ws.get(&id).copied() {
                Some(w) if w != self.active_workspace => inactive_windows.push(id),
                _ => active_windows.push(id),
            }
        }

        let work_x = self.gap as i32;
        let work_y = (self.bar_height + self.gap) as i32;
        let work_w = self.output_width.saturating_sub(self.gap * 2).max(1);
        let work_h = self
            .output_height
            .saturating_sub(self.bar_height + self.gap * 2)
            .max(1);

        let mut out = Vec::with_capacity(active_windows.len() + inactive_windows.len());

        if !active_windows.is_empty() {
            if ws.fullscreen {
                let active = ws
                    .focused
                    .filter(|f| active_windows.contains(f))
                    .unwrap_or(active_windows[0]);
                let output_rect = Rect {
                    x: 0,
                    y: 0,
                    width: self.output_width.max(1),
                    height: self.output_height.max(1),
                };
                for sid in active_windows {
                    if sid == active {
                        out.push((sid, output_rect));
                    } else {
                        out.push((sid, self.parked_rect(sid, output_rect.width, output_rect.height, 0)));
                    }
                }
            } else if active_windows.len() == 1 || ws.monocle {
                let active = ws
                    .focused
                    .filter(|f| active_windows.contains(f))
                    .unwrap_or(active_windows[0]);
                let full_rect = Rect {
                    x: work_x,
                    y: work_y,
                    width: work_w,
                    height: work_h,
                };
                for sid in active_windows {
                    if sid == active {
                        out.push((sid, full_rect));
                    } else {
                        out.push((sid, self.parked_rect(sid, work_w, work_h, work_y)));
                    }
                }
            } else {
                let avail_w = work_w.saturating_sub(self.gap);
                let master_w =
                    ((u64::from(avail_w) * u64::from(ws.master_ratio_pct)) / 100).max(1) as u32;
                let stack_x = work_x + (master_w + self.gap) as i32;
                let stack_w = work_w.saturating_sub(master_w + self.gap).max(1);

                out.push((
                    active_windows[0],
                    Rect {
                        x: work_x,
                        y: work_y,
                        width: master_w,
                        height: work_h,
                    },
                ));

                let stack_count = (active_windows.len() - 1) as u32;
                let total_gaps = self.gap.saturating_mul(stack_count.saturating_sub(1));
                let slot_h = (work_h.saturating_sub(total_gaps) / stack_count).max(1);

                for (i, &sid) in active_windows[1..].iter().enumerate() {
                    let y = work_y + (i as u32 * (slot_h + self.gap)) as i32;
                    let h = if i + 1 == active_windows.len() - 1 {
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
            }
        }

        // Park all windows belonging to inactive workspaces off-screen, preserving their dimensions
        // so switching workspaces back and forth avoids spurious resize/buffer reallocation storms.
        for sid in inactive_windows {
            out.push((sid, self.parked_rect(sid, work_w, work_h, work_y)));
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

/// Renders the top desktop status bar with interactive workspace pill indicators (`1..=9`)
/// on the left followed by the status label.
/// Renders the full HiDPI status bar with workspace indicators, left info/notice text, and a
/// right-aligned permanent status cluster (volume, date, time).
pub fn render_status_bar_with_workspaces(
    width: u32,
    height: u32,
    active_ws: usize,
    ws_counts: &[usize; WORKSPACE_COUNT],
    label: &str,
    out_bytes: &mut [u8],
) {
    render_status_bar_full(width, height, active_ws, ws_counts, label, "", out_bytes);
}

pub fn render_status_bar_full(
    width: u32,
    height: u32,
    active_ws: usize,
    ws_counts: &[usize; WORKSPACE_COUNT],
    label: &str,
    right_label: &str,
    out_bytes: &mut [u8],
) {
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
    let content_h = height.saturating_sub(accent_h as u32);
    let text_y = content_h.saturating_sub(text_h) / 2;

    let mut x = 8 * scale;
    let pill_pad_x = 3 * glyph_scale;
    let pill_w = 5 * glyph_scale + pill_pad_x * 2;
    let pill_y0 = 3 * scale;
    let pill_y1 = content_h.saturating_sub(3 * scale).max(pill_y0 + 1);
    let show_all = width >= 800;

    for (idx, &count) in ws_counts.iter().enumerate() {
        let is_active = idx == active_ws;
        if !show_all && !is_active && count == 0 {
            continue;
        }
        let (bg_opt, fg) = if is_active {
            (Some(STATUS_BAR_ACCENT), STATUS_BAR_BG)
        } else if count > 0 {
            (Some(STATUS_BAR_OCCUPIED_BG), STATUS_BAR_FG)
        } else {
            (None, STATUS_BAR_MUTED_FG)
        };
        if let Some(bg) = bg_opt {
            fill_bar_rect(
                out_bytes,
                width,
                height,
                x,
                pill_y0,
                x + pill_w,
                pill_y1,
                bg,
            );
        }
        let digit = [(b'1' + idx as u8)];
        let digit_str = std::str::from_utf8(&digit).unwrap_or("1");
        draw_text_5x7_scaled(
            out_bytes,
            width,
            height,
            x + pill_pad_x,
            text_y,
            glyph_scale,
            digit_str,
            fg,
        );
        x += pill_w + 3 * scale;
    }

    x += 4 * scale;
    let right_pad = 8 * scale;
    let right_max_x = if !right_label.is_empty() {
        let right_w = (right_label.len() as u32) * 6 * glyph_scale;
        let rx = width.saturating_sub(right_w + right_pad);
        draw_text_5x7_clipped(
            out_bytes,
            width,
            height,
            rx,
            text_y,
            glyph_scale,
            right_label,
            STATUS_BAR_FG,
            width.saturating_sub(right_pad / 2),
        );
        rx.saturating_sub(8 * scale)
    } else {
        width.saturating_sub(right_pad)
    };

    draw_text_5x7_clipped(
        out_bytes,
        width,
        height,
        x,
        text_y,
        glyph_scale,
        label,
        STATUS_BAR_FG,
        right_max_x,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_bar_rect(
    buf: &mut [u8],
    fb_w: u32,
    fb_h: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    color: u32,
) {
    let px = color.to_le_bytes();
    let rx0 = x0.min(fb_w) as usize;
    let rx1 = x1.min(fb_w) as usize;
    let ry0 = y0.min(fb_h) as usize;
    let ry1 = y1.min(fb_h) as usize;
    let w = fb_w as usize;
    for y in ry0..ry1 {
        let row_off = y * w * 4;
        for x in rx0..rx1 {
            buf[row_off + x * 4..row_off + x * 4 + 4].copy_from_slice(&px);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_5x7_scaled(
    buf: &mut [u8],
    fb_w: u32,
    fb_h: u32,
    x: u32,
    y: u32,
    scale: u32,
    text: &str,
    color: u32,
) {
    draw_text_5x7_clipped(buf, fb_w, fb_h, x, y, scale, text, color, fb_w);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_text_5x7_clipped(
    buf: &mut [u8],
    fb_w: u32,
    fb_h: u32,
    mut x: u32,
    y: u32,
    scale: u32,
    text: &str,
    color: u32,
    max_x: u32,
) {
    let px = color.to_le_bytes();
    let s = scale.max(1);
    let lim_x = max_x.min(fb_w);
    for ch in text.bytes() {
        if x + 5 * s > lim_x {
            break;
        }
        let glyph = glyph_5x7(ch);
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
                            if gx < lim_x {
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
        b'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        b'b' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x1E],
        b'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        b'd' => [0x01, 0x01, 0x0D, 0x13, 0x11, 0x11, 0x0F],
        b'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        b'f' => [0x06, 0x09, 0x08, 0x1C, 0x08, 0x08, 0x08],
        b'g' => [0x00, 0x0F, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        b'h' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x11],
        b'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        b'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        b'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        b'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x15, 0x11],
        b'n' => [0x00, 0x00, 0x16, 0x19, 0x11, 0x11, 0x11],
        b'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        b'p' => [0x00, 0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10],
        b'q' => [0x00, 0x0D, 0x13, 0x13, 0x0F, 0x01, 0x01],
        b'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        b's' => [0x00, 0x00, 0x0E, 0x10, 0x0E, 0x01, 0x1E],
        b't' => [0x08, 0x08, 0x1C, 0x08, 0x08, 0x09, 0x06],
        b'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        b'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'w' => [0x00, 0x00, 0x11, 0x15, 0x15, 0x15, 0x0A],
        b'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        b'y' => [0x00, 0x11, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        b'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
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
        b'>' => [0x10, 0x08, 0x04, 0x02, 0x04, 0x08, 0x10],
        b'<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        b'[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        b']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        b'!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        b'?' => [0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
        b'~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        b'@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0F],
        b'\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        b'"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        b'\\' => [0x10, 0x08, 0x04, 0x02, 0x01, 0x00, 0x00],
        b'#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        b'$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        b'&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        b'*' => [0x00, 0x0A, 0x04, 0x1F, 0x04, 0x0A, 0x00],
        b';' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x08],
        b'{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        b'}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        b'^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        b'`' => [0x08, 0x04, 0x02, 0x00, 0x00, 0x00, 0x00],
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
                fullscreen_requested: false,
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
                fullscreen_requested: false,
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
                fullscreen_requested: false,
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
                fullscreen_requested: false,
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
                fullscreen_requested: false,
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
                fullscreen_requested: false,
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
                fullscreen_requested: false,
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

    #[test]
    fn tiler_multi_workspace_switching_moving_and_offscreen_parking() {
        let mut tiler = MasterStackTiler::new(3840, 2160);
        let mk = |id: u64, w: u32, h: u32| SurfaceInfo {
            surface_id: id,
            stratum: Stratum::Normal,
            parent_id: None,
            width: w,
            height: h,
            pos_x: 0,
            pos_y: 0,
            focused: false,
            fullscreen_requested: false,
        };

        // Map two windows on Workspace 1 (index 0).
        let mut surfs = vec![mk(1, 1908, 2096), mk(2, 1908, 2096)];
        tiler.sync_windows(&surfs);
        assert_eq!(tiler.active_workspace, 0);
        assert_eq!(tiler.workspace_window_counts()[0], 2);

        // Switch to empty Workspace 2 (index 1): focus becomes None, WS1 windows park off-screen
        // while preserving their original dimensions.
        assert_eq!(tiler.switch_workspace(1), None);
        assert_eq!(tiler.active_workspace, 1);
        let plan_ws2_empty = tiler.compute_layout(&surfs);
        assert_eq!(plan_ws2_empty.len(), 2);
        for &(_, rect) in &plan_ws2_empty {
            assert!(rect.x >= 3840);
            assert_eq!((rect.width, rect.height), (1908, 2096));
        }

        // Map window 3 on Workspace 2 and toggle fullscreen on WS2 independently of WS1.
        surfs.push(mk(3, 3840, 2160));
        tiler.sync_windows(&surfs);
        assert_eq!(tiler.window_workspace(3), Some(1));
        tiler.toggle_fullscreen();
        assert!(tiler.fullscreen);
        let plan_ws2 = tiler.compute_layout(&surfs);
        assert_eq!(
            plan_ws2.iter().find(|(id, _)| *id == 3).unwrap().1,
            Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
            }
        );

        // Switch back to WS1: WS1 stays tiled (not fullscreen), WS2 window 3 parks off-screen at 3840x2160.
        assert_eq!(tiler.switch_workspace(0), Some(2));
        assert!(!tiler.fullscreen);
        let plan_ws1 = tiler.compute_layout(&surfs);
        let r1 = plan_ws1.iter().find(|(id, _)| *id == 1).unwrap().1;
        let r2 = plan_ws1.iter().find(|(id, _)| *id == 2).unwrap().1;
        let r3 = plan_ws1.iter().find(|(id, _)| *id == 3).unwrap().1;
        assert!(r1.x < 3840 && r2.x < 3840);
        assert!(r3.x >= 3840 && r3.width == 3840 && r3.height == 2160);

        // Move focused window 2 from WS1 to WS3 (index 2) without following.
        assert_eq!(tiler.move_focused_to_workspace(2, false), Some(1));
        assert_eq!(tiler.active_workspace, 0);
        assert_eq!(tiler.window_workspace(2), Some(2));
        assert_eq!(tiler.workspace_window_counts()[0], 1);
        assert_eq!(tiler.workspace_window_counts()[1], 1);
        assert_eq!(tiler.workspace_window_counts()[2], 1);

        // Relative cycle wraps around 9 workspaces cleanly.
        assert_eq!(tiler.switch_workspace_relative(-1), None);
        assert_eq!(tiler.active_workspace, 8);
        assert_eq!(tiler.switch_workspace_relative(1), Some(1));
        assert_eq!(tiler.active_workspace, 0);

        // Status bar renders workspace pills cleanly without altering corner background/accent pixels.
        let mut bar = vec![0u8; 1280 * 24 * 4];
        render_status_bar_with_workspaces(
            1280,
            24,
            0,
            &tiler.workspace_window_counts(),
            "TILE 50%",
            &mut bar,
        );
        let corner_px = u32::from_le_bytes(bar[(2 * 1280 + 2) * 4..(2 * 1280 + 2) * 4 + 4].try_into().unwrap());
        assert_eq!(corner_px, STATUS_BAR_BG);

        // Client fullscreen request (e.g. mpv --fullscreen) automatically activates fullscreen and
        // unsetting or closing restores tiled mode.
        let mut fs_surfs = vec![mk(1, 1908, 2096), SurfaceInfo { fullscreen_requested: true, ..mk(4, 3840, 2160) }];
        tiler.sync_windows(&fs_surfs);
        assert!(tiler.fullscreen);
        assert_eq!(tiler.focused, Some(4));
        let fs_plan = tiler.compute_layout(&fs_surfs);
        assert_eq!(
            fs_plan.iter().find(|(id, _)| *id == 4).unwrap().1,
            Rect { x: 0, y: 0, width: 3840, height: 2160 }
        );
        fs_surfs[1].fullscreen_requested = false;
        tiler.sync_windows(&fs_surfs);
        assert!(!tiler.fullscreen);
    }
}
