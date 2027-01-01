//! Live DRM/KMS double-buffered scanout sink (`KmsScanoutSink`) and testable `DisplaySink` trait.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::time::{Duration, Instant};

use aether_wire::Rect;

use crate::dmabuf::fourcc;
use crate::drm_sys::{
    DRM_CAP_CURSOR_HEIGHT, DRM_CAP_CURSOR_WIDTH, DRM_CLIENT_CAP_ATOMIC,
    DRM_CLIENT_CAP_UNIVERSAL_PLANES, DRM_MODE_ATOMIC_ALLOW_MODESET, DRM_MODE_CONNECTED,
    DRM_MODE_OBJECT_CONNECTOR, DRM_MODE_OBJECT_CRTC, DRM_MODE_PAGE_FLIP_EVENT,
    DRM_MODE_TYPE_PREFERRED, DrmHdrOutputMetadata, DrmModeCrtc, DrmModeModeInfo, DrmNode,
    DumbBufferMap,
};

pub trait DisplaySink {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn refresh_hz(&self) -> u32;
    fn present_argb8888(&mut self, pixels: &[u32]) -> io::Result<()>;
}

struct DumbFb {
    handle: u32,
    fb_id: u32,
    pitch: u32,
    map: DumbBufferMap,
}

struct ImportedFb {
    handle: u32,
    fb_id: u32,
}

struct HwCursor {
    handle: u32,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    visible: bool,
}

/// Live GBM-free DRM/KMS double-buffered scanout output targeting `/dev/dri/cardN`.
///
/// Supports both double-buffered CPU dumb scanout and zero-copy PRIME DMA-BUF direct scanout.
/// Restores the original CRTC mode and destroys scanout framebuffers cleanly on Drop.
pub struct KmsScanoutSink {
    node: DrmNode,
    connector_id: u32,
    crtc_id: u32,
    saved_crtc: DrmModeCrtc,
    mode: DrmModeModeInfo,
    mm_width: u32,
    mm_height: u32,
    preferred_hz: Option<u32>,
    available_hz: Vec<u32>,
    vrr_prop_id: Option<u32>,
    vrr_capable: bool,
    vrr_enabled: Option<bool>,
    hdr_meta_prop_id: Option<u32>,
    colorspace_prop_id: Option<u32>,
    colorspace_bt2020_rgb: Option<u64>,
    colorspace_default: Option<u64>,
    max_bpc_prop_id: Option<u32>,
    dpms_prop_id: Option<u32>,
    dpms_off: bool,
    link_status_prop_id: Option<u32>,
    hdr_blob_id: Option<u32>,
    hdr_enabled: bool,
    hdr_max_nits: u32,
    buffers: [DumbFb; 2],
    front_idx: usize,
    buf_needs_full: [bool; 2],
    buf_dirty: [Option<Rect>; 2],
    active_dmabuf_fb: Option<ImportedFb>,
    retiring_dmabuf_fb: Option<ImportedFb>,
    gpu_fbs: Option<[ImportedFb; 2]>,
    gpu_front_slot: Option<usize>,
    hw_cursor: Option<HwCursor>,
    atomic_capable: bool,
    modeset_done: bool,
    connector_disconnected: bool,
    hotplug_pending: bool,
    last_modeset_at: Instant,
    flip_pending: bool,
    flip_submitted_at: Instant,
}

fn union_rect(a: Option<Rect>, b: Rect) -> Option<Rect> {
    if b.width == 0 || b.height == 0 {
        return a;
    }
    match a {
        None => Some(b),
        Some(p) => {
            let x0 = p.x.min(b.x);
            let y0 = p.y.min(b.y);
            let x1 = p
                .x
                .saturating_add(p.width as i32)
                .max(b.x.saturating_add(b.width as i32));
            let y1 = p
                .y
                .saturating_add(p.height as i32)
                .max(b.y.saturating_add(b.height as i32));
            Some(Rect {
                x: x0,
                y: y0,
                width: (x1 - x0).max(0) as u32,
                height: (y1 - y0).max(0) as u32,
            })
        }
    }
}

/// Computes exact refresh rate in millihertz from DRM mode timing (`clock * 1e6 / (htotal * vtotal)`).
pub fn exact_mode_refresh_mhz(mode: DrmModeModeInfo) -> u32 {
    let denom = u64::from(mode.htotal) * u64::from(mode.vtotal);
    if mode.clock > 0 && denom > 0 {
        let mhz = (u64::from(mode.clock) * 1_000_000) / denom;
        if (10_000..=1_000_000).contains(&mhz) {
            return mhz as u32;
        }
    }
    mode.vrefresh.max(60).saturating_mul(1_000)
}

/// Selects the optimal DRM mode at native resolution: exact/closest match when `preferred_hz` is
/// specified, or highest supported refresh rate (e.g. 144Hz/120Hz) by default.
pub fn select_best_mode(modes: &[DrmModeModeInfo], preferred_hz: Option<u32>) -> DrmModeModeInfo {
    let pref = modes
        .iter()
        .copied()
        .find(|m| (m.ty & DRM_MODE_TYPE_PREFERRED) != 0)
        .or_else(|| {
            modes
                .iter()
                .copied()
                .max_by_key(|m| (u32::from(m.hdisplay) * u32::from(m.vdisplay), exact_mode_refresh_mhz(*m)))
        })
        .unwrap_or_default();
    let native_w = pref.hdisplay;
    let native_h = pref.vdisplay;
    let native_modes: Vec<DrmModeModeInfo> = modes
        .iter()
        .copied()
        .filter(|m| m.hdisplay == native_w && m.vdisplay == native_h)
        .collect();
    if native_modes.is_empty() {
        return pref;
    }
    match preferred_hz {
        Some(target_hz) => {
            let target_mhz = target_hz.saturating_mul(1_000) as i64;
            native_modes
                .into_iter()
                .min_by_key(|m| {
                    let mhz = exact_mode_refresh_mhz(*m) as i64;
                    ((mhz - target_mhz).abs(), -mhz)
                })
                .unwrap_or(pref)
        }
        None => native_modes
            .into_iter()
            .max_by_key(|m| exact_mode_refresh_mhz(*m))
            .unwrap_or(pref),
    }
}

impl KmsScanoutSink {
    pub fn open(card_path: &Path) -> io::Result<Self> {
        Self::open_with_refresh(card_path, None)
    }

