#![forbid(unsafe_code)]

//! Aether Compositor (Data Plane) and Deterministic Headless Backend.
//!
//! Responsibilities:
//! - Ingest asynchronous capability epoch updates from the Policy Broker.
//! - Enforce active capabilities and resource quotas locally on the hot path.
//! - Maintain a thin retained scene graph with strict z-order strata.
//! - Latch explicit-sync surface commits without blocking unrelated clients.
//! - Render deterministically on explicit frame steps (`step_frame`), enforce
//!   capture redaction for protected surfaces, and draw tamper-evident capture indicators.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

use aether_gpu::{
    CompositeLayer, FrameRenderer, GpuBorderRect, GpuLayerSource, GpuSceneLayer, HybridRenderer,
    VulkanDevice, dmabuf_is_ready, is_dmabuf_fd,
};
use aether_kms::{
    DisplayColorCaps, DmaBufDesc, DmaBufHeap, DmaBufPlane, FormatCaps, FormatModifierPair, fourcc,
    modifier, validate_dmabuf_import,
};
use aether_wire::{
    BufferFormatMeta, CapabilityGrant, CapabilityId, CapabilityScope, ClientQuotas, ColorMeta,
    CompositorMsg, ControlMsg, DeliveredInput, ErrorCode, FRAME_HEADER_LEN, Handle, HandleTable,
    IdentityId, InputEvent, MAX_PAYLOAD_BYTES, ProtectionFlags, Rect, RingError, SemanticNode,
    SeqPacketListener, SeqPacketStream, ShmMemfd, ShmRingConsumer, ShmRingProducer, Stratum,
    SurfaceInfo, SyncFence, Token, Transform2D,
};

pub const DEFAULT_CLEAR_COLOR: u32 = 0xFF10_1418;
pub const DEFAULT_INDICATOR_COLOR: u32 = 0xFFFF_3B30;
pub const REDACTED_PIXEL: u32 = 0xFF00_0000;

#[derive(Debug, Clone)]
pub struct CompositorConfig {
    pub width: u32,
    pub height: u32,
    pub frame_interval_ns: u64,
    /// Unsignaled acquire fences older than this many frames are dropped for hang recovery.
    pub max_fence_wait_frames: u64,
    pub quotas: ClientQuotas,
    pub clear_color: u32,
    pub indicator_rect: Rect,
    pub indicator_color: u32,
    /// When true, renders a software pointer cursor over the display framebuffer.
    pub cursor_visible: bool,
    /// When true, the DRM hardware cursor plane renders the pointer so pointer motion does not
    /// damage or composite the primary framebuffer.
    pub hardware_cursor: bool,
    /// When true, uses `HybridRenderer::auto()` (Vulkan GPU with software fallback).
    pub use_gpu_renderer: bool,
    /// When true, enables zero-copy KMS direct scanout bypass for full-output 1:1 DMA-BUF surfaces.
    pub kms_direct_scanout: bool,
    /// When true, enables zero-readback GPU-direct Vulkan-to-KMS composition via exported DMA-BUFs.
    pub gpu_direct_kms: bool,
    /// When true, full-output opaque 1:1 surfaces bypass intermediate `framebuffer` copy on KMS present.
    pub fast_fullscreen_present: bool,
    /// Output refresh rate in millihertz (e.g. `144_000` for 144Hz, `60_000` for 60Hz).
    pub refresh_mhz: u32,
    /// Physical output dimensions in millimeters from DRM connector EDID.
    pub mm_width: u32,
    pub mm_height: u32,
}

impl CompositorConfig {
    pub fn headless(width: u32, height: u32) -> Self {
        let ind_w = 8.min(width);
        let ind_h = 8.min(height);
        Self {
            width,
            height,
            frame_interval_ns: 16_666_666,
            max_fence_wait_frames: 4,
            quotas: ClientQuotas::default(),
            clear_color: DEFAULT_CLEAR_COLOR,
            indicator_rect: Rect {
                x: (width - ind_w) as i32,
                y: 0,
                width: ind_w,
                height: ind_h,
            },
            indicator_color: DEFAULT_INDICATOR_COLOR,
            cursor_visible: false,
            hardware_cursor: false,
            use_gpu_renderer: false,
            kms_direct_scanout: false,
            gpu_direct_kms: false,
            fast_fullscreen_present: false,
            refresh_mhz: 60_000,
            mm_width: (width.saturating_mul(254) / 960).max(160),
            mm_height: (height.saturating_mul(254) / 960).max(90),
        }
    }
}

/// Borrowed descriptor for zero-copy KMS PRIME direct scanout (`DRM_IOCTL_PRIME_FD_TO_HANDLE`).
pub struct DirectScanoutCandidate<'a> {
    pub surface_id: u64,
    pub fd: BorrowedFd<'a>,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
}

#[derive(Debug, Clone, Copy)]
enum ClientObject {
    Capability {
        cap_id: CapabilityId,
        scope: CapabilityScope,
    },
    Surface {
        surface_id: u64,
    },
}

struct ClientConn {
    stream: SeqPacketStream,
    identity: Option<IdentityId>,
    handles: HandleTable<ClientObject>,
    surface_count: u32,
    req_ring: Option<ShmRingConsumer>,
    rep_ring: Option<ShmRingProducer>,
    /// Activated hotkey capabilities owned by this connection: (cap_id, handle, keycode, modifiers).
    hotkeys: Vec<(CapabilityId, Handle, u32, u16)>,
    /// Active `LayoutControl` capability id when this connection acts as a tiling WM.
    layout_cap: Option<CapabilityId>,
    input_queue: VecDeque<DeliveredInput>,
}

struct PendingCommit {
    commit_seq: u64,
    submitted_at_frame: u64,
    width: u32,
    height: u32,
    stride: u32,
    pos_x: i32,
    pos_y: i32,
    damage: Rect,
    clip: Option<Rect>,
    transform: Transform2D,
    buffer_format: BufferFormatMeta,
    color: ColorMeta,
    protection: ProtectionFlags,
    semantics: Vec<SemanticNode>,
    buffer: Option<ShmMemfd>,
    acquire_fence: Option<SyncFence>,
    release_fence: Option<SyncFence>,
}

struct LatchedSurface {
    commit_seq: u64,
    width: u32,
    height: u32,
    stride: u32,
    pos_x: i32,
    pos_y: i32,
    clip: Option<Rect>,
    transform: Transform2D,
    buffer_format: BufferFormatMeta,
    color: ColorMeta,
    protection: ProtectionFlags,
    semantics: Vec<SemanticNode>,
    opaque: bool,
    /// ARGB8888 pixels copied from client ShmMemfd or Vulkan DMA-BUF readback.
    pixels: Vec<u32>,
    /// False when CPU pixel readback was skipped for direct KMS scanout or off-screen parking.
    pixels_valid: bool,
    /// Local surface damage rectangle when updated via linear partial copy, or `None` for full surface.
    last_damage: Option<Rect>,
    /// Retained buffer fd for zero-copy KMS direct scanout or deferred fallback readback.
    scanout_buffer: Option<ShmMemfd>,
    /// True when `scanout_buffer` is a kernel DMA-BUF (including `modifier::LINEAR` GPU buffers).
    is_dmabuf: bool,
    /// Deferred release fence held until KMS finishes scanning out this DMA-BUF.
    pending_release_fence: Option<SyncFence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FeedbackEntry {
    frame_seq: u64,
    timestamp_ns: u64,
    commit_seq: u64,
    dropped: bool,
}

struct SurfaceState {
    id: u64,
    owner: IdentityId,
    stratum: Stratum,
    parent: Option<u64>,
    z_index: i32,
    sync_with_parent: bool,
    fullscreen_requested: bool,
    layout_override: Option<Rect>,
    direct_scanout_rejected: bool,
    last_rejected_modifier: u64,
    pending: VecDeque<PendingCommit>,
    committed: Option<LatchedSurface>,
    feedback: VecDeque<FeedbackEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    pub frame_seq: u64,
    pub timestamp_ns: u64,
    pub latched_commits: usize,
    pub dropped_hung_commits: usize,
    pub capture_indicator_active: bool,
}

pub struct HeadlessCompositor {
    config: CompositorConfig,
    listener: Option<SeqPacketListener>,
    control_listener: Option<SeqPacketListener>,
    control_link: Option<SeqPacketStream>,
    conns: Vec<ClientConn>,
    epoch: u64,
    frame_seq: u64,
    next_surface_id: u64,
    next_commit_seq: u64,
    session_tokens: HashMap<Token, IdentityId>,
    grants: HashMap<CapabilityId, CapabilityGrant>,
    activation_tokens: HashMap<Token, CapabilityId>,
    revoked_caps: HashSet<CapabilityId>,
    expired_caps: HashSet<CapabilityId>,
    surfaces: HashMap<u64, SurfaceState>,
    /// Display output framebuffer (ARGB8888, row-major).
    framebuffer: Vec<u32>,
    /// Capture output framebuffer with `capture_excluded` surfaces blacked out.
    capture_framebuffer: Vec<u32>,
    capture_output_redacted: bool,
    capture_indicator_active: bool,
    focused_surface_id: Option<u64>,
    /// Maps keycode -> (hotkey_owner_identity, hotkey_cap_handle) grabbed on key-down.
    active_hotkey_keys: HashMap<u32, (IdentityId, Handle)>,
    /// Maps keycode -> surface_id that received key-down so key-up always returns to the same surface.
    pressed_key_owners: HashMap<u32, u64>,
    pointer_x: i32,
    pointer_y: i32,
    clipboard: Option<(String, Vec<u8>)>,
    gpu_renderer: Option<HybridRenderer>,
    dmabuf_importer: Option<VulkanDevice>,
    dmabuf_importer_probed: bool,
    direct_scanout_sid: Option<u64>,
    gpu_direct_frame_pending: bool,
    fast_present_sid: Option<u64>,
    active_scanout_release: Option<SyncFence>,
    retiring_scanout_release: Option<SyncFence>,
    framebuffer_composited: bool,
    hdr_override: Option<bool>,
    hdr_active: bool,
    hdr_max_nits: u32,
    dirty: bool,
    full_damage: bool,
    damage_rect: Option<Rect>,
    last_composited_damage: Option<Rect>,
    rx_buf: Vec<u8>,
    ctrl_buf: Vec<u8>,
}

impl HeadlessCompositor {
    pub fn new(
        config: CompositorConfig,
        listener: Option<SeqPacketListener>,
        control_link: Option<SeqPacketStream>,
    ) -> io::Result<Self> {
        if let Some(ref l) = listener {
            l.set_nonblocking(true)?;
        }
        if let Some(ref c) = control_link {
            c.set_nonblocking(true)?;
        }
        let pixel_count = (config.width as usize) * (config.height as usize);
        let clear = config.clear_color;
        let init_px = (config.width / 2) as i32;
        let init_py = (config.height / 2) as i32;
        let gpu_renderer = if config.use_gpu_renderer {
            Some(HybridRenderer::auto())
        } else {
            None
        };
        Ok(Self {
            config,
            listener,
            control_listener: None,
            control_link,
            conns: Vec::new(),
            epoch: 0,
            frame_seq: 0,
            next_surface_id: 1,
            next_commit_seq: 1,
            session_tokens: HashMap::new(),
            grants: HashMap::new(),
            activation_tokens: HashMap::new(),
            revoked_caps: HashSet::new(),
            expired_caps: HashSet::new(),
            surfaces: HashMap::new(),
            framebuffer: vec![clear; pixel_count],
            capture_framebuffer: vec![clear; pixel_count],
            capture_output_redacted: false,
            capture_indicator_active: false,
            focused_surface_id: None,
            active_hotkey_keys: HashMap::new(),
            pressed_key_owners: HashMap::new(),
            pointer_x: init_px,
            pointer_y: init_py,
            clipboard: None,
            gpu_renderer,
            dmabuf_importer: None,
            dmabuf_importer_probed: false,
            direct_scanout_sid: None,
            gpu_direct_frame_pending: false,
            fast_present_sid: None,
            active_scanout_release: None,
            retiring_scanout_release: None,
            framebuffer_composited: false,
            hdr_override: None,
            hdr_active: false,
            hdr_max_nits: 1000,
            dirty: true,
            full_damage: true,
            damage_rect: None,
            last_composited_damage: None,
            rx_buf: vec![0u8; MAX_PAYLOAD_BYTES + FRAME_HEADER_LEN],
            ctrl_buf: vec![0u8; MAX_PAYLOAD_BYTES + FRAME_HEADER_LEN],
        })
    }

    /// Returns a zero-copy KMS direct scanout candidate when the current frame bypassed CPU compositing.
    pub fn direct_scanout_candidate(&self) -> Option<DirectScanoutCandidate<'_>> {
        let sid = self.direct_scanout_sid?;
        let surf = self.surfaces.get(&sid)?;
        let l = surf.committed.as_ref()?;
        let shm = l.scanout_buffer.as_ref()?;
        Some(DirectScanoutCandidate {
            surface_id: sid,
            fd: shm.as_fd(),
            width: l.width,
            height: l.height,
            fourcc: l.buffer_format.fourcc,
            stride: l.stride,
            offset: l.buffer_format.offset,
            modifier: l.buffer_format.modifier,
        })
    }

    /// Confirms the result of `KmsScanoutSink::present_dmabuf` so `release_fence` is signaled
    /// only after the buffer is retired from CRTC scanout (preventing client writes to active VRAM).
    pub fn confirm_direct_scanout_flip(&mut self, flipped: bool) {
        let next_fence = self
            .direct_scanout_sid
            .and_then(|sid| self.surfaces.get_mut(&sid))
            .and_then(|s| s.committed.as_mut())
            .and_then(|l| l.pending_release_fence.take());
        if flipped {
            if let Some(old) = self.retiring_scanout_release.take() {
                let _ = old.signal();
            }
            self.retiring_scanout_release = self.active_scanout_release.take();
            self.active_scanout_release = next_fence;
        } else if let Some(unused) = next_fence {
            // EBUSY: KMS kept the previous buffer scanning out; release the skipped commit immediately.
            let _ = unused.signal();
        }
    }

    /// Releases any held direct-scanout fences after flipping back to a composited dumb FB or VT switch.
    pub fn release_scanout_fences(&mut self) {
        if let Some(old) = self.retiring_scanout_release.take() {
            let _ = old.signal();
        }
        if let Some(act) = self.active_scanout_release.take() {
            let _ = act.signal();
        }
    }

