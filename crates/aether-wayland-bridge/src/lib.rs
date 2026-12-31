#![forbid(unsafe_code)]

//! Isolated Wayland-to-Aether Rootless Compatibility Bridge.
//!
//! Speaks the native Wayland binary wire protocol (`AF_UNIX` `SOCK_STREAM` + `SCM_RIGHTS`) for:
//! - Core: `wl_display`, `wl_registry`, `wl_compositor`, `wl_subcompositor`/`wl_subsurface`,
//!   `wl_shm`/`wl_shm_pool`/`wl_buffer`, `wl_surface`, `wl_output` (v4), `wl_seat` (v5,
//!   `wl_pointer`, `wl_keyboard` + XKB v1 memfd + modifiers).
//! - Shell & Decorations: `xdg_wm_base`/`xdg_surface`/`xdg_toplevel`/`xdg_positioner`,
//!   `zxdg_decoration_manager_v1`.
//! - Zero-Copy Buffers: `zwp_linux_dmabuf_v1` (v4 feedback + v3 legacy) validated via `aether-kms`.
//! - Clipboard: `wl_data_device_manager` (v3) bridged to Aether capability-gated clipboard.
//!
//! Security isolation: each Wayland client runs under an attenuated Aether sub-identity
//! restricted to `CreateSurface { max_stratum: Normal }` plus optional brokered clipboard
//! capabilities (blocked automatically while `SecurePrompt` or `SessionLock` is active).

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::rc::Rc;
use std::time::Instant;

pub mod xwm;

use aether_client::{BrokerClient, CommitParams, CompositorClient};
use aether_gpu::VulkanDevice;
use aether_kms::{
    DmaBufDesc, DmaBufHeap, DmaBufPlane, FormatCaps, FormatModifierPair, default_render_node_dev_t,
    fourcc, modifier, validate_dmabuf_import,
};
use aether_wire::{
    BufferFormatMeta, CapabilityScope, ColorMeta, ColorSpace, Handle, IdentityId, InputEvent,
    ProtectionFlags, Rect, ShmMemfd, Stratum, SyncFence, Transform2D, UnixStreamFd,
    UnixStreamListener,
};
use xwm::{XwmAction, XwmClient};

pub const WL_DISPLAY_ID: u32 = 1;
/// First server-allocated Wayland object ID (`WL_SERVER_ID_START` in libwayland).
pub const WL_SERVER_ID_START: u32 = 0xFF00_0000;
pub const WL_SHM_FORMAT_ARGB8888: u32 = 0;
pub const WL_SHM_FORMAT_XRGB8888: u32 = 1;
pub const ZXDG_DECORATION_MODE_SERVER_SIDE: u32 = 2;

pub const GLOBAL_WL_COMPOSITOR: u32 = 1;
pub const GLOBAL_WL_SHM: u32 = 2;
pub const GLOBAL_XDG_WM_BASE: u32 = 3;
pub const GLOBAL_WL_SEAT: u32 = 4;
pub const GLOBAL_WL_OUTPUT: u32 = 5;
pub const GLOBAL_ZXDG_DECORATION_MANAGER: u32 = 6;
pub const GLOBAL_ZWP_LINUX_DMABUF: u32 = 7;
pub const GLOBAL_WL_DATA_DEVICE_MANAGER: u32 = 8;
pub const GLOBAL_WL_SUBCOMPOSITOR: u32 = 9;
pub const GLOBAL_WP_VIEWPORTER: u32 = 10;
pub const GLOBAL_ZXDG_OUTPUT_MANAGER: u32 = 11;
pub const GLOBAL_XWAYLAND_SHELL: u32 = 12;
pub const GLOBAL_WP_FRACTIONAL_SCALE_MANAGER: u32 = 13;
pub const GLOBAL_WP_CURSOR_SHAPE_MANAGER: u32 = 14;
pub const GLOBAL_XDG_ACTIVATION: u32 = 15;
pub const GLOBAL_ZWP_PRIMARY_SELECTION_MANAGER: u32 = 16;
pub const GLOBAL_XDG_TOPLEVEL_ICON_MANAGER: u32 = 17;
pub const GLOBAL_WP_COLOR_MANAGER: u32 = 18;

/// Fallback compact XKB v1 US QWERTY keymap when `xkbcli` is unavailable.
const FALLBACK_XKB_KEYMAP: &str = concat!(
    "xkb_keymap {\n",
    "xkb_keycodes \"evdev\" { minimum = 8; maximum = 255; ",
    "<ESC> = 9; <AE01> = 10; <AE02> = 11; <AE03> = 12; <AE04> = 13; <AE05> = 14; <AE06> = 15; ",
    "<AE07> = 16; <AE08> = 17; <AE09> = 18; <AE10> = 19; <AE11> = 20; <AE12> = 21; <BKSP> = 22; ",
    "<TAB> = 23; <AD01> = 24; <AD02> = 25; <AD03> = 26; <AD04> = 27; <AD05> = 28; <AD06> = 29; ",
    "<AD07> = 30; <AD08> = 31; <AD09> = 32; <AD10> = 33; <AD11> = 34; <AD12> = 35; <RTRN> = 36; ",
    "<LCTL> = 37; <AC01> = 38; <AC02> = 39; <AC03> = 40; <AC04> = 41; <AC05> = 42; <AC06> = 43; ",
    "<AC07> = 44; <AC08> = 45; <AC09> = 46; <AC10> = 47; <AC11> = 48; <TLDE> = 49; <LFSH> = 50; ",
    "<BKSL> = 51; <AB01> = 52; <AB02> = 53; <AB03> = 54; <AB04> = 55; <AB05> = 56; <AB06> = 57; ",
    "<AB07> = 58; <AB08> = 59; <AB09> = 60; <AB10> = 61; <RTSH> = 62; <LALT> = 64; <SPCE> = 65; ",
    "<UP> = 111; <LEFT> = 113; <RGHT> = 114; <DOWN> = 116; <LWIN> = 133; };\n",
    "xkb_types \"basic\" { virtual_modifiers NumLock; ",
    "type \"ONE_LEVEL\" { modifiers = none; }; ",
    "type \"ALPHABETIC\" { modifiers = Shift; map[Shift] = Level2; }; ",
    "type \"TWO_LEVEL\" { modifiers = Shift; map[Shift] = Level2; }; };\n",
    "xkb_compatibility \"basic\" { interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods,clearLocks); }; };\n",
    "xkb_symbols \"us\" { ",
    "key <ESC> { [ Escape ] }; key <BKSP> { [ BackSpace ] }; key <TAB> { [ Tab ] }; key <RTRN> { [ Return ] }; key <SPCE> { [ space ] }; ",
    "key <UP> { [ Up ] }; key <DOWN> { [ Down ] }; key <LEFT> { [ Left ] }; key <RGHT> { [ Right ] }; ",
    "key <TLDE> { [ grave, asciitilde ] }; key <AE01> { [ 1, exclam ] }; key <AE02> { [ 2, at ] }; ",
    "key <AE03> { [ 3, numbersign ] }; key <AE04> { [ 4, dollar ] }; key <AE05> { [ 5, percent ] }; ",
    "key <AE06> { [ 6, asciicircum ] }; key <AE07> { [ 7, ampersand ] }; key <AE08> { [ 8, asterisk ] }; ",
    "key <AE09> { [ 9, parenleft ] }; key <AE10> { [ 0, parenright ] }; key <AE11> { [ minus, underscore ] }; key <AE12> { [ equal, plus ] }; ",
    "key <AD01> { [ q, Q ] }; key <AD02> { [ w, W ] }; key <AD03> { [ e, E ] }; key <AD04> { [ r, R ] }; key <AD05> { [ t, T ] }; ",
    "key <AD06> { [ y, Y ] }; key <AD07> { [ u, U ] }; key <AD08> { [ i, I ] }; key <AD09> { [ o, O ] }; key <AD10> { [ p, P ] }; ",
    "key <AD11> { [ bracketleft, braceleft ] }; key <AD12> { [ bracketright, braceright ] }; key <BKSL> { [ backslash, bar ] }; ",
    "key <AC01> { [ a, A ] }; key <AC02> { [ s, S ] }; key <AC03> { [ d, D ] }; key <AC04> { [ f, F ] }; key <AC05> { [ g, G ] }; ",
    "key <AC06> { [ h, H ] }; key <AC07> { [ j, J ] }; key <AC08> { [ k, K ] }; key <AC09> { [ l, L ] }; ",
    "key <AC10> { [ semicolon, colon ] }; key <AC11> { [ apostrophe, quotedbl ] }; ",
    "key <AB01> { [ z, Z ] }; key <AB02> { [ x, X ] }; key <AB03> { [ c, C ] }; key <AB04> { [ v, V ] }; key <AB05> { [ b, B ] }; ",
    "key <AB06> { [ n, N ] }; key <AB07> { [ m, M ] }; key <AB08> { [ comma, less ] }; key <AB09> { [ period, greater ] }; key <AB10> { [ slash, question ] }; ",
    "key <LFSH> { [ Shift_L ] }; key <RTSH> { [ Shift_R ] }; key <LCTL> { [ Control_L ] }; key <LALT> { [ Alt_L ] }; key <LWIN> { [ Super_L ] }; ",
    "modifier_map Shift { <LFSH>, <RTSH> }; modifier_map Control { <LCTL> }; modifier_map Mod1 { <LALT> }; modifier_map Mod4 { <LWIN> }; };\n",
    "};\n\0"
);

fn load_xkb_keymap_bytes(layout: &str, variant: &str, options: &str) -> Vec<u8> {
    let layout = if layout.is_empty() { "us" } else { layout };
    let mut cmd = Command::new("xkbcli");
    cmd.args(["compile-keymap", "--rules", "evdev", "--model", "pc105", "--layout", layout]);
    if !variant.is_empty() {
        cmd.args(["--variant", variant]);
    }
    if !options.is_empty() {
        cmd.args(["--options", options]);
    }
    if let Ok(out) = cmd.output() {
        if out.status.success() && out.stdout.starts_with(b"xkb_keymap") {
            let mut bytes = out.stdout;
            if bytes.last() != Some(&0) {
                bytes.push(0);
            }
            return bytes;
        }
    }
    FALLBACK_XKB_KEYMAP.as_bytes().to_vec()
}

fn keymap_uses_level3_altgr(keymap: &[u8]) -> bool {
    keymap
        .windows(b"ISO_Level3_Shift".len())
        .any(|w| w == b"ISO_Level3_Shift")
}

/// Encodes one Wayland wire message: `[obj_id: u32][size: u16 << 16 | opcode: u16][args...]`.
pub fn wl_encode_msg(obj_id: u32, opcode: u16, args: &[u8]) -> Vec<u8> {
    let size = (8 + args.len()) as u16;
    let word1 = ((size as u32) << 16) | u32::from(opcode);
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&obj_id.to_le_bytes());
    out.extend_from_slice(&word1.to_le_bytes());
    out.extend_from_slice(args);
    out
}

pub fn wl_put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn wl_put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn wl_put_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len_nul = (bytes.len() + 1) as u32;
    wl_put_u32(out, len_nul);
    out.extend_from_slice(bytes);
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

