//! Live DRM/KMS double-buffered scanout sink (`KmsScanoutSink`) and testable `DisplaySink` trait.

use std::io;
use std::os::fd::BorrowedFd;
use std::path::Path;

use crate::dmabuf::fourcc;
use crate::drm_sys::{
    DRM_CLIENT_CAP_UNIVERSAL_PLANES, DRM_MODE_CONNECTED, DRM_MODE_TYPE_PREFERRED, DrmModeCrtc,
    DrmModeModeInfo, DrmNode, DumbBufferMap,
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
    buffers: [DumbFb; 2],
    front_idx: usize,
    active_dmabuf_fb: Option<ImportedFb>,
    retiring_dmabuf_fb: Option<ImportedFb>,
    modeset_done: bool,
}

impl KmsScanoutSink {
    pub fn open(card_path: &Path) -> io::Result<Self> {
        let node = DrmNode::open(card_path)?;
        let _ = node.set_client_cap(DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1);

        let (crtcs, conns, _encs) = node.get_resources()?;
        let mut selected: Option<(u32, u32, DrmModeModeInfo)> = None;

        for conn_id in conns {
            let (conn, modes, encoders) = node.get_connector(conn_id)?;
            if conn.connection != DRM_MODE_CONNECTED || modes.is_empty() {
                continue;
            }
            let mode = modes
                .iter()
                .copied()
                .find(|m| (m.ty & DRM_MODE_TYPE_PREFERRED) != 0)
                .unwrap_or(modes[0]);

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
                selected = Some((conn_id, cid, mode));
                break;
            }
        }

        let (connector_id, crtc_id, mode) = selected.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no connected KMS connector with available CRTC",
            )
        })?;
        let saved_crtc = node.get_crtc(crtc_id)?;
        let w = u32::from(mode.hdisplay);
        let h = u32::from(mode.vdisplay);

        let fb0 = alloc_dumb_fb(&node, w, h)?;
        let fb1 = alloc_dumb_fb(&node, w, h)?;

        Ok(Self {
            node,
            connector_id,
            crtc_id,
            saved_crtc,
            mode,
            buffers: [fb0, fb1],
            front_idx: 0,
            active_dmabuf_fb: None,
            retiring_dmabuf_fb: None,
            modeset_done: false,
        })
    }

    fn destroy_imported_fb(&self, fb: ImportedFb) {
        let _ = self.node.rm_fb(fb.fb_id);
        let _ = self.node.gem_close(fb.handle);
    }

    fn rotate_dmabuf_fb(&mut self, next: Option<ImportedFb>) {
        if let Some(old) = self.retiring_dmabuf_fb.take() {
            self.destroy_imported_fb(old);
        }
        self.retiring_dmabuf_fb = self.active_dmabuf_fb.take();
        self.active_dmabuf_fb = next;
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
                    self.modeset_done = true;
                    self.rotate_dmabuf_fb(Some(imported));
                    Ok(true)
                }
                Err(e) => {
                    self.destroy_imported_fb(imported);
                    Err(e)
                }
            }
        } else {
            match self.node.page_flip(self.crtc_id, fb_id, 0) {
                Ok(()) => {
                    self.rotate_dmabuf_fb(Some(imported));
                    Ok(true)
                }
                // EBUSY (16): previous flip pending vblank; drop new FB cleanly without stalling.
                Err(e) if e.raw_os_error() == Some(16) => {
                    self.destroy_imported_fb(imported);
                    Ok(false)
                }
                Err(_) => match self.node.set_crtc(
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
                },
            }
        }
    }

    /// Restores the saved console CRTC and drops DRM master so another VT can take over display.
    pub fn suspend_for_vt_switch(&mut self) {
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
        let _ = self.node.drop_master();
    }

    /// Re-acquires DRM master and marks modeset pending when switching back to this VT.
    pub fn resume_from_vt_switch(&mut self) -> io::Result<()> {
        self.node.set_master()?;
        self.modeset_done = false;
        Ok(())
    }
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
        self.mode.vrefresh.max(60)
    }

    fn present_argb8888(&mut self, pixels: &[u32]) -> io::Result<()> {
        let w = self.width() as usize;
        let h = self.height() as usize;
        if pixels.len() != w * h {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "framebuffer size mismatch for KMS mode",
            ));
        }
        let back_idx = 1 - self.front_idx;
        let back = &mut self.buffers[back_idx];
        let pitch = back.pitch as usize;
        back.map.copy_argb8888_rows(pixels, w, h, pitch);

        let fb_id = back.fb_id;
        if !self.modeset_done {
            self.node
                .set_crtc(self.crtc_id, fb_id, &[self.connector_id], Some(self.mode))?;
            self.modeset_done = true;
            self.front_idx = back_idx;
            self.rotate_dmabuf_fb(None);
        } else {
            match self.node.page_flip(self.crtc_id, fb_id, 0) {
                Ok(()) => {
                    self.front_idx = back_idx;
                    self.rotate_dmabuf_fb(None);
                }
                // EBUSY (16): previous page flip still pending vblank; avoid blocking SETCRTC stutter.
                Err(e) if e.raw_os_error() == Some(16) => {}
                Err(_) => {
                    self.node.set_crtc(
                        self.crtc_id,
                        fb_id,
                        &[self.connector_id],
                        Some(self.mode),
                    )?;
                    self.front_idx = back_idx;
                    self.rotate_dmabuf_fb(None);
                }
            }
        }
        Ok(())
    }
}

impl Drop for KmsScanoutSink {
    fn drop(&mut self) {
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
}