    /// Returns the zero-readback GPU composition scene (clear color, ordered layers, and focus
    /// borders) when a GPU-direct KMS frame is pending.
    pub fn gpu_direct_scene(&self) -> Option<(u32, Vec<GpuSceneLayer<'_>>, Vec<GpuBorderRect>)> {
        if !self.gpu_direct_frame_pending {
            return None;
        }
        let order = self.sorted_render_order();
        let out_w = self.config.width;
        let out_h = self.config.height;
        let out_rect = Rect {
            x: 0,
            y: 0,
            width: out_w,
            height: out_h,
        };
        let ui_scale = if out_w >= 2560 || out_h >= 1600 { 2 } else { 1 };
        let border_w = 2 * ui_scale;
        let mut layers = Vec::with_capacity(order.len());
        let mut borders = Vec::new();
        for (stratum, sid) in order {
            let s = &self.surfaces[&sid];
            let l = s.committed.as_ref()?;
            if l.transform.rotation_deg != 0 || l.clip.is_some() {
                return None;
            }
            let (dst_x, dst_y) = self.effective_origin(sid);
            let (mut dst_w, mut dst_h) = transformed_dims(l.width, l.height, l.transform);
            let (mut src_w, mut src_h) = (l.width, l.height);
            // Clip root surfaces and non-popup child subsurfaces (e.g. Firefox MozContainer)
            // to the root WM tile bounds so CSD margins or resize transitions never bleed over borders.
            let clip_tile = if s.parent.is_none() {
                s.layout_override
            } else if s.z_index < 10 {
                self.surfaces
                    .get(&self.root_surface_id(sid))
                    .and_then(|r| r.layout_override)
            } else {
                None
            };
            if let Some(tile) = clip_tile {
                let max_w = tile
                    .x
                    .saturating_add(tile.width as i32)
                    .saturating_sub(dst_x)
                    .max(0) as u32;
                let max_h = tile
                    .y
                    .saturating_add(tile.height as i32)
                    .saturating_sub(dst_y)
                    .max(0) as u32;
                if dst_w > max_w {
                    if l.transform.scale_x_fp16 == 65_536 {
                        src_w = src_w.min(max_w);
                    } else if dst_w > 0 {
                        src_w = (((src_w as u64) * (max_w as u64)) / (dst_w as u64)).max(1) as u32;
                    }
                    dst_w = max_w;
                }
                if dst_h > max_h {
                    if l.transform.scale_y_fp16 == 65_536 {
                        src_h = src_h.min(max_h);
                    } else if dst_h > 0 {
                        src_h = (((src_h as u64) * (max_h as u64)) / (dst_h as u64)).max(1) as u32;
                    }
                    dst_h = max_h;
                }
            }
            let inter = intersect_rects(
                Rect {
                    x: dst_x,
                    y: dst_y,
                    width: dst_w,
                    height: dst_h,
                },
                out_rect,
            );
            if inter.width == 0 || inter.height == 0 {
                continue;
            }
            let source = if l.is_dmabuf {
                let shm = l.scanout_buffer.as_ref()?;
                GpuLayerSource::DmaBuf {
                    fd: shm.as_fd(),
                    desc: DmaBufDesc {
                        fourcc: l.buffer_format.fourcc,
                        modifier: l.buffer_format.modifier,
                        width: l.width,
                        height: l.height,
                        planes: vec![DmaBufPlane {
                            offset: u64::from(l.buffer_format.offset),
                            stride: l.stride,
                            size_bytes: (l.stride as u64).saturating_mul(l.height as u64),
                        }],
                        heap: DmaBufHeap::DeviceLocal,
                        provenance_identity: IdentityId(0),
                    },
                }
            } else if l.pixels_valid {
                GpuLayerSource::CpuPixels {
                    surface_id: sid,
                    commit_seq: l.commit_seq,
                    buf_w: l.width,
                    buf_h: l.height,
                    pixels: &l.pixels,
                    damage: l.last_damage,
                }
            } else {
                return None;
            };
            // Tiled root application windows (e.g. Vulkan/GL games using ARGB8888 swapchains
            // with uninitialized/translucent alpha) are opaque on their tile; only floating
            // overlays and child subsurfaces alpha-blend over underlying surfaces.
            let layer_opaque = l.opaque || (s.parent.is_none() && stratum == Stratum::Normal);
            layers.push(GpuSceneLayer {
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                src_w,
                src_h,
                color: l.color,
                opaque: layer_opaque,
                source,
            });
            if self.config.cursor_visible && s.parent.is_none() && stratum == Stratum::Normal {
                let frame_rect = s.layout_override.unwrap_or(Rect {
                    x: dst_x,
                    y: dst_y,
                    width: dst_w,
                    height: dst_h,
                });
                let is_borderless_fullscreen = frame_rect.x <= 0
                    && frame_rect.y <= 0
                    && frame_rect.width >= out_w
                    && frame_rect.height >= out_h;
                if !is_borderless_fullscreen {
                    borders.push(GpuBorderRect {
                        rect: frame_rect,
                        thickness: border_w,
                        focused: self.focused_surface_id == Some(sid),
                        after_layer_idx: layers.len() - 1,
                    });
                }
            }
        }
        Some((self.config.clear_color, layers, borders))
    }

    /// Marks the pending GPU-direct KMS frame as presented and releases client buffer fences
    /// that were held across VRAM composition.
    pub fn finish_gpu_direct_frame(&mut self) {
        self.gpu_direct_frame_pending = false;
        self.damage_rect = None;
        self.full_damage = false;
        self.last_composited_damage = Some(Rect {
            x: 0,
            y: 0,
            width: self.config.width,
            height: self.config.height,
        });
        for surf in self.surfaces.values_mut() {
            if let Some(ref mut l) = surf.committed {
                if let Some(rel) = l.pending_release_fence.take() {
                    let _ = rel.signal();
                }
            }
        }
    }

    /// Disables GPU-direct KMS mode at runtime (e.g. after a driver error) and falls back cleanly.
    pub fn disable_gpu_direct_kms(&mut self) {
        self.config.gpu_direct_kms = false;
    }

    pub fn hdr_override(&self) -> Option<bool> {
        self.hdr_override
    }

    pub fn set_output_hdr_state(&mut self, enabled: bool, max_nits: u32) {
        self.hdr_active = enabled;
        self.hdr_max_nits = max_nits.clamp(400, 10_000);
    }

    /// Returns `(has_hdr, max_peak_nits)` across all currently visible surfaces on the output.
    pub fn visible_hdr_state(&self) -> (bool, u32) {
        let out_rect = Rect {
            x: 0,
            y: 0,
            width: self.config.width,
            height: self.config.height,
        };
        let mut any_hdr = false;
        let mut max_nits = 0u32;
        for (&sid, s) in &self.surfaces {
            let Some(ref l) = s.committed else {
                continue;
            };
            if !l.color.color_space.is_hdr() {
                continue;
            }
            let (ox, oy) = self.effective_origin(sid);
            let (dw, dh) = transformed_dims(l.width, l.height, l.transform);
            let inter = intersect_rects(
                Rect {
                    x: ox,
                    y: oy,
                    width: dw,
                    height: dh,
                },
                out_rect,
            );
            if inter.width > 0 && inter.height > 0 {
                any_hdr = true;
                max_nits = max_nits.max(l.color.max_luminance_nits);
            }
        }
        (any_hdr, max_nits)
    }

    fn can_gpu_direct_composite(&self) -> bool {
        let out_rect = Rect {
            x: 0,
            y: 0,
            width: self.config.width,
            height: self.config.height,
        };
        for (&sid, s) in &self.surfaces {
            let Some(ref l) = s.committed else {
                continue;
            };
            let (ox, oy) = self.effective_origin(sid);
            let (dw, dh) = transformed_dims(l.width, l.height, l.transform);
            let inter = intersect_rects(
                Rect {
                    x: ox,
                    y: oy,
                    width: dw,
                    height: dh,
                },
                out_rect,
            );
            if inter.width == 0 || inter.height == 0 {
                continue;
            }
            if l.transform.rotation_deg != 0 || l.clip.is_some() {
                return false;
            }
            if l.is_dmabuf && l.scanout_buffer.is_none() {
                return false;
            }
            if !l.is_dmabuf && !l.pixels_valid {
                return false;
            }
        }
        true
    }

    /// Marks the active direct-scanout surface as incompatible with KMS PRIME scanout and
    /// materializes the CPU-composited framebuffer as a seamless fallback.
    pub fn fallback_composite_framebuffer(&mut self) {
        let was_gpu_direct = self.gpu_direct_frame_pending;
        self.gpu_direct_frame_pending = false;
        let had_direct = if let Some(sid) = self.direct_scanout_sid.take() {
            if let Some(surf) = self.surfaces.get_mut(&sid) {
                if let Some(ref l) = surf.committed {
                    surf.direct_scanout_rejected = true;
                    surf.last_rejected_modifier = l.buffer_format.modifier;
                }
            }
            true
        } else {
            false
        };
        if (had_direct || was_gpu_direct) && !self.framebuffer_composited {
            self.decode_visible_undecoded_surfaces();
            self.composite_current_frame(self.capture_indicator_active);
        }
    }

    fn decode_visible_undecoded_surfaces(&mut self) {
        let out_rect = Rect {
            x: 0,
            y: 0,
            width: self.config.width,
            height: self.config.height,
        };
        let need_decode: Vec<u64> = self
            .surfaces
            .iter()
            .filter_map(|(&sid, s)| {
                let l = s.committed.as_ref()?;
                if l.pixels_valid || l.scanout_buffer.is_none() {
                    return None;
                }
                let (ox, oy) = self.effective_origin(sid);
                let (dw, dh) = transformed_dims(l.width, l.height, l.transform);
                let inter = intersect_rects(
                    Rect {
                        x: ox,
                        y: oy,
                        width: dw,
                        height: dh,
                    },
                    out_rect,
                );
                if inter.width > 0 && inter.height > 0 {
                    Some(sid)
                } else {
                    None
                }
            })
            .collect();
        for sid in need_decode {
            if let Some(surf) = self.surfaces.get_mut(&sid) {
                let root_normal = surf.parent.is_none() && surf.stratum == Stratum::Normal;
                if let Some(ref mut l) = surf.committed {
                    if let Some(ref shm) = l.scanout_buffer {
                        let force_opaque = root_normal
                            || matches!(
                                l.buffer_format.fourcc,
                                fourcc::XRGB8888
                                    | fourcc::XBGR8888
                                    | fourcc::XRGB2101010
                                    | fourcc::XBGR2101010
                                    | fourcc::XBGR16161616F
                            );
                        l.opaque = decode_buffer_pixels(
                            shm,
                            l.width,
                            l.height,
                            l.stride,
                            l.buffer_format,
                            force_opaque,
                            None,
                            &mut l.pixels,
                            &mut self.dmabuf_importer,
                            &mut self.dmabuf_importer_probed,
                        );
                        l.pixels_valid = true;
                    }
                    if let Some(rel) = l.pending_release_fence.take() {
                        let _ = rel.signal();
                    }
                }
            }
        }
    }