pub fn wl_put_array(out: &mut Vec<u8>, data: &[u8]) {
    wl_put_u32(out, data.len() as u32);
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn wl_get_u32(buf: &[u8], off: &mut usize) -> Option<u32> {
    if *off + 4 > buf.len() {
        return None;
    }
    let v = u32::from_le_bytes(buf[*off..*off + 4].try_into().ok()?);
    *off += 4;
    Some(v)
}

fn wl_get_i32(buf: &[u8], off: &mut usize) -> Option<i32> {
    wl_get_u32(buf, off).map(|u| u as i32)
}

fn wl_get_str(buf: &[u8], off: &mut usize) -> Option<String> {
    let len = wl_get_u32(buf, off)? as usize;
    if len == 0 || *off + len > buf.len() {
        return None;
    }
    let raw = &buf[*off..*off + len - 1];
    let padded = (len + 3) & !3;
    if *off + padded > buf.len() {
        return None;
    }
    *off += padded;
    std::str::from_utf8(raw).ok().map(str::to_owned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WlObject {
    Display,
    Registry,
    Compositor,
    Subcompositor,
    Subsurface { wl_surface_id: u32 },
    Shm,
    ShmPool,
    Buffer,
    Surface,
    Region,
    XdgWmBase,
    XdgPositioner,
    XdgSurface { wl_surface_id: u32 },
    XdgToplevel { xdg_surface_id: u32, wl_surface_id: u32 },
    XdgPopup { xdg_surface_id: u32, wl_surface_id: u32 },
    Seat { version: u32 },
    Pointer { version: u32 },
    Keyboard { version: u32 },
    Output,
    DecorationManager,
    ToplevelDecoration,
    LinuxDmabuf,
    LinuxDmabufFeedback,
    LinuxBufferParams,
    DataDeviceManager,
    DataSource,
    DataDevice,
    DataOffer,
    Viewporter,
    Viewport { wl_surface_id: u32 },
    XdgOutputManager { version: u32 },
    XdgOutput,
    XwaylandShell,
    XwaylandSurface { wl_surface_id: u32 },
    FractionalScaleManager,
    FractionalScale,
    CursorShapeManager,
    CursorShapeDevice,
    XdgActivation,
    XdgActivationToken,
    PrimarySelectionManager,
    PrimarySelectionSource,
    PrimarySelectionDevice,
    PrimarySelectionOffer,
    ToplevelIconManager,
    ToplevelIcon,
    ColorManager,
    ColorManagementOutput,
    ColorManagementSurface { wl_surface_id: u32 },
    ColorManagementSurfaceFeedback { wl_surface_id: u32 },
    ImageDescriptionCreatorParams,
    ImageDescription,
}

#[derive(Debug, Default, Clone)]
struct ColorCreatorParams {
    tf_named: Option<u32>,
    primaries_named: Option<u32>,
    max_nits: Option<u32>,
    ref_nits: Option<u32>,
    mastering_max_nits: Option<u32>,
    max_cll: Option<u32>,
}

impl ColorCreatorParams {
    fn to_color_meta(&self) -> ColorMeta {
        // wp_color_manager_v1 transfer_function: ext_linear=5, st2084_pq=11, hlg=13.
        let (color_space, default_nits, default_ref) = match self.tf_named {
            Some(11) => (ColorSpace::Bt2020Pq, 1000u32, 203u32),
            Some(13) => (ColorSpace::Bt2020Hlg, 1000u32, 203u32),
            Some(5) => (ColorSpace::ScRgbLinear, 1000u32, 80u32),
            _ => (ColorSpace::Srgb, 250u32, 80u32),
        };
        let peak = self
            .max_cll
            .or(self.mastering_max_nits)
            .or(self.max_nits)
            .filter(|&n| n > 0)
            .unwrap_or(default_nits)
            .clamp(80, 10_000);
        let sdr_white_nits = self
            .ref_nits
            .filter(|&n| n > 0)
            .unwrap_or(default_ref)
            .clamp(80, 1000);
        ColorMeta {
            color_space,
            max_luminance_nits: peak,
            sdr_white_nits,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionKind {
    Clipboard,
    Primary,
}

#[derive(Clone)]
struct ActiveSelection {
    owner_session_id: u64,
    source_id: u32,
    mimes: Vec<String>,
}

enum SelectionCmd {
    SetSelection {
        kind: SelectionKind,
        source_id: Option<u32>,
        mimes: Vec<String>,
    },
    SourceDestroyed {
        kind: SelectionKind,
        source_id: u32,
    },
    Receive {
        kind: SelectionKind,
        owner_session_id: u64,
        source_id: u32,
        mime: String,
        fd: OwnedFd,
    },
}

enum XwmOutCmd {
    ConfigureTiled(u32, Rect),
    Focus(u32),
    Close(u32),
}

struct ShmPoolState {
    shm: Rc<ShmMemfd>,
}

enum BufferBacking {
    Shm {
        /// Holds pool memfd alive even if the client destroys `wl_shm_pool` before commit
        /// (standard Wayland spec behavior used by Xwayland and Cairo).
        shm: Rc<ShmMemfd>,
        offset: usize,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
    },
    DmaBuf {
        shm: ShmMemfd,
        desc: DmaBufDesc,
    },
}

struct DmaBufParamsState {
    plane0_fd: Option<OwnedFd>,
    plane0_offset: u32,
    plane0_stride: u32,
    modifier: u64,
    plane_count: u32,
}

struct DataSourceState {
    mimes: Vec<String>,
}

enum DataOfferState {
    Inline {
        data: Vec<u8>,
    },
    WaylandSource {
        owner_session_id: u64,
        source_id: u32,
        kind: SelectionKind,
    },
}

#[derive(Default)]
struct RegionState {
    rects: Vec<Rect>,
}

#[derive(Clone, Copy, Default)]
struct XdgPositionerState {
    width: i32,
    height: i32,
    anchor_x: i32,
    anchor_y: i32,
    anchor_w: i32,
    anchor_h: i32,
    anchor: u32,
    gravity: u32,
    offset_x: i32,
    offset_y: i32,
}

impl XdgPositionerState {
    /// Computes popup `(x, y, width, height)` in parent-local logical coordinates per `xdg-shell`.
    fn resolve(&self, parent_logical: (i32, i32)) -> (i32, i32, i32, i32) {
        let w = if self.width > 0 { self.width } else { 240 };
        let h = if self.height > 0 { self.height } else { 200 };
        let ax = match self.anchor {
            3 | 5 | 6 => self.anchor_x,
            4 | 7 | 8 => self.anchor_x.saturating_add(self.anchor_w),
            _ => self.anchor_x.saturating_add(self.anchor_w / 2),
        };
        let ay = match self.anchor {
            1 | 5 | 7 => self.anchor_y,
            2 | 6 | 8 => self.anchor_y.saturating_add(self.anchor_h),
            _ => self.anchor_y.saturating_add(self.anchor_h / 2),
        };
        let mut px = match self.gravity {
            3 | 5 | 6 => ax.saturating_sub(w),
            4 | 7 | 8 => ax,
            _ => ax.saturating_sub(w / 2),
        }
        .saturating_add(self.offset_x);
        let mut py = match self.gravity {
            1 | 5 | 7 => ay.saturating_sub(h),
            2 | 6 | 8 => ay,
            _ => ay.saturating_sub(h / 2),
        }
        .saturating_add(self.offset_y);
        let (pw, ph) = parent_logical;
        if pw > 0 {
            px = px.clamp(0, (pw - w).max(0));
        }
        if ph > 0 {
            py = py.clamp(0, (ph - h).max(0));
        }
        (px, py, w, h)
    }
}

struct WlSurfaceState {
    aether_handle: Option<Handle>,
    aether_surface_id: Option<u64>,
    parent_wl_surface: Option<u32>,
    sub_pos_x: i32,
    sub_pos_y: i32,
    buffer_scale: u32,
    viewport_src: Option<(i32, i32, u32, u32)>,
    viewport_dst: Option<(u32, u32)>,
    applied_scale_x_fp16: u32,
    applied_scale_y_fp16: u32,
    last_logged_geom: Option<(u32, u32, u32, Option<(u32, u32)>, Option<(u32, u32)>, u32, u32)>,
    input_region_empty: bool,
    is_cursor: bool,
    xdg_surface_id: Option<u32>,
    xdg_toplevel_id: Option<u32>,
    xdg_popup_id: Option<u32>,
    /// Logical `(x, y, width, height)` from `xdg_surface::set_window_geometry` (CSD shadow crop).
    window_geom: Option<(i32, i32, i32, i32)>,
    /// Physical `(cx, cy)` origin cropped off this surface's buffer on the last commit.
    applied_crop_origin: (i32, i32),
    pending_xwayland_serial: Option<u64>,
    xwayland_serial: Option<u64>,
    x11_window_id: Option<u32>,
    x11_override_redirect: bool,
    x11_pos: (i32, i32),
    fullscreen: bool,
    activated: bool,
    initial_configure_sent: bool,
    mapped: bool,
    entered_output: bool,
    keyboard_entered: bool,
    last_tile_size: Option<(u32, u32)>,
    last_tile_rect: Option<Rect>,
    close_sent: bool,
    pending_buffer: Option<u32>,
    pending_buffer_changed: bool,
    pending_damage: Option<Rect>,
    pending_frame_cbs: Vec<u32>,
    color_meta: ColorMeta,
    /// In-flight buffer releases awaiting compositor release_fence (held across KMS direct scanout).
    inflight_releases: Vec<(u32, SyncFence)>,
    /// In-flight `wl_surface::frame` callbacks paced to compositor presentation feedback (latch).
    inflight_frame_cbs: Vec<u32>,
}

impl WlSurfaceState {
    fn is_managed_toplevel(&self) -> bool {
        self.xdg_toplevel_id.is_some()
            || (self.x11_window_id.is_some() && !self.x11_override_redirect)
    }

    fn has_visible_role(&self) -> bool {
        !self.is_cursor
            && (self.xdg_toplevel_id.is_some()
                || self.xdg_popup_id.is_some()
                || self.parent_wl_surface.is_some()
                || self.x11_window_id.is_some())
    }
}

struct WaylandClientSession {
    session_id: u64,
    stream: UnixStreamFd,
    started_at: Instant,
    rx_buf: Vec<u8>,
    rx_fds: VecDeque<OwnedFd>,
    objects: HashMap<u32, WlObject>,
    pools: HashMap<u32, ShmPoolState>,
    buffers: HashMap<u32, BufferBacking>,
    dmabuf_params: HashMap<u32, DmaBufParamsState>,
    data_sources: HashMap<u32, DataSourceState>,
    data_offers: HashMap<u32, DataOfferState>,
    primary_sources: HashMap<u32, DataSourceState>,
    primary_offers: HashMap<u32, DataOfferState>,
    color_creators: HashMap<u32, ColorCreatorParams>,
    image_descriptions: HashMap<u32, ColorMeta>,
    color_outputs: Vec<u32>,
    color_feedbacks: Vec<u32>,
    next_color_desc_identity: u32,
    regions: HashMap<u32, RegionState>,
    positioners: HashMap<u32, XdgPositionerState>,
    surfaces: HashMap<u32, WlSurfaceState>,
    aether_to_wl_surface: HashMap<u64, u32>,
    /// All active `wl_pointer` resources `(obj_id, seat_version)` bound by this client.
    pointers: Vec<(u32, u32)>,
    /// All active `wl_keyboard` resources `(obj_id, seat_version)` bound by this client.
    keyboards: Vec<(u32, u32)>,
    /// All active `wl_output` resources bound by this client.
    outputs: Vec<u32>,
    pointer_entered_surface: Option<u32>,
    last_pointer_fixed: (i32, i32),
    /// Per-axis (vertical=0, horizontal=1) 1/120th-detent remainder for legacy v5..v7 `axis_discrete`.
    axis_accum_120: [i32; 2],
    keyboard_entered_surface: Option<u32>,
    data_device_id: Option<u32>,
    primary_device_id: Option<u32>,
    last_native_clip: Option<(String, Vec<u8>)>,
    last_clip_poll: Instant,
    last_xkb_mods: u32,
    last_layout_poll: Instant,
    serial: u32,
    next_server_id: u32,
    free_server_ids: VecDeque<u32>,
    output_width: u32,
    output_height: u32,
    output_refresh_mhz: u32,
    output_mm_width: u32,
    output_mm_height: u32,
    session_scale: u32,
    client_comm: String,
    xkb_keymap: Vec<u8>,
    altgr_is_mod5: bool,
    hdr_preferred: bool,
    hdr_max_nits: u32,
    dmabuf_main_device: u64,
    dmabuf_modifiers: Vec<u64>,
    has_xwayland_shell: bool,
    xwm_out_cmds: Vec<XwmOutCmd>,
    selection_cmds: Vec<SelectionCmd>,
    aether_cc: CompositorClient,
    aether_identity: IdentityId,
    aether_surf_cap: Handle,
    aether_max_stratum: Stratum,
    aether_clip_read: Option<Handle>,
    aether_clip_write: Option<Handle>,
}

impl WaylandClientSession {
    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    fn time_ms(&self) -> u32 {
        self.started_at.elapsed().as_millis().max(1) as u32
    }

    fn alloc_server_id(&mut self) -> u32 {
        if let Some(id) = self.free_server_ids.pop_front() {
            return id;
        }
        let id = self.next_server_id;
        self.next_server_id = self.next_server_id.wrapping_add(1);
        id
    }

    /// Acknowledges destruction of a client-allocated object via `wl_display::delete_id`,
    /// or recycles a server-allocated ID (`>= WL_SERVER_ID_START`) without emitting `delete_id`
    /// (per Wayland spec, `delete_id` only applies to client-created IDs).
    fn release_object_id(&mut self, obj_id: u32) {
        if obj_id >= WL_SERVER_ID_START {
            self.free_server_ids.push_back(obj_id);
        } else {
            self.send_delete_id(obj_id);
        }
    }

    fn send_bytes_all(&self, mut buf: &[u8], fds: &[BorrowedFd<'_>]) {
        let mut first = true;
        let mut retries = 0u32;
        while !buf.is_empty() {
            let pass_fds = if first { fds } else { &[] };
            match self.stream.send_bytes(buf, pass_fds) {
                Ok(0) => break,
                Ok(n) => {
                    buf = &buf[n..];
                    first = false;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && retries < 280 => {
                    retries += 1;
                    if retries <= 32 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                }
                Err(_) => break,
            }
        }
    }

    fn send_event(&self, obj_id: u32, opcode: u16, args: &[u8]) {
        let msg = wl_encode_msg(obj_id, opcode, args);
        self.send_bytes_all(&msg, &[]);
    }

    fn send_event_with_fd(&self, obj_id: u32, opcode: u16, args: &[u8], fd: BorrowedFd<'_>) {
        let msg = wl_encode_msg(obj_id, opcode, args);
        self.send_bytes_all(&msg, &[fd]);
    }

    fn send_delete_id(&self, obj_id: u32) {
        if obj_id >= WL_SERVER_ID_START {
            return;
        }
        let mut del = Vec::new();
        wl_put_u32(&mut del, obj_id);
        self.send_event(WL_DISPLAY_ID, 1, &del);
    }

    fn resolve_wl_surface(&self, aether_sid: u64) -> Option<u32> {
        if let Some(&wl_sid) = self.aether_to_wl_surface.get(&aether_sid) {
            if self.surfaces.contains_key(&wl_sid) {
                return Some(wl_sid);
            }
        }
        self.surfaces
            .iter()
            .find(|(_, s)| s.mapped && s.is_managed_toplevel() && !s.is_cursor)
            .or_else(|| {
                self.surfaces
                    .iter()
                    .find(|(_, s)| s.is_managed_toplevel() && !s.is_cursor)
            })
            .map(|(&id, _)| id)
    }

    /// Resolves pointer target surface and converts physical surface-local `(x, y)` into
    /// Wayland 24.8 logical fixed-point coordinates, forwarding through input-transparent
    /// subsurfaces (such as Firefox's MozContainer WebRender subsurface) to their parent.
    fn resolve_pointer_target(&self, aether_sid: u64, phys_x: i32, phys_y: i32) -> Option<(u32, i32, i32)> {
        let mut wl_sid = self.resolve_wl_surface(aether_sid)?;
        let mut sx = phys_x;
        let mut sy = phys_y;
        let mut forwarded = false;
        for _ in 0..8 {
            let surf = self.surfaces.get(&wl_sid)?;
            if surf.input_region_empty {
                if let Some(parent) = surf.parent_wl_surface {
                    if let Some(psurf) = self.surfaces.get(&parent) {
                        let pscale = psurf.buffer_scale.max(self.output_scale()).max(1) as i32;
                        sx = sx.saturating_add(surf.sub_pos_x.saturating_mul(pscale));
                        sy = sy.saturating_add(surf.sub_pos_y.saturating_mul(pscale));
                        wl_sid = parent;
                        forwarded = true;
                        continue;
                    }
                }
            }
            break;
        }
        if !forwarded {
            if let Some(surf) = self.surfaces.get(&wl_sid) {
                sx = sx.saturating_add(surf.applied_crop_origin.0);
                sy = sy.saturating_add(surf.applied_crop_origin.1);
            }
        }
        // Invert the exact applied display transform into Wayland 24.8 logical surface coords.
        let (has_vp_dst, scale_x_fp16, scale_y_fp16, buf_scale) = self
            .surfaces
            .get(&wl_sid)
            .map(|s| {
                (
                    s.viewport_dst.is_some(),
                    s.applied_scale_x_fp16.max(1) as i64,
                    s.applied_scale_y_fp16.max(1) as i64,
                    s.buffer_scale.max(1) as i64,
                )
            })
            .unwrap_or((false, 65_536, 65_536, 1));
        let (fx, fy) = if has_vp_dst {
            let os = self.output_scale().max(1) as i64;
            (
                (((sx as i64) * 256) / os) as i32,
                (((sy as i64) * 256) / os) as i32,
            )
        } else {
            let denom_x = (scale_x_fp16 * buf_scale).max(1);
            let denom_y = (scale_y_fp16 * buf_scale).max(1);
            (
                (((sx as i64) * 65_536 * 256) / denom_x) as i32,
                (((sy as i64) * 65_536 * 256) / denom_y) as i32,
            )
        };
        Some((wl_sid, fx, fy))
    }

    fn resolve_toplevel_wl_surface(&self, aether_sid: u64) -> Option<u32> {
        if let Some(mut wl_sid) = self.resolve_wl_surface(aether_sid) {
            for _ in 0..8 {
                if let Some(parent) = self.surfaces.get(&wl_sid).and_then(|s| s.parent_wl_surface)
                {
                    if self.surfaces.contains_key(&parent) {
                        wl_sid = parent;
                        continue;
                    }
                }
                break;
            }
            if self.surfaces.contains_key(&wl_sid) {
                return Some(wl_sid);
            }
        }
        self.surfaces
            .iter()
            .find(|(_, s)| s.mapped && s.is_managed_toplevel() && !s.is_cursor)
            .or_else(|| {
                self.surfaces
                    .iter()
                    .find(|(_, s)| s.is_managed_toplevel() && !s.is_cursor)
            })
            .map(|(&id, _)| id)
    }

    fn send_pointer_frame(&self, pid: u32, ver: u32) {
        // wl_pointer::frame was added in wl_seat version 5; emitting it to v1..v4 clients
        // overflows their wl_pointer_listener vtable in libwayland-client.
        if ver >= 5 {
            self.send_event(pid, 5, &[]);
        }
    }

    fn ensure_pointer_entered_fixed(&mut self, wl_sid: u32, fx: i32, fy: i32) {
        if self.pointers.is_empty() {
            return;
        }
        if self.pointer_entered_surface == Some(wl_sid) {
            return;
        }
        let ptrs = self.pointers.clone();
        if let Some(old_sid) = self.pointer_entered_surface.take() {
            if self.surfaces.contains_key(&old_sid) {
                let serial = self.next_serial();
                let mut leave = Vec::new();
                wl_put_u32(&mut leave, serial);
                wl_put_u32(&mut leave, old_sid);
                for &(pid, _) in &ptrs {
                    self.send_event(pid, 1, &leave); // wl_pointer::leave
                }
            }
        }
        let serial = self.next_serial();
        let mut enter = Vec::new();
        wl_put_u32(&mut enter, serial);
        wl_put_u32(&mut enter, wl_sid);
        wl_put_i32(&mut enter, fx);
        wl_put_i32(&mut enter, fy);
        for &(pid, ver) in &ptrs {
            self.send_event(pid, 0, &enter); // wl_pointer::enter
            self.send_pointer_frame(pid, ver);
        }
        self.pointer_entered_surface = Some(wl_sid);
        self.last_pointer_fixed = (fx, fy);
        self.axis_accum_120 = [0, 0];
    }

    fn send_keyboard_enter_to(&mut self, kid: u32, wl_sid: u32) {
        let serial = self.next_serial();
        let mut args = Vec::new();
        wl_put_u32(&mut args, serial);
        wl_put_u32(&mut args, wl_sid);
        wl_put_array(&mut args, &[]);
        self.send_event(kid, 1, &args); // wl_keyboard::enter
        let mser = self.next_serial();
        let mut mods = Vec::new();
        wl_put_u32(&mut mods, mser);
        wl_put_u32(&mut mods, self.last_xkb_mods);
        wl_put_u32(&mut mods, 0);
        wl_put_u32(&mut mods, 0);
        wl_put_u32(&mut mods, 0);
        self.send_event(kid, 4, &mods); // wl_keyboard::modifiers
    }

    fn ensure_keyboard_entered(&mut self, wl_sid: u32) {
        if self.keyboards.is_empty() {
            return;
        }
        if self.keyboard_entered_surface == Some(wl_sid) {
            return;
        }
        let kbds = self.keyboards.clone();
        if let Some(old_sid) = self.keyboard_entered_surface.take() {
            if self.surfaces.contains_key(&old_sid) {
                let serial = self.next_serial();
                let mut leave = Vec::new();
                wl_put_u32(&mut leave, serial);
                wl_put_u32(&mut leave, old_sid);
                for &(kid, _) in &kbds {
                    self.send_event(kid, 2, &leave); // wl_keyboard::leave
                }
            }
        }
        for &(kid, _) in &kbds {
            self.send_keyboard_enter_to(kid, wl_sid);
        }
        if let Some(s) = self.surfaces.get_mut(&wl_sid) {
            s.keyboard_entered = true;
        }
        self.keyboard_entered_surface = Some(wl_sid);
    }

    fn supported_dmabuf_caps(&self) -> FormatCaps {
        const FORMATS: [u32; 10] = [
            fourcc::ARGB8888,
            fourcc::XRGB8888,
            fourcc::ABGR8888,
            fourcc::XBGR8888,
            fourcc::ABGR2101010,
            fourcc::XBGR2101010,
            fourcc::ARGB2101010,
            fourcc::XRGB2101010,
            fourcc::ABGR16161616F,
            fourcc::XBGR16161616F,
        ];
        let mut supported = Vec::with_capacity(self.dmabuf_modifiers.len() * FORMATS.len() + 10);
        for fmt in FORMATS {
            for &m in &self.dmabuf_modifiers {
                supported.push(FormatModifierPair {
                    fourcc: fmt,
                    modifier: m,
                });
            }
        }
        FormatCaps {
            supported,
            allow_protected_heap: false,
            max_width: 4096,
            max_height: 4096,
        }
    }

    /// Emits `zwp_linux_dmabuf_feedback_v1` events (`main_device`, `format_table` memfd,
    /// scanout + regular tranches, and `done`) so Mesa EGL/Vulkan and Xwayland Glamor enable GPU rendering.
    /// Lists 8-bit formats first so SDR apps retain 8-bit defaults while HDR apps can negotiate 10-bit/FP16.
    fn send_dmabuf_feedback(&self, feedback_id: u32) {
        const FORMATS: [u32; 10] = [
            fourcc::ARGB8888,
            fourcc::XRGB8888,
            fourcc::ABGR8888,
            fourcc::XBGR8888,
            fourcc::ABGR2101010,
            fourcc::XBGR2101010,
            fourcc::ARGB2101010,
            fourcc::XRGB2101010,
            fourcc::ABGR16161616F,
            fourcc::XBGR16161616F,
        ];
        let mut entries: Vec<(u32, u64)> =
            Vec::with_capacity(self.dmabuf_modifiers.len() * FORMATS.len() + FORMATS.len());
        for fmt in FORMATS {
            for &m in &self.dmabuf_modifiers {
                entries.push((fmt, m));
            }
            entries.push((fmt, modifier::INVALID));
        }

        let mut table_bytes = Vec::with_capacity(entries.len() * 16);
        for &(fmt, m) in &entries {
            table_bytes.extend_from_slice(&fmt.to_le_bytes());
            table_bytes.extend_from_slice(&0u32.to_le_bytes());
            table_bytes.extend_from_slice(&m.to_le_bytes());
        }

        let dev_bytes = self.dmabuf_main_device.to_ne_bytes();
        // opcode 2: main_device(device: array)
        let mut main_dev = Vec::new();
        wl_put_array(&mut main_dev, &dev_bytes);
        self.send_event(feedback_id, 2, &main_dev);

        // opcode 1: format_table(fd: fd, size: uint)
        if let Ok(shm) = ShmMemfd::create(table_bytes.len().max(16)) {
            if let Ok(mut map) = shm.map_mut() {
                map.as_mut_slice()[..table_bytes.len()].copy_from_slice(&table_bytes);
            }
            let mut ft = Vec::new();
            wl_put_u32(&mut ft, table_bytes.len() as u32);
            self.send_event_with_fd(feedback_id, 1, &ft, shm.as_fd());
        }

        let mut indices = Vec::with_capacity(entries.len() * 2);
        for idx in 0..entries.len() {
            indices.extend_from_slice(&(idx as u16).to_le_bytes());
        }

        // Emit scanout tranche (flags=1) followed by normal GPU tranche (flags=0).
        for flags in [1u32, 0u32] {
            let mut td = Vec::new();
            wl_put_array(&mut td, &dev_bytes);
            self.send_event(feedback_id, 4, &td); // tranche_target_device

            let mut tf = Vec::new();
            wl_put_u32(&mut tf, flags);
            self.send_event(feedback_id, 6, &tf); // tranche_flags

            let mut fmts = Vec::new();
            wl_put_array(&mut fmts, &indices);
            self.send_event(feedback_id, 5, &fmts); // tranche_formats

            self.send_event(feedback_id, 3, &[]); // tranche_done
        }

        // opcode 0: done()
        self.send_event(feedback_id, 0, &[]);
    }

    fn destroy_aether_surface(&mut self, wl_sid: u32) {
        if self.pointer_entered_surface == Some(wl_sid) {
            let ptrs = self.pointers.clone();
            let serial = self.next_serial();
            let mut leave = Vec::new();
            wl_put_u32(&mut leave, serial);
            wl_put_u32(&mut leave, wl_sid);
            for &(pid, ver) in &ptrs {
                self.send_event(pid, 1, &leave);
                self.send_pointer_frame(pid, ver);
            }
            self.pointer_entered_surface = None;
        }
        if self.keyboard_entered_surface == Some(wl_sid) {
            let kbds = self.keyboards.clone();
            let serial = self.next_serial();
            let mut leave = Vec::new();
            wl_put_u32(&mut leave, serial);
            wl_put_u32(&mut leave, wl_sid);
            for &(kid, _) in &kbds {
                self.send_event(kid, 2, &leave);
            }
            self.keyboard_entered_surface = None;
        }
        if let Some(s) = self.surfaces.get_mut(&wl_sid) {
            s.mapped = false;
            if let Some(h) = s.aether_handle.take() {
                let _ = self.aether_cc.destroy_surface(h);
            }
            if let Some(sid) = s.aether_surface_id.take() {
                self.aether_to_wl_surface.remove(&sid);
            }
        }
    }

    fn resolve_popup_geometry(&self, parent_wl: Option<u32>, pos_id: u32) -> (i32, i32, i32, i32) {
        let scale = self.output_scale().max(1) as i32;
        let parent_logical = parent_wl
            .and_then(|pid| self.surfaces.get(&pid))
            .and_then(|s| s.last_tile_size)
            .map(|(w, h)| ((w as i32) / scale, (h as i32) / scale))
            .unwrap_or(((self.output_width as i32) / scale, (self.output_height as i32) / scale));
        self.positioners
            .get(&pos_id)
            .copied()
            .unwrap_or_default()
            .resolve(parent_logical)
    }

    fn ensure_aether_surface(&mut self, wl_sid: u32) -> Option<Handle> {
        if let Some(h) = self.surfaces.get(&wl_sid).and_then(|s| s.aether_handle) {
            return Some(h);
        }
        let (parent_wl, is_popup) = {
            let s = self.surfaces.get(&wl_sid)?;
            (s.parent_wl_surface, s.xdg_popup_id.is_some())
        };
        if let Some(parent_id) = parent_wl {
            let parent_handle = self.ensure_aether_surface(parent_id)?;
            let z = if is_popup { 10 } else { 1 };
            if let Ok((h, sid)) =
                self.aether_cc
                    .create_subsurface(self.aether_surf_cap, parent_handle, z, false)
            {
                if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                    s.aether_handle = Some(h);
                    s.aether_surface_id = Some(sid);
                }
                self.aether_to_wl_surface.insert(sid, wl_sid);
                return Some(h);
            }
            return None;
        }
        let stratum = if self
            .surfaces
            .get(&wl_sid)
            .is_some_and(|s| s.x11_override_redirect || s.xdg_popup_id.is_some())
            && self.aether_max_stratum >= Stratum::Floating
        {
            Stratum::Floating
        } else {
            Stratum::Normal
        };
        if let Ok((h, sid)) = self.aether_cc.create_surface(self.aether_surf_cap, stratum) {
            let want_fs = if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                s.aether_handle = Some(h);
                s.aether_surface_id = Some(sid);
                s.fullscreen
            } else {
                false
            };
            self.aether_to_wl_surface.insert(sid, wl_sid);
            if want_fs {
                let _ = self.aether_cc.set_surface_fullscreen(h, true);
            }
            return Some(h);
        }
        None
    }

    fn output_scale(&self) -> u32 {
        self.session_scale.max(1)
    }

    fn send_toplevel_configure(&mut self, wl_sid: u32, size_override: Option<(u32, u32)>) {
        let Some((xdg_id, top_id, is_fs, is_act)) = self.surfaces.get(&wl_sid).and_then(|s| {
            Some((
                s.xdg_surface_id?,
                s.xdg_toplevel_id?,
                s.fullscreen,
                s.activated,
            ))
        }) else {
            return;
        };
        let scale = self.output_scale();
        let full_output = size_override == Some((self.output_width, self.output_height));
        let (init_w, init_h) = match size_override {
            Some((pw, ph)) => ((pw / scale).max(64) as i32, (ph / scale).max(64) as i32),
            None if scale == 1 && is_unscaled_client_comm(&self.client_comm) => (0, 0),
            None => {
                let lw = (self.output_width / scale).saturating_sub(16).min(1200).max(320) as i32;
                let lh = (self.output_height / scale).saturating_sub(40).min(800).max(200) as i32;
                (lw, lh)
            }
        };
        let mut top_args = Vec::new();
        wl_put_i32(&mut top_args, init_w);
        wl_put_i32(&mut top_args, init_h);
        // XDG_TOPLEVEL_STATE: FULLSCREEN=2, ACTIVATED=4, TILED_LEFT=5, TILED_RIGHT=6, TILED_TOP=7, TILED_BOTTOM=8
        let mut states = Vec::with_capacity(24);
        if is_fs || full_output {
            states.extend_from_slice(&2u32.to_le_bytes());
        } else {
            // Advertise tiled state from the initial configure so GTK3/Firefox omit CSD shadows.
            for st in [5u32, 6, 7, 8] {
                states.extend_from_slice(&st.to_le_bytes());
            }
        }
        if is_act {
            states.extend_from_slice(&4u32.to_le_bytes());
        }
        wl_put_array(&mut top_args, &states);
        self.send_event(top_id, 0, &top_args);

        let serial = self.next_serial();
        let mut cfg = Vec::new();
        wl_put_u32(&mut cfg, serial);
        self.send_event(xdg_id, 0, &cfg);

        if let Some(s) = self.surfaces.get_mut(&wl_sid) {
            s.initial_configure_sent = true;
            if let Some(sz) = size_override {
                s.last_tile_size = Some(sz);
            }
        }
    }

    fn is_wl_surface_focused(&mut self, wl_sid: u32) -> bool {
        let Some(h) = self.surfaces.get(&wl_sid).and_then(|s| s.aether_handle) else {
            return false;
        };
        self.aether_cc
            .get_surface_layout(h)
            .map(|(_, focused)| focused)
            .unwrap_or(false)
    }

    fn maybe_send_enter_events(&mut self, wl_sid: u32, check_keyboard_focus: bool) {
        if !self.outputs.is_empty() {
            let need_out = self
                .surfaces
                .get(&wl_sid)
                .is_some_and(|s| !s.entered_output && !s.is_cursor);
            if need_out {
                let outs = self.outputs.clone();
                for out_id in outs {
                    let mut args = Vec::new();
                    wl_put_u32(&mut args, out_id);
                    self.send_event(wl_sid, 0, &args); // wl_surface::enter(output)
                }
                if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                    s.entered_output = true;
                }
            }
        }
        if !check_keyboard_focus {
            return;
        }
        let is_mapped_toplevel = self
            .surfaces
            .get(&wl_sid)
            .is_some_and(|s| s.mapped && s.is_managed_toplevel());
        if is_mapped_toplevel && self.is_wl_surface_focused(wl_sid) {
            self.ensure_keyboard_entered(wl_sid);
            if let Some(x11_win) = self.surfaces.get(&wl_sid).and_then(|s| s.x11_window_id) {
                self.xwm_out_cmds.push(XwmOutCmd::Focus(x11_win));
            }
        }
    }

    fn push_inline_selection_offer(&mut self, kind: SelectionKind, mime: &str, data: Vec<u8>) {
        let (dev_id, sel_opcode, offer_obj) = match kind {
            SelectionKind::Clipboard => (self.data_device_id, 5u16, WlObject::DataOffer),
            SelectionKind::Primary => (
                self.primary_device_id,
                1u16,
                WlObject::PrimarySelectionOffer,
            ),
        };
        let Some(dev_id) = dev_id else {
            return;
        };
        let offer_id = self.alloc_server_id();
        self.objects.insert(offer_id, offer_obj);
        match kind {
            SelectionKind::Clipboard => {
                self.data_offers
                    .insert(offer_id, DataOfferState::Inline { data });
            }
            SelectionKind::Primary => {
                self.primary_offers
                    .insert(offer_id, DataOfferState::Inline { data });
            }
        }
        let mut a1 = Vec::new();
        wl_put_u32(&mut a1, offer_id);
        self.send_event(dev_id, 0, &a1);

        let mut a2 = Vec::new();
        wl_put_str(&mut a2, mime);
        self.send_event(offer_id, 0, &a2);

        let mut a3 = Vec::new();
        wl_put_u32(&mut a3, offer_id);
        self.send_event(dev_id, sel_opcode, &a3);
    }

    fn push_clipboard_selection_offer(&mut self) {
        let Some(cr_h) = self.aether_clip_read else {
            return;
        };
        if let Ok(Some((mime, data))) = self.aether_cc.get_clipboard(cr_h) {
            self.last_native_clip = Some((mime.clone(), data.clone()));
            self.push_inline_selection_offer(SelectionKind::Clipboard, &mime, data);
        }
    }

    fn push_wayland_selection_offer(&mut self, kind: SelectionKind, sel: Option<&ActiveSelection>) {
        let (dev_id, sel_opcode, offer_obj) = match kind {
            SelectionKind::Clipboard => (self.data_device_id, 5u16, WlObject::DataOffer),
            SelectionKind::Primary => (
                self.primary_device_id,
                1u16,
                WlObject::PrimarySelectionOffer,
            ),
        };
        let Some(dev_id) = dev_id else {
            return;
        };
        let Some(sel) = sel else {
            let mut a = Vec::new();
            wl_put_u32(&mut a, 0);
            self.send_event(dev_id, sel_opcode, &a);
            return;
        };
        let offer_id = self.alloc_server_id();
        self.objects.insert(offer_id, offer_obj);
        let backing = DataOfferState::WaylandSource {
            owner_session_id: sel.owner_session_id,
            source_id: sel.source_id,
            kind,
        };
        match kind {
            SelectionKind::Clipboard => {
                self.data_offers.insert(offer_id, backing);
            }
            SelectionKind::Primary => {
                self.primary_offers.insert(offer_id, backing);
            }
        }
        // data_offer(offer_id) -> opcode 0 on both wl_data_device and zwp_primary_selection_device_v1
        let mut a1 = Vec::new();
        wl_put_u32(&mut a1, offer_id);
        self.send_event(dev_id, 0, &a1);

        // offer(mime) -> opcode 0 on both wl_data_offer and zwp_primary_selection_offer_v1
        for mime in &sel.mimes {
            let mut a2 = Vec::new();
            wl_put_str(&mut a2, mime);
            self.send_event(offer_id, 0, &a2);
        }

        // selection(offer_id)
        let mut a3 = Vec::new();
        wl_put_u32(&mut a3, offer_id);
        self.send_event(dev_id, sel_opcode, &a3);
    }

    fn poll_aether_feedback_and_input(&mut self) {
        let mut to_release = Vec::new();
        for surf in self.surfaces.values_mut() {
            surf.inflight_releases.retain(|(buf_id, fence)| {
                if fence.is_signaled().unwrap_or(false) {
                    to_release.push(*buf_id);
                    false
                } else {
                    true
                }
            });
        }
        for buf_id in to_release {
            if self.objects.contains_key(&buf_id) {
                self.send_event(buf_id, 0, &[]); // wl_buffer::release
            }
        }

        // Fire wl_surface::frame callbacks on compositor latch (presentation feedback) so
        // swapchain clients keep rendering smoothly even while direct KMS scanout holds release_fence.
        let cb_surfaces: Vec<(u32, Handle)> = self
            .surfaces
            .iter()
            .filter_map(|(&wl_sid, s)| {
                if s.inflight_frame_cbs.is_empty() {
                    None
                } else {
                    s.aether_handle.map(|h| (wl_sid, h))
                }
            })
            .collect();
        let mut ready_frame_cbs = Vec::new();
        for (wl_sid, handle) in cb_surfaces {
            let mut latched = false;
            while let Ok(Some(_)) = self.aether_cc.poll_feedback(handle) {
                latched = true;
            }
            if latched {
                if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                    ready_frame_cbs.extend(s.inflight_frame_cbs.drain(..));
                }
            }
        }
        if !ready_frame_cbs.is_empty() {
            let ts = self.time_ms();
            for cb_id in ready_frame_cbs {
                let mut args = Vec::new();
                wl_put_u32(&mut args, ts);
                self.send_event(cb_id, 0, &args); // wl_callback::done
                self.send_delete_id(cb_id);
            }
        }

        // Propagate compositor tiling resizes, focus transitions, HDR mode toggles, and WM close requests.
        // Poll faster while a newly mapped toplevel is waiting for its first WM tile rect.
        let has_unplaced_toplevel = self.surfaces.values().any(|s| {
            s.is_managed_toplevel() && s.aether_handle.is_some() && s.last_tile_size.is_none()
        });
        let layout_poll_interval = if has_unplaced_toplevel {
            std::time::Duration::from_millis(15)
        } else {
            std::time::Duration::from_millis(80)
        };
        if self.last_layout_poll.elapsed() >= layout_poll_interval {
            self.last_layout_poll = Instant::now();
            if let Ok((hdr_on, hdr_nits)) = self.aether_cc.get_hdr_state() {
                if hdr_on != self.hdr_preferred || (hdr_on && hdr_nits != self.hdr_max_nits) {
                    self.hdr_preferred = hdr_on;
                    self.hdr_max_nits = hdr_nits.clamp(400, 10_000);
                    let outs = self.color_outputs.clone();
                    for oid in outs {
                        // wp_color_management_output_v1::image_description_changed()
                        self.send_event(oid, 0, &[]);
                    }
                    let fbs = self.color_feedbacks.clone();
                    for fid in fbs {
                        let ident = self.next_color_desc_identity;
                        self.next_color_desc_identity =
                            self.next_color_desc_identity.wrapping_add(1).max(1);
                        let mut a = Vec::new();
                        wl_put_u32(&mut a, ident);
                        // wp_color_management_surface_feedback_v1::preferred_changed(identity)
                        self.send_event(fid, 0, &a);
                    }
                }
            }
            if self.last_clip_poll.elapsed() >= std::time::Duration::from_millis(250) {
                self.last_clip_poll = Instant::now();
                if let Some(cr_h) = self.aether_clip_read {
                    if self.data_device_id.is_some() || self.primary_device_id.is_some() {
                        if let Ok(Some((mime, data))) = self.aether_cc.get_clipboard(cr_h) {
                            if !data.starts_with(b"wl-selection:")
                                && self.last_native_clip.as_ref()
                                    != Some(&(mime.clone(), data.clone()))
                            {
                                self.last_native_clip = Some((mime.clone(), data.clone()));
                                self.push_inline_selection_offer(
                                    SelectionKind::Clipboard,
                                    &mime,
                                    data.clone(),
                                );
                                self.push_inline_selection_offer(
                                    SelectionKind::Primary,
                                    &mime,
                                    data,
                                );
                            }
                        }
                    }
                }
            }
            let toplevel_checks: Vec<(
                u32,
                Handle,
                Option<(u32, u32)>,
                Option<Rect>,
                Option<u32>,
                Option<u32>,
                bool,
                bool,
            )> = self
                .surfaces
                .iter()
                .filter_map(|(&wl_sid, s)| {
                    if !s.is_managed_toplevel() {
                        return None;
                    }
                    let h = s.aether_handle?;
                    Some((
                        wl_sid,
                        h,
                        s.last_tile_size,
                        s.last_tile_rect,
                        s.xdg_toplevel_id,
                        s.x11_window_id,
                        s.close_sent,
                        s.mapped,
                    ))
                })
                .collect();
            for (wl_sid, handle, last_sz, last_rect, top_id_opt, x11_win_opt, close_sent, mapped) in
                toplevel_checks
            {
                match self.aether_cc.get_surface_layout(handle) {
                    Ok((rect_opt, is_focused)) => {
                        let mut need_cfg = false;
                        let mut cfg_sz = last_sz;
                        if let Some(rect) = rect_opt {
                            let cur = (rect.width, rect.height);
                            if top_id_opt.is_some()
                                && last_sz != Some(cur)
                                && rect.width >= 32
                                && rect.height >= 32
                            {
                                need_cfg = true;
                                cfg_sz = Some(cur);
                            }
                            if let Some(x11_win) = x11_win_opt {
                                if last_rect != Some(rect)
                                    && rect.width >= 32
                                    && rect.height >= 32
                                {
                                    if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                                        s.last_tile_size = Some(cur);
                                        s.last_tile_rect = Some(rect);
                                    }
                                    self.xwm_out_cmds
                                        .push(XwmOutCmd::ConfigureTiled(x11_win, rect));
                                }
                            }
                        }
                        if mapped && top_id_opt.is_some() {
                            if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                                if s.activated != is_focused {
                                    s.activated = is_focused;
                                    need_cfg = true;
                                }
                            }
                        }
                        if need_cfg && top_id_opt.is_some() {
                            self.send_toplevel_configure(wl_sid, cfg_sz);
                        }
                        if mapped && is_focused && self.keyboard_entered_surface != Some(wl_sid) {
                            self.ensure_keyboard_entered(wl_sid);
                            if let Some(x11_win) = x11_win_opt {
                                self.xwm_out_cmds.push(XwmOutCmd::Focus(x11_win));
                            }
                        } else if !is_focused && self.keyboard_entered_surface == Some(wl_sid) {
                            let kbds = self.keyboards.clone();
                            let serial = self.next_serial();
                            let mut leave = Vec::new();
                            wl_put_u32(&mut leave, serial);
                            wl_put_u32(&mut leave, wl_sid);
                            for &(kid, _) in &kbds {
                                self.send_event(kid, 2, &leave); // wl_keyboard::leave
                            }
                            self.keyboard_entered_surface = None;
                        }
                    }
                    Err(aether_client::ClientError::Denied {
                        code: aether_wire::ErrorCode::NotFound,
                        ..
                    }) if !close_sent => {
                        if let Some(tid) = top_id_opt {
                            self.send_event(tid, 1, &[]); // xdg_toplevel::close
                        }
                        if let Some(x11_win) = x11_win_opt {
                            self.xwm_out_cmds.push(XwmOutCmd::Close(x11_win));
                        }
                        if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                            s.close_sent = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        let now_ms = self.time_ms();
        for _ in 0..256 {
            let Ok(Some(deliv)) = self.aether_cc.poll_input() else {
                break;
            };
            match deliv.event {
                InputEvent::PointerMove { x, y } => {
                    if !self.pointers.is_empty() {
                        if let Some((wl_sid, fx, fy)) =
                            self.resolve_pointer_target(deliv.target_surface_id, x, y)
                        {
                            self.ensure_pointer_entered_fixed(wl_sid, fx, fy);
                            self.last_pointer_fixed = (fx, fy);
                            let mut args = Vec::new();
                            wl_put_u32(&mut args, now_ms);
                            wl_put_i32(&mut args, fx);
                            wl_put_i32(&mut args, fy);
                            let ptrs = self.pointers.clone();
                            for &(pid, ver) in &ptrs {
                                self.send_event(pid, 2, &args);
                                self.send_pointer_frame(pid, ver);
                            }
                        }
                    }
                }
                InputEvent::PointerButton { button, pressed } => {
                    if !self.pointers.is_empty() {
                        if let Some((wl_sid, _, _)) =
                            self.resolve_pointer_target(deliv.target_surface_id, 0, 0)
                        {
                            let (fx, fy) = self.last_pointer_fixed;
                            self.ensure_pointer_entered_fixed(wl_sid, fx, fy);
                            let serial = self.next_serial();
                            let mut args = Vec::new();
                            wl_put_u32(&mut args, serial);
                            wl_put_u32(&mut args, now_ms);
                            wl_put_u32(&mut args, button);
                            wl_put_u32(&mut args, u32::from(pressed));
                            let ptrs = self.pointers.clone();
                            for &(pid, ver) in &ptrs {
                                self.send_event(pid, 3, &args);
                                self.send_pointer_frame(pid, ver);
                            }
                        }
                    }
                }
                InputEvent::PointerAxis {
                    vertical,
                    horizontal,
                } => {
                    if !self.pointers.is_empty() && (vertical != 0 || horizontal != 0) {
                        if let Some((wl_sid, _, _)) =
                            self.resolve_pointer_target(deliv.target_surface_id, 0, 0)
                        {
                            let (fx, fy) = self.last_pointer_fixed;
                            self.ensure_pointer_entered_fixed(wl_sid, fx, fy);
                            let mut legacy_steps = [0i32; 2];
                            let has_legacy_discrete =
                                self.pointers.iter().any(|&(_, ver)| (5..8).contains(&ver));
                            if has_legacy_discrete {
                                for (idx, delta_120) in [vertical, horizontal].into_iter().enumerate() {
                                    if delta_120 == 0 {
                                        continue;
                                    }
                                    // Reset fractional remainder when scroll direction reverses.
                                    if self.axis_accum_120[idx] != 0
                                        && self.axis_accum_120[idx].signum() != delta_120.signum()
                                    {
                                        self.axis_accum_120[idx] = 0;
                                    }
                                    self.axis_accum_120[idx] =
                                        self.axis_accum_120[idx].saturating_add(delta_120);
                                    let steps = self.axis_accum_120[idx] / 120;
                                    self.axis_accum_120[idx] %= 120;
                                    legacy_steps[idx] = steps;
                                }
                            }
                            let ptrs = self.pointers.clone();
                            for &(pid, ver) in &ptrs {
                                if ver >= 5 {
                                    let mut src = Vec::new();
                                    wl_put_u32(&mut src, 0); // WL_POINTER_AXIS_SOURCE_WHEEL
                                    self.send_event(pid, 6, &src);
                                }
                                for (axis_id, delta_120) in [(0u32, vertical), (1u32, horizontal)] {
                                    if delta_120 == 0 {
                                        continue;
                                    }
                                    if ver >= 8 {
                                        let mut v120 = Vec::new();
                                        wl_put_u32(&mut v120, axis_id);
                                        wl_put_i32(&mut v120, delta_120);
                                        self.send_event(pid, 9, &v120); // wl_pointer::axis_value120
                                    } else if ver >= 5 {
                                        let steps = legacy_steps[axis_id as usize];
                                        if steps != 0 {
                                            let mut disc = Vec::new();
                                            wl_put_u32(&mut disc, axis_id);
                                            wl_put_i32(&mut disc, steps);
                                            self.send_event(pid, 8, &disc); // wl_pointer::axis_discrete
                                        }
                                    }
                                    // 120 units = 15.0 logical pixels -> 15 * 256 / 120 = 32 fixed units per 1/120 notch.
                                    let fixed_val = delta_120.saturating_mul(32);
                                    let mut ax = Vec::new();
                                    wl_put_u32(&mut ax, now_ms);
                                    wl_put_u32(&mut ax, axis_id);
                                    wl_put_i32(&mut ax, fixed_val);
                                    self.send_event(pid, 4, &ax); // wl_pointer::axis
                                }
                                self.send_pointer_frame(pid, ver);
                            }
                        }
                    }
                }
                InputEvent::Key {
                    keycode,
                    modifiers,
                    pressed,
                } => {
                    if self.keyboards.is_empty() {
                        if pressed {
                            eprintln!(
                                "aether-wayland-bridge: drop key={} for comm={} (no wl_keyboard bound)",
                                keycode, self.client_comm
                            );
                        }
                    } else if let Some(wl_sid) =
                        self.resolve_toplevel_wl_surface(deliv.target_surface_id)
                    {
                        if pressed || self.keyboard_entered_surface.is_none() {
                            if self.keyboard_entered_surface != Some(wl_sid) {
                                self.ensure_keyboard_entered(wl_sid);
                                if let Some(x11_win) =
                                    self.surfaces.get(&wl_sid).and_then(|s| s.x11_window_id)
                                {
                                    self.xwm_out_cmds.push(XwmOutCmd::Focus(x11_win));
                                }
                            }
                        }
                        if !pressed && self.keyboard_entered_surface != Some(wl_sid) {
                            // Surface already received wl_keyboard::leave which released its keys.
                            continue;
                        }
                        let kbds = self.keyboards.clone();
                        let serial = self.next_serial();
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, serial);
                        wl_put_u32(&mut args, now_ms);
                        wl_put_u32(&mut args, keycode);
                        wl_put_u32(&mut args, u32::from(pressed));
                        for &(kid, _) in &kbds {
                            self.send_event(kid, 3, &args);
                        }
                        // Translate Aether modifier bits -> XKB mask (Shift=1, Ctrl=4, Mod1=8, Mod4=64, Mod5/AltGr=128).
                        let altgr_bit = if self.altgr_is_mod5 { 128 } else { 8 };
                        let xkb_mods = (if (modifiers & 1) != 0 { 1 } else { 0 })
                            | (if (modifiers & 2) != 0 { 4 } else { 0 })
                            | (if (modifiers & 4) != 0 { 8 } else { 0 })
                            | (if (modifiers & 8) != 0 { 64 } else { 0 })
                            | (if (modifiers & 16) != 0 { altgr_bit } else { 0 });
                        if xkb_mods != self.last_xkb_mods {
                            self.last_xkb_mods = xkb_mods;
                            let mser = self.next_serial();
                            let mut m = Vec::new();
                            wl_put_u32(&mut m, mser);
                            wl_put_u32(&mut m, xkb_mods);
                            wl_put_u32(&mut m, 0);
                            wl_put_u32(&mut m, 0);
                            wl_put_u32(&mut m, 0);
                            for &(kid, _) in &kbds {
                                self.send_event(kid, 4, &m);
                            }
                        }
                    }
                }
            }
        }
    }

    fn poll_wayland(
        &mut self,
        active_clip: Option<&ActiveSelection>,
        active_prim: Option<&ActiveSelection>,
    ) -> bool {
        let mut tmp = [0u8; 4096];
        let mut fds = Vec::new();
        loop {
            match self.stream.recv_bytes(&mut tmp, &mut fds) {
                Ok(0) => return false,
                Ok(n) => {
                    self.rx_buf.extend_from_slice(&tmp[..n]);
                    self.rx_fds.extend(fds.drain(..));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return false,
            }
        }

        while self.rx_buf.len() >= 8 {
            let obj_id = u32::from_le_bytes(self.rx_buf[0..4].try_into().unwrap());
            let word1 = u32::from_le_bytes(self.rx_buf[4..8].try_into().unwrap());
            let opcode = (word1 & 0xFFFF) as u16;
            let size = (word1 >> 16) as usize;
            if size < 8 || size > 65536 {
                return false;
            }
            if self.rx_buf.len() < size {
                break;
            }
            let payload: Vec<u8> = self.rx_buf[8..size].to_vec();
            self.rx_buf.drain(..size);
            self.dispatch_request(obj_id, opcode, &payload, active_clip, active_prim);
        }
        true
    }

    fn dispatch_request(
        &mut self,
        obj_id: u32,
        opcode: u16,
        payload: &[u8],
        active_clip: Option<&ActiveSelection>,
        active_prim: Option<&ActiveSelection>,
    ) {
        let Some(&obj) = self.objects.get(&obj_id) else {
            return;
        };
        let mut off = 0usize;
        match (obj, opcode) {
            // wl_display::sync(callback: new_id)
            (WlObject::Display, 0) => {
                if let Some(cb_id) = wl_get_u32(payload, &mut off) {
                    let mut args = Vec::new();
                    wl_put_u32(&mut args, self.next_serial());
                    self.send_event(cb_id, 0, &args);
                    let mut del = Vec::new();
                    wl_put_u32(&mut del, cb_id);
                    self.send_event(WL_DISPLAY_ID, 1, &del);
                }
            }
            // wl_display::get_registry(registry: new_id)
            (WlObject::Display, 1) => {
                if let Some(reg_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(reg_id, WlObject::Registry);
                    for (name, iface, ver) in [
                        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32),
                        (GLOBAL_WL_SUBCOMPOSITOR, "wl_subcompositor", 1u32),
                        (GLOBAL_WL_SHM, "wl_shm", 1u32),
                        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2u32),
                        (GLOBAL_WL_SEAT, "wl_seat", 8u32),
                        (GLOBAL_WL_OUTPUT, "wl_output", 4u32),
                        (
                            GLOBAL_ZXDG_DECORATION_MANAGER,
                            "zxdg_decoration_manager_v1",
                            1u32,
                        ),
                        (GLOBAL_ZWP_LINUX_DMABUF, "zwp_linux_dmabuf_v1", 4u32),
                        (GLOBAL_WL_DATA_DEVICE_MANAGER, "wl_data_device_manager", 3u32),
                        (GLOBAL_WP_VIEWPORTER, "wp_viewporter", 1u32),
                        (GLOBAL_ZXDG_OUTPUT_MANAGER, "zxdg_output_manager_v1", 3u32),
                        (GLOBAL_XWAYLAND_SHELL, "xwayland_shell_v1", 1u32),
                        (
                            GLOBAL_WP_FRACTIONAL_SCALE_MANAGER,
                            "wp_fractional_scale_manager_v1",
                            1u32,
                        ),
                        (
                            GLOBAL_WP_CURSOR_SHAPE_MANAGER,
                            "wp_cursor_shape_manager_v1",
                            1u32,
                        ),
                        (GLOBAL_XDG_ACTIVATION, "xdg_activation_v1", 1u32),
                        (
                            GLOBAL_ZWP_PRIMARY_SELECTION_MANAGER,
                            "zwp_primary_selection_device_manager_v1",
                            1u32,
                        ),
                        (
                            GLOBAL_XDG_TOPLEVEL_ICON_MANAGER,
                            "xdg_toplevel_icon_manager_v1",
                            1u32,
                        ),
                        (GLOBAL_WP_COLOR_MANAGER, "wp_color_manager_v1", 1u32),
                    ] {
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, name);
                        wl_put_str(&mut args, iface);
                        wl_put_u32(&mut args, ver);
                        self.send_event(reg_id, 0, &args);
                    }
                }
            }
            // wl_registry::bind(name, interface, version, new_id)
            (WlObject::Registry, 0) => {
                let Some(name) = wl_get_u32(payload, &mut off) else { return };
                let Some(_iface) = wl_get_str(payload, &mut off) else { return };
                let Some(ver) = wl_get_u32(payload, &mut off) else { return };
                let Some(new_id) = wl_get_u32(payload, &mut off) else { return };
                match name {
                    GLOBAL_WL_COMPOSITOR => {
                        self.objects.insert(new_id, WlObject::Compositor);
                    }
                    GLOBAL_WL_SUBCOMPOSITOR => {
                        self.objects.insert(new_id, WlObject::Subcompositor);
                    }
                    GLOBAL_WL_SHM => {
                        self.objects.insert(new_id, WlObject::Shm);
                        for fmt in [WL_SHM_FORMAT_ARGB8888, WL_SHM_FORMAT_XRGB8888] {
                            let mut args = Vec::new();
                            wl_put_u32(&mut args, fmt);
                            self.send_event(new_id, 0, &args);
                        }
                    }
                    GLOBAL_XDG_WM_BASE => {
                        self.objects.insert(new_id, WlObject::XdgWmBase);
                    }
                    GLOBAL_WL_SEAT => {
                        let sver = ver.clamp(1, 8);
                        self.objects.insert(new_id, WlObject::Seat { version: sver });
                        // Emit wl_seat::name before capabilities so sctk SeatHandler sees seat name
                        // when new_capability triggers get_keyboard/get_pointer.
                        if sver >= 2 {
                            let mut sname = Vec::new();
                            wl_put_str(&mut sname, "aether-seat0");
                            self.send_event(new_id, 1, &sname);
                        }
                        let mut caps = Vec::new();
                        wl_put_u32(&mut caps, 1 | 2);
                        self.send_event(new_id, 0, &caps);
                    }
                    GLOBAL_WL_OUTPUT => {
                        self.objects.insert(new_id, WlObject::Output);
                        self.outputs.push(new_id);
                        let out_ver = ver.clamp(1, 4);
                        let mut g = Vec::new();
                        wl_put_i32(&mut g, 0);
                        wl_put_i32(&mut g, 0);
                        wl_put_i32(&mut g, self.output_mm_width as i32);
                        wl_put_i32(&mut g, self.output_mm_height as i32);
                        wl_put_i32(&mut g, 0);
                        wl_put_str(&mut g, "Aether");
                        wl_put_str(&mut g, "Aether-Display");
                        wl_put_i32(&mut g, 0);
                        self.send_event(new_id, 0, &g);

                        let mut m = Vec::new();
                        wl_put_u32(&mut m, 3);
                        wl_put_i32(&mut m, self.output_width as i32);
                        wl_put_i32(&mut m, self.output_height as i32);
                        wl_put_i32(&mut m, self.output_refresh_mhz as i32);
                        self.send_event(new_id, 1, &m);

                        if out_ver >= 2 {
                            let mut sc = Vec::new();
                            wl_put_i32(&mut sc, self.output_scale() as i32);
                            self.send_event(new_id, 3, &sc);
                        }
                        if out_ver >= 4 {
                            let mut nm = Vec::new();
                            wl_put_str(&mut nm, "AETHER-1");
                            self.send_event(new_id, 4, &nm);
                            let mut desc = Vec::new();
                            wl_put_str(&mut desc, "Aether Display Output");
                            self.send_event(new_id, 5, &desc);
                        }
                        if out_ver >= 2 {
                            self.send_event(new_id, 2, &[]);
                        }
                    }
                    GLOBAL_ZXDG_DECORATION_MANAGER => {
                        self.objects.insert(new_id, WlObject::DecorationManager);
                    }
                    GLOBAL_ZWP_LINUX_DMABUF => {
                        self.objects.insert(new_id, WlObject::LinuxDmabuf);
                        let dma_ver = ver.clamp(1, 4);
                        // Per linux-dmabuf-v1 spec, legacy format/modifier events are only emitted
                        // for v1..v3; v4 clients query format_table via get_default_feedback.
                        if dma_ver <= 3 {
                            let caps = self.supported_dmabuf_caps();
                            for pair in caps.supported {
                                let mut f = Vec::new();
                                wl_put_u32(&mut f, pair.fourcc);
                                self.send_event(new_id, 0, &f);
                                if dma_ver >= 3 {
                                    let mut m = Vec::new();
                                    wl_put_u32(&mut m, pair.fourcc);
                                    wl_put_u32(&mut m, (pair.modifier >> 32) as u32);
                                    wl_put_u32(&mut m, pair.modifier as u32);
                                    self.send_event(new_id, 1, &m);
                                }
                            }
                        }
                    }
                    GLOBAL_WL_DATA_DEVICE_MANAGER => {
                        self.objects.insert(new_id, WlObject::DataDeviceManager);
                    }
                    GLOBAL_WP_VIEWPORTER => {
                        self.objects.insert(new_id, WlObject::Viewporter);
                    }
                    GLOBAL_ZXDG_OUTPUT_MANAGER => {
                        self.objects.insert(
                            new_id,
                            WlObject::XdgOutputManager {
                                version: ver.clamp(1, 3),
                            },
                        );
                    }
                    GLOBAL_XWAYLAND_SHELL => {
                        self.objects.insert(new_id, WlObject::XwaylandShell);
                        self.has_xwayland_shell = true;
                    }
                    GLOBAL_WP_FRACTIONAL_SCALE_MANAGER => {
                        self.objects
                            .insert(new_id, WlObject::FractionalScaleManager);
                    }
                    GLOBAL_WP_CURSOR_SHAPE_MANAGER => {
                        self.objects.insert(new_id, WlObject::CursorShapeManager);
                    }
                    GLOBAL_XDG_ACTIVATION => {
                        self.objects.insert(new_id, WlObject::XdgActivation);
                    }
                    GLOBAL_ZWP_PRIMARY_SELECTION_MANAGER => {
                        self.objects
                            .insert(new_id, WlObject::PrimarySelectionManager);
                    }
                    GLOBAL_XDG_TOPLEVEL_ICON_MANAGER => {
                        self.objects.insert(new_id, WlObject::ToplevelIconManager);
                        // xdg_toplevel_icon_manager_v1::done() (opcode 1): required even with no icon_size preference.
                        self.send_event(new_id, 1, &[]);
                    }
                    GLOBAL_WP_COLOR_MANAGER => {
                        self.objects.insert(new_id, WlObject::ColorManager);
                        // opcode 0: supported_intent (0=perceptual, 1=relative)
                        for intent in [0u32, 1] {
                            let mut a = Vec::new();
                            wl_put_u32(&mut a, intent);
                            self.send_event(new_id, 0, &a);
                        }
                        // opcode 1: supported_feature
                        // 1=parametric, 2=set_primaries, 4=set_luminances,
                        // 5=set_mastering_display_primaries, 6=extended_target_volume, 7=windows_scrgb
                        for feat in [1u32, 2, 4, 5, 6, 7] {
                            let mut a = Vec::new();
                            wl_put_u32(&mut a, feat);
                            self.send_event(new_id, 1, &a);
                        }
                        // opcode 2: supported_tf_named (1=bt1886, 2=gamma22, 5=ext_linear, 9=srgb, 11=st2084_pq, 13=hlg)
                        for tf in [1u32, 2, 5, 9, 11, 13] {
                            let mut a = Vec::new();
                            wl_put_u32(&mut a, tf);
                            self.send_event(new_id, 2, &a);
                        }
                        // opcode 3: supported_primaries_named (1=srgb, 6=bt2020, 9=display_p3)
                        for prim in [1u32, 6, 9] {
                            let mut a = Vec::new();
                            wl_put_u32(&mut a, prim);
                            self.send_event(new_id, 3, &a);
                        }
                        // opcode 4: done()
                        self.send_event(new_id, 4, &[]);
                    }
                    _ => {}
                }
            }
            // wl_compositor::create_surface(id) — lazily bound to Aether on role assignment or commit.
            (WlObject::Compositor, 0) => {
                if let Some(wl_sid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(wl_sid, WlObject::Surface);
                    self.surfaces.insert(
                        wl_sid,
                        WlSurfaceState {
                            aether_handle: None,
                            aether_surface_id: None,
                            parent_wl_surface: None,
                            sub_pos_x: 0,
                            sub_pos_y: 0,
                            buffer_scale: 1,
                            viewport_src: None,
                            viewport_dst: None,
                            applied_scale_x_fp16: 65_536,
                            applied_scale_y_fp16: 65_536,
                            last_logged_geom: None,
                            input_region_empty: false,
                            is_cursor: false,
                            xdg_surface_id: None,
                            xdg_toplevel_id: None,
                            xdg_popup_id: None,
                            window_geom: None,
                            applied_crop_origin: (0, 0),
                            pending_xwayland_serial: None,
                            xwayland_serial: None,
                            x11_window_id: None,
                            x11_override_redirect: false,
                            x11_pos: (0, 0),
                            fullscreen: false,
                            activated: true,
                            initial_configure_sent: false,
                            mapped: false,
                            entered_output: false,
                            keyboard_entered: false,
                            last_tile_size: None,
                            last_tile_rect: None,
                            close_sent: false,
                            pending_buffer: None,
                            pending_buffer_changed: false,
                            pending_damage: None,
                            pending_frame_cbs: Vec::new(),
                            color_meta: ColorMeta::default(),
                            inflight_releases: Vec::new(),
                            inflight_frame_cbs: Vec::new(),
                        },
                    );
                }
            }
            // wl_compositor::create_region(id)
            (WlObject::Compositor, 1) => {
                if let Some(rid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(rid, WlObject::Region);
                    self.regions.insert(rid, RegionState::default());
                }
            }
            // wl_subcompositor::destroy()
            (WlObject::Subcompositor, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_subcompositor::get_subsurface(id, surface, parent)
            (WlObject::Subcompositor, 1) => {
                let Some(sub_id) = wl_get_u32(payload, &mut off) else { return };
                let Some(wl_sid) = wl_get_u32(payload, &mut off) else { return };
                let Some(parent_wl_sid) = wl_get_u32(payload, &mut off) else { return };
                self.objects
                    .insert(sub_id, WlObject::Subsurface { wl_surface_id: wl_sid });
                if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                    s.parent_wl_surface = Some(parent_wl_sid);
                }
                // Defer Aether surface creation until the subsurface commits a real buffer so
                // hidden parent dummy toplevels (e.g. Firefox GTK leader windows) are not tiled.
            }
            // wl_subsurface::destroy()
            (WlObject::Subsurface { wl_surface_id }, 0) => {
                self.destroy_aether_surface(wl_surface_id);
                if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                    s.parent_wl_surface = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_subsurface::set_position(x, y)
            (WlObject::Subsurface { wl_surface_id }, 1) => {
                if let (Some(x), Some(y)) =
                    (wl_get_i32(payload, &mut off), wl_get_i32(payload, &mut off))
                {
                    if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                        s.sub_pos_x = x;
                        s.sub_pos_y = y;
                    }
                }
            }
            // wl_shm::create_pool(id, size) + 1 fd
            (WlObject::Shm, 0) => {
                let Some(pool_id) = wl_get_u32(payload, &mut off) else { return };
                let Some(size) = wl_get_i32(payload, &mut off) else { return };
                if size <= 0 {
                    return;
                }
                if let Some(fd) = self.rx_fds.pop_front() {
                    if let Ok(shm) = ShmMemfd::from_owned_fd(fd, size as usize) {
                        self.objects.insert(pool_id, WlObject::ShmPool);
                        self.pools.insert(pool_id, ShmPoolState { shm: Rc::new(shm) });
                    }
                }
            }
            // wl_shm_pool::create_buffer(id, offset, width, height, stride, format)
            (WlObject::ShmPool, 0) => {
                let Some(buf_id) = wl_get_u32(payload, &mut off) else { return };
                let Some(offset) = wl_get_i32(payload, &mut off) else { return };
                let Some(width) = wl_get_i32(payload, &mut off) else { return };
                let Some(height) = wl_get_i32(payload, &mut off) else { return };
                let Some(stride) = wl_get_i32(payload, &mut off) else { return };
                let Some(format) = wl_get_u32(payload, &mut off) else { return };
                if offset < 0 || width <= 0 || height <= 0 || stride < width * 4 {
                    return;
                }
                let Some(pool_shm) = self.pools.get(&obj_id).map(|p| Rc::clone(&p.shm)) else {
                    return;
                };
                self.objects.insert(buf_id, WlObject::Buffer);
                self.buffers.insert(
                    buf_id,
                    BufferBacking::Shm {
                        shm: pool_shm,
                        offset: offset as usize,
                        width: width as u32,
                        height: height as u32,
                        stride: stride as u32,
                        format,
                    },
                );
            }
            // wl_shm_pool::destroy()
            (WlObject::ShmPool, 1) => {
                self.pools.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_shm_pool::resize(size)
            (WlObject::ShmPool, 2) => {
                if let Some(new_size) = wl_get_i32(payload, &mut off) {
                    if new_size > 0 {
                        if let Some(pool) = self.pools.get_mut(&obj_id) {
                            if let Ok(dup) = pool.shm.as_fd().try_clone_to_owned() {
                                if let Ok(resized) = ShmMemfd::from_owned_fd(dup, new_size as usize)
                                {
                                    pool.shm = Rc::new(resized);
                                }
                            }
                        }
                    }
                }
            }
            (WlObject::Buffer, 0) => {
                self.buffers.remove(&obj_id);
                self.objects.remove(&obj_id);
                for surf in self.surfaces.values_mut() {
                    surf.inflight_releases.retain(|(bid, _)| *bid != obj_id);
                    if surf.pending_buffer == Some(obj_id) {
                        surf.pending_buffer = None;
                    }
                }
                self.release_object_id(obj_id);
            }
            (WlObject::Region, 0) => {
                self.regions.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_region::add(x, y, width, height)
            (WlObject::Region, 1) => {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                ) {
                    if w > 0 && h > 0 {
                        if let Some(reg) = self.regions.get_mut(&obj_id) {
                            reg.rects.push(Rect {
                                x,
                                y,
                                width: w as u32,
                                height: h as u32,
                            });
                        }
                    }
                }
            }
            // wl_region::subtract(x, y, width, height)
            (WlObject::Region, 2) => {
                if let Some(reg) = self.regions.get_mut(&obj_id) {
                    reg.rects.clear();
                }
            }
            // wl_surface::destroy()
            (WlObject::Surface, 0) => {
                if self.pointer_entered_surface == Some(obj_id) {
                    let ptrs = self.pointers.clone();
                    let serial = self.next_serial();
                    let mut leave = Vec::new();
                    wl_put_u32(&mut leave, serial);
                    wl_put_u32(&mut leave, obj_id);
                    for &(pid, ver) in &ptrs {
                        self.send_event(pid, 1, &leave);
                        self.send_pointer_frame(pid, ver);
                    }
                    self.pointer_entered_surface = None;
                }
                if self.keyboard_entered_surface == Some(obj_id) {
                    let kbds = self.keyboards.clone();
                    let serial = self.next_serial();
                    let mut leave = Vec::new();
                    wl_put_u32(&mut leave, serial);
                    wl_put_u32(&mut leave, obj_id);
                    for &(kid, _) in &kbds {
                        self.send_event(kid, 2, &leave);
                    }
                    self.keyboard_entered_surface = None;
                }
                if let Some(surf) = self.surfaces.remove(&obj_id) {
                    if let Some(h) = surf.aether_handle {
                        let _ = self.aether_cc.destroy_surface(h);
                    }
                    if let Some(sid) = surf.aether_surface_id {
                        self.aether_to_wl_surface.remove(&sid);
                    }
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_surface::attach(buffer, x, y)
            (WlObject::Surface, 1) => {
                if let Some(buf_id) = wl_get_u32(payload, &mut off) {
                    if let Some(surf) = self.surfaces.get_mut(&obj_id) {
                        surf.pending_buffer = if buf_id == 0 { None } else { Some(buf_id) };
                        surf.pending_buffer_changed = true;
                    }
                }
            }
            // wl_surface::damage (surface-local) / damage_buffer (buffer-local)
            (WlObject::Surface, 2 | 9) => {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                ) {
                    if w > 0 && h > 0 {
                        let out_scale = self.output_scale().max(1);
                        if let Some(surf) = self.surfaces.get_mut(&obj_id) {
                            let scale = if opcode == 2 {
                                if surf.viewport_src.is_some() {
                                    // Surface-local damage with viewport crop cannot be mapped without buffer size;
                                    // use a large rect so commit clamps to full buffer cleanly.
                                    surf.pending_damage = Some(Rect {
                                        x: 0,
                                        y: 0,
                                        width: 65_535,
                                        height: 65_535,
                                    });
                                    return;
                                } else if surf.viewport_dst.is_some() {
                                    out_scale.max(surf.buffer_scale).max(1) as i32
                                } else {
                                    surf.buffer_scale.max(1) as i32
                                }
                            } else {
                                1
                            };
                            let r = Rect {
                                x: x.saturating_mul(scale),
                                y: y.saturating_mul(scale),
                                width: (w as u32).saturating_mul(scale as u32),
                                height: (h as u32).saturating_mul(scale as u32),
                            };
                            surf.pending_damage = Some(match surf.pending_damage {
                                None => r,
                                Some(prev) => {
                                    let x0 = prev.x.min(r.x);
                                    let y0 = prev.y.min(r.y);
                                    let x1 = prev
                                        .x
                                        .saturating_add(prev.width as i32)
                                        .max(r.x.saturating_add(r.width as i32));
                                    let y1 = prev
                                        .y
                                        .saturating_add(prev.height as i32)
                                        .max(r.y.saturating_add(r.height as i32));
                                    Rect {
                                        x: x0,
                                        y: y0,
                                        width: (x1 - x0).max(0) as u32,
                                        height: (y1 - y0).max(0) as u32,
                                    }
                                }
                            });
                        }
                    }
                }
            }
            // wl_surface::frame(callback)
            (WlObject::Surface, 3) => {
                if let Some(cb_id) = wl_get_u32(payload, &mut off) {
                    if let Some(surf) = self.surfaces.get_mut(&obj_id) {
                        surf.pending_frame_cbs.push(cb_id);
                    }
                }
            }
            // wl_surface::set_input_region(region)
            (WlObject::Surface, 5) => {
                if let Some(reg_id) = wl_get_u32(payload, &mut off) {
                    let is_empty = if reg_id == 0 {
                        false
                    } else {
                        self.regions
                            .get(&reg_id)
                            .is_some_and(|r| r.rects.is_empty())
                    };
                    if let Some(surf) = self.surfaces.get_mut(&obj_id) {
                        surf.input_region_empty = is_empty;
                    }
                }
            }
            // wl_surface::commit()
            (WlObject::Surface, 6) => {
                self.commit_wl_surface(obj_id);
            }
            // wl_surface::set_buffer_scale(scale)
            (WlObject::Surface, 8) => {
                if let Some(scale) = wl_get_i32(payload, &mut off) {
                    if scale >= 1 {
                        if let Some(surf) = self.surfaces.get_mut(&obj_id) {
                            surf.buffer_scale = scale as u32;
                        }
                    }
                }
            }
            // xdg_wm_base::destroy()
            (WlObject::XdgWmBase, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xdg_wm_base::create_positioner(id)
            (WlObject::XdgWmBase, 1) => {
                if let Some(pid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(pid, WlObject::XdgPositioner);
                    self.positioners.insert(pid, XdgPositionerState::default());
                }
            }
            // xdg_positioner::destroy()
            (WlObject::XdgPositioner, 0) => {
                self.positioners.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xdg_positioner::set_size(width, height)
            (WlObject::XdgPositioner, 1) => {
                if let (Some(w), Some(h)) =
                    (wl_get_i32(payload, &mut off), wl_get_i32(payload, &mut off))
                {
                    if let Some(p) = self.positioners.get_mut(&obj_id) {
                        p.width = w;
                        p.height = h;
                    }
                }
            }
            // xdg_positioner::set_anchor_rect(x, y, width, height)
            (WlObject::XdgPositioner, 2) => {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                ) {
                    if let Some(p) = self.positioners.get_mut(&obj_id) {
                        p.anchor_x = x;
                        p.anchor_y = y;
                        p.anchor_w = w;
                        p.anchor_h = h;
                    }
                }
            }
            // xdg_positioner::set_anchor(anchor)
            (WlObject::XdgPositioner, 3) => {
                if let Some(a) = wl_get_u32(payload, &mut off) {
                    if let Some(p) = self.positioners.get_mut(&obj_id) {
                        p.anchor = a;
                    }
                }
            }
            // xdg_positioner::set_gravity(gravity)
            (WlObject::XdgPositioner, 4) => {
                if let Some(g) = wl_get_u32(payload, &mut off) {
                    if let Some(p) = self.positioners.get_mut(&obj_id) {
                        p.gravity = g;
                    }
                }
            }
            // xdg_positioner::set_offset(x, y)
            (WlObject::XdgPositioner, 6) => {
                if let (Some(x), Some(y)) =
                    (wl_get_i32(payload, &mut off), wl_get_i32(payload, &mut off))
                {
                    if let Some(p) = self.positioners.get_mut(&obj_id) {
                        p.offset_x = x;
                        p.offset_y = y;
                    }
                }
            }
            // xdg_wm_base::get_xdg_surface(id, surface)
            (WlObject::XdgWmBase, 2) => {
                if let (Some(xdg_id), Some(wl_sid)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects
                        .insert(xdg_id, WlObject::XdgSurface { wl_surface_id: wl_sid });
                    if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                        s.xdg_surface_id = Some(xdg_id);
                    }
                }
            }
            // xdg_surface::destroy()
            (WlObject::XdgSurface { wl_surface_id }, 0) => {
                if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                    s.xdg_surface_id = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xdg_surface::get_toplevel(id)
            (WlObject::XdgSurface { wl_surface_id }, 1) => {
                if let Some(top_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(
                        top_id,
                        WlObject::XdgToplevel {
                            xdg_surface_id: obj_id,
                            wl_surface_id,
                        },
                    );
                    if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                        s.xdg_toplevel_id = Some(top_id);
                    }
                    // Defer Aether surface creation until first buffer commit so hidden/probe
                    // xdg_toplevels (such as GTK3/Firefox leader windows) are not tiled or focused.
                    self.send_toplevel_configure(wl_surface_id, None);
                }
            }
            // xdg_surface::get_popup(id, parent, positioner)
            (WlObject::XdgSurface { wl_surface_id }, 2) => {
                if let Some(popup_id) = wl_get_u32(payload, &mut off) {
                    let parent_xdg = wl_get_u32(payload, &mut off).unwrap_or(0);
                    let pos_id = wl_get_u32(payload, &mut off).unwrap_or(0);
                    let parent_wl = if parent_xdg != 0 {
                        match self.objects.get(&parent_xdg) {
                            Some(&WlObject::XdgSurface {
                                wl_surface_id: p_wl,
                            }) => Some(p_wl),
                            _ => None,
                        }
                    } else {
                        None
                    }
                    .or(self.keyboard_entered_surface)
                    .or_else(|| {
                        self.surfaces
                            .iter()
                            .find(|(id, s)| {
                                **id != wl_surface_id && s.mapped && s.is_managed_toplevel()
                            })
                            .map(|(&id, _)| id)
                    })
                    .filter(|&p| p != wl_surface_id);
                    let (px, py, pw, ph) = self.resolve_popup_geometry(parent_wl, pos_id);
                    self.objects.insert(
                        popup_id,
                        WlObject::XdgPopup {
                            xdg_surface_id: obj_id,
                            wl_surface_id,
                        },
                    );
                    if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                        s.xdg_popup_id = Some(popup_id);
                        s.parent_wl_surface = parent_wl;
                        s.sub_pos_x = px;
                        s.sub_pos_y = py;
                    }
                    let mut pcfg = Vec::new();
                    wl_put_i32(&mut pcfg, px);
                    wl_put_i32(&mut pcfg, py);
                    wl_put_i32(&mut pcfg, pw);
                    wl_put_i32(&mut pcfg, ph);
                    self.send_event(popup_id, 0, &pcfg); // xdg_popup::configure
                    let serial = self.next_serial();
                    let mut scfg = Vec::new();
                    wl_put_u32(&mut scfg, serial);
                    self.send_event(obj_id, 0, &scfg); // xdg_surface::configure
                }
            }
            // xdg_popup::destroy()
            (WlObject::XdgPopup { wl_surface_id, .. }, 0) => {
                self.destroy_aether_surface(wl_surface_id);
                if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                    s.xdg_popup_id = None;
                    s.parent_wl_surface = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xdg_popup::reposition(positioner, token)
            (
                WlObject::XdgPopup {
                    xdg_surface_id,
                    wl_surface_id,
                },
                2,
            ) => {
                if let (Some(pos_id), Some(token)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    let parent_wl = self
                        .surfaces
                        .get(&wl_surface_id)
                        .and_then(|s| s.parent_wl_surface);
                    let (px, py, pw, ph) = self.resolve_popup_geometry(parent_wl, pos_id);
                    if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                        s.sub_pos_x = px;
                        s.sub_pos_y = py;
                    }
                    let mut rep = Vec::new();
                    wl_put_u32(&mut rep, token);
                    self.send_event(obj_id, 2, &rep); // xdg_popup::repositioned
                    let mut pcfg = Vec::new();
                    wl_put_i32(&mut pcfg, px);
                    wl_put_i32(&mut pcfg, py);
                    wl_put_i32(&mut pcfg, pw);
                    wl_put_i32(&mut pcfg, ph);
                    self.send_event(obj_id, 0, &pcfg); // xdg_popup::configure
                    let serial = self.next_serial();
                    let mut scfg = Vec::new();
                    wl_put_u32(&mut scfg, serial);
                    self.send_event(xdg_surface_id, 0, &scfg); // xdg_surface::configure
                }
            }
            // xdg_surface::set_window_geometry(x, y, width, height)
            (WlObject::XdgSurface { wl_surface_id }, 3) => {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                ) {
                    if w > 0 && h > 0 {
                        if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                            s.window_geom = Some((x, y, w, h));
                        }
                    }
                }
            }
            // xdg_surface::ack_configure(serial)
            (WlObject::XdgSurface { wl_surface_id }, 4) => {
                let _serial = wl_get_u32(payload, &mut off);
                self.maybe_send_enter_events(wl_surface_id, false);
            }
            // xdg_toplevel::destroy()
            (WlObject::XdgToplevel { wl_surface_id, .. }, 0) => {
                self.destroy_aether_surface(wl_surface_id);
                if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                    s.xdg_toplevel_id = None;
                    s.fullscreen = false;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xdg_toplevel::set_fullscreen(output)
            (WlObject::XdgToplevel { wl_surface_id, .. }, 11) => {
                let _out = wl_get_u32(payload, &mut off);
                let aether_h = self.surfaces.get_mut(&wl_surface_id).and_then(|s| {
                    s.fullscreen = true;
                    s.aether_handle
                });
                if let Some(h) = aether_h {
                    let _ = self.aether_cc.set_surface_fullscreen(h, true);
                }
                self.send_toplevel_configure(
                    wl_surface_id,
                    Some((self.output_width, self.output_height)),
                );
            }
            // xdg_toplevel::unset_fullscreen()
            (WlObject::XdgToplevel { wl_surface_id, .. }, 12) => {
                let (prev_tile, aether_h) = self
                    .surfaces
                    .get_mut(&wl_surface_id)
                    .map(|s| {
                        s.fullscreen = false;
                        (s.last_tile_size, s.aether_handle)
                    })
                    .unwrap_or((None, None));
                if let Some(h) = aether_h {
                    let _ = self.aether_cc.set_surface_fullscreen(h, false);
                }
                self.send_toplevel_configure(wl_surface_id, prev_tile);
            }
            // zxdg_toplevel_decoration_v1::destroy()
            (WlObject::ToplevelDecoration, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zxdg_decoration_manager_v1::destroy()
            (WlObject::DecorationManager, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zxdg_decoration_manager_v1::get_toplevel_decoration(id, toplevel)
            (WlObject::DecorationManager, 1) => {
                if let (Some(dec_id), Some(_top_id)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(dec_id, WlObject::ToplevelDecoration);
                    let mut args = Vec::new();
                    wl_put_u32(&mut args, ZXDG_DECORATION_MODE_SERVER_SIDE);
                    self.send_event(dec_id, 0, &args);
                }
            }
            (WlObject::ToplevelDecoration, 1 | 2) => {
                let mut args = Vec::new();
                wl_put_u32(&mut args, ZXDG_DECORATION_MODE_SERVER_SIDE);
                self.send_event(obj_id, 0, &args);
            }
            // zwp_linux_dmabuf_v1::destroy()
            (WlObject::LinuxDmabuf, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zwp_linux_dmabuf_v1::create_params(params_id)
            (WlObject::LinuxDmabuf, 1) => {
                if let Some(params_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(params_id, WlObject::LinuxBufferParams);
                    self.dmabuf_params.insert(
                        params_id,
                        DmaBufParamsState {
                            plane0_fd: None,
                            plane0_offset: 0,
                            plane0_stride: 0,
                            modifier: modifier::LINEAR,
                            plane_count: 0,
                        },
                    );
                }
            }
            // zwp_linux_dmabuf_v1::get_default_feedback(id) (v4)
            (WlObject::LinuxDmabuf, 2) => {
                if let Some(fb_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(fb_id, WlObject::LinuxDmabufFeedback);
                    self.send_dmabuf_feedback(fb_id);
                }
            }
            // zwp_linux_dmabuf_v1::get_surface_feedback(id, surface) (v4)
            (WlObject::LinuxDmabuf, 3) => {
                if let (Some(fb_id), Some(_surf_id)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(fb_id, WlObject::LinuxDmabufFeedback);
                    self.send_dmabuf_feedback(fb_id);
                }
            }
            // zwp_linux_dmabuf_feedback_v1::destroy()
            (WlObject::LinuxDmabufFeedback, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zwp_linux_buffer_params_v1::destroy()
            (WlObject::LinuxBufferParams, 0) => {
                self.dmabuf_params.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zwp_linux_buffer_params_v1::add(plane_idx, offset, stride, mod_hi, mod_lo) + 1 fd
            (WlObject::LinuxBufferParams, 1) => {
                let Some(plane_idx) = wl_get_u32(payload, &mut off) else { return };
                let Some(offset) = wl_get_u32(payload, &mut off) else { return };
                let Some(stride) = wl_get_u32(payload, &mut off) else { return };
                let Some(mod_hi) = wl_get_u32(payload, &mut off) else { return };
                let Some(mod_lo) = wl_get_u32(payload, &mut off) else { return };
                if let Some(fd) = self.rx_fds.pop_front() {
                    if let Some(p) = self.dmabuf_params.get_mut(&obj_id) {
                        p.plane_count = p.plane_count.saturating_add(1);
                        if plane_idx == 0 {
                            p.plane0_fd = Some(fd);
                            p.plane0_offset = offset;
                            p.plane0_stride = stride;
                            p.modifier = (u64::from(mod_hi) << 32) | u64::from(mod_lo);
                        }
                    }
                }
            }
            // zwp_linux_buffer_params_v1::create(width, height, format, flags)
            (WlObject::LinuxBufferParams, 2) => {
                let Some(width) = wl_get_i32(payload, &mut off) else { return };
                let Some(height) = wl_get_i32(payload, &mut off) else { return };
                let Some(fmt) = wl_get_u32(payload, &mut off) else { return };
                let _flags = wl_get_u32(payload, &mut off);
                if let Some(backing) = self.build_dmabuf_backing(obj_id, width, height, fmt) {
                    let new_buf_id = self.alloc_server_id();
                    self.objects.insert(new_buf_id, WlObject::Buffer);
                    self.buffers.insert(new_buf_id, backing);
                    let mut args = Vec::new();
                    wl_put_u32(&mut args, new_buf_id);
                    self.send_event(obj_id, 0, &args);
                } else {
                    self.send_event(obj_id, 1, &[]);
                }
            }
            // zwp_linux_buffer_params_v1::create_immed(buffer_id, width, height, format, flags)
            (WlObject::LinuxBufferParams, 3) => {
                let Some(buf_id) = wl_get_u32(payload, &mut off) else { return };
                let Some(width) = wl_get_i32(payload, &mut off) else { return };
                let Some(height) = wl_get_i32(payload, &mut off) else { return };
                let Some(fmt) = wl_get_u32(payload, &mut off) else { return };
                let _flags = wl_get_u32(payload, &mut off);
                if let Some(backing) = self.build_dmabuf_backing(obj_id, width, height, fmt) {
                    self.objects.insert(buf_id, WlObject::Buffer);
                    self.buffers.insert(buf_id, backing);
                }
            }
            // wl_seat::get_pointer(id)
            (WlObject::Seat { version }, 0) => {
                if let Some(pid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(pid, WlObject::Pointer { version });
                    self.pointers.push((pid, version));
                }
            }
            // wl_pointer::set_cursor(serial, surface, hot_x, hot_y) -> mark cursor surface so it isn't tiled
            (WlObject::Pointer { .. }, 0) => {
                let _serial = wl_get_u32(payload, &mut off);
                if let Some(surf_id) = wl_get_u32(payload, &mut off) {
                    if surf_id != 0 {
                        if let Some(s) = self.surfaces.get_mut(&surf_id) {
                            s.is_cursor = true;
                        }
                        self.destroy_aether_surface(surf_id);
                    }
                }
            }
            // wl_pointer::release()
            (WlObject::Pointer { .. }, 1) => {
                self.pointers.retain(|&(id, _)| id != obj_id);
                if self.pointers.is_empty() {
                    self.pointer_entered_surface = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_seat::get_keyboard(id) -> send XKB v1 keymap memfd + repeat_info
            (WlObject::Seat { version }, 1) => {
                if let Some(kid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(kid, WlObject::Keyboard { version });
                    self.keyboards.push((kid, version));
                    if let Ok(shm) = ShmMemfd::create(self.xkb_keymap.len()) {
                        if let Ok(mut map) = shm.map_mut() {
                            map.as_mut_slice().copy_from_slice(&self.xkb_keymap);
                        }
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, 1); // WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1
                        wl_put_u32(&mut args, self.xkb_keymap.len() as u32);
                        self.send_event_with_fd(kid, 0, &args, shm.as_fd());
                    }
                    if version >= 4 {
                        let mut rep = Vec::new();
                        wl_put_i32(&mut rep, 25);
                        wl_put_i32(&mut rep, 400);
                        self.send_event(kid, 5, &rep);
                    }
                    if let Some(entered_wl) = self.keyboard_entered_surface {
                        if self.surfaces.contains_key(&entered_wl) {
                            self.send_keyboard_enter_to(kid, entered_wl);
                        }
                    } else {
                        let candidates: Vec<u32> = self
                            .surfaces
                            .iter()
                            .filter(|(_, s)| s.mapped && s.is_managed_toplevel() && !s.is_cursor)
                            .map(|(&id, _)| id)
                            .collect();
                        for top_wl in candidates {
                            if self.is_wl_surface_focused(top_wl) {
                                self.ensure_keyboard_entered(top_wl);
                                break;
                            }
                        }
                    }
                }
            }
            // wl_keyboard::release()
            (WlObject::Keyboard { .. }, 0) => {
                self.keyboards.retain(|&(id, _)| id != obj_id);
                if self.keyboards.is_empty() {
                    self.keyboard_entered_surface = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_seat::release()
            (WlObject::Seat { .. }, 3) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_output::release()
            (WlObject::Output, 0) => {
                self.outputs.retain(|&id| id != obj_id);
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_data_device_manager::create_data_source(id)
            (WlObject::DataDeviceManager, 0) => {
                if let Some(ds_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(ds_id, WlObject::DataSource);
                    self.data_sources
                        .insert(ds_id, DataSourceState { mimes: Vec::new() });
                }
            }
            // wl_data_device_manager::get_data_device(id, seat)
            (WlObject::DataDeviceManager, 1) => {
                if let (Some(dd_id), Some(_seat)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(dd_id, WlObject::DataDevice);
                    self.data_device_id = Some(dd_id);
                    if active_clip.is_some() {
                        self.push_wayland_selection_offer(SelectionKind::Clipboard, active_clip);
                    } else {
                        self.push_clipboard_selection_offer();
                    }
                }
            }
            // wl_data_source::offer(mime_type)
            (WlObject::DataSource, 0) => {
                if let Some(mime) = wl_get_str(payload, &mut off) {
                    if let Some(ds) = self.data_sources.get_mut(&obj_id) {
                        ds.mimes.push(mime);
                    }
                }
            }
            // wl_data_source::destroy()
            (WlObject::DataSource, 1) => {
                self.data_sources.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.selection_cmds.push(SelectionCmd::SourceDestroyed {
                    kind: SelectionKind::Clipboard,
                    source_id: obj_id,
                });
                self.send_delete_id(obj_id);
            }
            // wl_data_device::set_selection(source, serial)
            (WlObject::DataDevice, 1) => {
                if let Some(src_id) = wl_get_u32(payload, &mut off) {
                    if src_id == 0 {
                        self.selection_cmds.push(SelectionCmd::SetSelection {
                            kind: SelectionKind::Clipboard,
                            source_id: None,
                            mimes: Vec::new(),
                        });
                    } else if let Some(ds) = self.data_sources.get(&src_id) {
                        let mimes = ds.mimes.clone();
                        if let (Some(cw_h), Some(mime)) = (self.aether_clip_write, mimes.first()) {
                            let _ = self.aether_cc.set_clipboard(
                                cw_h,
                                mime.clone(),
                                format!("wl-selection:{mime}").into_bytes(),
                            );
                        }
                        self.selection_cmds.push(SelectionCmd::SetSelection {
                            kind: SelectionKind::Clipboard,
                            source_id: Some(src_id),
                            mimes,
                        });
                    }
                }
            }
            // wl_data_device::release()
            (WlObject::DataDevice, 2) => {
                if self.data_device_id == Some(obj_id) {
                    self.data_device_id = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wl_data_offer::receive(mime_type) + 1 fd
            (WlObject::DataOffer, 1) => {
                let mime = wl_get_str(payload, &mut off).unwrap_or_default();
                if let Some(fd) = self.rx_fds.pop_front() {
                    match self.data_offers.get(&obj_id) {
                        Some(DataOfferState::Inline { data }) => {
                            let mut file = File::from(fd);
                            let _ = file.write_all(data);
                        }
                        Some(DataOfferState::WaylandSource {
                            owner_session_id,
                            source_id,
                            kind,
                        }) => {
                            self.selection_cmds.push(SelectionCmd::Receive {
                                kind: *kind,
                                owner_session_id: *owner_session_id,
                                source_id: *source_id,
                                mime,
                                fd,
                            });
                        }
                        None => {}
                    }
                }
            }
            // wl_data_offer::destroy()
            (WlObject::DataOffer, 2) => {
                self.data_offers.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.release_object_id(obj_id);
            }
            // wp_viewporter::destroy()
            (WlObject::Viewporter, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_viewporter::get_viewport(id, surface)
            (WlObject::Viewporter, 1) => {
                if let (Some(vp_id), Some(wl_sid)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects
                        .insert(vp_id, WlObject::Viewport { wl_surface_id: wl_sid });
                }
            }
            // wp_viewport::destroy()
            (WlObject::Viewport { wl_surface_id }, 0) => {
                if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                    s.viewport_src = None;
                    s.viewport_dst = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_viewport::set_source(x: fixed, y: fixed, width: fixed, height: fixed)
            (WlObject::Viewport { wl_surface_id }, 1) => {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                ) {
                    if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                        if x == -256 && y == -256 && w == -256 && h == -256 {
                            s.viewport_src = None;
                        } else if w > 0 && h > 0 {
                            s.viewport_src = Some((
                                x >> 8,
                                y >> 8,
                                ((w + 128) >> 8).max(1) as u32,
                                ((h + 128) >> 8).max(1) as u32,
                            ));
                        }
                    }
                }
            }
            // wp_viewport::set_destination(width: int, height: int)
            (WlObject::Viewport { wl_surface_id }, 2) => {
                if let (Some(w), Some(h)) =
                    (wl_get_i32(payload, &mut off), wl_get_i32(payload, &mut off))
                {
                    if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                        if w == -1 && h == -1 {
                            s.viewport_dst = None;
                        } else if w > 0 && h > 0 {
                            s.viewport_dst = Some((w as u32, h as u32));
                        }
                    }
                }
            }
            // zxdg_output_manager_v1::destroy()
            (WlObject::XdgOutputManager { .. }, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zxdg_output_manager_v1::get_xdg_output(id, output)
            (WlObject::XdgOutputManager { version }, 1) => {
                if let (Some(xout_id), Some(wl_out_id)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(xout_id, WlObject::XdgOutput);
                    let scale = self.output_scale().max(1);
                    let log_w = (self.output_width / scale).max(1) as i32;
                    let log_h = (self.output_height / scale).max(1) as i32;

                    let mut pos = Vec::new();
                    wl_put_i32(&mut pos, 0);
                    wl_put_i32(&mut pos, 0);
                    self.send_event(xout_id, 0, &pos); // logical_position

                    let mut sz = Vec::new();
                    wl_put_i32(&mut sz, log_w);
                    wl_put_i32(&mut sz, log_h);
                    self.send_event(xout_id, 1, &sz); // logical_size

                    if version >= 2 {
                        let mut nm = Vec::new();
                        wl_put_str(&mut nm, "AETHER-1");
                        self.send_event(xout_id, 3, &nm);
                        let mut desc = Vec::new();
                        wl_put_str(&mut desc, "Aether Display Output");
                        self.send_event(xout_id, 4, &desc);
                    }
                    if version < 3 {
                        self.send_event(xout_id, 2, &[]); // zxdg_output_v1::done
                    } else if self.outputs.contains(&wl_out_id) {
                        self.send_event(wl_out_id, 2, &[]); // wl_output::done
                    }
                }
            }
            // zxdg_output_v1::destroy()
            (WlObject::XdgOutput, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xwayland_shell_v1::destroy()
            (WlObject::XwaylandShell, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xwayland_shell_v1::get_xwayland_surface(id, surface)
            (WlObject::XwaylandShell, 1) => {
                if let (Some(xws_id), Some(wl_sid)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects
                        .insert(xws_id, WlObject::XwaylandSurface { wl_surface_id: wl_sid });
                }
            }
            // xwayland_surface_v1::set_serial(serial_lo, serial_hi)
            (WlObject::XwaylandSurface { wl_surface_id }, 0) => {
                if let (Some(lo), Some(hi)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    let serial = u64::from(lo) | (u64::from(hi) << 32);
                    if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                        s.pending_xwayland_serial = Some(serial);
                    }
                }
            }
            // xwayland_surface_v1::destroy()
            (WlObject::XwaylandSurface { wl_surface_id }, 1) => {
                if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                    s.pending_xwayland_serial = None;
                    s.xwayland_serial = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_fractional_scale_manager_v1::destroy()
            (WlObject::FractionalScaleManager, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_fractional_scale_manager_v1::get_fractional_scale(id, surface)
            (WlObject::FractionalScaleManager, 1) => {
                if let (Some(fs_id), Some(_wl_sid)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(fs_id, WlObject::FractionalScale);
                    let mut args = Vec::new();
                    wl_put_u32(&mut args, self.output_scale().saturating_mul(120));
                    self.send_event(fs_id, 0, &args); // preferred_scale
                }
            }
            // wp_fractional_scale_v1::destroy()
            (WlObject::FractionalScale, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_cursor_shape_manager_v1::destroy()
            (WlObject::CursorShapeManager, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_cursor_shape_manager_v1::get_pointer(id, pointer) / get_tablet_tool_v2(id, tool)
            (WlObject::CursorShapeManager, 1 | 2) => {
                if let Some(dev_id) = wl_get_u32(payload, &mut off) {
                    let _ = wl_get_u32(payload, &mut off);
                    self.objects.insert(dev_id, WlObject::CursorShapeDevice);
                }
            }
            // wp_cursor_shape_device_v1::destroy()
            (WlObject::CursorShapeDevice, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xdg_activation_v1::destroy()
            (WlObject::XdgActivation, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xdg_activation_v1::get_activation_token(id)
            (WlObject::XdgActivation, 1) => {
                if let Some(tok_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(tok_id, WlObject::XdgActivationToken);
                }
            }
            // xdg_activation_v1::activate(token, surface)
            (WlObject::XdgActivation, 2) => {
                let _token = wl_get_str(payload, &mut off);
                if let Some(wl_sid) = wl_get_u32(payload, &mut off) {
                    if self
                        .surfaces
                        .get(&wl_sid)
                        .is_some_and(|s| s.mapped && s.is_managed_toplevel())
                        && self.is_wl_surface_focused(wl_sid)
                    {
                        self.ensure_keyboard_entered(wl_sid);
                    }
                }
            }
            // xdg_activation_token_v1::commit() -> done(token)
            (WlObject::XdgActivationToken, 3) => {
                let ser = self.next_serial();
                let token = format!("aether-act-{}-{ser}", self.session_id);
                let mut args = Vec::new();
                wl_put_str(&mut args, &token);
                self.send_event(obj_id, 0, &args);
            }
            // xdg_activation_token_v1::destroy()
            (WlObject::XdgActivationToken, 4) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zwp_primary_selection_device_manager_v1::create_source(id)
            (WlObject::PrimarySelectionManager, 0) => {
                if let Some(src_id) = wl_get_u32(payload, &mut off) {
                    self.objects
                        .insert(src_id, WlObject::PrimarySelectionSource);
                    self.primary_sources
                        .insert(src_id, DataSourceState { mimes: Vec::new() });
                }
            }
            // zwp_primary_selection_device_manager_v1::get_device(id, seat)
            (WlObject::PrimarySelectionManager, 1) => {
                if let (Some(dev_id), Some(_seat)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects
                        .insert(dev_id, WlObject::PrimarySelectionDevice);
                    self.primary_device_id = Some(dev_id);
                    if active_prim.is_some() {
                        self.push_wayland_selection_offer(SelectionKind::Primary, active_prim);
                    }
                }
            }
            // zwp_primary_selection_device_manager_v1::destroy()
            (WlObject::PrimarySelectionManager, 2) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zwp_primary_selection_source_v1::offer(mime_type)
            (WlObject::PrimarySelectionSource, 0) => {
                if let Some(mime) = wl_get_str(payload, &mut off) {
                    if let Some(ps) = self.primary_sources.get_mut(&obj_id) {
                        ps.mimes.push(mime);
                    }
                }
            }
            // zwp_primary_selection_source_v1::destroy()
            (WlObject::PrimarySelectionSource, 1) => {
                self.primary_sources.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.selection_cmds.push(SelectionCmd::SourceDestroyed {
                    kind: SelectionKind::Primary,
                    source_id: obj_id,
                });
                self.send_delete_id(obj_id);
            }
            // zwp_primary_selection_device_v1::set_selection(source, serial)
            (WlObject::PrimarySelectionDevice, 0) => {
                if let Some(src_id) = wl_get_u32(payload, &mut off) {
                    if src_id == 0 {
                        self.selection_cmds.push(SelectionCmd::SetSelection {
                            kind: SelectionKind::Primary,
                            source_id: None,
                            mimes: Vec::new(),
                        });
                    } else if let Some(ps) = self.primary_sources.get(&src_id) {
                        self.selection_cmds.push(SelectionCmd::SetSelection {
                            kind: SelectionKind::Primary,
                            source_id: Some(src_id),
                            mimes: ps.mimes.clone(),
                        });
                    }
                }
            }
            // zwp_primary_selection_device_v1::destroy()
            (WlObject::PrimarySelectionDevice, 1) => {
                if self.primary_device_id == Some(obj_id) {
                    self.primary_device_id = None;
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // zwp_primary_selection_offer_v1::receive(mime_type, fd)
            (WlObject::PrimarySelectionOffer, 0) => {
                let mime = wl_get_str(payload, &mut off).unwrap_or_default();
                if let Some(fd) = self.rx_fds.pop_front() {
                    match self.primary_offers.get(&obj_id) {
                        Some(DataOfferState::Inline { data }) => {
                            let mut file = File::from(fd);
                            let _ = file.write_all(data);
                        }
                        Some(DataOfferState::WaylandSource {
                            owner_session_id,
                            source_id,
                            kind,
                        }) => {
                            self.selection_cmds.push(SelectionCmd::Receive {
                                kind: *kind,
                                owner_session_id: *owner_session_id,
                                source_id: *source_id,
                                mime,
                                fd,
                            });
                        }
                        None => {}
                    }
                }
            }
            // zwp_primary_selection_offer_v1::destroy()
            (WlObject::PrimarySelectionOffer, 1) => {
                self.primary_offers.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.release_object_id(obj_id);
            }
            // xdg_toplevel_icon_manager_v1::destroy()
            (WlObject::ToplevelIconManager, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // xdg_toplevel_icon_manager_v1::create_icon(id)
            (WlObject::ToplevelIconManager, 1) => {
                if let Some(icon_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(icon_id, WlObject::ToplevelIcon);
                }
            }
            // xdg_toplevel_icon_v1::destroy()
            (WlObject::ToplevelIcon, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_color_manager_v1::destroy()
            (WlObject::ColorManager, 0) => {
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_color_manager_v1::get_output(id, output)
            (WlObject::ColorManager, 1) => {
                if let (Some(out_cm_id), Some(_out_id)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(out_cm_id, WlObject::ColorManagementOutput);
                    self.color_outputs.push(out_cm_id);
                }
            }
            // wp_color_manager_v1::get_surface(id, surface)
            (WlObject::ColorManager, 2) => {
                if let (Some(surf_cm_id), Some(wl_sid)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(
                        surf_cm_id,
                        WlObject::ColorManagementSurface {
                            wl_surface_id: wl_sid,
                        },
                    );
                }
            }
            // wp_color_manager_v1::get_surface_feedback(id, surface)
            (WlObject::ColorManager, 3) => {
                if let (Some(fb_id), Some(wl_sid)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(
                        fb_id,
                        WlObject::ColorManagementSurfaceFeedback {
                            wl_surface_id: wl_sid,
                        },
                    );
                    self.color_feedbacks.push(fb_id);
                }
            }
            // wp_color_manager_v1::create_parametric_creator(obj)
            (WlObject::ColorManager, 5) => {
                if let Some(creator_id) = wl_get_u32(payload, &mut off) {
                    self.objects
                        .insert(creator_id, WlObject::ImageDescriptionCreatorParams);
                    self.color_creators
                        .insert(creator_id, ColorCreatorParams::default());
                }
            }
            // wp_color_manager_v1::create_windows_scrgb(image_description)
            (WlObject::ColorManager, 6) => {
                if let Some(desc_id) = wl_get_u32(payload, &mut off) {
                    let meta = ColorMeta {
                        color_space: ColorSpace::ScRgbLinear,
                        max_luminance_nits: 1000,
                        sdr_white_nits: 80,
                    };
                    self.emit_image_description_ready(desc_id, meta);
                }
            }
            // wp_color_management_output_v1::destroy()
            (WlObject::ColorManagementOutput, 0) => {
                self.color_outputs.retain(|&id| id != obj_id);
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_color_management_output_v1::get_image_description(image_description)
            // Report honest SDR (80 nits) unless the desktop is running in persistent HDR10 mode
            // (--hdr on), so SDR clients stay in SDR without triggering unneeded HDR mode switches.
            (WlObject::ColorManagementOutput, 1) => {
                if let Some(desc_id) = wl_get_u32(payload, &mut off) {
                    let meta = self.preferred_color_meta();
                    self.emit_image_description_ready(desc_id, meta);
                }
            }
            // wp_color_management_surface_v1::destroy()
            (WlObject::ColorManagementSurface { wl_surface_id }, 0) => {
                if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                    s.color_meta = ColorMeta::default();
                }
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_color_management_surface_v1::set_image_description(image_description, render_intent)
            (WlObject::ColorManagementSurface { wl_surface_id }, 1) => {
                if let Some(desc_id) = wl_get_u32(payload, &mut off) {
                    let meta = self
                        .image_descriptions
                        .get(&desc_id)
                        .copied()
                        .unwrap_or_default();
                    if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                        s.color_meta = meta;
                    }
                }
            }
            // wp_color_management_surface_v1::unset_image_description()
            (WlObject::ColorManagementSurface { wl_surface_id }, 2) => {
                if let Some(s) = self.surfaces.get_mut(&wl_surface_id) {
                    s.color_meta = ColorMeta::default();
                }
            }
            // wp_color_management_surface_feedback_v1::destroy()
            (WlObject::ColorManagementSurfaceFeedback { .. }, 0) => {
                self.color_feedbacks.retain(|&id| id != obj_id);
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_color_management_surface_feedback_v1::get_preferred / get_preferred_parametric
            (WlObject::ColorManagementSurfaceFeedback { .. }, 1 | 2) => {
                if let Some(desc_id) = wl_get_u32(payload, &mut off) {
                    let meta = self.preferred_color_meta();
                    self.emit_image_description_ready(desc_id, meta);
                }
            }
            // wp_image_description_creator_params_v1::create(image_description) [destructor]
            (WlObject::ImageDescriptionCreatorParams, 0) => {
                let creator = self.color_creators.remove(&obj_id).unwrap_or_default();
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
                if let Some(desc_id) = wl_get_u32(payload, &mut off) {
                    let meta = creator.to_color_meta();
                    self.emit_image_description_ready(desc_id, meta);
                }
            }
            // wp_image_description_creator_params_v1::set_tf_named(tf)
            (WlObject::ImageDescriptionCreatorParams, 1) => {
                if let Some(tf) = wl_get_u32(payload, &mut off) {
                    if let Some(c) = self.color_creators.get_mut(&obj_id) {
                        c.tf_named = Some(tf);
                    }
                }
            }
            // wp_image_description_creator_params_v1::set_primaries_named(primaries)
            (WlObject::ImageDescriptionCreatorParams, 3) => {
                if let Some(prim) = wl_get_u32(payload, &mut off) {
                    if let Some(c) = self.color_creators.get_mut(&obj_id) {
                        c.primaries_named = Some(prim);
                    }
                }
            }
            // wp_image_description_creator_params_v1::set_luminances(min_lum, max_lum, ref_lum)
            (WlObject::ImageDescriptionCreatorParams, 5) => {
                let _min = wl_get_u32(payload, &mut off);
                let max_lum = wl_get_u32(payload, &mut off);
                let ref_lum = wl_get_u32(payload, &mut off);
                if let Some(c) = self.color_creators.get_mut(&obj_id) {
                    if let Some(m) = max_lum.filter(|&v| v > 0) {
                        c.max_nits = Some(m);
                    }
                    if let Some(r) = ref_lum.filter(|&v| v > 0) {
                        c.ref_nits = Some(r);
                    }
                }
            }
            // wp_image_description_creator_params_v1::set_mastering_luminance(min_lum, max_lum)
            (WlObject::ImageDescriptionCreatorParams, 7) => {
                let _min = wl_get_u32(payload, &mut off);
                if let Some(max_lum) = wl_get_u32(payload, &mut off) {
                    if max_lum > 0 {
                        if let Some(c) = self.color_creators.get_mut(&obj_id) {
                            c.mastering_max_nits = Some(max_lum);
                        }
                    }
                }
            }
            // wp_image_description_creator_params_v1::set_max_cll(max_cll)
            (WlObject::ImageDescriptionCreatorParams, 8) => {
                if let Some(cll) = wl_get_u32(payload, &mut off) {
                    if cll > 0 {
                        if let Some(c) = self.color_creators.get_mut(&obj_id) {
                            c.max_cll = Some(cll);
                        }
                    }
                }
            }
            // wp_image_description_v1::destroy()
            (WlObject::ImageDescription, 0) => {
                self.image_descriptions.remove(&obj_id);
                self.objects.remove(&obj_id);
                self.send_delete_id(obj_id);
            }
            // wp_image_description_v1::get_information(information)
            (WlObject::ImageDescription, 1) => {
                if let Some(info_id) = wl_get_u32(payload, &mut off) {
                    let meta = self
                        .image_descriptions
                        .get(&obj_id)
                        .copied()
                        .unwrap_or_default();
                    self.send_image_description_info(info_id, meta);
                }
            }
            _ => {}
        }
    }

    fn preferred_color_meta(&self) -> ColorMeta {
        if self.hdr_preferred {
            ColorMeta {
                color_space: ColorSpace::Bt2020Pq,
                max_luminance_nits: self.hdr_max_nits.clamp(400, 10_000),
                sdr_white_nits: 203,
            }
        } else {
            ColorMeta {
                color_space: ColorSpace::Srgb,
                max_luminance_nits: 80,
                sdr_white_nits: 80,
            }
        }
    }

    fn emit_image_description_ready(&mut self, desc_id: u32, meta: ColorMeta) {
        self.objects.insert(desc_id, WlObject::ImageDescription);
        self.image_descriptions.insert(desc_id, meta);
        let ident = self.next_color_desc_identity;
        self.next_color_desc_identity = self.next_color_desc_identity.wrapping_add(1).max(1);
        let mut a = Vec::new();
        wl_put_u32(&mut a, ident);
        self.send_event(desc_id, 1, &a); // wp_image_description_v1::ready(identity)
    }

    fn send_image_description_info(&self, info_id: u32, meta: ColorMeta) {
        let (primaries, prim_named, tf_named, min_lum, max_lum, ref_lum) = match meta.color_space {
            ColorSpace::Bt2020Pq => (
                [708_000i32, 292_000, 170_000, 797_000, 131_000, 46_000, 312_700, 329_000],
                6u32,  // bt2020
                11u32, // st2084_pq
                50u32, // 0.005 nits
                10_000u32,
                203u32,
            ),
            ColorSpace::Bt2020Hlg => (
                [708_000i32, 292_000, 170_000, 797_000, 131_000, 46_000, 312_700, 329_000],
                6u32,  // bt2020
                13u32, // hlg
                50u32,
                1000u32,
                203u32,
            ),
            ColorSpace::ScRgbLinear => (
                [640_000i32, 330_000, 300_000, 600_000, 150_000, 60_000, 312_700, 329_000],
                1u32, // srgb
                5u32, // ext_linear
                0u32,
                1000u32,
                80u32,
            ),
            ColorSpace::Srgb => (
                [640_000i32, 330_000, 300_000, 600_000, 150_000, 60_000, 312_700, 329_000],
                1u32, // srgb
                9u32, // srgb
                2000u32,
                80u32,
                80u32,
            ),
        };
        // opcode 2: primaries(8 ints)
        let mut p_args = Vec::with_capacity(32);
        for v in primaries {
            wl_put_i32(&mut p_args, v);
        }
        self.send_event(info_id, 2, &p_args);
        // opcode 3: primaries_named(uint)
        let mut pn = Vec::new();
        wl_put_u32(&mut pn, prim_named);
        self.send_event(info_id, 3, &pn);
        // opcode 5: tf_named(uint)
        let mut tn = Vec::new();
        wl_put_u32(&mut tn, tf_named);
        self.send_event(info_id, 5, &tn);
        // opcode 6: luminances(min_lum, max_lum, reference_lum)
        let mut lum = Vec::new();
        wl_put_u32(&mut lum, min_lum);
        wl_put_u32(&mut lum, max_lum);
        wl_put_u32(&mut lum, ref_lum);
        self.send_event(info_id, 6, &lum);
        // opcode 7: target_primaries(8 ints) — advertise BT.2020 wide target gamut for HDR capability.
        let target_primaries = if meta.max_luminance_nits >= 400 {
            [708_000i32, 292_000, 170_000, 797_000, 131_000, 46_000, 312_700, 329_000]
        } else {
            primaries
        };
        let mut tp_args = Vec::with_capacity(32);
        for v in target_primaries {
            wl_put_i32(&mut tp_args, v);
        }
        self.send_event(info_id, 7, &tp_args);
        // opcode 8: target_luminance(min_lum, max_lum)
        let mut tlum = Vec::new();
        wl_put_u32(&mut tlum, min_lum);
        wl_put_u32(&mut tlum, meta.max_luminance_nits.max(ref_lum));
        self.send_event(info_id, 8, &tlum);
        // opcode 0: done() [destructor]
        self.send_event(info_id, 0, &[]);
        self.send_delete_id(info_id);
    }

    fn build_dmabuf_backing(
        &mut self,
        params_id: u32,
        width: i32,
        height: i32,
        fourcc_code: u32,
    ) -> Option<BufferBacking> {
        let params = self.dmabuf_params.remove(&params_id)?;
        if width <= 0 || height <= 0 || params.plane_count != 1 {
            return None;
        }
        let fd = params.plane0_fd?;
        let w = width as u32;
        let h = height as u32;
        let needed = (params.plane0_offset as usize)
            .saturating_add((params.plane0_stride as usize).saturating_mul(h as usize));
        let shm = if params.modifier == modifier::LINEAR {
            ShmMemfd::from_owned_fd(fd, needed).ok()?
        } else {
            ShmMemfd::from_dmabuf_fd(fd, needed)
        };
        let check_mod = if params.modifier == modifier::INVALID {
            modifier::LINEAR
        } else {
            params.modifier
        };
        let check_desc = DmaBufDesc {
            fourcc: fourcc_code,
            modifier: check_mod,
            width: w,
            height: h,
            planes: vec![DmaBufPlane {
                offset: u64::from(params.plane0_offset),
                stride: params.plane0_stride,
                size_bytes: (params.plane0_stride as u64).saturating_mul(h as u64),
            }],
            heap: DmaBufHeap::System,
            provenance_identity: self.aether_identity,
        };
        let mut caps = self.supported_dmabuf_caps();
        if matches!(
            fourcc_code,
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
        ) && check_mod != modifier::INVALID
            && !caps
                .supported
                .iter()
                .any(|p| p.fourcc == fourcc_code && p.modifier == check_mod)
        {
            caps.supported.push(FormatModifierPair {
                fourcc: fourcc_code,
                modifier: check_mod,
            });
        }
        if validate_dmabuf_import(&check_desc, &caps).is_err() {
            return None;
        }
        let desc = DmaBufDesc {
            modifier: params.modifier,
            ..check_desc
        };
        Some(BufferBacking::DmaBuf { shm, desc })
    }

    fn commit_wl_surface(&mut self, wl_sid: u32) {
        // Latch pending xwayland_surface_v1 serial on commit before checking surface role.
        let defer_unpaired_xwl = if let Some(s) = self.surfaces.get_mut(&wl_sid) {
            if let Some(ser) = s.pending_xwayland_serial.take() {
                s.xwayland_serial = Some(ser);
            }
            s.xwayland_serial.is_some() && s.x11_window_id.is_none()
        } else {
            return;
        };
        if defer_unpaired_xwl {
            return;
        }
        let has_role = self
            .surfaces
            .get(&wl_sid)
            .is_some_and(WlSurfaceState::has_visible_role);
        if !has_role {
            let (buf_id, frame_cbs) = {
                let s = self.surfaces.get_mut(&wl_sid).unwrap();
                s.pending_buffer_changed = false;
                (
                    s.pending_buffer.take(),
                    std::mem::take(&mut s.pending_frame_cbs),
                )
            };
            if let Some(bid) = buf_id {
                if self.objects.contains_key(&bid) {
                    self.send_event(bid, 0, &[]); // wl_buffer::release
                }
            }
            for cb_id in frame_cbs {
                let mut args = Vec::new();
                wl_put_u32(&mut args, self.time_ms());
                self.send_event(cb_id, 0, &args);
                self.send_delete_id(cb_id);
            }
            return;
        }

        let (buf_id_opt, buf_changed) = {
            let s = self.surfaces.get_mut(&wl_sid).unwrap();
            let changed = s.pending_buffer_changed;
            s.pending_buffer_changed = false;
            (s.pending_buffer.take(), changed)
        };
        let Some(buf_id) = buf_id_opt else {
            // Explicit attach(NULL) + commit unmaps the surface and releases its Aether tile.
            if buf_changed {
                if let Some(s) = self.surfaces.get_mut(&wl_sid) {
                    s.mapped = false;
                    if let Some(h) = s.aether_handle.take() {
                        let _ = self.aether_cc.destroy_surface(h);
                    }
                    if let Some(sid) = s.aether_surface_id.take() {
                        self.aether_to_wl_surface.remove(&sid);
                    }
                }
            }
            // Buffer-less commit: send xdg_surface configure while unmapped and fire any frame callbacks.
            let (need_cfg, frame_cbs) = {
                let s = self.surfaces.get_mut(&wl_sid).unwrap();
                (
                    s.xdg_toplevel_id.is_some() && !s.mapped,
                    std::mem::take(&mut s.pending_frame_cbs),
                )
            };
            if need_cfg {
                self.send_toplevel_configure(wl_sid, None);
            }
            for cb_id in frame_cbs {
                let mut args = Vec::new();
                wl_put_u32(&mut args, self.time_ms());
                self.send_event(cb_id, 0, &args);
                self.send_delete_id(cb_id);
            }
            return;
        };

        let Some(aether_handle) = self.ensure_aether_surface(wl_sid) else {
            return;
        };

        let surf_bscale = self
            .surfaces
            .get(&wl_sid)
            .map(|s| s.buffer_scale.max(1))
            .unwrap_or(1);
        let surf_wgeom = self
            .surfaces
            .get(&wl_sid)
            .and_then(|s| s.window_geom);
        let (aether_shm, width, height, stride, fmt_meta, crop_origin) = match self.buffers.get(&buf_id) {
            Some(BufferBacking::Shm {
                shm,
                offset,
                width,
                height,
                stride,
                format,
            }) => {
                let total_bytes = (*stride as usize).saturating_mul(*height as usize);
                if offset.saturating_add(total_bytes) > shm.len() {
                    return;
                }
                // Apply xdg_surface::set_window_geometry CSD shadow crop zero-copy on SHM buffers.
                let (cx, cy, eff_w, eff_h) = match surf_wgeom {
                    Some((gx, gy, gw, gh)) if gx >= 0 && gy >= 0 && gw > 0 && gh > 0 => {
                        let px = (gx as u32).saturating_mul(surf_bscale);
                        let py = (gy as u32).saturating_mul(surf_bscale);
                        let pw = (gw as u32).saturating_mul(surf_bscale);
                        let ph = (gh as u32).saturating_mul(surf_bscale);
                        if px < *width && py < *height {
                            (px, py, pw.min(*width - px).max(1), ph.min(*height - py).max(1))
                        } else {
                            (0, 0, *width, *height)
                        }
                    }
                    _ => (0, 0, *width, *height),
                };
                let eff_off = offset
                    .saturating_add((cy as usize).saturating_mul(*stride as usize))
                    .saturating_add((cx as usize).saturating_mul(4));
                let eff_bytes = (eff_h.saturating_sub(1) as usize)
                    .saturating_mul(*stride as usize)
                    .saturating_add((eff_w as usize).saturating_mul(4));
                if eff_off.saturating_add(eff_bytes) > shm.len() {
                    return;
                }
                // Zero-copy fd forwarding: dup the client's wl_shm_pool memfd directly and
                // pass the exact buffer offset; wl_buffer::release waits for release_fence.
                let Ok(dup_fd) = shm.as_fd().try_clone_to_owned() else {
                    return;
                };
                let Ok(dup_shm) = ShmMemfd::from_owned_fd(dup_fd, eff_off + eff_bytes) else {
                    return;
                };
                let fourcc_code = if *format == WL_SHM_FORMAT_XRGB8888 {
                    fourcc::XRGB8888
                } else {
                    fourcc::ARGB8888
                };
                (
                    dup_shm,
                    eff_w,
                    eff_h,
                    *stride,
                    BufferFormatMeta {
                        fourcc: fourcc_code,
                        modifier: modifier::LINEAR,
                        offset: eff_off as u32,
                    },
                    (cx as i32, cy as i32),
                )
            }
            Some(BufferBacking::DmaBuf { shm, desc }) => {
                let Ok(dup_fd) = shm.as_fd().try_clone_to_owned() else {
                    return;
                };
                let dup_shm = if desc.modifier == modifier::LINEAR {
                    match ShmMemfd::from_owned_fd(dup_fd, shm.len()) {
                        Ok(s) => s,
                        Err(_) => return,
                    }
                } else {
                    ShmMemfd::from_dmabuf_fd(dup_fd, shm.len())
                };
                let plane0 = desc.planes[0];
                (
                    dup_shm,
                    desc.width,
                    desc.height,
                    plane0.stride,
                    BufferFormatMeta {
                        fourcc: desc.fourcc,
                        modifier: desc.modifier,
                        offset: plane0.offset as u32,
                    },
                    (0, 0),
                )
            }
            None => return,
        };

        let Ok(acq) = SyncFence::create() else { return };
        let Ok(rel) = SyncFence::create() else { return };
        let _ = acq.signal();

        let out_scale = self.output_scale().max(1);
        // Shift wl_subsurface children (e.g. Firefox MozContainer) by the parent's xdg
        // window_geometry origin so the visible viewport sits flush at (0, 0) of the tile.
        let parent_geom_origin = self
            .surfaces
            .get(&wl_sid)
            .filter(|s| s.xdg_popup_id.is_none())
            .and_then(|s| s.parent_wl_surface)
            .and_then(|pid| self.surfaces.get(&pid))
            .and_then(|p| p.window_geom)
            .map(|(gx, gy, _, _)| (gx.max(0), gy.max(0)))
            .unwrap_or((0, 0));
        let (
            pos_x,
            pos_y,
            damage,
            frame_cbs,
            buf_scale,
            tile_bounds,
            vp_src,
            vp_dst,
            is_toplevel,
            color_meta,
        ) = {
            let s = self.surfaces.get_mut(&wl_sid).unwrap();
            s.applied_crop_origin = crop_origin;
            let dmg = if crop_origin != (0, 0) {
                Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                }
            } else {
                s.pending_damage.take().unwrap_or(Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                })
            };
            let (px, py) = if s.x11_override_redirect {
                s.x11_pos
            } else {
                (
                    s.sub_pos_x
                        .saturating_sub(parent_geom_origin.0)
                        .saturating_mul(out_scale as i32),
                    s.sub_pos_y
                        .saturating_sub(parent_geom_origin.1)
                        .saturating_mul(out_scale as i32),
                )
            };
            (
                px,
                py,
                dmg,
                std::mem::take(&mut s.pending_frame_cbs),
                s.buffer_scale.max(1),
                s.last_tile_size,
                s.viewport_src,
                s.viewport_dst,
                s.is_managed_toplevel(),
                s.color_meta,
            )
        };
        let (scale_x_fp16, scale_y_fp16, clip) = if let Some((dst_w, dst_h)) = vp_dst {
            // wp_viewport::set_destination defines exact logical surface dimensions; scale to physical pixels.
            let dst_phys_w = dst_w.saturating_mul(out_scale).max(1);
            let dst_phys_h = dst_h.saturating_mul(out_scale).max(1);
            let (src_w, src_h) = match vp_src {
                Some((_, _, sw, sh)) => (
                    sw.saturating_mul(buf_scale).min(width).max(1),
                    sh.saturating_mul(buf_scale).min(height).max(1),
                ),
                None => (width.max(1), height.max(1)),
            };
            let sx = ((u64::from(dst_phys_w) * 65_536) / u64::from(src_w)).max(1) as u32;
            let sy = ((u64::from(dst_phys_h) * 65_536) / u64::from(src_h)).max(1) as u32;
            let clip_rect = vp_src.map(|_| Rect {
                x: 0,
                y: 0,
                width: dst_phys_w,
                height: dst_phys_h,
            });
            (sx, sy, clip_rect)
        } else {
            // Upscale non-HiDPI (buffer_scale < output_scale) surfaces to fill their tile on 4K,
            // or uniformly scale lower-resolution fullscreen buffers (e.g. 1080p game on 4K) to fit.
            let desired_fp16 = ((u64::from(out_scale) * 65_536) / u64::from(buf_scale)).max(1);
            let (max_w, max_h) = tile_bounds.unwrap_or((self.output_width, self.output_height));
            let is_fullscreen_tile =
                tile_bounds == Some((self.output_width, self.output_height));
            let scale_fp16 =
                if buf_scale < out_scale && width > 0 && height > 0 && max_w > 0 && max_h > 0 {
                    let fit_x = (u64::from(max_w) * 65_536) / u64::from(width);
                    let fit_y = (u64::from(max_h) * 65_536) / u64::from(height);
                    let fit = fit_x.min(fit_y).max(1);
                    if desired_fp16 <= fit + 2048 {
                        desired_fp16
                    } else if (63_488..=67_584).contains(&fit) {
                        65_536
                    } else {
                        fit.min(desired_fp16)
                    }
                } else if is_fullscreen_tile
                    && out_scale == 1
                    && width > 0
                    && height > 0
                    && width < max_w
                    && height < max_h
                    && width.saturating_mul(4) >= max_w
                {
                    let fit_x = (u64::from(max_w) * 65_536) / u64::from(width);
                    let fit_y = (u64::from(max_h) * 65_536) / u64::from(height);
                    fit_x.min(fit_y).max(65_536)
                } else {
                    desired_fp16
                } as u32;
            (scale_fp16, scale_fp16, None)
        };
        if let Some(s) = self.surfaces.get_mut(&wl_sid) {
            s.applied_scale_x_fp16 = scale_x_fp16;
            s.applied_scale_y_fp16 = scale_y_fp16;
            if is_toplevel {
                let geom_key = (
                    width,
                    height,
                    buf_scale,
                    vp_dst,
                    tile_bounds,
                    scale_x_fp16,
                    scale_y_fp16,
                );
                if s.last_logged_geom != Some(geom_key) {
                    s.last_logged_geom = Some(geom_key);
                    eprintln!(
                        "aether-wayland-bridge: comm={} oscale={out_scale} surf={wl_sid} buf={width}x{height} bscale={buf_scale} vp_src={vp_src:?} vp_dst={vp_dst:?} tile={tile_bounds:?} scale_fp16={scale_x_fp16}x{scale_y_fp16} fmt=0x{:x} mod=0x{:x}",
                        self.client_comm, fmt_meta.fourcc, fmt_meta.modifier
                    );
                }
            }
        }
        let transform = Transform2D {
            scale_x_fp16,
            scale_y_fp16,
            rotation_deg: 0,
        };

        if let Err(e) = self.aether_cc.commit_surface_with_format(
            CommitParams {
                surface_handle: aether_handle,
                width,
                height,
                stride,
                pos_x,
                pos_y,
                damage,
                clip,
                transform,
                color: color_meta,
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                buffer: Some(&aether_shm),
                acquire_fence: Some(&acq),
                release_fence: Some(&rel),
            },
            fmt_meta,
        ) {
            eprintln!(
                "aether-wayland-bridge: commit_surface failed comm={} surf={wl_sid} {width}x{height} stride={stride} fmt=0x{:x} mod=0x{:x}: {e:?}",
                self.client_comm, fmt_meta.fourcc, fmt_meta.modifier
            );
        }

        let (was_mapped, parent_wl) = if let Some(s) = self.surfaces.get_mut(&wl_sid) {
            let prev_mapped = s.mapped;
            s.mapped = true;
            // wl_buffer::release waits on release_fence (held while KMS scans out the buffer);
            // wl_surface::frame fires on compositor latch via poll_feedback.
            s.inflight_releases.push((buf_id, rel));
            s.inflight_frame_cbs.extend(frame_cbs);
            (prev_mapped, s.parent_wl_surface)
        } else {
            (true, None)
        };
        if let Some(pid) = parent_wl {
            let parent_was_mapped = if let Some(p) = self.surfaces.get_mut(&pid) {
                let pm = p.mapped;
                p.mapped = true;
                pm
            } else {
                true
            };
            self.maybe_send_enter_events(pid, !parent_was_mapped);
        }

        self.maybe_send_enter_events(wl_sid, !was_mapped);
    }
}

fn read_peer_comm(stream: &UnixStreamFd) -> String {
    let Ok(cred) = stream.peer_cred() else {
        return String::new();
    };
    if cred.pid <= 0 {
        return String::new();
    }
    std::fs::read_to_string(format!("/proc/{}/comm", cred.pid))
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// Clients that expect 1:1 physical pixel geometry across wl_output, xdg_output, and xdg_toplevel
/// (rootful Xwayland without HiDPI scaling splits XRandR mode from logical configure size at scale=2).
fn is_unscaled_client_comm(comm: &str) -> bool {
    comm == "Xwayland" || comm.starts_with("Xwayland") || comm == "gamescope"
}

/// Rootless Wayland-to-Aether bridge server.
pub struct WaylandBridgeServer {
    listener: UnixStreamListener,
    wayland_socket_path: PathBuf,
    broker_path: PathBuf,
    compositor_path: PathBuf,
    parent_broker: BrokerClient,
    xkb_keymap: Vec<u8>,
    altgr_is_mod5: bool,
    wl_scale_override: Option<u32>,
    hdr_preferred: bool,
    hdr_max_nits: u32,
    dmabuf_main_device: u64,
    dmabuf_modifiers: Vec<u64>,
    xwayland_child: Option<Child>,
    xwayland_display: Option<String>,
    xwm: Option<XwmClient>,
    pending_serial_pairs: HashMap<u64, (u32, bool, i32, i32)>,
    pending_id_pairs: HashMap<u32, (u32, bool, i32, i32)>,
    next_session_id: u64,
    active_clipboard: Option<ActiveSelection>,
    active_primary: Option<ActiveSelection>,
    sessions: Vec<WaylandClientSession>,
}

impl WaylandBridgeServer {
    pub fn bind(
        wayland_socket_path: &Path,
        broker_socket_path: &Path,
        compositor_socket_path: &Path,
    ) -> io::Result<Self> {
        let layout = std::env::var("XKB_DEFAULT_LAYOUT").unwrap_or_else(|_| "us".to_owned());
        let variant = std::env::var("XKB_DEFAULT_VARIANT").unwrap_or_default();
        let options = std::env::var("XKB_DEFAULT_OPTIONS").unwrap_or_default();
        Self::bind_with_options(
            wayland_socket_path,
            broker_socket_path,
            compositor_socket_path,
            &layout,
            &variant,
            &options,
            None,
        )
    }

    pub fn bind_with_keymap(
        wayland_socket_path: &Path,
        broker_socket_path: &Path,
        compositor_socket_path: &Path,
        kb_layout: &str,
        kb_variant: &str,
        kb_options: &str,
    ) -> io::Result<Self> {
        Self::bind_with_options(
            wayland_socket_path,
            broker_socket_path,
            compositor_socket_path,
            kb_layout,
            kb_variant,
            kb_options,
            None,
        )
    }

    pub fn bind_with_options(
        wayland_socket_path: &Path,
        broker_socket_path: &Path,
        compositor_socket_path: &Path,
        kb_layout: &str,
        kb_variant: &str,
        kb_options: &str,
        wl_scale_override: Option<u32>,
    ) -> io::Result<Self> {
        let mut parent_broker = BrokerClient::connect(broker_socket_path)?;
        parent_broker
            .authenticate()
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, format!("{e:?}")))?;

        let listener = UnixStreamListener::bind(wayland_socket_path)?;
        listener.set_nonblocking(true)?;
        let xkb_keymap = load_xkb_keymap_bytes(kb_layout, kb_variant, kb_options);
        let altgr_is_mod5 = keymap_uses_level3_altgr(&xkb_keymap);
        let dmabuf_main_device = default_render_node_dev_t().unwrap_or((226u64 << 8) | 128);
        let mut dmabuf_modifiers = VulkanDevice::try_create()
            .ok()
            .map(|d| d.info.supported_bgra8_modifiers.clone())
            .unwrap_or_else(|| vec![modifier::LINEAR]);
        if !dmabuf_modifiers.contains(&modifier::LINEAR) {
            dmabuf_modifiers.push(modifier::LINEAR);
        }
        Ok(Self {
            listener,
            wayland_socket_path: wayland_socket_path.to_path_buf(),
            broker_path: broker_socket_path.to_path_buf(),
            compositor_path: compositor_socket_path.to_path_buf(),
            parent_broker,
            xkb_keymap,
            altgr_is_mod5,
            wl_scale_override: wl_scale_override.map(|s| s.clamp(1, 2)),
            hdr_preferred: false,
            hdr_max_nits: 1000,
            dmabuf_main_device,
            dmabuf_modifiers,
            xwayland_child: None,
            xwayland_display: None,
            xwm: None,
            pending_serial_pairs: HashMap::new(),
            pending_id_pairs: HashMap::new(),
            next_session_id: 1,
            active_clipboard: None,
            active_primary: None,
            sessions: Vec::new(),
        })
    }

    /// Configures whether `wp_color_manager_v1` preferred/output descriptions advertise HDR10
    /// (`--hdr on`) or SDR (`--hdr auto|off`).
    pub fn set_hdr_preferred(&mut self, enabled: bool, max_nits: u32) {
        self.hdr_preferred = enabled;
        self.hdr_max_nits = max_nits.clamp(400, 10_000);
    }

    /// Attaches an external X11 WM socket stream (used by `spawn_rootless_xwayland` and tests).
    pub fn attach_xwm_stream(&mut self, stream: UnixStreamFd) -> io::Result<()> {
        self.xwm = Some(XwmClient::from_stream(stream)?);
        Ok(())
    }

    /// Spawns `Xwayland <display> -rootless -noreset -wm <fd>` managed directly by this bridge's XWM.
    pub fn spawn_rootless_xwayland(&mut self, display: &str) -> io::Result<()> {
        let (wm_stream, child_wm_fd) = UnixStreamFd::pair_inheritable()?;
        let runtime_dir = self
            .wayland_socket_path
            .parent()
            .unwrap_or_else(|| Path::new("/tmp"));
        let wl_name = self
            .wayland_socket_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("wayland-0");
        let wm_fd_arg = child_wm_fd.as_raw_fd().to_string();
        let child = Command::new("Xwayland")
            .args([display, "-rootless", "-noreset", "-wm", &wm_fd_arg])
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env("WAYLAND_DISPLAY", wl_name)
            .spawn()?;
        drop(child_wm_fd);
        self.xwayland_child = Some(child);
        self.xwayland_display = Some(display.to_owned());
        self.xwm = Some(XwmClient::from_stream(wm_stream)?);
        eprintln!("aether-wayland-bridge: spawned rootless Xwayland on {display}");
        Ok(())
    }

    pub fn has_inflight_frames(&self) -> bool {
        self.sessions.iter().any(|s| {
            s.surfaces
                .values()
                .any(|st| !st.inflight_frame_cbs.is_empty() || !st.inflight_releases.is_empty())
        })
    }

    pub fn watched_fds(&self) -> Vec<BorrowedFd<'_>> {
        let mut fds = Vec::with_capacity(self.sessions.len() + 2);
        fds.push(self.listener.as_fd());
        if let Some(ref xwm) = self.xwm {
            fds.push(xwm.as_fd());
        }
        for s in &self.sessions {
            fds.push(s.stream.as_fd());
        }
        fds
    }

    fn apply_xwm_pair(
        sess: &mut WaylandClientSession,
        wl_sid: u32,
        x11_win: u32,
        override_redirect: bool,
        x: i32,
        y: i32,
    ) {
        let has_deferred_buf = if let Some(s) = sess.surfaces.get_mut(&wl_sid) {
            s.x11_window_id = Some(x11_win);
            s.x11_override_redirect = override_redirect;
            s.x11_pos = (x, y);
            s.pending_buffer.is_some()
        } else {
            false
        };
        if has_deferred_buf {
            sess.commit_wl_surface(wl_sid);
        }
    }

    pub fn poll_once(&mut self) -> io::Result<()> {
        loop {
            match self.listener.accept() {
                Ok(stream) => {
                    stream.set_nonblocking(true)?;
                    match self.create_isolated_session(stream) {
                        Ok(sess) => self.sessions.push(sess),
                        Err(e) => eprintln!("aether-wayland-bridge: client session failed: {e}"),
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }

        let mut xwm_actions = Vec::new();
        if let Some(ref mut xwm) = self.xwm {
            match xwm.poll_once(&mut xwm_actions) {
                Ok(true) => {}
                Ok(false) | Err(_) => {
                    self.xwm = None;
                }
            }
        }

        for act in xwm_actions {
            match act {
                XwmAction::PairSurfaceSerial {
                    x11_win,
                    serial,
                    override_redirect,
                    x,
                    y,
                } => {
                    let mut paired = false;
                    for sess in &mut self.sessions {
                        if let Some(wl_sid) = sess
                            .surfaces
                            .iter()
                            .find(|(_, s)| s.xwayland_serial == Some(serial))
                            .map(|(&id, _)| id)
                        {
                            Self::apply_xwm_pair(sess, wl_sid, x11_win, override_redirect, x, y);
                            paired = true;
                            break;
                        }
                    }
                    if !paired {
                        self.pending_serial_pairs
                            .insert(serial, (x11_win, override_redirect, x, y));
                    }
                }
                XwmAction::PairSurfaceId {
                    x11_win,
                    wl_sid,
                    override_redirect,
                    x,
                    y,
                } => {
                    let mut paired = false;
                    for sess in &mut self.sessions {
                        if (sess.has_xwayland_shell || is_unscaled_client_comm(&sess.client_comm))
                            && sess.surfaces.contains_key(&wl_sid)
                        {
                            Self::apply_xwm_pair(sess, wl_sid, x11_win, override_redirect, x, y);
                            paired = true;
                            break;
                        }
                    }
                    if !paired {
                        self.pending_id_pairs
                            .insert(wl_sid, (x11_win, override_redirect, x, y));
                    }
                }
                XwmAction::WindowGeometry {
                    x11_win,
                    x,
                    y,
                    override_redirect: true,
                    ..
                } => {
                    for sess in &mut self.sessions {
                        for s in sess.surfaces.values_mut() {
                            if s.x11_window_id == Some(x11_win) && s.x11_override_redirect {
                                s.x11_pos = (x, y);
                            }
                        }
                    }
                }
                XwmAction::WindowUnmapped { x11_win } | XwmAction::WindowDestroyed { x11_win } => {
                    for sess in &mut self.sessions {
                        let matching: Vec<u32> = sess
                            .surfaces
                            .iter()
                            .filter(|(_, s)| s.x11_window_id == Some(x11_win))
                            .map(|(&id, _)| id)
                            .collect();
                        for wl_sid in matching {
                            if let Some(s) = sess.surfaces.get_mut(&wl_sid) {
                                s.mapped = false;
                                if let Some(h) = s.aether_handle.take() {
                                    let _ = sess.aether_cc.destroy_surface(h);
                                }
                                if let Some(sid) = s.aether_surface_id.take() {
                                    sess.aether_to_wl_surface.remove(&sid);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Pass 1: service all Wayland sockets immediately so wl_display::sync (key repeat) and
        // input/buffer requests are never stalled behind another session's compositor IPC.
        let mut xwm_cmds = Vec::new();
        let mut selection_events: Vec<(u64, SelectionCmd)> = Vec::new();
        let mut dead_session_ids: Vec<u64> = Vec::new();
        let pending_serial = &mut self.pending_serial_pairs;
        let pending_id = &mut self.pending_id_pairs;
        let clip_snap = self.active_clipboard.as_ref();
        let prim_snap = self.active_primary.as_ref();
        self.sessions.retain_mut(|s| {
            let alive = s.poll_wayland(clip_snap, prim_snap);
            if alive {
                // Reconcile any newly committed xwayland_surface_v1 serials against buffered X11 pairs.
                if !pending_serial.is_empty() || !pending_id.is_empty() {
                    let candidates: Vec<(u32, Option<u64>)> = s
                        .surfaces
                        .iter()
                        .filter(|(_, st)| st.x11_window_id.is_none())
                        .map(|(&wl_sid, st)| (wl_sid, st.xwayland_serial))
                        .collect();
                    for (wl_sid, ser_opt) in candidates {
                        if let Some(ser) = ser_opt {
                            if let Some((x11_win, or_flag, x, y)) = pending_serial.remove(&ser) {
                                Self::apply_xwm_pair(s, wl_sid, x11_win, or_flag, x, y);
                                continue;
                            }
                        }
                        if (s.has_xwayland_shell || is_unscaled_client_comm(&s.client_comm))
                            && pending_id.contains_key(&wl_sid)
                        {
                            if let Some((x11_win, or_flag, x, y)) = pending_id.remove(&wl_sid) {
                                Self::apply_xwm_pair(s, wl_sid, x11_win, or_flag, x, y);
                            }
                        }
                    }
                }
                let sid = s.session_id;
                for cmd in s.selection_cmds.drain(..) {
                    selection_events.push((sid, cmd));
                }
            } else {
                dead_session_ids.push(s.session_id);
            }
            alive
        });

        // Pass 2: poll compositor feedback, layout, and input delivery for active sessions.
        for s in &mut self.sessions {
            s.poll_aether_feedback_and_input();
            xwm_cmds.extend(s.xwm_out_cmds.drain(..));
        }

        for dead_id in dead_session_ids {
            if self
                .active_clipboard
                .as_ref()
                .is_some_and(|a| a.owner_session_id == dead_id)
            {
                self.active_clipboard = None;
                for sess in &mut self.sessions {
                    sess.push_wayland_selection_offer(SelectionKind::Clipboard, None);
                }
            }
            if self
                .active_primary
                .as_ref()
                .is_some_and(|a| a.owner_session_id == dead_id)
            {
                self.active_primary = None;
                for sess in &mut self.sessions {
                    sess.push_wayland_selection_offer(SelectionKind::Primary, None);
                }
            }
        }

        for (from_sid, cmd) in selection_events {
            match cmd {
                SelectionCmd::SetSelection {
                    kind,
                    source_id,
                    mimes,
                } => {
                    let prev = match kind {
                        SelectionKind::Clipboard => self.active_clipboard.take(),
                        SelectionKind::Primary => self.active_primary.take(),
                    };
                    if let Some(p) = prev {
                        if Some(p.source_id) != source_id || p.owner_session_id != from_sid {
                            let cancel_op = match kind {
                                SelectionKind::Clipboard => 2u16, // wl_data_source::cancelled
                                SelectionKind::Primary => 1u16, // zwp_primary_selection_source_v1::cancelled
                            };
                            if let Some(owner) = self
                                .sessions
                                .iter()
                                .find(|s| s.session_id == p.owner_session_id)
                            {
                                if owner.objects.contains_key(&p.source_id) {
                                    owner.send_event(p.source_id, cancel_op, &[]);
                                }
                            }
                        }
                    }
                    let next = source_id.map(|sid| ActiveSelection {
                        owner_session_id: from_sid,
                        source_id: sid,
                        mimes,
                    });
                    match kind {
                        SelectionKind::Clipboard => self.active_clipboard = next.clone(),
                        SelectionKind::Primary => self.active_primary = next.clone(),
                    }
                    for sess in &mut self.sessions {
                        sess.push_wayland_selection_offer(kind, next.as_ref());
                    }
                }
                SelectionCmd::SourceDestroyed { kind, source_id } => {
                    let slot = match kind {
                        SelectionKind::Clipboard => &mut self.active_clipboard,
                        SelectionKind::Primary => &mut self.active_primary,
                    };
                    if slot
                        .as_ref()
                        .is_some_and(|a| a.owner_session_id == from_sid && a.source_id == source_id)
                    {
                        *slot = None;
                        for sess in &mut self.sessions {
                            sess.push_wayland_selection_offer(kind, None);
                        }
                    }
                }
                SelectionCmd::Receive {
                    kind,
                    owner_session_id,
                    source_id,
                    mime,
                    fd,
                } => {
                    if let Some(owner) = self
                        .sessions
                        .iter()
                        .find(|s| s.session_id == owner_session_id)
                    {
                        if owner.objects.contains_key(&source_id) {
                            let send_op = match kind {
                                SelectionKind::Clipboard => 1u16, // wl_data_source::send(mime, fd)
                                SelectionKind::Primary => 0u16, // zwp_primary_selection_source_v1::send(mime, fd)
                            };
                            let mut args = Vec::new();
                            wl_put_str(&mut args, &mime);
                            owner.send_event_with_fd(source_id, send_op, &args, fd.as_fd());
                        }
                    }
                }
            }
        }

        if let Some(ref mut xwm) = self.xwm {
            for cmd in xwm_cmds {
                match cmd {
                    XwmOutCmd::ConfigureTiled(win, rect) => xwm.configure_tiled_window(win, rect),
                    XwmOutCmd::Focus(win) => xwm.focus_window(win),
                    XwmOutCmd::Close(win) => xwm.close_window(win),
                }
            }
        }
        Ok(())
    }

    fn create_isolated_session(&mut self, stream: UnixStreamFd) -> io::Result<WaylandClientSession> {
        let client_comm = read_peer_comm(&stream);
        let req_stratum = if is_unscaled_client_comm(&client_comm) || self.xwm.is_some() {
            Stratum::Floating
        } else {
            Stratum::Normal
        };
        let (sub_id, sub_token, aether_max_stratum) = match self.parent_broker.delegate_sub_identity(
            "legacy-wayland-client",
            vec![
                CapabilityScope::CreateSurface {
                    max_stratum: req_stratum,
                },
                CapabilityScope::ClipboardRead,
                CapabilityScope::ClipboardWrite,
            ],
        ) {
            Ok((id, tok)) => (id, tok, req_stratum),
            Err(_) if req_stratum != Stratum::Normal => {
                let (id, tok) = self
                    .parent_broker
                    .delegate_sub_identity(
                        "legacy-wayland-client",
                        vec![
                            CapabilityScope::CreateSurface {
                                max_stratum: Stratum::Normal,
                            },
                            CapabilityScope::ClipboardRead,
                            CapabilityScope::ClipboardWrite,
                        ],
                    )
                    .map_err(|e| {
                        io::Error::new(io::ErrorKind::PermissionDenied, format!("{e:?}"))
                    })?;
                (id, tok, Stratum::Normal)
            }
            Err(e) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{e:?}"),
                ));
            }
        };

        let mut sub_broker = BrokerClient::connect(&self.broker_path)?;
        sub_broker
            .authenticate_sub_identity(sub_token)
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, format!("{e:?}")))?;
        let (_, _, cap_token) = sub_broker
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: aether_max_stratum,
                },
                0,
            )
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, format!("{e:?}")))?;
        let cr_tok = sub_broker
            .request_capability(CapabilityScope::ClipboardRead, 0)
            .ok()
            .map(|(_, _, t)| t);
        let cw_tok = sub_broker
            .request_capability(CapabilityScope::ClipboardWrite, 0)
            .ok()
            .map(|(_, _, t)| t);

        let mut cc = CompositorClient::connect(&self.compositor_path)?;
        let mut welcome = None;
        for _ in 0..20 {
            if let Ok(w) = cc.hello(sub_token) {
                welcome = Some(w);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (_, output_width, output_height) = welcome.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "compositor did not ingest delegated Wayland sub-identity",
            )
        })?;
        let output_refresh_mhz = cc.output_refresh_mhz();
        let (output_mm_width, output_mm_height) = cc.output_physical_mm();

        let mut activate_retry = |tok| -> Option<Handle> {
            for _ in 0..20 {
                if let Ok(h) = cc.activate_capability(tok) {
                    return Some(h);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            None
        };
        let aether_surf_cap = activate_retry(cap_token).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "compositor did not ingest delegated Wayland capability",
            )
        })?;
        let aether_clip_read = cr_tok.and_then(&mut activate_retry);
        let aether_clip_write = cw_tok.and_then(&mut activate_retry);

        let auto_scale = if output_width >= 2560 || output_height >= 1600 {
            2
        } else {
            1
        };
        if let Some(ref mut xwm) = self.xwm {
            xwm.set_hidpi_scale(self.wl_scale_override.unwrap_or(auto_scale));
        }
        let session_scale = match self.wl_scale_override {
            Some(s) => s,
            None if is_unscaled_client_comm(&client_comm) => 1,
            None => auto_scale,
        };

        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.wrapping_add(1).max(1);

        let mut objects = HashMap::new();
        objects.insert(WL_DISPLAY_ID, WlObject::Display);
        let (hdr_preferred, hdr_max_nits) = match cc.get_hdr_state() {
            Ok((on, nits)) if on => (true, nits.clamp(400, 10_000)),
            _ => (self.hdr_preferred, self.hdr_max_nits),
        };
        Ok(WaylandClientSession {
            session_id,
            stream,
            started_at: Instant::now(),
            rx_buf: Vec::new(),
            rx_fds: VecDeque::new(),
            objects,
            pools: HashMap::new(),
            buffers: HashMap::new(),
            dmabuf_params: HashMap::new(),
            data_sources: HashMap::new(),
            data_offers: HashMap::new(),
            primary_sources: HashMap::new(),
            primary_offers: HashMap::new(),
            color_creators: HashMap::new(),
            image_descriptions: HashMap::new(),
            color_outputs: Vec::new(),
            color_feedbacks: Vec::new(),
            next_color_desc_identity: 1,
            regions: HashMap::new(),
            positioners: HashMap::new(),
            surfaces: HashMap::new(),
            aether_to_wl_surface: HashMap::new(),
            pointers: Vec::new(),
            keyboards: Vec::new(),
            outputs: Vec::new(),
            pointer_entered_surface: None,
            last_pointer_fixed: (0, 0),
            axis_accum_120: [0, 0],
            keyboard_entered_surface: None,
            data_device_id: None,
            primary_device_id: None,
            last_native_clip: None,
            last_clip_poll: Instant::now() - std::time::Duration::from_secs(1),
            last_xkb_mods: 0,
            last_layout_poll: Instant::now() - std::time::Duration::from_secs(1),
            serial: 1,
            next_server_id: WL_SERVER_ID_START,
            free_server_ids: VecDeque::new(),
            output_width,
            output_height,
            output_refresh_mhz,
            output_mm_width,
            output_mm_height,
            session_scale,
            client_comm,
            xkb_keymap: self.xkb_keymap.clone(),
            altgr_is_mod5: self.altgr_is_mod5,
            hdr_preferred,
            hdr_max_nits,
            dmabuf_main_device: self.dmabuf_main_device,
            dmabuf_modifiers: self.dmabuf_modifiers.clone(),
            has_xwayland_shell: false,
            xwm_out_cmds: Vec::new(),
            selection_cmds: Vec::new(),
            aether_cc: cc,
            aether_identity: sub_id,
            aether_surf_cap,
            aether_max_stratum,
            aether_clip_read,
            aether_clip_write,
        })
    }
}

impl Drop for WaylandBridgeServer {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.xwayland_child {
            // Send SIGTERM first so Xwayland removes /tmp/.X<N>-lock and /tmp/.X11-unix/X<N> cleanly.
            let _ = aether_wire::send_sigterm(child.id());
            let deadline = Instant::now() + std::time::Duration::from_millis(500);
            let mut exited = false;
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(disp) = self.xwayland_display.take() {
            if let Some(num) = disp.strip_prefix(':') {
                let _ = std::fs::remove_file(format!("/tmp/.X{num}-lock"));
                let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{num}"));
            }
        }
    }
}
