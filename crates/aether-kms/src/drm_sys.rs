//! Linux DRM/KMS ioctl ABI bindings verified against `<drm/drm.h>` and `<drm/drm_mode.h>`.
//!
//! Covers:
//! - `DRM_IOCTL_SYNCOBJ_*` (create, destroy, handle_to_fd, fd_to_handle, timeline_signal,
//!   timeline_wait, query, eventfd).
//! - `DRM_IOCTL_MODE_ATOMIC` (`DRM_MODE_ATOMIC_TEST_ONLY`, `NONBLOCK`, `ALLOW_MODESET`).
//! - `DRM_IOCTL_MODE_CREATE_LEASE` / `DRM_IOCTL_MODE_REVOKE_LEASE`.

use std::ffi::CString;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use aether_wire::Rect;

const O_RDWR: i32 = 2;
const O_CLOEXEC: i32 = 0o2000000;
const PROT_READ: i32 = 0x1;
const PROT_WRITE: i32 = 0x2;
const MAP_SHARED: i32 = 0x01;
const POLLIN: i16 = 0x0001;

pub const DRM_EVENT_VBLANK: u32 = 0x01;
pub const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const DRM_IOCTL_BASE: u32 = b'd' as u32;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u32, nr: u32, size: usize) -> u64 {
    ((dir as u64) << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | (nr as u64)
}

const fn drm_iow<T>(nr: u32) -> u64 {
    ioc(IOC_WRITE, DRM_IOCTL_BASE, nr, size_of::<T>())
}

const fn drm_iowr<T>(nr: u32) -> u64 {
    ioc(IOC_READ | IOC_WRITE, DRM_IOCTL_BASE, nr, size_of::<T>())
}

pub const DRM_CAP_CURSOR_WIDTH: u64 = 8;
pub const DRM_CAP_CURSOR_HEIGHT: u64 = 9;
pub const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
pub const DRM_CLIENT_CAP_ATOMIC: u64 = 3;
pub const DRM_MODE_CONNECTED: u32 = 1;
pub const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
pub const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
pub const DRM_MODE_FB_MODIFIERS: u32 = 1 << 1;
pub const DRM_MODE_CURSOR_BO: u32 = 0x01;
pub const DRM_MODE_CURSOR_MOVE: u32 = 0x02;
pub const DRM_MODE_OBJECT_CRTC: u32 = 0xcccc_cccc;
pub const DRM_MODE_OBJECT_CONNECTOR: u32 = 0xc0c0_c0c0;

pub const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;
pub const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;
pub const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x0400;

pub const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE: u32 = 1 << 2;
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE: u32 = 1 << 1;
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE: u32 = 1 << 1;
pub const DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED: u32 = 1 << 0;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjCreate {
    pub handle: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjDestroy {
    pub handle: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjHandle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
    pub pad: u32,
    pub point: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjTimelineArray {
    pub handles: u64,
    pub points: u64,
    pub count_handles: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjTimelineWait {
    pub handles: u64,
    pub points: u64,
    pub timeout_nsec: i64,
    pub count_handles: u32,
    pub flags: u32,
    pub first_signaled: u32,
    pub pad: u32,
    pub deadline_nsec: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeAtomic {
    pub flags: u32,
    pub count_objs: u32,
    pub objs_ptr: u64,
    pub count_props_ptr: u64,
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub reserved: u64,
    pub user_data: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCreateLease {
    pub object_ids: u64,
    pub object_count: u32,
    pub flags: u32,
    pub lessee_id: u32,
    pub fd: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeRevokeLease {
    pub lessee_id: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmGetCap {
    pub capability: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSetClientCap {
    pub capability: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCursor {
    pub flags: u32,
    pub crtc_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub handle: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCursor2 {
    pub flags: u32,
    pub crtc_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub handle: u32,
    pub hot_x: i32,
    pub hot_y: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DrmModeModeInfo {
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub hskew: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub vscan: u16,
    pub vrefresh: u32,
    pub flags: u32,
    pub ty: u32,
    pub name: [u8; 32],
}

impl Default for DrmModeModeInfo {
    fn default() -> Self {
        Self {
            clock: 0,
            hdisplay: 0,
            hsync_start: 0,
            hsync_end: 0,
            htotal: 0,
            hskew: 0,
            vdisplay: 0,
            vsync_start: 0,
            vsync_end: 0,
            vtotal: 0,
            vscan: 0,
            vrefresh: 0,
            flags: 0,
            ty: 0,
            name: [0u8; 32],
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCardRes {
    pub fb_id_ptr: u64,
    pub crtc_id_ptr: u64,
    pub connector_id_ptr: u64,
    pub encoder_id_ptr: u64,
    pub count_fbs: u32,
    pub count_crtcs: u32,
    pub count_connectors: u32,
    pub count_encoders: u32,
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCrtc {
    pub set_connectors_ptr: u64,
    pub count_connectors: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub x: u32,
    pub y: u32,
    pub gamma_size: u32,
    pub mode_valid: u32,
    pub mode: DrmModeModeInfo,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeGetEncoder {
    pub encoder_id: u32,
    pub encoder_type: u32,
    pub crtc_id: u32,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeGetConnector {
    pub encoders_ptr: u64,
    pub modes_ptr: u64,
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub count_modes: u32,
    pub count_props: u32,
    pub count_encoders: u32,
    pub encoder_id: u32,
    pub connector_id: u32,
    pub connector_type: u32,
    pub connector_type_id: u32,
    pub connection: u32,
    pub mm_width: u32,
    pub mm_height: u32,
    pub subpixel: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeFbCmd2 {
    pub fb_id: u32,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub flags: u32,
    pub handles: [u32; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    pub modifier: [u64; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCreateDumb {
    pub height: u32,
    pub width: u32,
    pub bpp: u32,
    pub flags: u32,
    pub handle: u32,
    pub pitch: u32,
    pub size: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeMapDumb {
    pub handle: u32,
    pub pad: u32,
    pub offset: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeDestroyDumb {
    pub handle: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCrtcPageFlip {
    pub crtc_id: u32,
    pub fb_id: u32,
    pub flags: u32,
    pub reserved: u32,
    pub user_data: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmGemClose {
    pub handle: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmPrimeHandle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DrmModeGetProperty {
    pub values_ptr: u64,
    pub enum_blob_ptr: u64,
    pub prop_id: u32,
    pub flags: u32,
    pub name: [u8; 32],
    pub count_values: u32,
    pub count_enum_blobs: u32,
}

impl Default for DrmModeGetProperty {
    fn default() -> Self {
        Self {
            values_ptr: 0,
            enum_blob_ptr: 0,
            prop_id: 0,
            flags: 0,
            name: [0u8; 32],
            count_values: 0,
            count_enum_blobs: 0,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeObjGetProperties {
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub count_props: u32,
    pub obj_id: u32,
    pub obj_type: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeObjSetProperty {
    pub value: u64,
    pub prop_id: u32,
    pub obj_id: u32,
    pub obj_type: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DrmModePropertyEnum {
    pub value: u64,
    pub name: [u8; 32],
}

impl Default for DrmModePropertyEnum {
    fn default() -> Self {
        Self {
            value: 0,
            name: [0u8; 32],
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCreateBlob {
    pub data: u64,
    pub length: u32,
    pub blob_id: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeDestroyBlob {
    pub blob_id: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmHdrPrimary {
    pub x: u16,
    pub y: u16,
}

/// CTA-861-G HDR Metadata Infoframe (`struct hdr_metadata_infoframe` in `<drm/drm_mode.h>`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmHdrMetadataInfoframe {
    /// 0 = Traditional Gamma SDR, 2 = SMPTE ST.2084 (PQ), 3 = HLG.
    pub eotf: u8,
    pub metadata_type: u8,
    pub display_primaries: [DrmHdrPrimary; 3],
    pub white_point: DrmHdrPrimary,
    pub max_display_mastering_luminance: u16,
    pub min_display_mastering_luminance: u16,
    pub max_cll: u16,
    pub max_fall: u16,
}

/// DRM `HDR_OUTPUT_METADATA` blob payload (`struct hdr_output_metadata`, 32 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmHdrOutputMetadata {
    /// 0 = `HDMI_STATIC_METADATA_TYPE1`.
    pub metadata_type: u32,
    pub hdmi_metadata_type1: DrmHdrMetadataInfoframe,
}

impl DrmHdrOutputMetadata {
    /// Constructs standard BT.2020 SMPTE ST.2084 (HDR10) static metadata.
    pub fn hdr10_bt2020(max_nits: u32) -> Self {
        let peak = max_nits.clamp(400, 10_000) as u16;
        // BT.2020 primaries & D65 white point in 0.00002 units (CTA-861-G).
        Self {
            metadata_type: 0,
            hdmi_metadata_type1: DrmHdrMetadataInfoframe {
                eotf: 2, // HDMI_EOTF_SMPTE_ST2084
                metadata_type: 0,
                display_primaries: [
                    DrmHdrPrimary { x: 35_400, y: 14_600 }, // Red (0.708, 0.292)
                    DrmHdrPrimary { x: 8_500, y: 39_850 },  // Green (0.170, 0.797)
                    DrmHdrPrimary { x: 6_550, y: 2_300 },   // Blue (0.131, 0.046)
                ],
                white_point: DrmHdrPrimary { x: 15_635, y: 16_450 }, // D65 (0.3127, 0.3290)
                max_display_mastering_luminance: peak,
                min_display_mastering_luminance: 50, // 0.005 nits (0.0001 cd/m^2 units)
                max_cll: peak,
                max_fall: (peak / 2).max(200),
            },
        }
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        let info = &self.hdmi_metadata_type1;
        out[0..4].copy_from_slice(&self.metadata_type.to_le_bytes());
        out[4] = info.eotf;
        out[5] = info.metadata_type;
        for (i, p) in info.display_primaries.iter().enumerate() {
            let off = 6 + i * 4;
            out[off..off + 2].copy_from_slice(&p.x.to_le_bytes());
            out[off + 2..off + 4].copy_from_slice(&p.y.to_le_bytes());
        }
        out[18..20].copy_from_slice(&info.white_point.x.to_le_bytes());
        out[20..22].copy_from_slice(&info.white_point.y.to_le_bytes());
        out[22..24].copy_from_slice(&info.max_display_mastering_luminance.to_le_bytes());
        out[24..26].copy_from_slice(&info.min_display_mastering_luminance.to_le_bytes());
        out[26..28].copy_from_slice(&info.max_cll.to_le_bytes());
        out[28..30].copy_from_slice(&info.max_fall.to_le_bytes());
        out
    }
}

pub const DRM_IOCTL_GEM_CLOSE: u64 = drm_iow::<DrmGemClose>(0x09);
pub const DRM_IOCTL_GET_CAP: u64 = drm_iowr::<DrmGetCap>(0x0C);
pub const DRM_IOCTL_SET_CLIENT_CAP: u64 = drm_iow::<DrmSetClientCap>(0x0D);
pub const DRM_IOCTL_SET_MASTER: u64 = ioc(0, DRM_IOCTL_BASE, 0x1E, 0);
pub const DRM_IOCTL_DROP_MASTER: u64 = ioc(0, DRM_IOCTL_BASE, 0x1F, 0);
pub const DRM_IOCTL_PRIME_FD_TO_HANDLE: u64 = drm_iowr::<DrmPrimeHandle>(0x2E);
pub const DRM_IOCTL_MODE_GETRESOURCES: u64 = drm_iowr::<DrmModeCardRes>(0xA0);
pub const DRM_IOCTL_MODE_GETCRTC: u64 = drm_iowr::<DrmModeCrtc>(0xA1);
pub const DRM_IOCTL_MODE_SETCRTC: u64 = drm_iowr::<DrmModeCrtc>(0xA2);
pub const DRM_IOCTL_MODE_CURSOR: u64 = drm_iowr::<DrmModeCursor>(0xA3);
pub const DRM_IOCTL_MODE_GETENCODER: u64 = drm_iowr::<DrmModeGetEncoder>(0xA6);
pub const DRM_IOCTL_MODE_GETCONNECTOR: u64 = drm_iowr::<DrmModeGetConnector>(0xA7);
pub const DRM_IOCTL_MODE_GETPROPERTY: u64 = drm_iowr::<DrmModeGetProperty>(0xAA);
pub const DRM_IOCTL_MODE_RMFB: u64 = drm_iowr::<u32>(0xAF);
pub const DRM_IOCTL_MODE_PAGE_FLIP: u64 = drm_iowr::<DrmModeCrtcPageFlip>(0xB0);
pub const DRM_IOCTL_MODE_CREATE_DUMB: u64 = drm_iowr::<DrmModeCreateDumb>(0xB2);
pub const DRM_IOCTL_MODE_MAP_DUMB: u64 = drm_iowr::<DrmModeMapDumb>(0xB3);
pub const DRM_IOCTL_MODE_DESTROY_DUMB: u64 = drm_iowr::<DrmModeDestroyDumb>(0xB4);
pub const DRM_IOCTL_MODE_ADDFB2: u64 = drm_iowr::<DrmModeFbCmd2>(0xB8);
pub const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: u64 = drm_iowr::<DrmModeObjGetProperties>(0xB9);
pub const DRM_IOCTL_MODE_OBJ_SETPROPERTY: u64 = drm_iowr::<DrmModeObjSetProperty>(0xBA);
pub const DRM_IOCTL_MODE_CURSOR2: u64 = drm_iowr::<DrmModeCursor2>(0xBB);
pub const DRM_IOCTL_MODE_ATOMIC: u64 = drm_iowr::<DrmModeAtomic>(0xBC);
pub const DRM_IOCTL_MODE_CREATEPROPBLOB: u64 = drm_iowr::<DrmModeCreateBlob>(0xBD);
pub const DRM_IOCTL_MODE_DESTROYPROPBLOB: u64 = drm_iowr::<DrmModeDestroyBlob>(0xBE);
pub const DRM_IOCTL_SYNCOBJ_CREATE: u64 = drm_iowr::<DrmSyncobjCreate>(0xBF);
pub const DRM_IOCTL_SYNCOBJ_DESTROY: u64 = drm_iowr::<DrmSyncobjDestroy>(0xC0);
pub const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: u64 = drm_iowr::<DrmSyncobjHandle>(0xC1);
pub const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: u64 = drm_iowr::<DrmSyncobjHandle>(0xC2);
pub const DRM_IOCTL_MODE_CREATE_LEASE: u64 = drm_iowr::<DrmModeCreateLease>(0xC6);
pub const DRM_IOCTL_MODE_REVOKE_LEASE: u64 = drm_iowr::<DrmModeRevokeLease>(0xC9);
pub const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: u64 = drm_iowr::<DrmSyncobjTimelineWait>(0xCA);
pub const DRM_IOCTL_SYNCOBJ_QUERY: u64 = drm_iowr::<DrmSyncobjTimelineArray>(0xCB);
pub const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: u64 = drm_iowr::<DrmSyncobjTimelineArray>(0xCD);

unsafe extern "C" {
    fn open(path: *const i8, oflag: i32, ...) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn mmap(
        addr: *mut std::ffi::c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut std::ffi::c_void;
    fn munmap(addr: *mut std::ffi::c_void, length: usize) -> i32;
}

/// Owned read/write mapping of a KMS dumb scanout buffer.
pub struct DumbBufferMap {
    ptr: *mut u8,
    len: usize,
}

impl DumbBufferMap {
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// Fast scanline memcpy of ARGB8888 pixels into mapped KMS scanout memory.
    pub fn copy_argb8888_rows(&mut self, pixels: &[u32], width: usize, height: usize, pitch: usize) {
        let row_bytes = width * 4;
        if pitch == row_bytes && self.len >= row_bytes * height {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr().cast::<u8>(),
                    self.ptr,
                    row_bytes * height,
                );
            }
            return;
        }
        for y in 0..height {
            let dst_off = y * pitch;
            if dst_off + row_bytes <= self.len {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        pixels[y * width..].as_ptr().cast::<u8>(),
                        self.ptr.add(dst_off),
                        row_bytes,
                    );
                }
            }
        }
    }

    /// Damage-clipped scanline memcpy of ARGB8888 pixels into mapped KMS scanout memory.
    pub fn copy_argb8888_rect(
        &mut self,
        pixels: &[u32],
        width: usize,
        height: usize,
        pitch: usize,
        rect: Rect,
    ) {
        let x0 = rect.x.clamp(0, width as i32) as usize;
        let y0 = rect.y.clamp(0, height as i32) as usize;
        let x1 = rect
            .x
            .saturating_add(rect.width as i32)
            .clamp(0, width as i32) as usize;
        let y1 = rect
            .y
            .saturating_add(rect.height as i32)
            .clamp(0, height as i32) as usize;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        if x0 == 0 && y0 == 0 && x1 == width && y1 == height {
            self.copy_argb8888_rows(pixels, width, height, pitch);
            return;
        }
        let span_bytes = (x1 - x0) * 4;
        for y in y0..y1 {
            let dst_off = y * pitch + x0 * 4;
            if dst_off + span_bytes <= self.len {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        pixels[y * width + x0..].as_ptr().cast::<u8>(),
                        self.ptr.add(dst_off),
                        span_bytes,
                    );
                }
            }
        }
    }

    /// Stamps a crisp black-outlined white software cursor directly into mapped KMS scanout memory.
    pub fn draw_cursor_overlay(
        &mut self,
        fb_w: u32,
        fb_h: u32,
        pitch: usize,
        px: i32,
        py: i32,
        scale: u32,
    ) {
        const SPRITE: [&[u8; 9]; 12] = [
            b"X........",
            b"XX.......",
            b"XWX......",
            b"XWWX.....",
            b"XWWWX....",
            b"XWWWWX...",
            b"XWWWWWX..",
            b"XWWWWWWX.",
            b"XWWWXXXX.",
            b"XWWX.....",
            b"XWX......",
            b"XX.......",
        ];
        let s = scale.max(1) as i32;
        let dst = self.as_mut_slice();
        for (dy, row) in SPRITE.iter().enumerate() {
            for sy in 0..s {
                let y = py + (dy as i32) * s + sy;
                if y < 0 || y >= fb_h as i32 {
                    continue;
                }
                let row_off = (y as usize) * pitch;
                for (dx, &ch) in row.iter().enumerate() {
                    let color = match ch {
                        b'X' => 0xFF00_0000u32.to_le_bytes(),
                        b'W' => 0xFFFF_FFFFu32.to_le_bytes(),
                        _ => continue,
                    };
                    for sx in 0..s {
                        let x = px + (dx as i32) * s + sx;
                        if x >= 0 && x < fb_w as i32 {
                            let off = row_off + (x as usize) * 4;
                            if off + 4 <= dst.len() {
                                dst[off..off + 4].copy_from_slice(&color);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Populates a transparent ARGB8888 hardware cursor BO with the crisp arrow sprite at `(0, 0)`.
    pub fn draw_cursor_plane_bo(&mut self, width: u32, height: u32, pitch: usize, scale: u32) {
        self.as_mut_slice().fill(0);
        self.draw_cursor_overlay(width, height, pitch, 0, 0, scale);
    }
}

impl Drop for DumbBufferMap {
    fn drop(&mut self) {
        unsafe {
            let _ = munmap(self.ptr.cast::<std::ffi::c_void>(), self.len);
        }
    }
}

/// Owned handle to a Linux DRM device node (`/dev/dri/card*` or `/dev/dri/renderD*`).
pub struct DrmNode {
    fd: OwnedFd,
}

impl DrmNode {
    pub fn open(path: &Path) -> io::Result<Self> {
        let cpath = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in DRM path"))?;
        let raw = unsafe { open(cpath.as_ptr(), O_RDWR | O_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            fd: self.fd.try_clone()?,
        })
    }

    fn do_ioctl<T>(&self, req: u64, arg: &mut T) -> io::Result<()> {
        loop {
            let rc = unsafe { ioctl(self.fd.as_raw_fd(), req, arg as *mut T) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(());
        }
    }

    pub fn set_master(&self) -> io::Result<()> {
        let rc = unsafe { ioctl(self.fd.as_raw_fd(), DRM_IOCTL_SET_MASTER, 0usize) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn drop_master(&self) -> io::Result<()> {
        let rc = unsafe { ioctl(self.fd.as_raw_fd(), DRM_IOCTL_DROP_MASTER, 0usize) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn syncobj_create(&self, flags: u32) -> io::Result<u32> {
        let mut arg = DrmSyncobjCreate { handle: 0, flags };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_CREATE, &mut arg)?;
        Ok(arg.handle)
    }

    pub fn syncobj_destroy(&self, handle: u32) -> io::Result<()> {
        let mut arg = DrmSyncobjDestroy { handle, pad: 0 };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_DESTROY, &mut arg)
    }

    pub fn syncobj_timeline_signal(&self, handle: u32, point: u64) -> io::Result<()> {
        let handles = [handle];
        let points = [point];
        let mut arg = DrmSyncobjTimelineArray {
            handles: handles.as_ptr() as u64,
            points: points.as_ptr() as u64,
            count_handles: 1,
            flags: 0,
        };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL, &mut arg)
    }

    pub fn syncobj_query(&self, handle: u32, flags: u32) -> io::Result<u64> {
        let handles = [handle];
        let mut points = [0u64];
        let mut arg = DrmSyncobjTimelineArray {
            handles: handles.as_ptr() as u64,
            points: points.as_mut_ptr() as u64,
            count_handles: 1,
            flags,
        };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_QUERY, &mut arg)?;
        Ok(points[0])
    }

    pub fn syncobj_timeline_wait(
        &self,
        handle: u32,
        point: u64,
        timeout_nsec: i64,
        flags: u32,
    ) -> io::Result<bool> {
        let handles = [handle];
        let points = [point];
        let mut arg = DrmSyncobjTimelineWait {
            handles: handles.as_ptr() as u64,
            points: points.as_ptr() as u64,
            timeout_nsec,
            count_handles: 1,
            flags,
            first_signaled: 0,
            pad: 0,
            deadline_nsec: 0,
        };
        match self.do_ioctl(DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, &mut arg) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(62) => Ok(false), // ETIME
            Err(e) => Err(e),
        }
    }

    pub fn syncobj_handle_to_fd(
        &self,
        handle: u32,
        point: u64,
        flags: u32,
    ) -> io::Result<OwnedFd> {
        let mut arg = DrmSyncobjHandle {
            handle,
            flags,
            fd: -1,
            pad: 0,
            point,
        };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &mut arg)?;
        if arg.fd < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "kernel returned negative syncobj fd",
            ));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
    }

    pub fn syncobj_fd_to_handle(
        &self,
        fd: BorrowedFd<'_>,
        point: u64,
        flags: u32,
    ) -> io::Result<u32> {
        let mut arg = DrmSyncobjHandle {
            handle: 0,
            flags,
            fd: fd.as_raw_fd(),
            pad: 0,
            point,
        };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &mut arg)?;
        Ok(arg.handle)
    }

    pub fn mode_atomic(
        &self,
        flags: u32,
        objs: &[u32],
        count_props: &[u32],
        props: &[u32],
        prop_values: &[u64],
    ) -> io::Result<()> {
        let mut arg = DrmModeAtomic {
            flags,
            count_objs: objs.len() as u32,
            objs_ptr: objs.as_ptr() as u64,
            count_props_ptr: count_props.as_ptr() as u64,
            props_ptr: props.as_ptr() as u64,
            prop_values_ptr: prop_values.as_ptr() as u64,
            reserved: 0,
            user_data: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_ATOMIC, &mut arg)
    }

    pub fn mode_create_lease(&self, object_ids: &[u32]) -> io::Result<(u32, OwnedFd)> {
        let mut arg = DrmModeCreateLease {
            object_ids: object_ids.as_ptr() as u64,
            object_count: object_ids.len() as u32,
            flags: O_CLOEXEC as u32,
            lessee_id: 0,
            fd: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_CREATE_LEASE, &mut arg)?;
        Ok((arg.lessee_id, unsafe { OwnedFd::from_raw_fd(arg.fd as i32) }))
    }

    pub fn mode_revoke_lease(&self, lessee_id: u32) -> io::Result<()> {
        let mut arg = DrmModeRevokeLease { lessee_id };
        self.do_ioctl(DRM_IOCTL_MODE_REVOKE_LEASE, &mut arg)
    }

    pub fn get_cap(&self, capability: u64) -> io::Result<u64> {
        let mut arg = DrmGetCap {
            capability,
            value: 0,
        };
        self.do_ioctl(DRM_IOCTL_GET_CAP, &mut arg)?;
        Ok(arg.value)
    }

    pub fn set_client_cap(&self, capability: u64, value: u64) -> io::Result<()> {
        let mut arg = DrmSetClientCap { capability, value };
        self.do_ioctl(DRM_IOCTL_SET_CLIENT_CAP, &mut arg)
    }

    pub fn set_cursor_bo(
        &self,
        crtc_id: u32,
        handle: u32,
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
    ) -> io::Result<()> {
        let mut arg2 = DrmModeCursor2 {
            flags: DRM_MODE_CURSOR_BO,
            crtc_id,
            x: 0,
            y: 0,
            width,
            height,
            handle,
            hot_x,
            hot_y,
        };
        if self.do_ioctl(DRM_IOCTL_MODE_CURSOR2, &mut arg2).is_ok() {
            return Ok(());
        }
        let mut arg = DrmModeCursor {
            flags: DRM_MODE_CURSOR_BO,
            crtc_id,
            x: 0,
            y: 0,
            width,
            height,
            handle,
        };
        self.do_ioctl(DRM_IOCTL_MODE_CURSOR, &mut arg)
    }

    pub fn move_cursor(&self, crtc_id: u32, x: i32, y: i32) -> io::Result<()> {
        let mut arg = DrmModeCursor {
            flags: DRM_MODE_CURSOR_MOVE,
            crtc_id,
            x,
            y,
            width: 0,
            height: 0,
            handle: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_CURSOR, &mut arg)
    }

    pub fn get_resources(&self) -> io::Result<(Vec<u32>, Vec<u32>, Vec<u32>)> {
        let mut res = DrmModeCardRes::default();
        self.do_ioctl(DRM_IOCTL_MODE_GETRESOURCES, &mut res)?;
        let mut crtcs = vec![0u32; res.count_crtcs as usize];
        let mut conns = vec![0u32; res.count_connectors as usize];
        let mut encs = vec![0u32; res.count_encoders as usize];
        let mut fbs = vec![0u32; res.count_fbs as usize];
        res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
        res.connector_id_ptr = conns.as_mut_ptr() as u64;
        res.encoder_id_ptr = encs.as_mut_ptr() as u64;
        res.fb_id_ptr = fbs.as_mut_ptr() as u64;
        self.do_ioctl(DRM_IOCTL_MODE_GETRESOURCES, &mut res)?;
        crtcs.truncate(res.count_crtcs as usize);
        conns.truncate(res.count_connectors as usize);
        encs.truncate(res.count_encoders as usize);
        Ok((crtcs, conns, encs))
    }

    pub fn get_connector(
        &self,
        connector_id: u32,
    ) -> io::Result<(DrmModeGetConnector, Vec<DrmModeModeInfo>, Vec<u32>)> {
        let mut conn = DrmModeGetConnector {
            connector_id,
            ..Default::default()
        };
        self.do_ioctl(DRM_IOCTL_MODE_GETCONNECTOR, &mut conn)?;
        let mut modes = vec![DrmModeModeInfo::default(); conn.count_modes as usize];
        let mut encoders = vec![0u32; conn.count_encoders as usize];
        let mut props = vec![0u32; conn.count_props as usize];
        let mut prop_vals = vec![0u64; conn.count_props as usize];
        conn.modes_ptr = modes.as_mut_ptr() as u64;
        conn.encoders_ptr = encoders.as_mut_ptr() as u64;
        conn.props_ptr = props.as_mut_ptr() as u64;
        conn.prop_values_ptr = prop_vals.as_mut_ptr() as u64;
        self.do_ioctl(DRM_IOCTL_MODE_GETCONNECTOR, &mut conn)?;
        modes.truncate(conn.count_modes as usize);
        encoders.truncate(conn.count_encoders as usize);
        Ok((conn, modes, encoders))
    }

    pub fn get_encoder(&self, encoder_id: u32) -> io::Result<DrmModeGetEncoder> {
        let mut enc = DrmModeGetEncoder {
            encoder_id,
            ..Default::default()
        };
        self.do_ioctl(DRM_IOCTL_MODE_GETENCODER, &mut enc)?;
        Ok(enc)
    }

    pub fn get_crtc(&self, crtc_id: u32) -> io::Result<DrmModeCrtc> {
        let mut crtc = DrmModeCrtc {
            crtc_id,
            ..Default::default()
        };
        self.do_ioctl(DRM_IOCTL_MODE_GETCRTC, &mut crtc)?;
        Ok(crtc)
    }

    pub fn set_crtc(
        &self,
        crtc_id: u32,
        fb_id: u32,
        connectors: &[u32],
        mode: Option<DrmModeModeInfo>,
    ) -> io::Result<()> {
        let mut crtc = DrmModeCrtc {
            set_connectors_ptr: connectors.as_ptr() as u64,
            count_connectors: connectors.len() as u32,
            crtc_id,
            fb_id,
            x: 0,
            y: 0,
            gamma_size: 0,
            mode_valid: u32::from(mode.is_some()),
            mode: mode.unwrap_or_default(),
        };
        self.do_ioctl(DRM_IOCTL_MODE_SETCRTC, &mut crtc)
    }

    pub fn page_flip(&self, crtc_id: u32, fb_id: u32, flags: u32) -> io::Result<()> {
        let mut flip = DrmModeCrtcPageFlip {
            crtc_id,
            fb_id,
            flags,
            reserved: 0,
            user_data: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_PAGE_FLIP, &mut flip)
    }

    /// Non-blocking drain of pending DRM events (`drm_event` packets) from the device fd.
    /// Returns the number of `DRM_EVENT_FLIP_COMPLETE` events consumed.
    pub fn drain_flip_events(&self) -> usize {
        let mut flips = 0usize;
        let mut buf = [0u8; 1024];
        loop {
            let mut pfd = PollFd {
                fd: self.fd.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            };
            let ready = unsafe { poll(&mut pfd, 1, 0) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if ready == 0 || (pfd.revents & POLLIN) == 0 {
                break;
            }
            let n = unsafe {
                read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<std::ffi::c_void>(),
                    buf.len(),
                )
            };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            flips += count_flip_complete_events(&buf[..n as usize]);
        }
        flips
    }

    pub fn create_dumb(&self, width: u32, height: u32, bpp: u32) -> io::Result<DrmModeCreateDumb> {
        let mut arg = DrmModeCreateDumb {
            height,
            width,
            bpp,
            flags: 0,
            handle: 0,
            pitch: 0,
            size: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_CREATE_DUMB, &mut arg)?;
        Ok(arg)
    }

    pub fn map_dumb(&self, handle: u32, size: usize) -> io::Result<DumbBufferMap> {
        let mut arg = DrmModeMapDumb {
            handle,
            pad: 0,
            offset: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_MAP_DUMB, &mut arg)?;
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                self.fd.as_raw_fd(),
                arg.offset as i64,
            )
        };
        if ptr as usize == usize::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(DumbBufferMap {
            ptr: ptr.cast::<u8>(),
            len: size,
        })
    }

    pub fn destroy_dumb(&self, handle: u32) -> io::Result<()> {
        let mut arg = DrmModeDestroyDumb { handle };
        self.do_ioctl(DRM_IOCTL_MODE_DESTROY_DUMB, &mut arg)
    }

    pub fn add_fb2(
        &self,
        width: u32,
        height: u32,
        pixel_format: u32,
        handle: u32,
        pitch: u32,
    ) -> io::Result<u32> {
        let mut cmd = DrmModeFbCmd2 {
            fb_id: 0,
            width,
            height,
            pixel_format,
            flags: 0,
            handles: [handle, 0, 0, 0],
            pitches: [pitch, 0, 0, 0],
            offsets: [0; 4],
            modifier: [0; 4],
        };
        self.do_ioctl(DRM_IOCTL_MODE_ADDFB2, &mut cmd)?;
        Ok(cmd.fb_id)
    }

    pub fn add_fb2_with_modifier(
        &self,
        width: u32,
        height: u32,
        pixel_format: u32,
        handle: u32,
        pitch: u32,
        offset: u32,
        modifier: u64,
    ) -> io::Result<u32> {
        let use_mod = modifier != crate::dmabuf::modifier::INVALID;
        let mut cmd = DrmModeFbCmd2 {
            fb_id: 0,
            width,
            height,
            pixel_format,
            flags: if use_mod { DRM_MODE_FB_MODIFIERS } else { 0 },
            handles: [handle, 0, 0, 0],
            pitches: [pitch, 0, 0, 0],
            offsets: [offset, 0, 0, 0],
            modifier: if use_mod { [modifier, 0, 0, 0] } else { [0; 4] },
        };
        self.do_ioctl(DRM_IOCTL_MODE_ADDFB2, &mut cmd)?;
        Ok(cmd.fb_id)
    }

    pub fn prime_fd_to_handle(&self, dmabuf_fd: BorrowedFd<'_>) -> io::Result<u32> {
        let mut arg = DrmPrimeHandle {
            handle: 0,
            flags: 0,
            fd: dmabuf_fd.as_raw_fd(),
        };
        self.do_ioctl(DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut arg)?;
        if arg.handle == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DRM_IOCTL_PRIME_FD_TO_HANDLE returned handle 0",
            ));
        }
        Ok(arg.handle)
    }

    pub fn gem_close(&self, handle: u32) -> io::Result<()> {
        let mut arg = DrmGemClose { handle, pad: 0 };
        self.do_ioctl(DRM_IOCTL_GEM_CLOSE, &mut arg)
    }

    pub fn rm_fb(&self, mut fb_id: u32) -> io::Result<()> {
        self.do_ioctl(DRM_IOCTL_MODE_RMFB, &mut fb_id)
    }

    pub fn find_object_property(
        &self,
        obj_id: u32,
        obj_type: u32,
        target_name: &str,
    ) -> io::Result<Option<(u32, u64)>> {
        let mut req = DrmModeObjGetProperties {
            props_ptr: 0,
            prop_values_ptr: 0,
            count_props: 0,
            obj_id,
            obj_type,
        };
        self.do_ioctl(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut req)?;
        if req.count_props == 0 {
            return Ok(None);
        }
        let mut props = vec![0u32; req.count_props as usize];
        let mut values = vec![0u64; req.count_props as usize];
        req.props_ptr = props.as_mut_ptr() as u64;
        req.prop_values_ptr = values.as_mut_ptr() as u64;
        self.do_ioctl(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut req)?;
        let count = (req.count_props as usize).min(props.len());
        for i in 0..count {
            let mut gp = DrmModeGetProperty {
                prop_id: props[i],
                ..Default::default()
            };
            if self.do_ioctl(DRM_IOCTL_MODE_GETPROPERTY, &mut gp).is_ok() {
                let nul = gp
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(gp.name.len());
                if let Ok(name) = std::str::from_utf8(&gp.name[..nul]) {
                    if name == target_name {
                        return Ok(Some((props[i], values[i])));
                    }
                }
            }
        }
        Ok(None)
    }

    pub fn set_object_property(
        &self,
        obj_id: u32,
        obj_type: u32,
        prop_id: u32,
        value: u64,
    ) -> io::Result<()> {
        let mut req = DrmModeObjSetProperty {
            value,
            prop_id,
            obj_id,
            obj_type,
        };
        self.do_ioctl(DRM_IOCTL_MODE_OBJ_SETPROPERTY, &mut req)
    }

    pub fn create_property_blob(&self, data: &[u8]) -> io::Result<u32> {
        let mut req = DrmModeCreateBlob {
            data: data.as_ptr() as u64,
            length: data.len() as u32,
            blob_id: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_CREATEPROPBLOB, &mut req)?;
        Ok(req.blob_id)
    }

    pub fn destroy_property_blob(&self, blob_id: u32) -> io::Result<()> {
        let mut req = DrmModeDestroyBlob { blob_id };
        self.do_ioctl(DRM_IOCTL_MODE_DESTROYPROPBLOB, &mut req)
    }

    /// Resolves the numeric value of an enum entry (e.g. `"BT2020_RGB"`, `"Default"`) on a DRM property.
    pub fn find_property_enum_value(
        &self,
        prop_id: u32,
        target_enum: &str,
    ) -> io::Result<Option<u64>> {
        let mut gp = DrmModeGetProperty {
            prop_id,
            ..Default::default()
        };
        self.do_ioctl(DRM_IOCTL_MODE_GETPROPERTY, &mut gp)?;
        if gp.count_enum_blobs == 0 {
            return Ok(None);
        }
        let mut values = vec![0u64; gp.count_values as usize];
        let mut enums = vec![DrmModePropertyEnum::default(); gp.count_enum_blobs as usize];
        gp.values_ptr = values.as_mut_ptr() as u64;
        gp.enum_blob_ptr = enums.as_mut_ptr() as u64;
        self.do_ioctl(DRM_IOCTL_MODE_GETPROPERTY, &mut gp)?;
        let count = (gp.count_enum_blobs as usize).min(enums.len());
        for e in &enums[..count] {
            let nul = e.name.iter().position(|&b| b == 0).unwrap_or(e.name.len());
            if let Ok(name) = std::str::from_utf8(&e.name[..nul]) {
                if name == target_enum {
                    return Ok(Some(e.value));
                }
            }
        }
        Ok(None)
    }
}

/// Returns the Linux `dev_t` (`st_rdev`) of a DRM device node such as `/dev/dri/renderD128`.
pub fn drm_device_dev_t(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.rdev())
}

/// Resolves the primary DRM render node `dev_t` for `zwp_linux_dmabuf_v1` v4 feedback.
pub fn default_render_node_dev_t() -> Option<u64> {
    for candidate in ["/dev/dri/renderD128", "/dev/dri/renderD129", "/dev/dri/card0"] {
        if let Some(dev) = drm_device_dev_t(Path::new(candidate)) {
            if dev != 0 {
                return Some(dev);
            }
        }
    }
    None
}

/// Parses concatenated kernel `struct drm_event { u32 type; u32 length; }` packets.
pub(crate) fn count_flip_complete_events(bytes: &[u8]) -> usize {
    let mut off = 0usize;
    let mut count = 0usize;
    while off + 8 <= bytes.len() {
        let ty = u32::from_ne_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        let len = u32::from_ne_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ]) as usize;
        if len < 8 || off + len > bytes.len() {
            break;
        }
        if ty == DRM_EVENT_FLIP_COMPLETE {
            count += 1;
        }
        off += len;
    }
    count
}

impl AsFd for DrmNode {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_event_parser_counts_flip_complete_packets() {
        let mut buf = Vec::new();
        // Packet 1: DRM_EVENT_VBLANK, 32 bytes
        buf.extend_from_slice(&DRM_EVENT_VBLANK.to_ne_bytes());
        buf.extend_from_slice(&32u32.to_ne_bytes());
        buf.extend_from_slice(&[0u8; 24]);
        // Packet 2: DRM_EVENT_FLIP_COMPLETE, 32 bytes
        buf.extend_from_slice(&DRM_EVENT_FLIP_COMPLETE.to_ne_bytes());
        buf.extend_from_slice(&32u32.to_ne_bytes());
        buf.extend_from_slice(&[0u8; 24]);
        // Packet 3: DRM_EVENT_FLIP_COMPLETE, 32 bytes
        buf.extend_from_slice(&DRM_EVENT_FLIP_COMPLETE.to_ne_bytes());
        buf.extend_from_slice(&32u32.to_ne_bytes());
        buf.extend_from_slice(&[0u8; 24]);
        assert_eq!(count_flip_complete_events(&buf), 2);
        // Truncated trailing packet is ignored safely.
        buf.extend_from_slice(&DRM_EVENT_FLIP_COMPLETE.to_ne_bytes());
        buf.extend_from_slice(&32u32.to_ne_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        assert_eq!(count_flip_complete_events(&buf), 2);
        // Zero-length header terminates without infinite loop.
        assert_eq!(count_flip_complete_events(&[0u8; 16]), 0);
    }

    #[test]
    fn prime_and_gem_close_abi_matches_linux_headers() {
        assert_eq!(size_of::<DrmGemClose>(), 8);
        assert_eq!(size_of::<DrmPrimeHandle>(), 12);
        assert_eq!(size_of::<DrmGetCap>(), 16);
        assert_eq!(size_of::<DrmModeCursor>(), 28);
        assert_eq!(size_of::<DrmModeCursor2>(), 36);
        assert_eq!(size_of::<DrmModeGetProperty>(), 64);
        assert_eq!(size_of::<DrmModeObjGetProperties>(), 32);
        assert_eq!(size_of::<DrmModeObjSetProperty>(), 24);
        assert_eq!(size_of::<DrmModeCreateBlob>(), 16);
        assert_eq!(size_of::<DrmModeDestroyBlob>(), 4);
        assert_eq!(size_of::<DrmHdrOutputMetadata>(), 32);
        assert_eq!(DRM_IOCTL_GEM_CLOSE, 0x4008_6409);
        assert_eq!(DRM_IOCTL_GET_CAP, 0xC010_640C);
        assert_eq!(DRM_IOCTL_PRIME_FD_TO_HANDLE, 0xC00C_642E);
        assert_eq!(DRM_IOCTL_MODE_CURSOR, 0xC01C_64A3);
        assert_eq!(DRM_IOCTL_MODE_GETPROPERTY, 0xC040_64AA);
        assert_eq!(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, 0xC020_64B9);
        assert_eq!(DRM_IOCTL_MODE_OBJ_SETPROPERTY, 0xC018_64BA);
        assert_eq!(DRM_IOCTL_MODE_CURSOR2, 0xC024_64BB);
        assert_eq!(DRM_IOCTL_MODE_CREATEPROPBLOB, 0xC010_64BD);
        assert_eq!(DRM_IOCTL_MODE_DESTROYPROPBLOB, 0xC004_64BE);
    }
}