    pub fn gpu_backend_name(&self) -> &'static str {
        match &self.gpu_renderer {
            Some(r) => r.capabilities().backend_name,
            None => "headless-cpu",
        }
    }

    pub fn bind(
        config: CompositorConfig,
        socket_path: &Path,
        control_link: SeqPacketStream,
    ) -> io::Result<Self> {
        let listener = SeqPacketListener::bind(socket_path)?;
        Self::new(config, Some(listener), Some(control_link))
    }

    /// Binds both the client-facing Unix socket and the Broker control-plane Unix socket.
    pub fn bind_daemons(
        config: CompositorConfig,
        client_socket_path: &Path,
        control_socket_path: &Path,
    ) -> io::Result<Self> {
        let listener = SeqPacketListener::bind(client_socket_path)?;
        let control_listener = SeqPacketListener::bind(control_socket_path)?;
        control_listener.set_nonblocking(true)?;
        let mut comp = Self::new(config, Some(listener), None)?;
        comp.control_listener = Some(control_listener);
        Ok(comp)
    }

    /// Returns all active socket descriptors for `Epoll::sync_fds`.
    pub fn watched_fds(&self) -> Vec<BorrowedFd<'_>> {
        let mut fds = Vec::with_capacity(self.conns.len() + 3);
        if let Some(ref l) = self.listener {
            fds.push(l.as_fd());
        }
        if let Some(ref cl) = self.control_listener {
            fds.push(cl.as_fd());
        }
        if let Some(ref c) = self.control_link {
            fds.push(c.as_fd());
        }
        for conn in &self.conns {
            fds.push(conn.stream.as_fd());
        }
        fds
    }

    pub fn has_registered_shm_rings(&self) -> bool {
        self.conns.iter().any(|c| c.req_ring.is_some())
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
        self.full_damage = true;
    }

    fn damage_all(&mut self) {
        self.dirty = true;
        self.full_damage = true;
    }

    fn damage_area(&mut self, rect: Rect) {
        let out_rect = Rect {
            x: 0,
            y: 0,
            width: self.config.width,
            height: self.config.height,
        };
        let clipped = intersect_rects(rect, out_rect);
        if clipped.width == 0 || clipped.height == 0 {
            return;
        }
        self.dirty = true;
        if self.full_damage {
            return;
        }
        self.damage_rect = Some(match self.damage_rect {
            None => clipped,
            Some(prev) => {
                let x0 = prev.x.min(clipped.x);
                let y0 = prev.y.min(clipped.y);
                let x1 = prev
                    .x
                    .saturating_add(prev.width as i32)
                    .max(clipped.x.saturating_add(clipped.width as i32));
                let y1 = prev
                    .y
                    .saturating_add(prev.height as i32)
                    .max(clipped.y.saturating_add(clipped.height as i32));
                Rect {
                    x: x0,
                    y: y0,
                    width: (x1 - x0).max(0) as u32,
                    height: (y1 - y0).max(0) as u32,
                }
            }
        });
    }

    fn cursor_bbox(&self, x: i32, y: i32) -> Rect {
        let ui_scale = if self.config.width >= 2560 || self.config.height >= 1600 {
            2
        } else {
            1
        };
        Rect {
            x: x.saturating_sub(2),
            y: y.saturating_sub(2),
            width: 9 * ui_scale + 4,
            height: 12 * ui_scale + 4,
        }
    }

    pub fn framebuffer_was_composited(&self) -> bool {
        self.framebuffer_composited
    }

    /// Returns the damage rectangle composited in the last `step_frame()`, or `None` when the
    /// entire output must be copied (e.g., fast fullscreen present or first frame).
    pub fn last_frame_damage(&self) -> Option<Rect> {
        if self.fast_present_sid.is_some() {
            return None;
        }
        self.last_composited_damage
    }

    /// Returns true when any committed `Stratum::SessionLock` surface is active.
    pub fn is_session_locked(&self) -> bool {
        self.surfaces
            .values()
            .any(|s| s.stratum == Stratum::SessionLock && s.committed.is_some())
    }

    /// Returns `true` when a single root `Normal` surface fills the entire output (borderless
    /// fullscreen game/app), used to enable CRTC VRR automatically in `--vrr auto` mode.
    pub fn is_single_fullscreen_surface(&self) -> bool {
        if self.is_session_locked() {
            return false;
        }
        if self.direct_scanout_sid.is_some() || self.fast_present_sid.is_some() {
            return true;
        }
        let out_w = self.config.width;
        let out_h = self.config.height;
        let out_rect = Rect {
            x: 0,
            y: 0,
            width: out_w,
            height: out_h,
        };
        let layout_wm_active = self.has_active_layout_controller();
        let mut visible_root_normal = 0usize;
        let mut covers_output = false;
        for (&sid, s) in &self.surfaces {
            if !self.surface_is_placed(sid, layout_wm_active) {
                continue;
            }
            let Some(ref l) = s.committed else {
                continue;
            };
            let (ox, oy) = self.effective_origin(sid);
            let (dw, dh) = transformed_dims(l.width, l.height, l.transform);
            let inter = intersect_rects(
                Rect {
                    x: ox,
                    y: oy,
                    width: dw,
                    height: dh,
                },
                out_rect,
            );
            if inter.width == 0 || inter.height == 0 {
                continue;
            }
            if s.stratum != Stratum::Normal {
                return false;
            }
            if s.parent.is_none() {
                visible_root_normal += 1;
                if ox <= 0 && oy <= 0 && dw >= out_w && dh >= out_h {
                    covers_output = true;
                }
            }
        }
        visible_root_normal == 1 && covers_output
    }

    pub fn has_pending_commits(&self) -> bool {
        self.surfaces.values().any(|s| !s.pending.is_empty())
    }

    pub fn has_expiring_grants(&self) -> bool {
        self.grants.values().any(|g| g.expires_at_frame != 0)
    }

    pub fn attach_control_link(&mut self, link: SeqPacketStream) -> io::Result<()> {
        link.set_nonblocking(true)?;
        self.control_link = Some(link);
        Ok(())
    }

    pub fn add_client_stream(&mut self, stream: SeqPacketStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        self.conns.push(ClientConn {
            stream,
            identity: None,
            handles: HandleTable::new(self.config.quotas.max_handles),
            surface_count: 0,
            req_ring: None,
            rep_ring: None,
            hotkeys: Vec::new(),
            layout_cap: None,
            input_queue: VecDeque::new(),
        });
        Ok(())
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    pub fn framebuffer(&self) -> &[u32] {
        if let Some(sid) = self.fast_present_sid {
            if let Some(l) = self.surfaces.get(&sid).and_then(|s| s.committed.as_ref()) {
                return &l.pixels;
            }
        }
        &self.framebuffer
    }

    /// Returns `(pixels, optional_cursor_overlay)` for KMS scanout, bypassing the redundant
    /// `surface.pixels -> framebuffer` 33 MB copy when a single full-output opaque 1:1 surface is active.
    pub fn present_framebuffer(&self) -> (&[u32], Option<(i32, i32, u32)>) {
        if let Some(sid) = self.fast_present_sid {
            if let Some(l) = self.surfaces.get(&sid).and_then(|s| s.committed.as_ref()) {
                let cursor = if self.config.cursor_visible && !self.config.hardware_cursor {
                    let ui_scale = if self.config.width >= 2560 || self.config.height >= 1600 {
                        2
                    } else {
                        1
                    };
                    Some((self.pointer_x, self.pointer_y, ui_scale))
                } else {
                    None
                };
                return (&l.pixels, cursor);
            }
        }
        (&self.framebuffer, None)
    }

    pub fn pixel(&self, x: u32, y: u32) -> u32 {
        self.framebuffer[(y as usize) * (self.config.width as usize) + (x as usize)]
    }

    pub fn capture_indicator_active(&self) -> bool {
        self.capture_indicator_active
    }

    pub fn surface_color_meta(&self, surface_id: u64) -> Option<ColorMeta> {
        self.surfaces
            .get(&surface_id)
            .and_then(|s| s.committed.as_ref().map(|c| c.color))
    }

    pub fn surface_commit_seq(&self, surface_id: u64) -> Option<u64> {
        self.surfaces
            .get(&surface_id)
            .and_then(|s| s.committed.as_ref().map(|c| c.commit_seq))
    }

    pub fn surface_buffer_format(&self, surface_id: u64) -> Option<BufferFormatMeta> {
        self.surfaces
            .get(&surface_id)
            .and_then(|s| s.committed.as_ref().map(|c| c.buffer_format))
    }

    pub fn focused_surface(&self) -> Option<u64> {
        self.focused_surface_id
    }

    /// Returns the active exclusive-input-grab surface (`SessionLock` takes precedence over `SecurePrompt`).
    fn exclusive_grab_surface(&self) -> Option<u64> {
        let mut best: Option<(Stratum, u64)> = None;
        for s in self.surfaces.values() {
            if s.committed.is_some()
                && (s.stratum == Stratum::SecurePrompt || s.stratum == Stratum::SessionLock)
            {
                let key = (s.stratum, s.id);
                if best.is_none_or(|b| key > b) {
                    best = Some(key);
                }
            }
        }
        best.map(|(_, id)| id)
    }

    /// Routes hardware `evdev`/HID input enforcing `SessionLock`/`SecurePrompt` exclusive grabs,
    /// hit-tested focus transitions, and scoped hotkey leases.
    pub fn inject_hardware_input(&mut self, event: InputEvent) {
        if let InputEvent::PointerMove { x, y } = event {
            if self.config.cursor_visible
                && !self.config.hardware_cursor
                && (self.pointer_x != x || self.pointer_y != y)
            {
                let old_box = self.cursor_bbox(self.pointer_x, self.pointer_y);
                let new_box = self.cursor_bbox(x, y);
                self.damage_area(old_box);
                self.damage_area(new_box);
            }
            self.pointer_x = x;
            self.pointer_y = y;
        }

        // Exclusive grab invariant: SessionLock / SecurePrompt capture all hardware input;
        // lower strata and global hotkeys cannot intercept keystrokes or pointer events.
        if let Some(grab_sid) = self.exclusive_grab_surface() {
            self.focused_surface_id = Some(grab_sid);
            let local_event = match event {
                InputEvent::PointerMove { x, y } => {
                    let (sx, sy) = self.effective_origin(grab_sid);
                    InputEvent::PointerMove {
                        x: x - sx,
                        y: y - sy,
                    }
                }
                other => other,
            };
            self.deliver_input_to_surface(grab_sid, local_event);
            return;
        }

        match event {
            InputEvent::PointerMove { x, y } => {
                if let Some((sid, sx, sy)) = self.hit_test(x, y) {
                    self.deliver_input_to_surface(
                        sid,
                        InputEvent::PointerMove {
                            x: x - sx,
                            y: y - sy,
                        },
                    );
                }
            }
            InputEvent::PointerButton { button, pressed } => {
                let hit_sid = self
                    .hit_test(self.pointer_x, self.pointer_y)
                    .map(|(sid, _, _)| sid);
                if pressed {
                    if let Some(sid) = hit_sid {
                        let root = self.root_surface_id(sid);
                        if self.focused_surface_id != Some(root) {
                            self.focused_surface_id = Some(root);
                            if self.config.cursor_visible {
                                self.damage_all();
                            }
                        }
                    }
                }
                let target = hit_sid
                    .filter(|&sid| self.focused_surface_id == Some(self.root_surface_id(sid)))
                    .or(self.focused_surface_id);
                if let Some(sid) = target {
                    self.deliver_input_to_surface(sid, InputEvent::PointerButton { button, pressed });
                }
            }
            InputEvent::PointerAxis {
                vertical,
                horizontal,
            } => {
                let target = self
                    .hit_test(self.pointer_x, self.pointer_y)
                    .map(|(sid, _, _)| sid)
                    .or(self.focused_surface_id);
                if let Some(sid) = target {
                    self.deliver_input_to_surface(
                        sid,
                        InputEvent::PointerAxis {
                            vertical,
                            horizontal,
                        },
                    );
                }
            }
            InputEvent::Key {
                keycode,
                modifiers,
                pressed,
            } => {
                if !pressed {
                    // Release keys symmetrically: if grabbed by a hotkey on press, route release only
                    // to that hotkey owner; otherwise always release on the surface that received press.
                    if let Some((owner_id, handle)) = self.active_hotkey_keys.remove(&keycode) {
                        if let Some(conn) = self
                            .conns
                            .iter_mut()
                            .find(|c| c.identity == Some(owner_id))
                        {
                            Self::push_conn_input(
                                conn,
                                DeliveredInput {
                                    target_surface_id: 0,
                                    event: InputEvent::Key {
                                        keycode,
                                        modifiers,
                                        pressed: false,
                                    },
                                    hotkey_cap_handle: Some(handle),
                                },
                            );
                        }
                        return;
                    }
                    let target_sid = self
                        .pressed_key_owners
                        .remove(&keycode)
                        .filter(|sid| self.surfaces.contains_key(sid))
                        .or(self.focused_surface_id);
                    if let Some(sid) = target_sid {
                        self.deliver_input_to_surface(
                            sid,
                            InputEvent::Key {
                                keycode,
                                modifiers,
                                pressed: false,
                            },
                        );
                    }
                    return;
                }

                // Check active, non-revoked, non-expired scoped hotkey leases on key press only.
                let mut delivered_hotkey = false;
                for conn in &mut self.conns {
                    let mut matched: Option<Handle> = None;
                    conn.hotkeys.retain(|(cap_id, handle, kc, mods)| {
                        let active = self.grants.get(cap_id).is_some_and(|g| {
                            g.expires_at_frame == 0 || self.frame_seq < g.expires_at_frame
                        }) && !self.revoked_caps.contains(cap_id)
                            && !self.expired_caps.contains(cap_id);
                        if !active {
                            return false;
                        }
                        if *kc == keycode && (*mods == 0xFFFF || *mods == modifiers) && matched.is_none() {
                            matched = Some(*handle);
                        }
                        true
                    });
                    if let Some(h) = matched {
                        if let Some(owner_id) = conn.identity {
                            self.active_hotkey_keys.insert(keycode, (owner_id, h));
                        }
                        Self::push_conn_input(
                            conn,
                            DeliveredInput {
                                target_surface_id: 0,
                                event: InputEvent::Key {
                                    keycode,
                                    modifiers,
                                    pressed: true,
                                },
                                hotkey_cap_handle: Some(h),
                            },
                        );
                        delivered_hotkey = true;
                        break;
                    }
                }
                if !delivered_hotkey {
                    if let Some(sid) = self.focused_surface_id {
                        self.pressed_key_owners.insert(keycode, sid);
                        self.deliver_input_to_surface(
                            sid,
                            InputEvent::Key {
                                keycode,
                                modifiers,
                                pressed: true,
                            },
                        );
                    }
                }
            }
        }
    }

    fn push_conn_input(conn: &mut ClientConn, item: DeliveredInput) {
        // Coalesce consecutive pointer motion and axis deltas for the same target surface so
        // 1000Hz gaming mice cannot bloat latency or overflow key/button releases.
        match item.event {
            InputEvent::PointerMove { x, y } => {
                if let Some(back) = conn.input_queue.back_mut() {
                    if back.target_surface_id == item.target_surface_id
                        && back.hotkey_cap_handle == item.hotkey_cap_handle
                    {
                        if let InputEvent::PointerMove {
                            x: ref mut bx,
                            y: ref mut by,
                        } = back.event
                        {
                            *bx = x;
                            *by = y;
                            return;
                        }
                    }
                }
                if conn.input_queue.len() < 256 {
                    conn.input_queue.push_back(item);
                }
            }
            InputEvent::PointerAxis {
                vertical,
                horizontal,
            } => {
                if let Some(back) = conn.input_queue.back_mut() {
                    if back.target_surface_id == item.target_surface_id
                        && back.hotkey_cap_handle == item.hotkey_cap_handle
                    {
                        if let InputEvent::PointerAxis {
                            vertical: ref mut bv,
                            horizontal: ref mut bh,
                        } = back.event
                        {
                            *bv = bv.saturating_add(vertical);
                            *bh = bh.saturating_add(horizontal);
                            return;
                        }
                    }
                }
                if conn.input_queue.len() < 256 {
                    conn.input_queue.push_back(item);
                }
            }
            InputEvent::Key { .. } | InputEvent::PointerButton { .. } => {
                // Never drop discrete key or button press/release events behind queued pointer moves.
                if conn.input_queue.len() >= 256 {
                    if let Some(pos) = conn
                        .input_queue
                        .iter()
                        .position(|ev| matches!(ev.event, InputEvent::PointerMove { .. }))
                    {
                        conn.input_queue.remove(pos);
                    }
                }
                if conn.input_queue.len() < 1024 {
                    conn.input_queue.push_back(item);
                }
            }
        }
    }

    fn deliver_input_to_surface(&mut self, surface_id: u64, event: InputEvent) {
        let Some(owner) = self.surfaces.get(&surface_id).map(|s| s.owner) else {
            return;
        };
        if let Some(conn) = self.conns.iter_mut().find(|c| c.identity == Some(owner)) {
            Self::push_conn_input(
                conn,
                DeliveredInput {
                    target_surface_id: surface_id,
                    event,
                    hotkey_cap_handle: None,
                },
            );
        }
    }

    fn effective_origin(&self, mut surface_id: u64) -> (i32, i32) {
        let mut ox = 0i32;
        let mut oy = 0i32;
        for _ in 0..16 {
            let Some(s) = self.surfaces.get(&surface_id) else {
                break;
            };
            let (x, y) = if let Some(r) = s.layout_override {
                (r.x, r.y)
            } else if let Some(ref c) = s.committed {
                (c.pos_x, c.pos_y)
            } else {
                (0, 0)
            };
            ox = ox.saturating_add(x);
            oy = oy.saturating_add(y);
            match s.parent {
                Some(p) => surface_id = p,
                None => break,
            }
        }
        (ox, oy)
    }

    fn root_surface_id(&self, mut surface_id: u64) -> u64 {
        for _ in 0..16 {
            match self.surfaces.get(&surface_id).and_then(|s| s.parent) {
                Some(p) => surface_id = p,
                None => break,
            }
        }
        surface_id
    }

    fn effective_clip(&self, surface_id: u64) -> Rect {
        let mut clip = Rect {
            x: 0,
            y: 0,
            width: self.config.width,
            height: self.config.height,
        };
        let mut cur = Some(surface_id);
        for _ in 0..16 {
            let Some(sid) = cur else { break };
            let Some(s) = self.surfaces.get(&sid) else {
                break;
            };
            if let Some(r) = s.layout_override {
                clip = intersect_rects(clip, r);
            }
            if let Some(ref c) = s.committed {
                if let Some(local_clip) = c.clip {
                    let (ox, oy) = self.effective_origin(sid);
                    let world_clip = Rect {
                        x: ox.saturating_add(local_clip.x),
                        y: oy.saturating_add(local_clip.y),
                        width: local_clip.width,
                        height: local_clip.height,
                    };
                    clip = intersect_rects(clip, world_clip);
                }
            }
            cur = s.parent;
        }
        clip
    }

    /// Returns true while a connected client holds an active `LayoutControl` capability (e.g.
    /// `aether-shelld`). While active, newly committed `Normal` root surfaces wait for their first
    /// `SetSurfaceLayout` tile rect before rendering so they never flash at `(0, 0)`.
    fn has_active_layout_controller(&self) -> bool {
        self.conns.iter().any(|conn| {
            conn.layout_cap
                .is_some_and(|cid| self.grants.contains_key(&cid))
        })
    }

    fn surface_is_placed(&self, surface_id: u64, layout_wm_active: bool) -> bool {
        if !layout_wm_active {
            return true;
        }
        let root_id = self.root_surface_id(surface_id);
        match self.surfaces.get(&root_id) {
            Some(root) if root.stratum == Stratum::Normal => root.layout_override.is_some(),
            _ => true,
        }
    }

    fn sorted_render_order(&self) -> Vec<(Stratum, u64)> {
        let layout_wm_active = self.has_active_layout_controller();
        let mut order: Vec<(Stratum, u64, i32, u64)> = self
            .surfaces
            .values()
            .filter(|s| s.committed.is_some() && self.surface_is_placed(s.id, layout_wm_active))
            .map(|s| {
                let root = self.root_surface_id(s.id);
                let rel_z = if s.parent.is_none() {
                    0
                } else if s.z_index < 0 {
                    s.z_index
                } else {
                    s.z_index.saturating_add(1)
                };
                (s.stratum, root, rel_z, s.id)
            })
            .collect();
        order.sort_unstable();
        order.into_iter().map(|(st, _, _, sid)| (st, sid)).collect()
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<(u64, i32, i32)> {
        let order = self.sorted_render_order();
        for (_, sid) in order.into_iter().rev() {
            let s = &self.surfaces[&sid];
            let Some(ref latched) = s.committed else {
                continue;
            };
            let (ox, oy) = self.effective_origin(sid);
            let (dw, dh) = transformed_dims(latched.width, latched.height, latched.transform);
            let bounds = intersect_rects(
                Rect {
                    x: ox,
                    y: oy,
                    width: dw,
                    height: dh,
                },
                self.effective_clip(sid),
            );
            if x >= bounds.x
                && y >= bounds.y
                && x < bounds.x.saturating_add(bounds.width as i32)
                && y < bounds.y.saturating_add(bounds.height as i32)
            {
                return Some((sid, ox, oy));
            }
        }
        None
    }

    /// Drains Broker control-plane updates first (preserving causal order before
    /// client activations), then accepts and processes non-blocking client messages.
    pub fn poll_once(&mut self) -> io::Result<usize> {
        self.poll_control()?;

        if let Some(ref listener) = self.listener {
            loop {
                match listener.accept() {
                    Ok(stream) => {
                        stream.set_nonblocking(true)?;
                        self.conns.push(ClientConn {
                            stream,
                            identity: None,
                            handles: HandleTable::new(self.config.quotas.max_handles),
                            surface_count: 0,
                            req_ring: None,
                            rep_ring: None,
                            hotkeys: Vec::new(),
                            layout_cap: None,
                            input_queue: VecDeque::new(),
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }

        let mut processed = 0usize;
        let mut rx_buf = std::mem::take(&mut self.rx_buf);
        let mut ring_buf = Vec::new();
        let mut fds = Vec::new();
        let mut disconnected = Vec::new();

        for idx in 0..self.conns.len() {
            // Drain bounded batch from registered shared-memory request ring (zero syscalls).
            for _ in 0..64 {
                let pop_res = match self.conns[idx].req_ring.as_mut() {
                    Some(ring) => ring.try_pop(&mut ring_buf),
                    None => break,
                };
                match pop_res {
                    Ok(()) => {
                        processed += 1;
                        let (reply, reply_fds) = match CompositorMsg::decode(&ring_buf, 0) {
                            Ok(msg) => self.handle_client_msg(idx, msg, Vec::new()),
                            Err(e) => (
                                CompositorMsg::Error {
                                    code: ErrorCode::ProtocolError,
                                    message: format!("ring decode error: {e}"),
                                },
                                Vec::new(),
                            ),
                        };
                        if let Ok(encoded) = reply.encode() {
                            if reply_fds.is_empty() {
                                if let Some(ref mut rep) = self.conns[idx].rep_ring {
                                    if rep.try_push(&encoded).is_ok() {
                                        continue;
                                    }
                                }
                            }
                            let borrowed: Vec<_> = reply_fds.iter().map(|f| f.as_fd()).collect();
                            let _ = self.conns[idx].stream.send_packet(&encoded, &borrowed);
                        }
                    }
                    Err(RingError::Empty) => break,
                    Err(_) => {
                        disconnected.push(idx);
                        break;
                    }
                }
            }
            if disconnected.last() == Some(&idx) {
                continue;
            }

            loop {
                match self.conns[idx].stream.recv_packet(&mut rx_buf, &mut fds) {
                    Ok(0) => {
                        disconnected.push(idx);
                        break;
                    }
                    Ok(n) => {
                        processed += 1;
                        let incoming_fds = std::mem::take(&mut fds);
                        let (reply, reply_fds) =
                            match CompositorMsg::decode(&rx_buf[..n], incoming_fds.len()) {
                                Ok(msg) => self.handle_client_msg(idx, msg, incoming_fds),
                                Err(e) => (
                                    CompositorMsg::Error {
                                        code: ErrorCode::ProtocolError,
                                        message: format!("decode error: {e}"),
                                    },
                                    Vec::new(),
                                ),
                            };
                        if let Ok(encoded) = reply.encode() {
                            let borrowed: Vec<_> = reply_fds.iter().map(|f| f.as_fd()).collect();
                            let _ = self.conns[idx].stream.send_packet(&encoded, &borrowed);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        disconnected.push(idx);
                        break;
                    }
                }
            }
        }
        self.rx_buf = rx_buf;

        for idx in disconnected.into_iter().rev() {
            let conn = self.conns.swap_remove(idx);
            if conn.layout_cap.is_some() {
                self.damage_all();
            }
            if let Some(id) = conn.identity {
                let before = self.surfaces.len();
                self.surfaces.retain(|_, s| s.owner != id);
                if self.surfaces.len() != before {
                    self.damage_all();
                    self.pressed_key_owners
                        .retain(|_, sid| self.surfaces.contains_key(sid));
                    self.active_hotkey_keys.retain(|_, (oid, _)| *oid != id);
                    if self
                        .focused_surface_id
                        .is_some_and(|f| !self.surfaces.contains_key(&f))
                    {
                        self.focused_surface_id = None;
                    }
                }
            }
        }

        Ok(processed)
    }

    fn poll_control(&mut self) -> io::Result<()> {
        if let Some(ref cl) = self.control_listener {
            loop {
                match cl.accept() {
                    Ok(link) => {
                        link.set_nonblocking(true)?;
                        self.control_link = Some(link);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }

        let mut ctrl_buf = std::mem::take(&mut self.ctrl_buf);
        let mut fds = Vec::new();
        let mut disconnected = false;
        let mut pending_msgs = Vec::new();

        if let Some(ref link) = self.control_link {
            loop {
                match link.recv_packet(&mut ctrl_buf, &mut fds) {
                    Ok(0) => {
                        disconnected = true;
                        break;
                    }
                    Ok(n) => {
                        if let Ok(msg) = ControlMsg::decode(&ctrl_buf[..n], fds.len()) {
                            pending_msgs.push(msg);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        self.ctrl_buf = ctrl_buf;

        for msg in pending_msgs {
            self.apply_control_msg(msg);
            if let Some(ref link) = self.control_link {
                let ack = ControlMsg::Ack {
                    epoch: self.epoch,
                    frame_seq: self.frame_seq,
                };
                if let Ok(bytes) = ack.encode() {
                    let _ = link.send_packet(&bytes, &[]);
                }
            }
        }

        if disconnected {
            // Preserve last committed capability epoch; never disrupt running clients.
            self.control_link = None;
        }
        Ok(())
    }

    fn apply_control_msg(&mut self, msg: ControlMsg) {
        match msg {
            ControlMsg::RegisterIdentity {
                identity,
                session_token,
                ..
            } => {
                self.session_tokens.insert(session_token, identity);
            }
            ControlMsg::EpochGrant { epoch, grant } => {
                if epoch >= self.epoch {
                    self.epoch = epoch;
                }
                self.activation_tokens
                    .insert(grant.activation_token, grant.cap_id);
                self.grants.insert(grant.cap_id, grant);
                self.damage_all();
            }
            ControlMsg::EpochRevoke { epoch, cap_id } => {
                if epoch >= self.epoch {
                    self.epoch = epoch;
                }
                if let Some(old) = self.grants.remove(&cap_id) {
                    self.activation_tokens.remove(&old.activation_token);
                }
                self.revoked_caps.insert(cap_id);
                self.damage_all();
            }
            ControlMsg::EpochSync {
                epoch,
                active_grants,
            } => {
                self.epoch = epoch;
                let incoming_ids: HashSet<CapabilityId> =
                    active_grants.iter().map(|g| g.cap_id).collect();
                for existing in self.grants.keys().copied().collect::<Vec<_>>() {
                    if !incoming_ids.contains(&existing) {
                        self.revoked_caps.insert(existing);
                    }
                }
                self.grants.clear();
                self.activation_tokens.clear();
                for grant in active_grants {
                    self.activation_tokens
                        .insert(grant.activation_token, grant.cap_id);
                    self.grants.insert(grant.cap_id, grant);
                }
                self.damage_all();
            }
            ControlMsg::Ack { .. } => {}
        }
    }

    /// Deterministic virtual-clock frame step:
    /// 1. Advance `frame_seq` and expire TTL capabilities.
    /// 2. Latch ready explicit-sync commits and drop hung fences past deadline.
    /// 3. Composite display and redacted-capture framebuffers in strict Stratum order.
    /// 4. Draw forced tamper-evident capture indicator on `Indicator` stratum when active.
    pub fn step_frame(&mut self) -> FrameStats {
        self.frame_seq += 1;
        let frame_seq = self.frame_seq;
        let timestamp_ns = frame_seq * self.config.frame_interval_ns;

        // 1. Expire ephemeral capability grants deterministically at virtual frame boundary.
        let expired_ids: Vec<CapabilityId> = self
            .grants
            .iter()
            .filter_map(|(&id, g)| {
                if g.expires_at_frame != 0 && frame_seq >= g.expires_at_frame {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        for id in expired_ids {
            if let Some(g) = self.grants.remove(&id) {
                self.activation_tokens.remove(&g.activation_token);
            }
            self.expired_caps.insert(id);
        }

        // 2. Latch ready commits with synchronized subsurface coupling and hung-fence recovery.
        let mut latched_commits = 0usize;
        let mut dropped_hung_commits = 0usize;
        let max_wait = self.config.max_fence_wait_frames;
        let mut latched_parents: HashSet<u64> = HashSet::new();

        // Phase 2a: independent surfaces (root surfaces and desynchronized subsurfaces).
        let capture_active = self
            .grants
            .values()
            .any(|g| g.scope.requires_capture_indicator());
        let out_w = self.config.width;
        let out_h = self.config.height;

        let mut newly_mapped_normal: Option<u64> = None;
        let out_rect = Rect {
            x: 0,
            y: 0,
            width: out_w,
            height: out_h,
        };
        let indep_ids: Vec<u64> = self
            .surfaces
            .values()
            .filter(|s| s.parent.is_none() || !s.sync_with_parent)
            .map(|s| s.id)
            .collect();
        let allow_gpu_direct_skip = self.config.gpu_direct_kms && !capture_active;
        for sid in indep_ids {
            let (allow_direct_skip, is_offscreen) = {
                let s = &self.surfaces[&sid];
                let direct = self.config.kms_direct_scanout
                    && !capture_active
                    && s.parent.is_none()
                    && s.stratum == Stratum::Normal
                    && !s.direct_scanout_rejected
                    && s.layout_override.is_some_and(|r| {
                        r.x == 0 && r.y == 0 && r.width == out_w && r.height == out_h
                    });
                let offscreen = !capture_active
                    && s.parent.is_none()
                    && s.layout_override.is_some_and(|r| {
                        let inter = intersect_rects(r, out_rect);
                        inter.width == 0 || inter.height == 0
                    });
                (direct, offscreen)
            };
            let surf = self.surfaces.get_mut(&sid).unwrap();
            let was_unmapped = surf.committed.is_none();
            let is_normal_root = surf.parent.is_none() && surf.stratum == Stratum::Normal;
            let (latched, dropped) = latch_surface_pending(
                surf,
                frame_seq,
                timestamp_ns,
                max_wait,
                out_w,
                out_h,
                allow_direct_skip,
                allow_gpu_direct_skip,
                is_offscreen,
                &mut self.dmabuf_importer,
                &mut self.dmabuf_importer_probed,
            );
            if latched > 0 {
                latched_parents.insert(sid);
                if was_unmapped && is_normal_root && surf.committed.is_some() {
                    newly_mapped_normal = Some(sid);
                }
            }
            latched_commits += latched;
            dropped_hung_commits += dropped;
        }

        // Auto-focus newly mapped Normal windows (or restore focus if none active).
        if let Some(sid) = newly_mapped_normal {
            if self.exclusive_grab_surface().is_none() {
                self.focused_surface_id = Some(sid);
                self.full_damage = true;
            }
        } else if self.focused_surface_id.is_none() && self.exclusive_grab_surface().is_none() {
            self.focused_surface_id = self
                .surfaces
                .values()
                .filter(|s| {
                    if s.parent.is_some() || s.stratum != Stratum::Normal || s.committed.is_none() {
                        return false;
                    }
                    let l = s.committed.as_ref().unwrap();
                    let (ox, oy) = self.effective_origin(s.id);
                    let (dw, dh) = transformed_dims(l.width, l.height, l.transform);
                    let inter = intersect_rects(
                        Rect {
                            x: ox,
                            y: oy,
                            width: dw,
                            height: dh,
                        },
                        out_rect,
                    );
                    inter.width > 0 && inter.height > 0
                })
                .map(|s| s.id)
                .max();
            if self.focused_surface_id.is_some() {
                self.full_damage = true;
            }
        }

        // Phase 2b: synchronized child subsurfaces latch atomically when their parent latches.
        for _ in 0..16 {
            let sync_ids: Vec<u64> = self
                .surfaces
                .values()
                .filter(|s| {
                    s.sync_with_parent
                        && s.parent.is_some_and(|p| latched_parents.contains(&p))
                        && !latched_parents.contains(&s.id)
                })
                .map(|s| s.id)
                .collect();
            if sync_ids.is_empty() {
                break;
            }
            for sid in sync_ids {
                let (latched, dropped) = latch_surface_pending(
                    self.surfaces.get_mut(&sid).unwrap(),
                    frame_seq,
                    timestamp_ns,
                    max_wait,
                    out_w,
                    out_h,
                    false,
                    allow_gpu_direct_skip,
                    false,
                    &mut self.dmabuf_importer,
                    &mut self.dmabuf_importer_probed,
                );
                if latched > 0 {
                    latched_parents.insert(sid);
                }
                latched_commits += latched;
                dropped_hung_commits += dropped;
            }
        }

        // Accumulate screen-space damage for every surface that latched a new commit.
        if !self.full_damage && !latched_parents.is_empty() {
            let ui_scale = if out_w >= 2560 || out_h >= 1600 { 2 } else { 1 };
            let margin = (2 * ui_scale) as i32;
            for &sid in &latched_parents {
                if let Some(s) = self.surfaces.get(&sid) {
                    if let Some(ref l) = s.committed {
                        let (ox, oy) = self.effective_origin(sid);
                        let identity_xform = l.transform.rotation_deg == 0
                            && l.transform.scale_x_fp16 == 65_536
                            && l.transform.scale_y_fp16 == 65_536;
                        if let (true, Some(local_dmg)) = (identity_xform, l.last_damage) {
                            let clip = self.effective_clip(sid);
                            let screen_dmg = intersect_rects(
                                Rect {
                                    x: ox.saturating_add(local_dmg.x),
                                    y: oy.saturating_add(local_dmg.y),
                                    width: local_dmg.width,
                                    height: local_dmg.height,
                                },
                                clip,
                            );
                            self.damage_area(screen_dmg);
                            continue;
                        }
                        let (dw, dh) = transformed_dims(l.width, l.height, l.transform);
                        let mut rect = Rect {
                            x: ox.saturating_sub(margin),
                            y: oy.saturating_sub(margin),
                            width: dw.saturating_add((margin * 2) as u32),
                            height: dh.saturating_add((margin * 2) as u32),
                        };
                        if let Some(lo) = s.layout_override {
                            let rx0 = rect.x.min(lo.x.saturating_sub(margin));
                            let ry0 = rect.y.min(lo.y.saturating_sub(margin));
                            let rx1 = rect
                                .x
                                .saturating_add(rect.width as i32)
                                .max(lo.x.saturating_add(lo.width as i32).saturating_add(margin));
                            let ry1 = rect
                                .y
                                .saturating_add(rect.height as i32)
                                .max(lo.y.saturating_add(lo.height as i32).saturating_add(margin));
                            rect = Rect {
                                x: rx0,
                                y: ry0,
                                width: (rx1 - rx0).max(0) as u32,
                                height: (ry1 - ry0).max(0) as u32,
                            };
                        }
                        self.damage_area(rect);
                    }
                }
            }
        }

        // 3. Check zero-copy KMS direct scanout eligibility (single full-output 1:1 Normal surface).
        if self.capture_indicator_active != capture_active {
            self.full_damage = true;
        }
        self.capture_indicator_active = capture_active;
        self.direct_scanout_sid = None;
        self.gpu_direct_frame_pending = false;
        self.framebuffer_composited = false;

        let direct_candidate_sid = if self.config.kms_direct_scanout && !capture_active {
            self.find_direct_scanout_surface()
        } else {
            None
        };

        let needs_present = self.full_damage
            || self.damage_rect.is_some()
            || self.last_composited_damage.is_none()
            || capture_active;

        if let Some(sid) = direct_candidate_sid {
            self.direct_scanout_sid = Some(sid);
        } else if self.config.gpu_direct_kms
            && !capture_active
            && needs_present
            && self.can_gpu_direct_composite()
        {
            self.gpu_direct_frame_pending = true;
        } else if needs_present {
            // Materialize pixels only for visible surfaces whose readback was skipped (direct scanout,
            // GPU-direct KMS, or previously parked off-screen). Off-screen surfaces remain lazily undecoded.
            self.decode_visible_undecoded_surfaces();
            self.composite_current_frame(capture_active);
        }

        self.dirty = false;

        // Keep Broker's cached frame_seq synchronized so ephemeral TTL grants do not expire prematurely.
        if frame_seq.is_multiple_of(4) {
            if let Some(ref link) = self.control_link {
                let ack = ControlMsg::Ack {
                    epoch: self.epoch,
                    frame_seq,
                };
                if let Ok(bytes) = ack.encode() {
                    let _ = link.send_packet(&bytes, &[]);
                }
            }
        }

        FrameStats {
            frame_seq,
            timestamp_ns,
            latched_commits,
            dropped_hung_commits,
            capture_indicator_active: capture_active,
        }
    }

    fn find_direct_scanout_surface(&self) -> Option<u64> {
        let out_w = self.config.width;
        let out_h = self.config.height;
        let out_rect = Rect {
            x: 0,
            y: 0,
            width: out_w,
            height: out_h,
        };
        let order = self.sorted_render_order();
        let mut visible: Vec<u64> = Vec::new();
        for &(_, sid) in &order {
            let (ox, oy) = self.effective_origin(sid);
            let l = self.surfaces[&sid].committed.as_ref()?;
            let (dw, dh) = transformed_dims(l.width, l.height, l.transform);
            let srect = Rect {
                x: ox,
                y: oy,
                width: dw,
                height: dh,
            };
            let inter = intersect_rects(srect, out_rect);
            if inter.width > 0 && inter.height > 0 {
                visible.push(sid);
            }
        }
        if visible.len() != 1 {
            return None;
        }
        let sid = visible[0];
        let s = &self.surfaces[&sid];
        if s.parent.is_some() || s.stratum != Stratum::Normal || s.direct_scanout_rejected {
            return None;
        }
        let l = s.committed.as_ref()?;
        let (ox, oy) = self.effective_origin(sid);
        if ox != 0
            || oy != 0
            || l.width != out_w
            || l.height != out_h
            || l.transform.scale_x_fp16 != 65_536
            || l.transform.scale_y_fp16 != 65_536
            || l.transform.rotation_deg != 0
            || l.clip.is_some()
            || l.scanout_buffer.is_none()
        {
            return None;
        }
        // NVIDIA block-linear/compressed modifiers (vendor 0x03) require explicit sync
        // (wp_linux_drm_syncobj_v1 + IN_FENCE_FD) for tear/flicker-free direct KMS scanout;
        // route through synchronized Vulkan DMA-BUF import until explicit sync is wired.
        if (l.buffer_format.modifier >> 56) == 0x03 {
            return None;
        }
        Some(sid)
    }

    fn composite_current_frame(&mut self, capture_active: bool) {
        self.fast_present_sid = None;
        let order = self.sorted_render_order();
        let out_w = self.config.width;
        let out_h = self.config.height;

        // Fast fullscreen present path: when a single opaque 1:1 root surface covers the entire
        // output with no visible overlays/popups/capture, skip copying 33 MB into `self.framebuffer`.
        if self.config.fast_fullscreen_present && !capture_active && self.gpu_renderer.is_none() {
            let out_rect = Rect {
                x: 0,
                y: 0,
                width: out_w,
                height: out_h,
            };
            let mut visible_sids = Vec::new();
            for &(_, sid) in &order {
                let (ox, oy) = self.effective_origin(sid);
                let l = self.surfaces[&sid].committed.as_ref().unwrap();
                let (dw, dh) = transformed_dims(l.width, l.height, l.transform);
                let inter = intersect_rects(
                    Rect {
                        x: ox,
                        y: oy,
                        width: dw,
                        height: dh,
                    },
                    out_rect,
                );
                if inter.width > 0 && inter.height > 0 {
                    visible_sids.push(sid);
                }
            }
            if visible_sids.len() == 1 {
                let sid = visible_sids[0];
                let s = &self.surfaces[&sid];
                let l = s.committed.as_ref().unwrap();
                let (ox, oy) = self.effective_origin(sid);
                if s.parent.is_none()
                    && s.stratum == Stratum::Normal
                    && l.opaque
                    && ox == 0
                    && oy == 0
                    && l.width == out_w
                    && l.height == out_h
                    && l.transform.scale_x_fp16 == 65_536
                    && l.transform.scale_y_fp16 == 65_536
                    && l.transform.rotation_deg == 0
                    && l.clip.is_none()
                {
                    self.fast_present_sid = Some(sid);
                    self.last_composited_damage = None;
                    self.damage_rect = None;
                    self.full_damage = false;
                    self.framebuffer_composited = true;
                    return;
                }
            }
        }

        let out_rect = Rect {
            x: 0,
            y: 0,
            width: out_w,
            height: out_h,
        };
        let frame_dmg = if self.full_damage
            || capture_active
            || self.gpu_renderer.is_some()
            || self.last_composited_damage.is_none()
        {
            out_rect
        } else {
            self.damage_rect.unwrap_or(out_rect)
        };
        let is_full_frame = frame_dmg == out_rect;

        let full_opaque_cover = order.iter().any(|&(_, sid)| {
            let s = &self.surfaces[&sid];
            let Some(l) = s.committed.as_ref() else {
                return false;
            };
            let (ox, oy) = self.effective_origin(sid);
            l.opaque
                && ox == 0
                && oy == 0
                && l.width == out_w
                && l.height == out_h
                && l.transform.scale_x_fp16 == 65_536
                && l.transform.scale_y_fp16 == 65_536
                && l.transform.rotation_deg == 0
                && l.clip.is_none()
        });
        if !full_opaque_cover {
            if is_full_frame {
                self.framebuffer.fill(self.config.clear_color);
            } else {
                fill_rect(
                    &mut self.framebuffer,
                    out_w,
                    out_h,
                    frame_dmg,
                    self.config.clear_color,
                );
            }
        }
        if capture_active {
            self.capture_framebuffer.fill(self.config.clear_color);
        }
        self.capture_output_redacted = false;

        let mut indicator_drawn = false;

        // If GPU renderer is enabled and all surfaces have unrotated full-output clips,
        // accelerate display composition through `HybridRenderer` (Vulkan / color-aware fallback).
        let can_use_gpu = self.gpu_renderer.is_some()
            && order.iter().all(|&(_, sid)| {
                let s = &self.surfaces[&sid];
                let l = s.committed.as_ref().unwrap();
                l.transform.rotation_deg == 0 && l.clip.is_none()
            });
        if can_use_gpu {
            let mut gpu_layers = Vec::with_capacity(order.len());
            for &(_, sid) in &order {
                let (dst_x, dst_y) = self.effective_origin(sid);
                let l = self.surfaces[&sid].committed.as_ref().unwrap();
                let (dst_w, dst_h) = transformed_dims(l.width, l.height, l.transform);
                gpu_layers.push(CompositeLayer {
                    dst_x,
                    dst_y,
                    dst_w,
                    dst_h,
                    src_w: l.width,
                    src_h: l.height,
                    pixels: &l.pixels,
                    color: l.color,
                    redact: false,
                });
            }
            if let Some(ref mut gpu) = self.gpu_renderer {
                let _ = gpu.render_frame(
                    out_w,
                    out_h,
                    self.config.clear_color,
                    DisplayColorCaps::sdr_srgb(),
                    &gpu_layers,
                    None,
                    &mut self.framebuffer,
                );
            }
        }

        for (stratum, sid) in order {
            // Forced indicator sits on Stratum::Indicator above Overlay/SecurePrompt and below SessionLock.
            if capture_active && !indicator_drawn && stratum > Stratum::Indicator {
                fill_rect(
                    &mut self.framebuffer,
                    out_w,
                    out_h,
                    self.config.indicator_rect,
                    self.config.indicator_color,
                );
                fill_rect(
                    &mut self.capture_framebuffer,
                    out_w,
                    out_h,
                    self.config.indicator_rect,
                    self.config.indicator_color,
                );
                indicator_drawn = true;
            }

            let (dst_x, dst_y) = self.effective_origin(sid);
            let clip = self.effective_clip(sid);
            let surface = &self.surfaces[&sid];
            let latched = surface.committed.as_ref().unwrap();

            if !can_use_gpu {
                let blit_clip = if is_full_frame {
                    clip
                } else {
                    intersect_rects(clip, frame_dmg)
                };
                if blit_clip.width > 0 && blit_clip.height > 0 {
                    blit_surface_transformed(
                        &mut self.framebuffer,
                        out_w,
                        out_h,
                        dst_x,
                        dst_y,
                        blit_clip,
                        latched.transform,
                        latched.width,
                        latched.height,
                        &latched.pixels,
                        latched.opaque,
                        false,
                    );
                }
            }

            if self.config.cursor_visible && surface.parent.is_none() && stratum == Stratum::Normal {
                let ui_scale = if out_w >= 2560 || out_h >= 1600 { 2 } else { 1 };
                let border_w = 2 * ui_scale;
                let frame_rect = surface.layout_override.unwrap_or(Rect {
                    x: dst_x,
                    y: dst_y,
                    width: latched.width,
                    height: latched.height,
                });
                let is_borderless_fullscreen = frame_rect.x <= 0
                    && frame_rect.y <= 0
                    && frame_rect.width >= out_w
                    && frame_rect.height >= out_h;
                let outer = Rect {
                    x: frame_rect.x.saturating_sub(border_w as i32),
                    y: frame_rect.y.saturating_sub(border_w as i32),
                    width: frame_rect.width.saturating_add(border_w * 2),
                    height: frame_rect.height.saturating_add(border_w * 2),
                };
                let border_hits = is_full_frame || {
                    let inter = intersect_rects(outer, frame_dmg);
                    inter.width > 0 && inter.height > 0
                };
                if !is_borderless_fullscreen && border_hits {
                    let border_color = if self.focused_surface_id == Some(sid) {
                        0xFF47_6A8A
                    } else {
                        0xFF2A_3444
                    };
                    draw_outer_border(
                        &mut self.framebuffer,
                        out_w,
                        out_h,
                        frame_rect,
                        border_w,
                        border_color,
                    );
                }
            }

            if capture_active {
                let redact =
                    latched.protection.capture_excluded || latched.protection.secure_heap;
                if redact {
                    self.capture_output_redacted = true;
                }
                blit_surface_transformed(
                    &mut self.capture_framebuffer,
                    out_w,
                    out_h,
                    dst_x,
                    dst_y,
                    clip,
                    latched.transform,
                    latched.width,
                    latched.height,
                    &latched.pixels,
                    latched.opaque,
                    redact,
                );
            }
        }

        if capture_active && !indicator_drawn {
            fill_rect(
                &mut self.framebuffer,
                out_w,
                out_h,
                self.config.indicator_rect,
                self.config.indicator_color,
            );
            fill_rect(
                &mut self.capture_framebuffer,
                out_w,
                out_h,
                self.config.indicator_rect,
                self.config.indicator_color,
            );
        }

        if self.config.cursor_visible && !self.config.hardware_cursor && !self.is_session_locked() {
            let ui_scale = if out_w >= 2560 || out_h >= 1600 { 2 } else { 1 };
            draw_cursor(
                &mut self.framebuffer,
                out_w,
                out_h,
                self.pointer_x,
                self.pointer_y,
                ui_scale,
            );
        }

        self.last_composited_damage = Some(frame_dmg);
        self.damage_rect = None;
        self.full_damage = false;
        self.framebuffer_composited = true;
    }

    fn validate_capability(
        &mut self,
        conn_idx: usize,
        cap_handle: Handle,
    ) -> Result<CapabilityScope, (ErrorCode, String)> {
        let Some(&ClientObject::Capability { cap_id, scope }) =
            self.conns[conn_idx].handles.get(cap_handle)
        else {
            return Err((
                ErrorCode::Unauthorized,
                "invalid or non-capability handle".to_owned(),
            ));
        };
        if self.revoked_caps.contains(&cap_id) {
            self.conns[conn_idx].handles.remove(cap_handle);
            return Err((ErrorCode::Revoked, "capability revoked".to_owned()));
        }
        if self.expired_caps.contains(&cap_id) {
            self.conns[conn_idx].handles.remove(cap_handle);
            return Err((ErrorCode::Expired, "capability expired".to_owned()));
        }
        let Some(grant) = self.grants.get(&cap_id) else {
            self.conns[conn_idx].handles.remove(cap_handle);
            return Err((ErrorCode::Unauthorized, "capability no longer active".to_owned()));
        };
        if grant.expires_at_frame != 0 && self.frame_seq >= grant.expires_at_frame {
            self.conns[conn_idx].handles.remove(cap_handle);
            return Err((ErrorCode::Expired, "capability expired".to_owned()));
        }
        Ok(scope)
    }

    fn handle_client_msg(
        &mut self,
        conn_idx: usize,
        msg: CompositorMsg,
        mut fds: Vec<OwnedFd>,
    ) -> (CompositorMsg, Vec<OwnedFd>) {
        match msg {
            CompositorMsg::Hello { session_token } => {
                let Some(&identity) = self.session_tokens.get(&session_token) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "unknown session token".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                self.conns[conn_idx].identity = Some(identity);
                (
                    CompositorMsg::Welcome {
                        identity,
                        output_width: self.config.width,
                        output_height: self.config.height,
                        output_refresh_mhz: self.config.refresh_mhz,
                        output_mm_width: self.config.mm_width,
                        output_mm_height: self.config.mm_height,
                    },
                    Vec::new(),
                )
            }

            CompositorMsg::RegisterShmRings {
                req_capacity,
                rep_capacity,
            } => {
                if self.conns[conn_idx].identity.is_none() {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "must complete Hello first".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if fds.len() != 2 {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::ProtocolError,
                            message: "RegisterShmRings requires 2 memfd fds".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let mut iter = fds.drain(..);
                let req_fd = iter.next().unwrap();
                let rep_fd = iter.next().unwrap();
                let req = match ShmRingConsumer::attach(req_fd, req_capacity as usize) {
                    Ok(r) => r,
                    Err(e) => {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::InvalidArgument,
                                message: format!("invalid req ring: {e}"),
                            },
                            Vec::new(),
                        );
                    }
                };
                let rep = match ShmRingProducer::attach(rep_fd, rep_capacity as usize) {
                    Ok(r) => r,
                    Err(e) => {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::InvalidArgument,
                                message: format!("invalid rep ring: {e}"),
                            },
                            Vec::new(),
                        );
                    }
                };
                self.conns[conn_idx].req_ring = Some(req);
                self.conns[conn_idx].rep_ring = Some(rep);
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::ActivateCapability { activation_token } => {
                let Some(identity) = self.conns[conn_idx].identity else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "must complete Hello first".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(cap_id) = self.activation_tokens.remove(&activation_token) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid or already-consumed activation token".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(grant) = self.grants.get(&cap_id) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Revoked,
                            message: "capability already revoked or expired".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if grant.identity != identity {
                    // Do not leak grant to wrong identity; restore token? Better: fail closed.
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not belong to caller identity".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let scope = grant.scope;
                match self.conns[conn_idx]
                    .handles
                    .insert(ClientObject::Capability { cap_id, scope })
                {
                    Ok(handle) => {
                        if let CapabilityScope::RegisterHotkey { keycode, modifiers } = scope {
                            self.conns[conn_idx]
                                .hotkeys
                                .push((cap_id, handle, keycode, modifiers));
                        } else if scope == CapabilityScope::LayoutControl {
                            self.conns[conn_idx].layout_cap = Some(cap_id);
                        }
                        (CompositorMsg::CapabilityActivated { handle }, Vec::new())
                    }
                    Err(()) => (
                        CompositorMsg::Error {
                            code: ErrorCode::QuotaExceeded,
                            message: "client handle quota exceeded".to_owned(),
                        },
                        Vec::new(),
                    ),
                }
            }

            CompositorMsg::CreateSurface {
                cap_handle,
                stratum,
            } => {
                let Some(identity) = self.conns[conn_idx].identity else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "unauthenticated connection".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                let CapabilityScope::CreateSurface { max_stratum } = scope else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit surface creation".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if stratum > max_stratum {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: format!(
                                "stratum {stratum:?} exceeds granted max_stratum {max_stratum:?}"
                            ),
                        },
                        Vec::new(),
                    );
                }
                if self.conns[conn_idx].surface_count >= self.config.quotas.max_surfaces {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::QuotaExceeded,
                            message: "surface quota exceeded".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let surface_id = self.next_surface_id;
                self.next_surface_id += 1;
                let surface_handle = match self.conns[conn_idx]
                    .handles
                    .insert(ClientObject::Surface { surface_id })
                {
                    Ok(h) => h,
                    Err(()) => {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::QuotaExceeded,
                                message: "handle quota exceeded".to_owned(),
                            },
                            Vec::new(),
                        );
                    }
                };
                self.conns[conn_idx].surface_count += 1;
                self.surfaces.insert(
                    surface_id,
                    SurfaceState {
                        id: surface_id,
                        owner: identity,
                        stratum,
                        parent: None,
                        z_index: 0,
                        sync_with_parent: false,
                        fullscreen_requested: false,
                        layout_override: None,
                        direct_scanout_rejected: false,
                        last_rejected_modifier: modifier::INVALID,
                        pending: VecDeque::new(),
                        committed: None,
                        feedback: VecDeque::new(),
                    },
                );
                (
                    CompositorMsg::SurfaceCreated {
                        surface_handle,
                        surface_id,
                    },
                    Vec::new(),
                )
            }

            CompositorMsg::CreateSubsurface {
                cap_handle,
                parent_surface_handle,
                z_index,
                sync_with_parent,
            } => {
                let Some(identity) = self.conns[conn_idx].identity else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "unauthenticated connection".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                let CapabilityScope::CreateSurface { max_stratum } = scope else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit surface creation".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(&ClientObject::Surface {
                    surface_id: parent_id,
                }) = self.conns[conn_idx].handles.get(parent_surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid parent surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(parent_stratum) = self.surfaces.get(&parent_id).map(|p| p.stratum) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "parent surface not found".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if parent_stratum > max_stratum {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "parent stratum exceeds granted max_stratum".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if self.conns[conn_idx].surface_count >= self.config.quotas.max_surfaces {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::QuotaExceeded,
                            message: "surface quota exceeded".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let surface_id = self.next_surface_id;
                self.next_surface_id += 1;
                let surface_handle = match self.conns[conn_idx]
                    .handles
                    .insert(ClientObject::Surface { surface_id })
                {
                    Ok(h) => h,
                    Err(()) => {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::QuotaExceeded,
                                message: "handle quota exceeded".to_owned(),
                            },
                            Vec::new(),
                        );
                    }
                };
                self.conns[conn_idx].surface_count += 1;
                self.surfaces.insert(
                    surface_id,
                    SurfaceState {
                        id: surface_id,
                        owner: identity,
                        stratum: parent_stratum,
                        parent: Some(parent_id),
                        z_index,
                        sync_with_parent,
                        fullscreen_requested: false,
                        layout_override: None,
                        direct_scanout_rejected: false,
                        last_rejected_modifier: modifier::INVALID,
                        pending: VecDeque::new(),
                        committed: None,
                        feedback: VecDeque::new(),
                    },
                );
                (
                    CompositorMsg::SurfaceCreated {
                        surface_handle,
                        surface_id,
                    },
                    Vec::new(),
                )
            }

            CompositorMsg::DestroySurface { surface_handle } => {
                let Some(ClientObject::Surface { surface_id }) =
                    self.conns[conn_idx].handles.remove(surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "unknown surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                self.surfaces.remove(&surface_id);
                // Cascade destroy child subsurfaces.
                let mut removed = HashSet::from([surface_id]);
                loop {
                    let children: Vec<u64> = self
                        .surfaces
                        .values()
                        .filter(|s| s.parent.is_some_and(|p| removed.contains(&p)))
                        .map(|s| s.id)
                        .collect();
                    if children.is_empty() {
                        break;
                    }
                    for cid in children {
                        self.surfaces.remove(&cid);
                        removed.insert(cid);
                    }
                }
                if self.focused_surface_id.is_some_and(|f| removed.contains(&f)) {
                    self.focused_surface_id = None;
                }
                self.conns[conn_idx].surface_count = self.conns[conn_idx]
                    .surface_count
                    .saturating_sub(removed.len() as u32);
                self.damage_all();
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::CommitSurface {
                surface_handle,
                width,
                height,
                stride,
                pos_x,
                pos_y,
                damage,
                clip,
                transform,
                buffer_format,
                color,
                protection,
                semantics,
                has_buffer,
                has_acquire_fence,
                has_release_fence,
            } => {
                let Some(&ClientObject::Surface { surface_id }) =
                    self.conns[conn_idx].handles.get(surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let owner_id = self.conns[conn_idx].identity;
                if let Some(owner) = owner_id {
                    let other_nodes: usize = self
                        .surfaces
                        .values()
                        .filter(|s| s.owner == owner && s.id != surface_id)
                        .map(|s| {
                            let committed = s.committed.as_ref().map_or(0, |c| c.semantics.len());
                            let pending = s.pending.back().map_or(0, |p| p.semantics.len());
                            committed.max(pending)
                        })
                        .sum();
                    if other_nodes + semantics.len() > self.config.quotas.max_semantic_nodes as usize
                    {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::QuotaExceeded,
                                message: "semantic node quota exceeded".to_owned(),
                            },
                            Vec::new(),
                        );
                    }
                }
                if width == 0
                    || height == 0
                    || stride < width.saturating_mul(4)
                    || width > 4096
                    || height > 4096
                {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::InvalidArgument,
                            message: "invalid buffer dimensions or stride".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let bpp: usize = match buffer_format.fourcc {
                    fourcc::ABGR16161616F | fourcc::XBGR16161616F => 8,
                    _ => 4,
                };
                let expected_bytes = (buffer_format.offset as usize)
                    .saturating_add((stride as usize).saturating_mul(height.saturating_sub(1) as usize))
                    .saturating_add((width as usize).saturating_mul(bpp));
                // Validate DMA-BUF / buffer format descriptor through aether-kms.
                // Accept ARGB8888/XRGB8888/ABGR8888/XBGR8888 with LINEAR or GPU hardware modifiers (single-plane).
                let mut supported_pairs = vec![
                    FormatModifierPair {
                        fourcc: fourcc::ARGB8888,
                        modifier: modifier::LINEAR,
                    },
                    FormatModifierPair {
                        fourcc: fourcc::XRGB8888,
                        modifier: modifier::LINEAR,
                    },
                    FormatModifierPair {
                        fourcc: fourcc::ABGR8888,
                        modifier: modifier::LINEAR,
                    },
                    FormatModifierPair {
                        fourcc: fourcc::XBGR8888,
                        modifier: modifier::LINEAR,
                    },
                    FormatModifierPair {
                        fourcc: fourcc::ARGB8888,
                        modifier: modifier::AMD_GFX11_DCC,
                    },
                    FormatModifierPair {
                        fourcc: fourcc::XRGB8888,
                        modifier: modifier::I915_Y_TILED,
                    },
                ];
                let normalized_mod_for_check = if buffer_format.modifier == modifier::INVALID {
                    modifier::LINEAR
                } else {
                    buffer_format.modifier
                };
                if matches!(
                    buffer_format.fourcc,
                    fourcc::ARGB8888
                        | fourcc::XRGB8888
                        | fourcc::ABGR8888
                        | fourcc::XBGR8888
                        | fourcc::ABGR2101010
                        | fourcc::XBGR2101010
                        | fourcc::ARGB2101010
                        | fourcc::XRGB2101010
                        | fourcc::ABGR16161616F
                        | fourcc::XBGR16161616F
                ) {
                    supported_pairs.push(FormatModifierPair {
                        fourcc: buffer_format.fourcc,
                        modifier: normalized_mod_for_check,
                    });
                }
                let format_caps = FormatCaps {
                    supported: supported_pairs,
                    allow_protected_heap: true,
                    max_width: 4096,
                    max_height: 4096,
                };
                let dmabuf_desc = DmaBufDesc {
                    fourcc: buffer_format.fourcc,
                    modifier: normalized_mod_for_check,
                    width,
                    height,
                    planes: vec![DmaBufPlane {
                        offset: u64::from(buffer_format.offset),
                        stride,
                        size_bytes: (stride as u64).saturating_mul(height as u64),
                    }],
                    heap: if protection.secure_heap {
                        DmaBufHeap::ProtectedSecure
                    } else {
                        DmaBufHeap::System
                    },
                    provenance_identity: owner_id.unwrap_or(IdentityId(0)),
                };
                if let Err(e) = validate_dmabuf_import(&dmabuf_desc, &format_caps) {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::InvalidArgument,
                            message: format!("invalid buffer format/modifier: {e:?}"),
                        },
                        Vec::new(),
                    );
                }
                let mut fd_iter = fds.drain(..);
                let buffer = if has_buffer {
                    let Some(fd) = fd_iter.next() else {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::ProtocolError,
                                message: "missing buffer fd".to_owned(),
                            },
                            Vec::new(),
                        );
                    };
                    if buffer_format.modifier == modifier::LINEAR {
                        match ShmMemfd::from_owned_fd(fd, expected_bytes) {
                            Ok(shm) => Some(shm),
                            Err(e) => {
                                return (
                                    CompositorMsg::Error {
                                        code: ErrorCode::InvalidArgument,
                                        message: format!("invalid buffer fd: {e}"),
                                    },
                                    Vec::new(),
                                );
                            }
                        }
                    } else {
                        Some(ShmMemfd::from_dmabuf_fd(fd, expected_bytes))
                    }
                } else {
                    None
                };
                let acquire_fence = if has_acquire_fence {
                    fd_iter.next().map(SyncFence::from_owned_fd)
                } else {
                    None
                };
                let release_fence = if has_release_fence {
                    fd_iter.next().map(SyncFence::from_owned_fd)
                } else {
                    None
                };

                let Some(surface) = self.surfaces.get_mut(&surface_id) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "surface destroyed".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if surface.pending.len() >= self.config.quotas.max_pending_commits as usize {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::QuotaExceeded,
                            message: "pending commit queue full".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let commit_seq = self.next_commit_seq;
                self.next_commit_seq += 1;
                surface.pending.push_back(PendingCommit {
                    commit_seq,
                    submitted_at_frame: self.frame_seq,
                    width,
                    height,
                    stride,
                    pos_x,
                    pos_y,
                    damage,
                    clip,
                    transform,
                    buffer_format,
                    color,
                    protection,
                    semantics,
                    buffer,
                    acquire_fence,
                    release_fence,
                });
                self.dirty = true;
                (CompositorMsg::CommitAccepted { commit_seq }, Vec::new())
            }

            CompositorMsg::SetLayout {
                cap_handle,
                target_surface_id,
                rect,
                dry_run,
            } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::LayoutControl {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit layout control".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let Some(surface) = self.surfaces.get_mut(&target_surface_id) else {
                    return (
                        CompositorMsg::LayoutResult {
                            applied: false,
                            valid: false,
                            reason: "target surface not found".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                // Layout control cannot move TrustedShell security strata.
                if surface.stratum >= Stratum::SecurePrompt {
                    return (
                        CompositorMsg::LayoutResult {
                            applied: false,
                            valid: false,
                            reason: "cannot reposition protected security stratum".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if rect.width == 0 || rect.height == 0 {
                    return (
                        CompositorMsg::LayoutResult {
                            applied: false,
                            valid: false,
                            reason: "layout rect must have non-zero area".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if dry_run {
                    return (
                        CompositorMsg::LayoutResult {
                            applied: false,
                            valid: true,
                            reason: "dry-run valid".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                surface.layout_override = Some(rect);
                self.damage_all();
                (
                    CompositorMsg::LayoutResult {
                        applied: true,
                        valid: true,
                        reason: "applied".to_owned(),
                    },
                    Vec::new(),
                )
            }

            CompositorMsg::PollCapture { cap_handle } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if self.frame_seq == 0 {
                    return (CompositorMsg::NoFrame, Vec::new());
                }
                match scope {
                    CapabilityScope::CaptureOutput => {
                        let w = self.config.width;
                        let h = self.config.height;
                        let stride = w * 4;
                        match export_pixels_memfd(&self.capture_framebuffer) {
                            Ok(fd) => (
                                CompositorMsg::CaptureFrame {
                                    frame_seq: self.frame_seq,
                                    width: w,
                                    height: h,
                                    stride,
                                    redacted: self.capture_output_redacted,
                                },
                                vec![fd],
                            ),
                            Err(e) => (
                                CompositorMsg::Error {
                                    code: ErrorCode::ProtocolError,
                                    message: format!("capture export failed: {e}"),
                                },
                                Vec::new(),
                            ),
                        }
                    }
                    CapabilityScope::CaptureSurface { target_surface_id } => {
                        let Some(surface) = self.surfaces.get(&target_surface_id) else {
                            return (CompositorMsg::NoFrame, Vec::new());
                        };
                        let Some(ref latched) = surface.committed else {
                            return (CompositorMsg::NoFrame, Vec::new());
                        };
                        let redact =
                            latched.protection.capture_excluded || latched.protection.secure_heap;
                        let pixels = if redact {
                            vec![REDACTED_PIXEL; latched.pixels.len()]
                        } else {
                            latched.pixels.clone()
                        };
                        let stride = latched.width * 4;
                        match export_pixels_memfd(&pixels) {
                            Ok(fd) => (
                                CompositorMsg::CaptureFrame {
                                    frame_seq: self.frame_seq,
                                    width: latched.width,
                                    height: latched.height,
                                    stride,
                                    redacted: redact,
                                },
                                vec![fd],
                            ),
                            Err(e) => (
                                CompositorMsg::Error {
                                    code: ErrorCode::ProtocolError,
                                    message: format!("capture export failed: {e}"),
                                },
                                Vec::new(),
                            ),
                        }
                    }
                    _ => (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit capture".to_owned(),
                        },
                        Vec::new(),
                    ),
                }
            }

            CompositorMsg::QuerySemantics { cap_handle } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::ReadSemantics {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit semantics read".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let mut nodes = Vec::new();
                for s in self.surfaces.values() {
                    if let Some(ref latched) = s.committed {
                        for sem in &latched.semantics {
                            nodes.push((s.id, sem.clone()));
                        }
                    }
                }
                nodes.sort_by_key(|(sid, node)| (*sid, node.id));
                (CompositorMsg::SemanticsSnapshot { nodes }, Vec::new())
            }

            CompositorMsg::PollFeedback { surface_handle } => {
                let Some(&ClientObject::Surface { surface_id }) =
                    self.conns[conn_idx].handles.get(surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(surface) = self.surfaces.get_mut(&surface_id) else {
                    return (CompositorMsg::NoFeedback, Vec::new());
                };
                match surface.feedback.pop_front() {
                    Some(fb) => (
                        CompositorMsg::PresentationFeedback {
                            frame_seq: fb.frame_seq,
                            timestamp_ns: fb.timestamp_ns,
                            commit_seq: fb.commit_seq,
                            dropped: fb.dropped,
                        },
                        Vec::new(),
                    ),
                    None => (CompositorMsg::NoFeedback, Vec::new()),
                }
            }

            CompositorMsg::PollInput => match self.conns[conn_idx].input_queue.pop_front() {
                Some(delivered) => (CompositorMsg::InputEventMsg { delivered }, Vec::new()),
                None => (CompositorMsg::NoInput, Vec::new()),
            },

            CompositorMsg::InjectInput { cap_handle, event } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                let CapabilityScope::InjectInput { target_surface_id } = scope else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit input injection".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                // Synthetic input cannot bypass active SecurePrompt or SessionLock grabs.
                if self.exclusive_grab_surface().is_some() {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "input injection blocked while security stratum is active"
                                .to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if !self.surfaces.contains_key(&target_surface_id) {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "target surface not found".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                self.deliver_input_to_surface(target_surface_id, event);
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::ListSurfaces { cap_handle } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::LayoutControl {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit listing surfaces".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let mut surfaces: Vec<SurfaceInfo> = self
                    .surfaces
                    .values()
                    .map(|s| {
                        let (pos_x, pos_y) = self.effective_origin(s.id);
                        let (width, height) = if let Some(r) = s.layout_override {
                            (r.width, r.height)
                        } else if let Some(ref c) = s.committed {
                            (c.width, c.height)
                        } else {
                            (0, 0)
                        };
                        SurfaceInfo {
                            surface_id: s.id,
                            stratum: s.stratum,
                            parent_id: s.parent,
                            width,
                            height,
                            pos_x,
                            pos_y,
                            focused: self.focused_surface_id == Some(self.root_surface_id(s.id)),
                            fullscreen_requested: s.fullscreen_requested,
                        }
                    })
                    .collect();
                surfaces.sort_by_key(|s| s.surface_id);
                (CompositorMsg::SurfaceList { surfaces }, Vec::new())
            }

            CompositorMsg::SetClipboard {
                cap_handle,
                mime,
                data,
            } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::ClipboardWrite {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit clipboard write".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if self.exclusive_grab_surface().is_some() {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "clipboard blocked while security stratum is active"
                                .to_owned(),
                        },
                        Vec::new(),
                    );
                }
                self.clipboard = Some((mime, data));
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::GetClipboard { cap_handle } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::ClipboardRead {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit clipboard read".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if self.exclusive_grab_surface().is_some() {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "clipboard read blocked while security stratum is active"
                                .to_owned(),
                        },
                        Vec::new(),
                    );
                }
                match self.clipboard.clone() {
                    Some((mime, data)) => (CompositorMsg::ClipboardData { mime, data }, Vec::new()),
                    None => (CompositorMsg::NoClipboard, Vec::new()),
                }
            }

            CompositorMsg::FocusSurface {
                cap_handle,
                target_surface_id,
            } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::LayoutControl {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit focus control".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if self.exclusive_grab_surface().is_some() {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "focus control blocked while security stratum is active"
                                .to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if target_surface_id == 0 {
                    if self.focused_surface_id.is_some() {
                        self.focused_surface_id = None;
                        self.damage_all();
                    }
                    return (CompositorMsg::Ok, Vec::new());
                }
                let Some(surface) = self.surfaces.get(&target_surface_id) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "target surface not found".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if surface.stratum >= Stratum::SecurePrompt {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "cannot focus protected security stratum".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let root = self.root_surface_id(target_surface_id);
                if self.focused_surface_id != Some(root) {
                    self.focused_surface_id = Some(root);
                    self.damage_all();
                }
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::CloseSurface {
                cap_handle,
                target_surface_id,
            } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::LayoutControl {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit closing surfaces".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let Some(stratum) = self.surfaces.get(&target_surface_id).map(|s| s.stratum) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "target surface not found".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if stratum >= Stratum::SecurePrompt {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "cannot close protected security stratum".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                self.surfaces.remove(&target_surface_id);
                let mut removed = HashSet::from([target_surface_id]);
                loop {
                    let children: Vec<u64> = self
                        .surfaces
                        .values()
                        .filter(|s| s.parent.is_some_and(|p| removed.contains(&p)))
                        .map(|s| s.id)
                        .collect();
                    if children.is_empty() {
                        break;
                    }
                    for cid in children {
                        self.surfaces.remove(&cid);
                        removed.insert(cid);
                    }
                }
                if self.focused_surface_id.is_some_and(|f| removed.contains(&f)) {
                    self.focused_surface_id = self
                        .surfaces
                        .values()
                        .filter(|s| {
                            s.parent.is_none()
                                && s.stratum == Stratum::Normal
                                && s.committed.is_some()
                        })
                        .map(|s| s.id)
                        .max();
                }
                self.damage_all();
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::GetSurfaceLayout { surface_handle } => {
                let Some(&ClientObject::Surface { surface_id }) =
                    self.conns[conn_idx].handles.get(surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(surface) = self.surfaces.get(&surface_id) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "surface closed".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let focused = self.focused_surface_id == Some(self.root_surface_id(surface_id));
                (
                    CompositorMsg::SurfaceLayout {
                        rect: surface.layout_override,
                        focused,
                    },
                    Vec::new(),
                )
            }

            CompositorMsg::SetSurfaceFullscreen {
                surface_handle,
                fullscreen,
            } => {
                let Some(&ClientObject::Surface { surface_id }) =
                    self.conns[conn_idx].handles.get(surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if let Some(surf) = self.surfaces.get_mut(&surface_id) {
                    surf.fullscreen_requested = fullscreen;
                    (CompositorMsg::Ok, Vec::new())
                } else {
                    (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "surface not found".to_owned(),
                        },
                        Vec::new(),
                    )
                }
            }

            CompositorMsg::SetHdrEnabled {
                cap_handle,
                enabled,
            } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::LayoutControl {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit HDR control".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                self.hdr_override = Some(enabled);
                self.damage_all();
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::GetHdrState => (
                CompositorMsg::HdrState {
                    enabled: self.hdr_active,
                    max_nits: self.hdr_max_nits,
                },
                Vec::new(),
            ),

            _ => (
                CompositorMsg::Error {
                    code: ErrorCode::ProtocolError,
                    message: "unexpected compositor request".to_owned(),
                },
                Vec::new(),
            ),
        }
    }
}

/// Copies ARGB8888 pixels from linear `shm` into reusable `out` buffer, updating only `damage`
/// when reusing an identically sized buffer. Returns `Some(all_opaque)` on success or `None` if
/// CPU mmap is unavailable (e.g., VRAM-only GPU DMA-BUF).
#[allow(clippy::too_many_arguments)]
fn copy_argb_pixels_into(
    shm: &ShmMemfd,
    width: u32,
    height: u32,
    stride: u32,
    base_offset: usize,
    force_opaque: bool,
    swap_rb: bool,
    damage: Option<Rect>,
    out: &mut Vec<u32>,
) -> Option<bool> {
    let w = width as usize;
    let h = height as usize;
    let total = w * h;
    let full_copy = out.len() != total || damage.is_none();
    if out.len() != total {
        out.resize(total, 0);
    }

    let (x0, y0, x1, y1) = if full_copy {
        (0usize, 0usize, w, h)
    } else {
        let d = damage.unwrap();
        let dx0 = d.x.clamp(0, width as i32) as usize;
        let dy0 = d.y.clamp(0, height as i32) as usize;
        let dx1 = d.x.saturating_add(d.width as i32).clamp(0, width as i32) as usize;
        let dy1 = d.y.saturating_add(d.height as i32).clamp(0, height as i32) as usize;
        if dx1 <= dx0 || dy1 <= dy0 {
            return Some(force_opaque);
        }
        (dx0, dy0, dx1, dy1)
    };

    let map = shm.map_read_only().ok()?;
    let src = map.as_slice();
    let s_stride = stride as usize;
    let span = x1 - x0;
    let mut all_opaque = true;
    for y in y0..y1 {
        let row_byte_start = base_offset + y * s_stride + x0 * 4;
        let row_byte_end = row_byte_start + span * 4;
        if row_byte_end > src.len() {
            continue;
        }
        let src_row = &src[row_byte_start..row_byte_end];
        let dst_row = &mut out[y * w + x0..y * w + x1];
        if force_opaque {
            if swap_rb {
                for (dst, ch) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                    *dst = u32::from_le_bytes([ch[2], ch[1], ch[0], 0xFF]);
                }
            } else {
                for (dst, ch) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                    *dst = u32::from_le_bytes([ch[0], ch[1], ch[2], 0xFF]);
                }
            }
        } else {
            let mut row_and = 0xFF00_0000u32;
            if swap_rb {
                for (dst, ch) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                    let px = u32::from_le_bytes([ch[2], ch[1], ch[0], ch[3]]);
                    row_and &= px;
                    *dst = px;
                }
            } else {
                for (dst, ch) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                    let px = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                    row_and &= px;
                    *dst = px;
                }
            }
            if (row_and & 0xFF00_0000) != 0xFF00_0000 {
                all_opaque = false;
            }
        }
    }
    Some(force_opaque || all_opaque)
}

/// Decodes an SHM or GPU DMA-BUF buffer into ARGB8888 `out` pixels.
///
/// Uses zero-overhead CPU `mmap` for linear buffers and lazily initializes a Vulkan
/// `VK_EXT_external_memory_dma_buf` importer for tiled/compressed/VRAM GPU DMA-BUFs.
#[allow(clippy::too_many_arguments)]
fn decode_buffer_pixels(
    shm: &ShmMemfd,
    width: u32,
    height: u32,
    stride: u32,
    buffer_format: BufferFormatMeta,
    force_opaque: bool,
    damage: Option<Rect>,
    out: &mut Vec<u32>,
    dmabuf_importer: &mut Option<VulkanDevice>,
    dmabuf_importer_probed: &mut bool,
) -> bool {
    let swap_rb = matches!(
        buffer_format.fourcc,
        fourcc::ABGR8888 | fourcc::XBGR8888
    );
    if buffer_format.modifier == modifier::LINEAR {
        if let Some(opaque) = copy_argb_pixels_into(
            shm,
            width,
            height,
            stride,
            buffer_format.offset as usize,
            force_opaque,
            swap_rb,
            damage,
            out,
        ) {
            return opaque;
        }
    }
    if !*dmabuf_importer_probed {
        *dmabuf_importer_probed = true;
        *dmabuf_importer = VulkanDevice::try_create().ok();
    }
    if let Some(vk) = dmabuf_importer.as_mut() {
        if let Ok(dup_fd) = shm.as_fd().try_clone_to_owned() {
            let desc = DmaBufDesc {
                fourcc: buffer_format.fourcc,
                modifier: buffer_format.modifier,
                width,
                height,
                planes: vec![DmaBufPlane {
                    offset: u64::from(buffer_format.offset),
                    stride,
                    size_bytes: (stride as u64).saturating_mul(height as u64),
                }],
                heap: DmaBufHeap::DeviceLocal,
                provenance_identity: IdentityId(0),
            };
            let vk_dmg = damage.and_then(|d| {
                let x0 = d.x.clamp(0, width as i32) as u32;
                let y0 = d.y.clamp(0, height as i32) as u32;
                let x1 = d.x.saturating_add(d.width as i32).clamp(0, width as i32) as u32;
                let y1 = d.y.saturating_add(d.height as i32).clamp(0, height as i32) as u32;
                if x1 > x0 && y1 > y0 {
                    Some((x0, y0, x1 - x0, y1 - y0))
                } else {
                    None
                }
            });
            if let Ok(opaque) =
                vk.readback_dmabuf_to_argb8888(&desc, dup_fd, force_opaque, vk_dmg, out)
            {
                return opaque;
            }
        }
    }
    // Last-resort linear mmap attempt if Vulkan readback unavailable.
    copy_argb_pixels_into(
        shm,
        width,
        height,
        stride,
        buffer_format.offset as usize,
        force_opaque,
        swap_rb,
        damage,
        out,
    )
    .unwrap_or(force_opaque)
}

fn export_pixels_memfd(pixels: &[u32]) -> io::Result<OwnedFd> {
    let byte_len = pixels.len() * 4;
    let shm = ShmMemfd::create(byte_len)?;
    {
        let mut map = shm.map_mut()?;
        let dst = map.as_mut_slice();
        for (i, px) in pixels.iter().enumerate() {
            dst[i * 4..i * 4 + 4].copy_from_slice(&px.to_le_bytes());
        }
    }
    // Duplicate fd as owned via try_clone_to_owned on BorrowedFd (safe, zero unsafe).
    shm.as_fd().try_clone_to_owned()
}

fn fill_rect(fb: &mut [u32], fb_w: u32, fb_h: u32, rect: Rect, color: u32) {
    let x0 = rect.x.max(0) as u32;
    let y0 = rect.y.max(0) as u32;
    let x1 = (rect.x.saturating_add(rect.width as i32)).clamp(0, fb_w as i32) as u32;
    let y1 = (rect.y.saturating_add(rect.height as i32)).clamp(0, fb_h as i32) as u32;
    for y in y0..y1 {
        let row = (y as usize) * (fb_w as usize);
        for x in x0..x1 {
            fb[row + x as usize] = color;
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn latch_surface_pending(
    surface: &mut SurfaceState,
    frame_seq: u64,
    timestamp_ns: u64,
    max_wait: u64,
    out_w: u32,
    out_h: u32,
    allow_direct_skip: bool,
    allow_gpu_direct_skip: bool,
    is_offscreen: bool,
    dmabuf_importer: &mut Option<VulkanDevice>,
    dmabuf_importer_probed: &mut bool,
) -> (usize, usize) {
    let mut latched = 0usize;
    let mut dropped = 0usize;
    let mut latest_ready: Option<PendingCommit> = None;
    let mut coalesced_damage: Option<Rect> = None;
    let mut coalesced_same_dims = true;
    while let Some(front) = surface.pending.front() {
        let fence_ready = match &front.acquire_fence {
            None => true,
            Some(f) => f.is_signaled().unwrap_or(false),
        };
        // Non-blocking kernel dma_resv readiness check for GPU DMA-BUFs: defer up to 1 frame
        // when the client GPU draw is still in flight so we never stall the compositor event loop.
        let gpu_ready = if !fence_ready {
            false
        } else if !is_offscreen
            && front.buffer_format.modifier != modifier::LINEAR
            && frame_seq.saturating_sub(front.submitted_at_frame) < 2
        {
            front
                .buffer
                .as_ref()
                .is_none_or(|shm| dmabuf_is_ready(shm.as_fd()))
        } else {
            true
        };
        if fence_ready && gpu_ready {
            let commit = surface.pending.pop_front().unwrap();
            if let Some(prev_ready) = latest_ready.replace(commit) {
                if let Some(ref rel) = prev_ready.release_fence {
                    let _ = rel.signal();
                }
                surface.feedback.push_back(FeedbackEntry {
                    frame_seq,
                    timestamp_ns,
                    commit_seq: prev_ready.commit_seq,
                    dropped: false,
                });
                let cur = latest_ready.as_ref().unwrap();
                if prev_ready.width != cur.width || prev_ready.height != cur.height {
                    coalesced_same_dims = false;
                }
                if prev_ready.damage.width > 0 && prev_ready.damage.height > 0 {
                    coalesced_damage = Some(match coalesced_damage {
                        None => prev_ready.damage,
                        Some(p) => {
                            let x0 = p.x.min(prev_ready.damage.x);
                            let y0 = p.y.min(prev_ready.damage.y);
                            let x1 = p
                                .x
                                .saturating_add(p.width as i32)
                                .max(prev_ready.damage.x.saturating_add(prev_ready.damage.width as i32));
                            let y1 = p
                                .y
                                .saturating_add(p.height as i32)
                                .max(prev_ready.damage.y.saturating_add(prev_ready.damage.height as i32));
                            Rect {
                                x: x0,
                                y: y0,
                                width: (x1 - x0).max(0) as u32,
                                height: (y1 - y0).max(0) as u32,
                            }
                        }
                    });
                } else {
                    coalesced_same_dims = false;
                }
                latched += 1;
            }
        } else if !fence_ready && frame_seq.saturating_sub(front.submitted_at_frame) >= max_wait {
            let hung = surface.pending.pop_front().unwrap();
            if let Some(ref rel) = hung.release_fence {
                let _ = rel.signal();
            }
            surface.feedback.push_back(FeedbackEntry {
                frame_seq,
                timestamp_ns,
                commit_seq: hung.commit_seq,
                dropped: true,
            });
            dropped += 1;
        } else {
            break;
        }
    }

    if let Some(commit) = latest_ready {
        if surface.direct_scanout_rejected
            && commit.buffer_format.modifier != surface.last_rejected_modifier
        {
            surface.direct_scanout_rejected = false;
        }
        let prev = surface.committed.take();
        let (mut pixels, prev_same_dims, prev_opaque, prev_valid) = match prev {
            Some(p) => {
                if let Some(rel) = p.pending_release_fence {
                    let _ = rel.signal();
                }
                let same = p.width == commit.width && p.height == commit.height;
                (p.pixels, same, p.opaque, p.pixels_valid)
            }
            None => (Vec::new(), false, false, false),
        };
        let force_opaque = (surface.parent.is_none() && surface.stratum == Stratum::Normal)
            || matches!(
                commit.buffer_format.fourcc,
                fourcc::XRGB8888
                    | fourcc::XBGR8888
                    | fourcc::XRGB2101010
                    | fourcc::XBGR2101010
                    | fourcc::XBGR16161616F
            );
        let skip_direct = allow_direct_skip
            && commit.buffer.is_some()
            && (commit.buffer_format.modifier >> 56) != 0x03
            && commit.width == out_w
            && commit.height == out_h
            && commit.transform.scale_x_fp16 == 65_536
            && commit.transform.scale_y_fp16 == 65_536
            && commit.transform.rotation_deg == 0
            && commit.clip.is_none();
        let is_dmabuf = commit.buffer.as_ref().is_some_and(|shm| {
            commit.buffer_format.modifier != modifier::LINEAR || is_dmabuf_fd(shm.as_fd())
        });
        let skip_gpu_direct = allow_gpu_direct_skip
            && is_dmabuf
            && commit.transform.rotation_deg == 0
            && commit.clip.is_none();
        let skip_cpu = skip_direct || skip_gpu_direct || (is_offscreen && commit.buffer.is_some());

        let mut applied_damage = None;
        let (opaque, pixels_valid) = if skip_cpu {
            (force_opaque, false)
        } else if let Some(ref shm) = commit.buffer {
            let damage_opt = if coalesced_same_dims
                && prev_same_dims
                && prev_valid
                && commit.damage.width > 0
                && commit.damage.height > 0
            {
                let d = match coalesced_damage {
                    None => commit.damage,
                    Some(p) => {
                        let x0 = p.x.min(commit.damage.x);
                        let y0 = p.y.min(commit.damage.y);
                        let x1 = p
                            .x
                            .saturating_add(p.width as i32)
                            .max(commit.damage.x.saturating_add(commit.damage.width as i32));
                        let y1 = p
                            .y
                            .saturating_add(p.height as i32)
                            .max(commit.damage.y.saturating_add(commit.damage.height as i32));
                        Rect {
                            x: x0,
                            y: y0,
                            width: (x1 - x0).max(0) as u32,
                            height: (y1 - y0).max(0) as u32,
                        }
                    }
                };
                Some(d)
            } else {
                None
            };
            applied_damage = damage_opt;
            let region_opaque = decode_buffer_pixels(
                shm,
                commit.width,
                commit.height,
                commit.stride,
                commit.buffer_format,
                force_opaque,
                damage_opt,
                &mut pixels,
                dmabuf_importer,
                dmabuf_importer_probed,
            );
            let opq = if damage_opt.is_some() {
                prev_opaque && region_opaque
            } else {
                region_opaque
            };
            (opq, true)
        } else if prev_same_dims && prev_valid {
            (prev_opaque, true)
        } else {
            pixels.clear();
            pixels.resize((commit.width as usize) * (commit.height as usize), 0);
            (false, true)
        };

        let pending_release_fence = if skip_direct || skip_gpu_direct {
            commit.release_fence
        } else {
            if let Some(ref rel) = commit.release_fence {
                let _ = rel.signal();
            }
            None
        };

        surface.committed = Some(LatchedSurface {
            commit_seq: commit.commit_seq,
            width: commit.width,
            height: commit.height,
            stride: commit.stride,
            pos_x: commit.pos_x,
            pos_y: commit.pos_y,
            clip: commit.clip,
            transform: commit.transform,
            buffer_format: commit.buffer_format,
            color: commit.color,
            protection: commit.protection,
            semantics: commit.semantics,
            opaque,
            pixels,
            pixels_valid,
            last_damage: applied_damage,
            scanout_buffer: commit.buffer,
            is_dmabuf,
            pending_release_fence,
        });
        surface.feedback.push_back(FeedbackEntry {
            frame_seq,
            timestamp_ns,
            commit_seq: commit.commit_seq,
            dropped: false,
        });
        latched += 1;
    }
    (latched, dropped)
}

fn intersect_rects(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let ax1 = a.x.saturating_add(a.width as i32);
    let ay1 = a.y.saturating_add(a.height as i32);
    let bx1 = b.x.saturating_add(b.width as i32);
    let by1 = b.y.saturating_add(b.height as i32);
    let x1 = ax1.min(bx1);
    let y1 = ay1.min(by1);
    if x1 <= x0 || y1 <= y0 {
        Rect {
            x: x0,
            y: y0,
            width: 0,
            height: 0,
        }
    } else {
        Rect {
            x: x0,
            y: y0,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        }
    }
}

fn transformed_dims(src_w: u32, src_h: u32, t: Transform2D) -> (u32, u32) {
    let (rw, rh) = if t.rotation_deg == 90 || t.rotation_deg == 270 {
        (src_h, src_w)
    } else {
        (src_w, src_h)
    };
    let dw = (((rw as u64) * (t.scale_x_fp16 as u64)) >> 16).max(1) as u32;
    let dh = (((rh as u64) * (t.scale_y_fp16 as u64)) >> 16).max(1) as u32;
    (dw, dh)
}

#[allow(clippy::too_many_arguments)]
fn blit_surface_transformed(
    fb: &mut [u32],
    fb_w: u32,
    fb_h: u32,
    dst_x: i32,
    dst_y: i32,
    clip: Rect,
    transform: Transform2D,
    src_w: u32,
    src_h: u32,
    src: &[u32],
    opaque: bool,
    redact: bool,
) {
    if src_w == 0 || src_h == 0 || clip.width == 0 || clip.height == 0 {
        return;
    }
    let (dst_w, dst_h) = transformed_dims(src_w, src_h, transform);
    let dst_rect = intersect_rects(
        Rect {
            x: dst_x,
            y: dst_y,
            width: dst_w,
            height: dst_h,
        },
        intersect_rects(
            clip,
            Rect {
                x: 0,
                y: 0,
                width: fb_w,
                height: fb_h,
            },
        ),
    );
    if dst_rect.width == 0 || dst_rect.height == 0 {
        return;
    }

    let identity_xform = transform.rotation_deg == 0
        && transform.scale_x_fp16 == 65_536
        && transform.scale_y_fp16 == 65_536;

    let x0 = dst_rect.x;
    let y0 = dst_rect.y;
    let x1 = x0 + dst_rect.width as i32;
    let y1 = y0 + dst_rect.height as i32;

    if identity_xform {
        let span = (x1 - x0) as usize;
        let sx0 = (x0 - dst_x) as usize;
        let dx0 = x0 as usize;
        let fw = fb_w as usize;
        let sw = src_w as usize;
        if redact {
            for dy in y0..y1 {
                let d_off = (dy as usize) * fw + dx0;
                fb[d_off..d_off + span].fill(REDACTED_PIXEL);
            }
        } else if opaque {
            for dy in y0..y1 {
                let sy = (dy - dst_y) as usize;
                let d_off = (dy as usize) * fw + dx0;
                let s_off = sy * sw + sx0;
                fb[d_off..d_off + span].copy_from_slice(&src[s_off..s_off + span]);
            }
        } else {
            for dy in y0..y1 {
                let sy = (dy - dst_y) as usize;
                let d_off = (dy as usize) * fw + dx0;
                let s_off = sy * sw + sx0;
                let d_row = &mut fb[d_off..d_off + span];
                let s_row = &src[s_off..s_off + span];
                for (dst, &px) in d_row.iter_mut().zip(s_row.iter()) {
                    let alpha = px >> 24;
                    if alpha == 0xFF {
                        *dst = px;
                    } else if alpha > 0 {
                        *dst = blend_src_over(px, *dst);
                    }
                }
            }
        }
        return;
    }

    // Fast path for exact 2x integer upscale (1x Wayland/Xwayland surfaces on 4K HiDPI displays).
    if transform.rotation_deg == 0
        && transform.scale_x_fp16 == 131_072
        && transform.scale_y_fp16 == 131_072
    {
        let fw = fb_w as usize;
        let sw = src_w as usize;
        let max_sx = sw - 1;
        let max_sy = (src_h as usize) - 1;
        for dy in y0..y1 {
            let sy = (((dy - dst_y) as usize) >> 1).min(max_sy);
            let d_row = (dy as usize) * fw;
            let s_row = sy * sw;
            if redact {
                fb[d_row + (x0 as usize)..d_row + (x1 as usize)].fill(REDACTED_PIXEL);
            } else if opaque {
                for dx in x0..x1 {
                    let sx = (((dx - dst_x) as usize) >> 1).min(max_sx);
                    fb[d_row + (dx as usize)] = src[s_row + sx];
                }
            } else {
                for dx in x0..x1 {
                    let sx = (((dx - dst_x) as usize) >> 1).min(max_sx);
                    let px = src[s_row + sx];
                    let alpha = px >> 24;
                    if alpha == 0xFF {
                        fb[d_row + (dx as usize)] = px;
                    } else if alpha > 0 {
                        fb[d_row + (dx as usize)] = blend_src_over(px, fb[d_row + (dx as usize)]);
                    }
                }
            }
        }
        return;
    }

    let (rot_w, rot_h) = if transform.rotation_deg == 90 || transform.rotation_deg == 270 {
        (src_h, src_w)
    } else {
        (src_w, src_h)
    };

    for dy in y0..y1 {
        let oy = (dy - dst_y) as u64;
        let ry = ((oy * (rot_h as u64)) / (dst_h as u64)).min((rot_h - 1) as u64) as u32;
        let d_row = (dy as usize) * (fb_w as usize);
        for dx in x0..x1 {
            if redact {
                fb[d_row + dx as usize] = REDACTED_PIXEL;
                continue;
            }
            let ox = (dx - dst_x) as u64;
            let rx = ((ox * (rot_w as u64)) / (dst_w as u64)).min((rot_w - 1) as u64) as u32;
            let (sx, sy) = match transform.rotation_deg {
                90 => (ry, src_h - 1 - rx),
                180 => (src_w - 1 - rx, src_h - 1 - ry),
                270 => (src_w - 1 - ry, rx),
                _ => (rx, ry),
            };
            let px = src[(sy as usize) * (src_w as usize) + (sx as usize)];
            let alpha = (px >> 24) & 0xFF;
            if alpha == 0xFF {
                fb[d_row + dx as usize] = px;
            } else if alpha > 0 {
                fb[d_row + dx as usize] = blend_src_over(px, fb[d_row + dx as usize]);
            }
        }
    }
}

fn blend_src_over(src: u32, dst: u32) -> u32 {
    let sa = (src >> 24) & 0xFF;
    let inv = 255 - sa;
    let r = (((src >> 16) & 0xFF) * sa + ((dst >> 16) & 0xFF) * inv) / 255;
    let g = (((src >> 8) & 0xFF) * sa + ((dst >> 8) & 0xFF) * inv) / 255;
    let b = ((src & 0xFF) * sa + (dst & 0xFF) * inv) / 255;
    (0xFF << 24) | (r << 16) | (g << 8) | b
}

/// Draws a crisp outer border around `rect` (inside tile gaps so surface pixels are unoccluded).
fn draw_outer_border(
    fb: &mut [u32],
    fb_w: u32,
    fb_h: u32,
    rect: Rect,
    thickness: u32,
    color: u32,
) {
    let t = thickness as i32;
    let top = Rect {
        x: rect.x - t,
        y: rect.y - t,
        width: rect.width.saturating_add(thickness * 2),
        height: thickness,
    };
    let bottom = Rect {
        x: rect.x - t,
        y: rect.y.saturating_add(rect.height as i32),
        width: rect.width.saturating_add(thickness * 2),
        height: thickness,
    };
    let left = Rect {
        x: rect.x - t,
        y: rect.y,
        width: thickness,
        height: rect.height,
    };
    let right = Rect {
        x: rect.x.saturating_add(rect.width as i32),
        y: rect.y,
        width: thickness,
        height: rect.height,
    };
    for r in [top, bottom, left, right] {
        fill_rect(fb, fb_w, fb_h, r, color);
    }
}

/// Draws a crisp black-outlined white pointer cursor at `(px, py)` scaled by `scale`.
fn draw_cursor(fb: &mut [u32], fb_w: u32, fb_h: u32, px: i32, py: i32, scale: u32) {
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
    for (dy, row) in SPRITE.iter().enumerate() {
        for sy in 0..s {
            let y = py + (dy as i32) * s + sy;
            if y < 0 || y >= fb_h as i32 {
                continue;
            }
            let off = (y as usize) * (fb_w as usize);
            for (dx, &ch) in row.iter().enumerate() {
                let color = match ch {
                    b'X' => 0xFF00_0000,
                    b'W' => 0xFFFF_FFFF,
                    _ => continue,
                };
                for sx in 0..s {
                    let x = px + (dx as i32) * s + sx;
                    if x >= 0 && x < fb_w as i32 {
                        fb[off + x as usize] = color;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_wire::{CapabilityGrant, CapabilityId, CapabilityScope, Handle, SeqPacketStream};

    fn make_test_conn(id: IdentityId) -> ClientConn {
        let (a, _b) = SeqPacketStream::pair().unwrap();
        ClientConn {
            stream: a,
            identity: Some(id),
            handles: HandleTable::new(64),
            surface_count: 0,
            hotkeys: Vec::new(),
            layout_cap: None,
            input_queue: VecDeque::new(),
            req_ring: None,
            rep_ring: None,
        }
    }

    fn make_dummy_surface(id: u64, owner: IdentityId) -> SurfaceState {
        SurfaceState {
            id,
            owner,
            stratum: Stratum::Normal,
            parent: None,
            z_index: 0,
            sync_with_parent: false,
            fullscreen_requested: false,
            layout_override: None,
            direct_scanout_rejected: false,
            last_rejected_modifier: 0,
            pending: VecDeque::new(),
            committed: None,
            feedback: VecDeque::new(),
        }
    }

    #[test]
    fn input_queue_coalesces_pointer_moves_and_routes_key_releases_symmetrically() {
        let mut comp = HeadlessCompositor::new(CompositorConfig::headless(640, 480), None, None)
            .unwrap();
        let game_id = IdentityId(1);
        let shell_id = IdentityId(2);
        let other_id = IdentityId(3);

        let mut shell_conn = make_test_conn(shell_id);
        let hk_cap = CapabilityId(10);
        let hk_handle = Handle(1);
        comp.grants.insert(
            hk_cap,
            CapabilityGrant {
                cap_id: hk_cap,
                identity: shell_id,
                scope: CapabilityScope::RegisterHotkey {
                    keycode: 16,  // Q
                    modifiers: 4, // Alt
                },
                activation_token: [1u8; 16],
                expires_at_frame: 0,
            },
        );
        shell_conn.hotkeys.push((hk_cap, hk_handle, 16, 4));

        comp.conns.push(make_test_conn(game_id));
        comp.conns.push(shell_conn);
        comp.conns.push(make_test_conn(other_id));
        comp.surfaces.insert(1, make_dummy_surface(1, game_id));
        comp.surfaces.insert(2, make_dummy_surface(2, other_id));
        comp.focused_surface_id = Some(1);

        // 1. Hold Q without Alt, press Alt, then flood 500 pointer moves, then release Q with Alt.
        // Alt+Q hotkey must NOT swallow Q's release, and 500 PointerMoves must coalesce without dropping Q up.
        comp.inject_hardware_input(InputEvent::Key {
            keycode: 16,
            modifiers: 0,
            pressed: true,
        });
        for i in 0..500 {
            comp.deliver_input_to_surface(
                1,
                InputEvent::PointerMove {
                    x: i,
                    y: i / 2,
                },
            );
        }
        comp.inject_hardware_input(InputEvent::Key {
            keycode: 16,
            modifiers: 4, // Alt now held
            pressed: false,
        });

        let game_q = &comp.conns[0].input_queue;
        assert_eq!(game_q.len(), 3, "500 moves must coalesce to 1 between key down and up");
        assert_eq!(
            game_q[0].event,
            InputEvent::Key {
                keycode: 16,
                modifiers: 0,
                pressed: true,
            }
        );
        assert_eq!(game_q[1].event, InputEvent::PointerMove { x: 499, y: 249 });
        assert_eq!(
            game_q[2].event,
            InputEvent::Key {
                keycode: 16,
                modifiers: 4,
                pressed: false,
            }
        );
        assert!(
            comp.conns[1].input_queue.is_empty(),
            "shell hotkey must not receive unmatched key-up"
        );

        // 2. Hold W on surface 1, change focus to surface 2, then release W -> release returns to surface 1.
        comp.conns[0].input_queue.clear();
        comp.inject_hardware_input(InputEvent::Key {
            keycode: 17,
            modifiers: 0,
            pressed: true,
        });
        comp.focused_surface_id = Some(2);
        comp.inject_hardware_input(InputEvent::Key {
            keycode: 17,
            modifiers: 0,
            pressed: false,
        });
        assert_eq!(comp.conns[0].input_queue.len(), 2);
        assert_eq!(
            comp.conns[0].input_queue[1].event,
            InputEvent::Key {
                keycode: 17,
                modifiers: 0,
                pressed: false,
            }
        );
        assert!(comp.conns[2].input_queue.is_empty());
    }

    #[test]
    fn unplaced_normal_surface_waits_for_layout_when_wm_active() {
        let mut comp =
            HeadlessCompositor::new(CompositorConfig::headless(640, 480), None, None).unwrap();
        let app_id = IdentityId(1);
        let shell_id = IdentityId(2);

        let mut shell_conn = make_test_conn(shell_id);
        let lay_cap = CapabilityId(42);
        comp.grants.insert(
            lay_cap,
            CapabilityGrant {
                cap_id: lay_cap,
                identity: shell_id,
                scope: CapabilityScope::LayoutControl,
                activation_token: [7u8; 16],
                expires_at_frame: 0,
            },
        );
        shell_conn.layout_cap = Some(lay_cap);
        comp.conns.push(make_test_conn(app_id));
        comp.conns.push(shell_conn);

        let make_committed = |id, owner, stratum| {
            let mut s = make_dummy_surface(id, owner);
            s.stratum = stratum;
            s.committed = Some(LatchedSurface {
                commit_seq: 1,
                width: 64,
                height: 64,
                stride: 64 * 4,
                pos_x: 0,
                pos_y: 0,
                clip: None,
                transform: Transform2D::default(),
                buffer_format: BufferFormatMeta::default(),
                color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                opaque: true,
                pixels: vec![0xFF22_88EE; 64 * 64],
                pixels_valid: true,
                last_damage: None,
                scanout_buffer: None,
                is_dmabuf: false,
                pending_release_fence: None,
            });
            s
        };
        comp.surfaces
            .insert(1, make_committed(1, app_id, Stratum::Normal));
        comp.surfaces
            .insert(2, make_committed(2, shell_id, Stratum::Overlay));

        // While LayoutControl WM is active, unplaced Normal surface stays hidden (no (0, 0) flash),
        // while Overlay surface renders immediately.
        assert_eq!(comp.sorted_render_order(), vec![(Stratum::Overlay, 2)]);

        // Once WM assigns a tile rect, Normal surface enters render order at its tile.
        comp.surfaces.get_mut(&1).unwrap().layout_override = Some(Rect {
            x: 200,
            y: 48,
            width: 300,
            height: 300,
        });
        assert_eq!(
            comp.sorted_render_order(),
            vec![(Stratum::Normal, 1), (Stratum::Overlay, 2)]
        );

        // If WM disconnects, unplaced Normal surfaces fall back to visible immediately.
        comp.surfaces.get_mut(&1).unwrap().layout_override = None;
        comp.conns.pop();
        assert_eq!(
            comp.sorted_render_order(),
            vec![(Stratum::Normal, 1), (Stratum::Overlay, 2)]
        );
    }
}