    pub fn open_with_refresh(card_path: &Path, preferred_hz: Option<u32>) -> io::Result<Self> {
        let node = DrmNode::open(card_path)?;
        let _ = node.set_client_cap(DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1);
        let atomic_capable = node.set_client_cap(DRM_CLIENT_CAP_ATOMIC, 1).is_ok();

        let (crtcs, conns, _encs) = node.get_resources()?;
        let mut selected: Option<(u32, u32, DrmModeModeInfo, u32, u32, Vec<u32>)> = None;

        for conn_id in conns {
            let (conn, modes, encoders) = node.get_connector(conn_id)?;
            if conn.connection != DRM_MODE_CONNECTED || modes.is_empty() {
                continue;
            }
            let mode = select_best_mode(&modes, preferred_hz);
            let mut available_hz: Vec<u32> = modes
                .iter()
                .filter(|m| m.hdisplay == mode.hdisplay && m.vdisplay == mode.vdisplay)
                .map(|m| (exact_mode_refresh_mhz(*m) + 500) / 1_000)
                .collect();
            available_hz.sort_unstable_by(|a, b| b.cmp(a));
            available_hz.dedup();

            // Resolve active or compatible CRTC for this connector.
            let mut crtc_id = None;
            if conn.encoder_id != 0 {
                if let Ok(enc) = node.get_encoder(conn.encoder_id) {
                    if enc.crtc_id != 0 {
                        crtc_id = Some(enc.crtc_id);
                    }
                }
            }
            if crtc_id.is_none() {
                for enc_id in encoders {
                    if let Ok(enc) = node.get_encoder(enc_id) {
                        for (idx, &cid) in crtcs.iter().enumerate() {
                            if (enc.possible_crtcs & (1u32 << idx)) != 0 {
                                crtc_id = Some(cid);
                                break;
                            }
                        }
                    }
                    if crtc_id.is_some() {
                        break;
                    }
                }
            }
            if let Some(cid) = crtc_id {
                selected = Some((conn_id, cid, mode, conn.mm_width, conn.mm_height, available_hz));
                break;
            }
        }

        let (connector_id, crtc_id, mode, raw_mm_w, raw_mm_h, available_hz) =
            selected.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "no connected KMS connector with available CRTC",
                )
            })?;
        let saved_crtc = node.get_crtc(crtc_id)?;
        let w = u32::from(mode.hdisplay);
        let h = u32::from(mode.vdisplay);
        let mm_width = if raw_mm_w > 0 {
            raw_mm_w
        } else {
            (w.saturating_mul(254) / 960).max(160)
        };
        let mm_height = if raw_mm_h > 0 {
            raw_mm_h
        } else {
            (h.saturating_mul(254) / 960).max(90)
        };

        let vrr_capable = node
            .find_object_property(connector_id, DRM_MODE_OBJECT_CONNECTOR, "vrr_capable")
            .ok()
            .flatten()
            .is_some_and(|(_, v)| v != 0);
        let (vrr_prop_id, vrr_enabled) = node
            .find_object_property(crtc_id, DRM_MODE_OBJECT_CRTC, "VRR_ENABLED")
            .ok()
            .flatten()
            .map(|(pid, val)| (Some(pid), Some(val != 0)))
            .unwrap_or((None, None));
        let hdr_meta_prop_id = node
            .find_object_property(connector_id, DRM_MODE_OBJECT_CONNECTOR, "HDR_OUTPUT_METADATA")
            .ok()
            .flatten()
            .map(|(pid, _)| pid);
        let colorspace_prop_id = node
            .find_object_property(connector_id, DRM_MODE_OBJECT_CONNECTOR, "Colorspace")
            .ok()
            .flatten()
            .map(|(pid, _)| pid);
        let colorspace_bt2020_rgb = colorspace_prop_id.and_then(|pid| {
            node.find_property_enum_value(pid, "BT2020_RGB")
                .ok()
                .flatten()
                .or_else(|| node.find_property_enum_value(pid, "BT2020_YCC").ok().flatten())
        });
        let colorspace_default = colorspace_prop_id.and_then(|pid| {
            node.find_property_enum_value(pid, "Default").ok().flatten()
        });
        let max_bpc_prop_id = node
            .find_object_property(connector_id, DRM_MODE_OBJECT_CONNECTOR, "max bpc")
            .ok()
            .flatten()
            .map(|(pid, _)| pid);
        let dpms_prop_id = node
            .find_object_property(connector_id, DRM_MODE_OBJECT_CONNECTOR, "DPMS")
            .ok()
            .flatten()
            .map(|(pid, _)| pid);
        let link_status_prop_id = node
            .find_object_property(connector_id, DRM_MODE_OBJECT_CONNECTOR, "link-status")
            .ok()
            .flatten()
            .map(|(pid, _)| pid);
        if let Some(pid) = max_bpc_prop_id {
            let _ = node.set_object_property(connector_id, DRM_MODE_OBJECT_CONNECTOR, pid, 10);
        }

        let fb0 = alloc_dumb_fb(&node, w, h)?;
        let fb1 = alloc_dumb_fb(&node, w, h)?;
        let hw_cursor = init_hw_cursor(&node, crtc_id, w, h);

        Ok(Self {
            node,
            connector_id,
            crtc_id,
            saved_crtc,
            mode,
            mm_width,
            mm_height,
            preferred_hz,
            available_hz,
            vrr_prop_id,
            vrr_capable,
            vrr_enabled,
            hdr_meta_prop_id,
            colorspace_prop_id,
            colorspace_bt2020_rgb,
            colorspace_default,
            max_bpc_prop_id,
            dpms_prop_id,
            dpms_off: false,
            link_status_prop_id,
            hdr_blob_id: None,
            hdr_enabled: false,
            hdr_max_nits: 1000,
            buffers: [fb0, fb1],
            front_idx: 0,
            buf_needs_full: [true, true],
            buf_dirty: [None, None],
            active_dmabuf_fb: None,
            retiring_dmabuf_fb: None,
            gpu_fbs: None,
            gpu_front_slot: None,
            hw_cursor,
            atomic_capable,
            modeset_done: false,
            connector_disconnected: false,
            hotplug_pending: false,
            last_modeset_at: Instant::now(),
            flip_pending: false,
            flip_submitted_at: Instant::now(),
        })
    }

    pub fn drm_fd(&self) -> BorrowedFd<'_> {
        self.node.as_fd()
    }

    pub fn is_flip_pending(&self) -> bool {
        self.flip_pending
    }

    /// Drains `DRM_EVENT_FLIP_COMPLETE` events from the DRM fd without blocking.
    /// Returns `true` when an in-flight flip completed (or exceeded the 50 ms safety timeout).
    pub fn poll_flip_events(&mut self) -> bool {
        let completed = self.node.drain_flip_events();
        if completed > 0 {
            let was_pending = self.flip_pending;
            self.flip_pending = false;
            return was_pending;
        }
        if self.flip_pending && self.flip_submitted_at.elapsed() >= Duration::from_millis(50) {
            self.flip_pending = false;
            return true;
        }
        false
    }

    pub fn has_hardware_cursor(&self) -> bool {
        self.hw_cursor.is_some()
    }

    /// Updates the DRM hardware cursor plane position directly without touching the primary FB.
    pub fn move_hardware_cursor(&mut self, x: i32, y: i32) {
        if let Some(ref mut cur) = self.hw_cursor {
            if cur.x == x && cur.y == y {
                return;
            }
            cur.x = x;
            cur.y = y;
            if cur.visible && self.modeset_done {
                let _ = self.node.move_cursor(self.crtc_id, x, y);
            }
        }
    }

    pub fn set_hardware_cursor_visible(&mut self, visible: bool) {
        if let Some(ref mut cur) = self.hw_cursor {
            if cur.visible == visible {
                return;
            }
            cur.visible = visible;
            if self.modeset_done {
                if visible {
                    let _ = self
                        .node
                        .set_cursor_bo(self.crtc_id, cur.handle, cur.width, cur.height, 0, 0);
                    let _ = self.node.move_cursor(self.crtc_id, cur.x, cur.y);
                } else {
                    let _ = self.node.set_cursor_bo(self.crtc_id, 0, 0, 0, 0, 0);
                }
            }
        }
    }

    fn apply_hardware_cursor_state(&self) {
        if let Some(ref cur) = self.hw_cursor {
            if cur.visible {
                let _ = self
                    .node
                    .set_cursor_bo(self.crtc_id, cur.handle, cur.width, cur.height, 0, 0);
                let _ = self.node.move_cursor(self.crtc_id, cur.x, cur.y);
            } else {
                let _ = self.node.set_cursor_bo(self.crtc_id, 0, 0, 0, 0, 0);
            }
        }
    }

    pub fn refresh_mhz(&self) -> u32 {
        exact_mode_refresh_mhz(self.mode)
    }

    pub fn physical_size_mm(&self) -> (u32, u32) {
        (self.mm_width, self.mm_height)
    }

    pub fn available_refresh_rates(&self) -> &[u32] {
        &self.available_hz
    }

    pub fn vrr_capable(&self) -> bool {
        self.vrr_capable && self.vrr_prop_id.is_some()
    }

    pub fn vrr_enabled(&self) -> bool {
        self.vrr_enabled.unwrap_or(false)
    }

    pub fn hdr_capable(&self) -> bool {
        self.hdr_meta_prop_id.is_some()
            && self.colorspace_prop_id.is_some()
            && self.colorspace_bt2020_rgb.is_some()
    }

    pub fn hdr_enabled(&self) -> bool {
        self.hdr_enabled
    }

    /// Toggles HDMI/DP HDR10 (BT.2020 + SMPTE ST.2084 PQ) output metadata on the connector.
    /// Commits `Colorspace` and `HDR_OUTPUT_METADATA` in a single atomic KMS transaction when
    /// supported so the display executes one HDMI InfoFrame transition instead of blanking twice.
    /// Returns `Ok(true)` if the state changed, `Ok(false)` if unchanged or unsupported.
    pub fn set_hdr_enabled(&mut self, enable: bool, max_nits: u32) -> io::Result<bool> {
        let Some(meta_pid) = self.hdr_meta_prop_id else {
            return Ok(false);
        };
        if enable && !self.hdr_capable() {
            return Ok(false);
        }
        let target_nits = max_nits.clamp(400, 10_000);
        if self.hdr_enabled == enable && (!enable || self.hdr_max_nits == target_nits) {
            return Ok(false);
        }
        if enable {
            let meta = DrmHdrOutputMetadata::hdr10_bt2020(target_nits).to_bytes();
            let blob_id = self.node.create_property_blob(&meta)?;
            let mut props = Vec::with_capacity(2);
            let mut vals = Vec::with_capacity(2);
            if let (Some(cs_pid), Some(bt2020)) =
                (self.colorspace_prop_id, self.colorspace_bt2020_rgb)
            {
                props.push(cs_pid);
                vals.push(bt2020);
            }
            props.push(meta_pid);
            vals.push(u64::from(blob_id));

            let atomic_ok = self.atomic_capable
                && self
                    .node
                    .mode_atomic(
                        DRM_MODE_ATOMIC_ALLOW_MODESET,
                        &[self.connector_id],
                        &[props.len() as u32],
                        &props,
                        &vals,
                    )
                    .is_ok();
            if !atomic_ok {
                for (&pid, &val) in props.iter().zip(vals.iter()) {
                    if let Err(e) = self.node.set_object_property(
                        self.connector_id,
                        DRM_MODE_OBJECT_CONNECTOR,
                        pid,
                        val,
                    ) {
                        let _ = self.node.destroy_property_blob(blob_id);
                        return Err(e);
                    }
                }
            }
            if let Some(old) = self.hdr_blob_id.replace(blob_id) {
                let _ = self.node.destroy_property_blob(old);
            }
            self.hdr_enabled = true;
            self.hdr_max_nits = target_nits;
            self.last_modeset_at = Instant::now();
            Ok(true)
        } else {
            let mut props = Vec::with_capacity(2);
            let mut vals = Vec::with_capacity(2);
            props.push(meta_pid);
            vals.push(0);
            if let (Some(cs_pid), Some(def_val)) =
                (self.colorspace_prop_id, self.colorspace_default)
            {
                props.push(cs_pid);
                vals.push(def_val);
            }
            let atomic_ok = self.atomic_capable
                && self
                    .node
                    .mode_atomic(
                        DRM_MODE_ATOMIC_ALLOW_MODESET,
                        &[self.connector_id],
                        &[props.len() as u32],
                        &props,
                        &vals,
                    )
                    .is_ok();
            if !atomic_ok {
                for (&pid, &val) in props.iter().zip(vals.iter()) {
                    let _ = self.node.set_object_property(
                        self.connector_id,
                        DRM_MODE_OBJECT_CONNECTOR,
                        pid,
                        val,
                    );
                }
            }
            if let Some(old) = self.hdr_blob_id.take() {
                let _ = self.node.destroy_property_blob(old);
            }
            self.hdr_enabled = false;
            self.last_modeset_at = Instant::now();
            Ok(true)
        }
    }

    /// Toggles the DRM CRTC `VRR_ENABLED` software property without triggering an HDMI hotplug.
    /// Returns `Ok(true)` if the property was changed, `Ok(false)` if unchanged or unsupported.
    pub fn set_vrr_enabled(&mut self, enable: bool) -> io::Result<bool> {
        let Some(prop_id) = self.vrr_prop_id else {
            return Ok(false);
        };
        if enable && !self.vrr_capable {
            return Ok(false);
        }
        if self.vrr_enabled == Some(enable) {
            return Ok(false);
        }
        self.node
            .set_object_property(self.crtc_id, DRM_MODE_OBJECT_CRTC, prop_id, u64::from(enable))?;
        self.vrr_enabled = Some(enable);
        Ok(true)
    }

    pub fn is_connector_disconnected(&self) -> bool {
        self.connector_disconnected
    }

    /// Handles a kernel `NETLINK_KOBJECT_UEVENT` DRM hotplug event (monitor power-cycle,
    /// cable reconnect, or OSD VRR/HDR toggle) and forces link retraining when connected.
    pub fn handle_hotplug_event(&mut self) -> bool {
        self.hotplug_pending = true;
        self.probe_and_recover(true)
    }

    /// Probes connector HPD status and automatically re-applies CRTC modeset after monitor
    /// power cycles, OSD toggles (e.g. VRR/HDR switch), or HDMI cable reconnects.
    ///
    /// Fast no-op while healthy: avoids `DRM_IOCTL_MODE_GETCONNECTOR` DDC/I2C EDID probes
    /// (50–150 ms blocking kernel stalls on NVIDIA/HDMI) during normal connected operation.
    pub fn check_hotplug_and_recover(&mut self) -> bool {
        if self.modeset_done && !self.connector_disconnected && !self.hotplug_pending {
            return false;
        }
        self.probe_and_recover(self.hotplug_pending)
    }

    fn probe_and_recover(&mut self, from_uevent: bool) -> bool {
        let Ok((conn, modes, _)) = self.node.get_connector(self.connector_id) else {
            return false;
        };
        if conn.connection != DRM_MODE_CONNECTED || modes.is_empty() {
            let _ = self.node.drain_flip_events();
            self.flip_pending = false;
            self.connector_disconnected = true;
            self.modeset_done = false;
            self.hotplug_pending = false;
            self.buf_needs_full = [true, true];
            self.buf_dirty = [None, None];
            return false;
        }
        let link_bad = self
            .node
            .find_object_property(self.connector_id, DRM_MODE_OBJECT_CONNECTOR, "link-status")
            .ok()
            .flatten()
            .is_some_and(|(_, v)| v != 0);
        let was_down = self.connector_disconnected || !self.modeset_done;
        if !was_down && !link_bad {
            // Suppress self-triggered HOTPLUG=1 uevents emitted by NVIDIA DRM right after our own
            // SetCrtc modeset (preventing an infinite blank/re-enable loop).
            if !from_uevent || self.last_modeset_at.elapsed() < Duration::from_secs(2) {
                self.hotplug_pending = false;
                return false;
            }
        }
        let force_retrain = from_uevent && self.modeset_done;
        // Re-check vrr_capable after EDID refresh (e.g. user toggled VRR in TV OSD).
        self.vrr_capable = self
            .node
            .find_object_property(self.connector_id, DRM_MODE_OBJECT_CONNECTOR, "vrr_capable")
            .ok()
            .flatten()
            .is_some_and(|(_, v)| v != 0);
        // Reset link-status to GOOD (0) if kernel marked the HDMI/DP link BAD during power-off.
        if let Some(pid) = self.link_status_prop_id {
            let _ = self.node.set_object_property(
                self.connector_id,
                DRM_MODE_OBJECT_CONNECTOR,
                pid,
                0,
            );
        }
        // Pick matching resolution mode (preserving dumb/GPU buffer geometry).
        let cur_w = self.mode.hdisplay;
        let cur_h = self.mode.vdisplay;
        let same_res: Vec<DrmModeModeInfo> = modes
            .iter()
            .copied()
            .filter(|m| m.hdisplay == cur_w && m.vdisplay == cur_h)
            .collect();
        if !same_res.is_empty() {
            self.mode = select_best_mode(&same_res, self.preferred_hz);
        }
        let fb_id = match (self.gpu_front_slot, &self.gpu_fbs) {
            (Some(s), Some(fbs)) => fbs[s & 1].fb_id,
            _ => self.buffers[self.front_idx].fb_id,
        };
        // Briefly blank CRTC on external hotplug retrain so NVIDIA DRM executes a full HDMI FRL / DP
        // link retrain rather than eliding an identical (fb_id, mode) SetCrtc call.
        if force_retrain {
            let _ = self.node.set_crtc(self.crtc_id, 0, &[], None);
        }
        if let Some(pid) = self.dpms_prop_id {
            let _ = self.node.set_object_property(
                self.connector_id,
                DRM_MODE_OBJECT_CONNECTOR,
                pid,
                0, // DRM_MODE_DPMS_ON
            );
        }
        if let Some(pid) = self.max_bpc_prop_id {
            let _ = self.node.set_object_property(
                self.connector_id,
                DRM_MODE_OBJECT_CONNECTOR,
                pid,
                10,
            );
        }
        if let (Some(pid), Some(vrr)) = (self.vrr_prop_id, self.vrr_enabled) {
            let _ = self.node.set_object_property(
                self.crtc_id,
                DRM_MODE_OBJECT_CRTC,
                pid,
                u64::from(vrr && self.vrr_capable),
            );
        }
        if self.hdr_enabled {
            if let (Some(cs_pid), Some(bt2020)) =
                (self.colorspace_prop_id, self.colorspace_bt2020_rgb)
            {
                let _ = self.node.set_object_property(
                    self.connector_id,
                    DRM_MODE_OBJECT_CONNECTOR,
                    cs_pid,
                    bt2020,
                );
            }
            if let (Some(meta_pid), Some(blob_id)) = (self.hdr_meta_prop_id, self.hdr_blob_id) {
                let _ = self.node.set_object_property(
                    self.connector_id,
                    DRM_MODE_OBJECT_CONNECTOR,
                    meta_pid,
                    u64::from(blob_id),
                );
            }
        }
        if self
            .node
            .set_crtc(self.crtc_id, fb_id, &[self.connector_id], Some(self.mode))
            .is_ok()
        {
            let _ = self.node.drain_flip_events();
            self.flip_pending = false;
            self.connector_disconnected = false;
            self.modeset_done = true;
            self.hotplug_pending = false;
            self.last_modeset_at = Instant::now();
            self.buf_needs_full = [true, true];
            self.buf_dirty = [None, None];
            self.apply_hardware_cursor_state();
            return true;
        }
        let _ = self.node.drain_flip_events();
        self.flip_pending = false;
        self.modeset_done = false;
        self.connector_disconnected = true;
        false
    }

    /// Copies `pixels` directly into the back KMS dumb buffer and optionally stamps a cursor
    /// overlay in-place before flipping (avoiding a redundant 33 MB intermediate framebuffer copy).
    pub fn present_argb8888_with_cursor(
        &mut self,
        pixels: &[u32],
        cursor: Option<(i32, i32, u32)>,
    ) -> io::Result<()> {
        self.present_argb8888_damaged(pixels, None, cursor)
    }

    /// Damage-tracked double-buffered KMS present.
    ///
    /// Copies only the accumulated dirty rectangle for the target back dumb buffer (age=2 tracking)
    /// when `damage` is `Some` and no in-place cursor overlay is requested, reducing 4K memory traffic
    /// from 33 MB/frame to a few kilobytes on cursor moves and terminal updates.
    pub fn present_argb8888_damaged(
        &mut self,
        pixels: &[u32],
        damage: Option<Rect>,
        cursor: Option<(i32, i32, u32)>,
    ) -> io::Result<()> {
        let w = self.width() as usize;
        let h = self.height() as usize;
        if pixels.len() != w * h {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "framebuffer size mismatch for KMS mode",
            ));
        }
        let back_idx = 1 - self.front_idx;
        if let Some(dmg) = damage {
            self.buf_dirty[0] = union_rect(self.buf_dirty[0], dmg);
            self.buf_dirty[1] = union_rect(self.buf_dirty[1], dmg);
        } else {
            self.buf_needs_full = [true, true];
            self.buf_dirty = [None, None];
        }
        if cursor.is_some() {
            // In-place cursor stamping mutates the back buffer directly; force full sync on next use.
            self.buf_needs_full[back_idx] = true;
        }

        self.poll_flip_events();
        if self.modeset_done && self.flip_pending {
            return Ok(());
        }

        let back = &mut self.buffers[back_idx];
        let pitch = back.pitch as usize;
        if self.buf_needs_full[back_idx] {
            back.map.copy_argb8888_rows(pixels, w, h, pitch);
            self.buf_needs_full[back_idx] = false;
            self.buf_dirty[back_idx] = None;
        } else if let Some(rect) = self.buf_dirty[back_idx].take() {
            back.map.copy_argb8888_rect(pixels, w, h, pitch, rect);
        }
        if let Some((px, py, scale)) = cursor {
            back.map
                .draw_cursor_overlay(w as u32, h as u32, pitch, px, py, scale);
            self.buf_needs_full[back_idx] = true;
        }

        let fb_id = back.fb_id;
        self.gpu_front_slot = None;
        if !self.modeset_done {
            match self
                .node
                .set_crtc(self.crtc_id, fb_id, &[self.connector_id], Some(self.mode))
            {
                Ok(()) => {
                    self.flip_pending = false;
                    self.modeset_done = true;
                    self.connector_disconnected = false;
                    self.last_modeset_at = Instant::now();
                    self.front_idx = back_idx;
                    self.rotate_dmabuf_fb(None);
                    self.apply_hardware_cursor_state();
                }
                Err(_) => {
                    self.flip_pending = false;
                    self.connector_disconnected = true;
                    self.buf_needs_full = [true, true];
                    self.buf_dirty = [None, None];
                }
            }
        } else {
            match self
                .node
                .page_flip(self.crtc_id, fb_id, DRM_MODE_PAGE_FLIP_EVENT)
            {
                Ok(()) => {
                    self.flip_pending = true;
                    self.flip_submitted_at = Instant::now();
                    self.front_idx = back_idx;
                    self.rotate_dmabuf_fb(None);
                }
                // EBUSY (16): previous page flip still pending vblank; avoid blocking SETCRTC stutter.
                Err(e) if e.raw_os_error() == Some(16) => {
                    self.flip_pending = true;
                    self.flip_submitted_at = Instant::now();
                }
                Err(_) => {
                    let _ = self.node.drain_flip_events();
                    self.flip_pending = false;
                    match self.node.set_crtc(
                        self.crtc_id,
                        fb_id,
                        &[self.connector_id],
                        Some(self.mode),
                    ) {
                        Ok(()) => {
                            self.front_idx = back_idx;
                            self.rotate_dmabuf_fb(None);
                        }
                        Err(_) => {
                            self.modeset_done = false;
                            self.connector_disconnected = true;
                            self.buf_needs_full = [true, true];
                            self.buf_dirty = [None, None];
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn destroy_imported_fb(&self, fb: ImportedFb) {
        let _ = self.node.rm_fb(fb.fb_id);
        let _ = self.node.gem_close(fb.handle);
    }

    fn rotate_dmabuf_fb(&mut self, next: Option<ImportedFb>) {
        if next.is_some() {
            self.buf_needs_full = [true, true];
            self.buf_dirty = [None, None];
            self.gpu_front_slot = None;
        }
        if let Some(old) = self.retiring_dmabuf_fb.take() {
            self.destroy_imported_fb(old);
        }
        self.retiring_dmabuf_fb = self.active_dmabuf_fb.take();
        self.active_dmabuf_fb = next;
    }

    /// Registers a persistent pair of Vulkan-exported VRAM DMA-BUFs as KMS framebuffers once
    /// at startup for zero-readback GPU-direct scanout flips (`present_gpu_fb`).
    #[allow(clippy::type_complexity)]
    pub fn register_gpu_scanout_buffers(
        &mut self,
        bufs: [(BorrowedFd<'_>, u32, u32, u32, u32, u32, u64); 2],
    ) -> io::Result<()> {
        let mut imported: Vec<ImportedFb> = Vec::with_capacity(2);
        for (fd, width, height, fourcc_code, stride, offset, modifier) in bufs {
            if width != self.width() || height != self.height() {
                for fb in imported {
                    self.destroy_imported_fb(fb);
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "gpu scanout buffer dimensions do not match KMS mode",
                ));
            }
            let handle = match self.node.prime_fd_to_handle(fd) {
                Ok(h) => h,
                Err(e) => {
                    for fb in imported {
                        self.destroy_imported_fb(fb);
                    }
                    return Err(e);
                }
            };
            let fb_id = match self
                .node
                .add_fb2_with_modifier(width, height, fourcc_code, handle, stride, offset, modifier)
            {
                Ok(id) => id,
                Err(e) => {
                    let _ = self.node.gem_close(handle);
                    for fb in imported {
                        self.destroy_imported_fb(fb);
                    }
                    return Err(e);
                }
            };
            imported.push(ImportedFb { handle, fb_id });
        }
        if let Some(old) = self.gpu_fbs.take() {
            for fb in old {
                self.destroy_imported_fb(fb);
            }
        }
        let mut it = imported.into_iter();
        self.gpu_fbs = Some([it.next().unwrap(), it.next().unwrap()]);
        Ok(())
    }

    /// Flips a pre-registered Vulkan VRAM framebuffer (`slot = 0 | 1`) directly onto the CRTC.
    /// Returns `Ok(true)` when accepted, `Ok(false)` on `EBUSY` (previous flip still pending).
    pub fn present_gpu_fb(&mut self, slot: usize) -> io::Result<bool> {
        let idx = slot & 1;
        let fb_id = self
            .gpu_fbs
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no gpu scanout buffers"))?[idx]
            .fb_id;
        self.poll_flip_events();
        if self.modeset_done && self.flip_pending {
            return Ok(false);
        }
        self.buf_needs_full = [true, true];
        self.buf_dirty = [None, None];
        if !self.modeset_done {
            match self
                .node
                .set_crtc(self.crtc_id, fb_id, &[self.connector_id], Some(self.mode))
            {
                Ok(()) => {
                    self.flip_pending = false;
                    self.modeset_done = true;
                    self.connector_disconnected = false;
                    self.last_modeset_at = Instant::now();
                    self.gpu_front_slot = Some(idx);
                    self.rotate_dmabuf_fb(None);
                    self.apply_hardware_cursor_state();
                    Ok(true)
                }
                Err(e) => {
                    self.flip_pending = false;
                    self.connector_disconnected = true;
                    Err(e)
                }
            }
        } else {
            match self
                .node
                .page_flip(self.crtc_id, fb_id, DRM_MODE_PAGE_FLIP_EVENT)
            {
                Ok(()) => {
                    self.flip_pending = true;
                    self.flip_submitted_at = Instant::now();
                    self.gpu_front_slot = Some(idx);
                    self.rotate_dmabuf_fb(None);
                    Ok(true)
                }
                Err(e) if e.raw_os_error() == Some(16) => {
                    self.flip_pending = true;
                    self.flip_submitted_at = Instant::now();
                    Ok(false)
                }
                Err(_) => {
                    let _ = self.node.drain_flip_events();
                    self.flip_pending = false;
                    match self.node.set_crtc(
                        self.crtc_id,
                        fb_id,
                        &[self.connector_id],
                        Some(self.mode),
                    ) {
                        Ok(()) => {
                            self.gpu_front_slot = Some(idx);
                            self.rotate_dmabuf_fb(None);
                            self.apply_hardware_cursor_state();
                            Ok(true)
                        }
                        Err(e) => {
                            self.modeset_done = false;
                            self.connector_disconnected = true;
                            Err(e)
                        }
                    }
                }
            }
        }
    }

    /// Zero-copy direct KMS scanout of an imported GPU DMA-BUF onto the active CRTC.
    ///
    /// Returns `Ok(true)` when KMS accepted a new flip/modeset to this buffer, `Ok(false)` on
    /// `EBUSY` (previous buffer still scanning out), or `Err` when direct scanout is unsupported.
    /// Keeps the previously scanning FB alive across one flip before releasing its DRM FB/GEM handle.
    #[allow(clippy::too_many_arguments)]
    pub fn present_dmabuf(
        &mut self,
        dmabuf_fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        fourcc_code: u32,
        stride: u32,
        offset: u32,
        modifier: u64,
    ) -> io::Result<bool> {
        if width != self.width() || height != self.height() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "dmabuf dimensions do not match KMS mode",
            ));
        }
        self.poll_flip_events();
        if self.modeset_done && self.flip_pending {
            return Ok(false);
        }
        let handle = self.node.prime_fd_to_handle(dmabuf_fd)?;
        let fb_res = self
            .node
            .add_fb2_with_modifier(width, height, fourcc_code, handle, stride, offset, modifier)
            .or_else(|e| {
                if fourcc_code == fourcc::ARGB8888 {
                    self.node.add_fb2_with_modifier(
                        width,
                        height,
                        fourcc::XRGB8888,
                        handle,
                        stride,
                        offset,
                        modifier,
                    )
                } else {
                    Err(e)
                }
            });
        let fb_id = match fb_res {
            Ok(id) => id,
            Err(e) => {
                let _ = self.node.gem_close(handle);
                return Err(e);
            }
        };
        let imported = ImportedFb { handle, fb_id };

        if !self.modeset_done {
            match self
                .node
                .set_crtc(self.crtc_id, fb_id, &[self.connector_id], Some(self.mode))
            {
                Ok(()) => {
                    self.flip_pending = false;
                    self.modeset_done = true;
                    self.rotate_dmabuf_fb(Some(imported));
                    Ok(true)
                }
                Err(e) => {
                    self.flip_pending = false;
                    self.destroy_imported_fb(imported);
                    Err(e)
                }
            }
        } else {
            match self
                .node
                .page_flip(self.crtc_id, fb_id, DRM_MODE_PAGE_FLIP_EVENT)
            {
                Ok(()) => {
                    self.flip_pending = true;
                    self.flip_submitted_at = Instant::now();
                    self.rotate_dmabuf_fb(Some(imported));
                    Ok(true)
                }
                // EBUSY (16): previous flip pending vblank; drop new FB cleanly without stalling.
                Err(e) if e.raw_os_error() == Some(16) => {
                    self.flip_pending = true;
                    self.flip_submitted_at = Instant::now();
                    self.destroy_imported_fb(imported);
                    Ok(false)
                }
                Err(_) => {
                    let _ = self.node.drain_flip_events();
                    self.flip_pending = false;
                    match self.node.set_crtc(
                        self.crtc_id,
                        fb_id,
                        &[self.connector_id],
                        Some(self.mode),
                    ) {
                        Ok(()) => {
                            self.rotate_dmabuf_fb(Some(imported));
                            Ok(true)
                        }
                        Err(e) => {
                            self.destroy_imported_fb(imported);
                            Err(e)
                        }
                    }
                }
            }
        }
    }

    /// Returns true while the connector is powered down via `DRM_MODE_DPMS_OFF`.
    pub fn is_dpms_off(&self) -> bool {
        self.dpms_off
    }

    /// Powers off the display panel (`DRM_MODE_DPMS_OFF`) for OLED-safe lock-screen sleep.
    pub fn set_dpms_off(&mut self) -> io::Result<()> {
        if self.dpms_off {
            return Ok(());
        }
        let _ = self.node.drain_flip_events();
        self.flip_pending = false;
        if self.hw_cursor.is_some() {
            let _ = self.node.set_cursor_bo(self.crtc_id, 0, 0, 0, 0, 0);
        }
        if let Some(pid) = self.dpms_prop_id {
            self.node.set_object_property(
                self.connector_id,
                DRM_MODE_OBJECT_CONNECTOR,
                pid,
                3, // DRM_MODE_DPMS_OFF
            )?;
        } else {
            self.node.set_crtc(self.crtc_id, 0, &[], None)?;
        }
        self.dpms_off = true;
        Ok(())
    }

    /// Powers the display panel back on (`DRM_MODE_DPMS_ON`) and restores active CRTC scanout.
    pub fn set_dpms_on(&mut self) -> io::Result<()> {
        if !self.dpms_off {
            return Ok(());
        }
        if let Some(pid) = self.dpms_prop_id {
            let _ = self.node.set_object_property(
                self.connector_id,
                DRM_MODE_OBJECT_CONNECTOR,
                pid,
                0, // DRM_MODE_DPMS_ON
            );
        }
        let fb_id = match (self.gpu_front_slot, &self.gpu_fbs) {
            (Some(s), Some(fbs)) => fbs[s & 1].fb_id,
            _ => self.buffers[self.front_idx].fb_id,
        };
        let res = self
            .node
            .set_crtc(self.crtc_id, fb_id, &[self.connector_id], Some(self.mode));
        let _ = self.node.drain_flip_events();
        self.dpms_off = false;
        self.flip_pending = false;
        self.connector_disconnected = false;
        self.modeset_done = res.is_ok();
        self.last_modeset_at = Instant::now();
        self.buf_needs_full = [true, true];
        self.buf_dirty = [None, None];
        self.apply_hardware_cursor_state();
        res
    }

    /// Restores the saved console CRTC and drops DRM master so another VT can take over display.
    pub fn suspend_for_vt_switch(&mut self) {
        let _ = self.node.drain_flip_events();
        self.flip_pending = false;
        if self.dpms_off {
            if let Some(pid) = self.dpms_prop_id {
                let _ = self.node.set_object_property(
                    self.connector_id,
                    DRM_MODE_OBJECT_CONNECTOR,
                    pid,
                    0,
                );
            }
            self.dpms_off = false;
        }
        if self.hdr_enabled {
            let _ = self.set_hdr_enabled(false, self.hdr_max_nits);
        }
        if self.hw_cursor.is_some() {
            let _ = self.node.set_cursor_bo(self.crtc_id, 0, 0, 0, 0, 0);
        }
        if self.modeset_done && self.saved_crtc.mode_valid != 0 {
            let _ = self.node.set_crtc(
                self.saved_crtc.crtc_id,
                self.saved_crtc.fb_id,
                &[self.connector_id],
                Some(self.saved_crtc.mode),
            );
        }
        if let Some(fb) = self.retiring_dmabuf_fb.take() {
            self.destroy_imported_fb(fb);
        }
        if let Some(fb) = self.active_dmabuf_fb.take() {
            self.destroy_imported_fb(fb);
        }
        self.modeset_done = false;
        self.buf_needs_full = [true, true];
        self.buf_dirty = [None, None];
        let _ = self.node.drop_master();
    }

    /// Re-acquires DRM master and marks modeset pending when switching back to this VT.
    pub fn resume_from_vt_switch(&mut self) -> io::Result<()> {
        self.node.set_master()?;
        let _ = self.node.drain_flip_events();
        self.flip_pending = false;
        self.modeset_done = false;
        self.buf_needs_full = [true, true];
        self.buf_dirty = [None, None];
        Ok(())
    }
}

fn init_hw_cursor(node: &DrmNode, crtc_id: u32, out_w: u32, out_h: u32) -> Option<HwCursor> {
    let cw = node
        .get_cap(DRM_CAP_CURSOR_WIDTH)
        .ok()
        .filter(|&v| (64..=256).contains(&v))
        .unwrap_or(64) as u32;
    let ch = node
        .get_cap(DRM_CAP_CURSOR_HEIGHT)
        .ok()
        .filter(|&v| (64..=256).contains(&v))
        .unwrap_or(64) as u32;
    let dumb = node.create_dumb(cw, ch, 32).ok()?;
    let scale = if out_w >= 2560 || out_h >= 1600 { 2 } else { 1 };
    let mapped = match node.map_dumb(dumb.handle, dumb.size as usize) {
        Ok(mut m) => {
            m.draw_cursor_plane_bo(cw, ch, dumb.pitch as usize, scale);
            drop(m);
            true
        }
        Err(_) => false,
    };
    if !mapped {
        let _ = node.destroy_dumb(dumb.handle);
        return None;
    }
    if node.set_cursor_bo(crtc_id, dumb.handle, cw, ch, 0, 0).is_err() {
        let _ = node.destroy_dumb(dumb.handle);
        return None;
    }
    let init_x = (out_w / 2) as i32;
    let init_y = (out_h / 2) as i32;
    let _ = node.move_cursor(crtc_id, init_x, init_y);
    Some(HwCursor {
        handle: dumb.handle,
        width: cw,
        height: ch,
        x: init_x,
        y: init_y,
        visible: true,
    })
}

fn alloc_dumb_fb(node: &DrmNode, width: u32, height: u32) -> io::Result<DumbFb> {
    let dumb = node.create_dumb(width, height, 32)?;
    let fb_id = match node.add_fb2(width, height, fourcc::XRGB8888, dumb.handle, dumb.pitch) {
        Ok(id) => id,
        Err(e) => {
            let _ = node.destroy_dumb(dumb.handle);
            return Err(e);
        }
    };
    let map = match node.map_dumb(dumb.handle, dumb.size as usize) {
        Ok(m) => m,
        Err(e) => {
            let _ = node.rm_fb(fb_id);
            let _ = node.destroy_dumb(dumb.handle);
            return Err(e);
        }
    };
    Ok(DumbFb {
        handle: dumb.handle,
        fb_id,
        pitch: dumb.pitch,
        map,
    })
}

impl DisplaySink for KmsScanoutSink {
    fn width(&self) -> u32 {
        u32::from(self.mode.hdisplay)
    }

    fn height(&self) -> u32 {
        u32::from(self.mode.vdisplay)
    }

    fn refresh_hz(&self) -> u32 {
        ((exact_mode_refresh_mhz(self.mode) + 500) / 1_000).max(60)
    }

    fn present_argb8888(&mut self, pixels: &[u32]) -> io::Result<()> {
        self.present_argb8888_with_cursor(pixels, None)
    }
}

impl Drop for KmsScanoutSink {
    fn drop(&mut self) {
        let _ = self.node.drain_flip_events();
        self.flip_pending = false;
        if self.dpms_off {
            if let Some(pid) = self.dpms_prop_id {
                let _ = self.node.set_object_property(
                    self.connector_id,
                    DRM_MODE_OBJECT_CONNECTOR,
                    pid,
                    0, // DRM_MODE_DPMS_ON
                );
            }
            self.dpms_off = false;
        }
        if self.hdr_enabled || self.hdr_blob_id.is_some() {
            let _ = self.set_hdr_enabled(false, self.hdr_max_nits);
        }
        if let Some(cur) = self.hw_cursor.take() {
            let _ = self.node.set_cursor_bo(self.crtc_id, 0, 0, 0, 0, 0);
            let _ = self.node.destroy_dumb(cur.handle);
        }
        if self.modeset_done && self.saved_crtc.mode_valid != 0 {
            let _ = self.node.set_crtc(
                self.saved_crtc.crtc_id,
                self.saved_crtc.fb_id,
                &[self.connector_id],
                Some(self.saved_crtc.mode),
            );
        }
        if let Some(fb) = self.retiring_dmabuf_fb.take() {
            self.destroy_imported_fb(fb);
        }
        if let Some(fb) = self.active_dmabuf_fb.take() {
            self.destroy_imported_fb(fb);
        }
        if let Some(fbs) = self.gpu_fbs.take() {
            for fb in fbs {
                self.destroy_imported_fb(fb);
            }
        }
        for fb in &self.buffers {
            let _ = self.node.rm_fb(fb.fb_id);
            let _ = self.node.destroy_dumb(fb.handle);
        }
    }
}

/// Deterministic double-buffered scanout sink for headless/CI verification.
pub struct MockScanoutSink {
    width: u32,
    height: u32,
    refresh_hz: u32,
    buffers: [Vec<u32>; 2],
    front_idx: usize,
    pub flip_count: u64,
}

impl MockScanoutSink {
    pub fn new(width: u32, height: u32, refresh_hz: u32) -> Self {
        let len = (width as usize) * (height as usize);
        Self {
            width,
            height,
            refresh_hz,
            buffers: [vec![0u32; len], vec![0u32; len]],
            front_idx: 0,
            flip_count: 0,
        }
    }

    pub fn front_buffer(&self) -> &[u32] {
        &self.buffers[self.front_idx]
    }
}

impl DisplaySink for MockScanoutSink {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn refresh_hz(&self) -> u32 {
        self.refresh_hz
    }

    fn present_argb8888(&mut self, pixels: &[u32]) -> io::Result<()> {
        if pixels.len() != (self.width as usize) * (self.height as usize) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "framebuffer size mismatch",
            ));
        }
        let back = 1 - self.front_idx;
        self.buffers[back].copy_from_slice(pixels);
        self.front_idx = back;
        self.flip_count += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_buffered_scanout_sink_swaps_cleanly() {
        let mut sink = MockScanoutSink::new(16, 16, 60);
        let f1 = vec![0xFF11_2233u32; 256];
        let f2 = vec![0xFF44_5566u32; 256];
        sink.present_argb8888(&f1).unwrap();
        assert_eq!(sink.flip_count, 1);
        assert_eq!(sink.front_buffer()[0], 0xFF11_2233);
        sink.present_argb8888(&f2).unwrap();
        assert_eq!(sink.flip_count, 2);
        assert_eq!(sink.front_buffer()[0], 0xFF44_5566);
    }

    #[test]
    fn select_best_mode_picks_highest_refresh_or_requested_hz() {
        let m60 = DrmModeModeInfo {
            hdisplay: 3840,
            vdisplay: 2160,
            vrefresh: 60,
            ty: DRM_MODE_TYPE_PREFERRED,
            ..Default::default()
        };
        let m120 = DrmModeModeInfo {
            hdisplay: 3840,
            vdisplay: 2160,
            vrefresh: 120,
            ..Default::default()
        };
        let m144 = DrmModeModeInfo {
            hdisplay: 3840,
            vdisplay: 2160,
            vrefresh: 144,
            ..Default::default()
        };
        let m1080_240 = DrmModeModeInfo {
            hdisplay: 1920,
            vdisplay: 1080,
            vrefresh: 240,
            ..Default::default()
        };
        let modes = [m60, m120, m144, m1080_240];
        // Default: highest refresh at native 3840x2160 -> 144Hz (ignores lower-res 240Hz).
        assert_eq!(select_best_mode(&modes, None).vrefresh, 144);
        // Explicit 120Hz request selects 120Hz at native resolution.
        assert_eq!(select_best_mode(&modes, Some(120)).vrefresh, 120);
        // Explicit 60Hz request selects 60Hz.
        assert_eq!(select_best_mode(&modes, Some(60)).vrefresh, 60);
    }
}
