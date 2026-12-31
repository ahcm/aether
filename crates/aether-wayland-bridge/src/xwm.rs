//! Minimal non-blocking X11 Window Manager (`aether-xwm`) for rootless `Xwayland -rootless -wm`.
//!
//! Speaks native little-endian X11R6 binary wire protocol + `Composite` extension with zero
//! external dependencies (`#![forbid(unsafe_code)]`). Pairs X11 windows to Wayland `wl_surface`
//! objects via `WL_SURFACE_SERIAL` (`xwayland_shell_v1`) and legacy `WL_SURFACE_ID`.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};

use aether_wire::{Rect, UnixStreamFd};

const X11_ATOM_ATOM: u32 = 4;
const X11_ATOM_RESOURCE_MANAGER: u32 = 23;
const X11_ATOM_STRING: u32 = 31;
const X11_ATOM_WINDOW: u32 = 33;

const CW_EVENT_MASK: u32 = 0x0000_0800;
const SUBSTRUCTURE_NOTIFY_MASK: u32 = 0x0008_0000;
const SUBSTRUCTURE_REDIRECT_MASK: u32 = 0x0010_0000;
const STRUCTURE_NOTIFY_MASK: u32 = 0x0002_0000;

const CONFIG_X: u16 = 1 << 0;
const CONFIG_Y: u16 = 1 << 1;
const CONFIG_WIDTH: u16 = 1 << 2;
const CONFIG_HEIGHT: u16 = 1 << 3;
const CONFIG_BORDER_WIDTH: u16 = 1 << 4;
const CONFIG_STACK_MODE: u16 = 1 << 6;

const ATOM_NAMES: [&str; 17] = [
    "WM_PROTOCOLS",
    "WM_DELETE_WINDOW",
    "WM_TAKE_FOCUS",
    "WL_SURFACE_ID",
    "WL_SURFACE_SERIAL",
    "_NET_SUPPORTED",
    "_NET_SUPPORTING_WM_CHECK",
    "_NET_WM_NAME",
    "UTF8_STRING",
    "_NET_ACTIVE_WINDOW",
    "_NET_WM_STATE",
    "_NET_WM_STATE_FULLSCREEN",
    "_NET_WM_STATE_MAXIMIZED_VERT",
    "_NET_WM_STATE_MAXIMIZED_HORZ",
    "_NET_CLOSE_WINDOW",
    "_XSETTINGS_S0",
    "_XSETTINGS_SETTINGS",
];

pub const INIT_ATOM_COUNT: usize = ATOM_NAMES.len();

#[derive(Default, Clone, Copy)]
struct XwmAtoms {
    wm_protocols: u32,
    wm_delete_window: u32,
    wm_take_focus: u32,
    wl_surface_id: u32,
    wl_surface_serial: u32,
    net_supported: u32,
    net_supporting_wm_check: u32,
    net_wm_name: u32,
    utf8_string: u32,
    net_active_window: u32,
    net_wm_state: u32,
    net_wm_state_fullscreen: u32,
    net_wm_state_maximized_vert: u32,
    net_wm_state_maximized_horz: u32,
    net_close_window: u32,
    xsettings_s0: u32,
    xsettings_settings: u32,
}

#[derive(Debug, Clone)]
pub struct X11WinState {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub override_redirect: bool,
    pub mapped: bool,
    pub fullscreen: bool,
    pub surface_serial: Option<u64>,
    pub wl_surface_id: Option<u32>,
    pub aether_tiled_rect: Option<Rect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XwmAction {
    PairSurfaceSerial {
        x11_win: u32,
        serial: u64,
        override_redirect: bool,
        x: i32,
        y: i32,
    },
    PairSurfaceId {
        x11_win: u32,
        wl_sid: u32,
        override_redirect: bool,
        x: i32,
        y: i32,
    },
    WindowGeometry {
        x11_win: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        override_redirect: bool,
    },
    WindowUnmapped {
        x11_win: u32,
    },
    WindowDestroyed {
        x11_win: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum XwmPhase {
    ReadingSetup,
    InitReplies { received: usize },
    Running,
}

pub struct XwmClient {
    stream: UnixStreamFd,
    phase: XwmPhase,
    rx_buf: Vec<u8>,
    tx_buf: VecDeque<u8>,
    root_window: u32,
    screen_width: u16,
    screen_height: u16,
    hidpi_scale: u32,
    xsettings_serial: u32,
    resource_id_base: u32,
    composite_major: u8,
    atoms: XwmAtoms,
    windows: HashMap<u32, X11WinState>,
    focused_win: Option<u32>,
}

impl XwmClient {
    pub fn from_stream(stream: UnixStreamFd) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let mut client = Self {
            stream,
            phase: XwmPhase::ReadingSetup,
            rx_buf: Vec::with_capacity(4096),
            tx_buf: VecDeque::with_capacity(4096),
            root_window: 0,
            screen_width: 0,
            screen_height: 0,
            hidpi_scale: 0,
            xsettings_serial: 0,
            resource_id_base: 0,
            composite_major: 0,
            atoms: XwmAtoms::default(),
            windows: HashMap::new(),
            focused_win: None,
        };
        // Little-endian X11R11.0 setup request (no auth required on -wm socketpair).
        client.queue_tx(&[b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let _ = client.flush_tx();
        Ok(client)
    }

    pub fn is_ready(&self) -> bool {
        self.phase == XwmPhase::Running
    }

    /// Sets the X11 HiDPI scale factor (`1` = 96 DPI, `2` = 192 DPI) and publishes
    /// `RESOURCE_MANAGER` (`Xft.dpi`) + `_XSETTINGS_S0` (`Gdk/WindowScalingFactor`, `Xft/DPI`).
    pub fn set_hidpi_scale(&mut self, scale: u32) {
        let clamped = scale.clamp(1, 4);
        if self.hidpi_scale == clamped {
            return;
        }
        self.hidpi_scale = clamped;
        if self.phase == XwmPhase::Running {
            self.publish_hidpi_settings();
            let _ = self.flush_tx();
        }
    }

    pub fn window(&self, x11_win: u32) -> Option<&X11WinState> {
        self.windows.get(&x11_win)
    }

    fn queue_tx(&mut self, bytes: &[u8]) {
        self.tx_buf.extend(bytes);
    }

    fn flush_tx(&mut self) -> bool {
        while !self.tx_buf.is_empty() {
            let (front, _) = self.tx_buf.as_slices();
            if front.is_empty() {
                self.tx_buf.make_contiguous();
                continue;
            }
            match self.stream.send_bytes(front, &[]) {
                Ok(0) => return false,
                Ok(n) => {
                    self.tx_buf.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return false,
            }
        }
        true
    }

    /// Drives non-blocking X11 I/O and returns actions to reconcile with Wayland surfaces.
    /// Returns `Ok(false)` if the X11 WM connection closed.
    pub fn poll_once(&mut self, out_actions: &mut Vec<XwmAction>) -> io::Result<bool> {
        if !self.flush_tx() {
            return Ok(false);
        }
        let mut tmp = [0u8; 4096];
        let mut fds = Vec::new();
        loop {
            match self.stream.recv_bytes(&mut tmp, &mut fds) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.rx_buf.extend_from_slice(&tmp[..n]);
                    fds.clear();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return Ok(false),
            }
        }

        loop {
            match self.phase {
                XwmPhase::ReadingSetup => {
                    if self.rx_buf.len() < 8 {
                        break;
                    }
                    let status = self.rx_buf[0];
                    let extra_words =
                        u16::from_le_bytes(self.rx_buf[6..8].try_into().unwrap()) as usize;
                    let total = 8 + extra_words * 4;
                    if self.rx_buf.len() < total {
                        break;
                    }
                    let setup: Vec<u8> = self.rx_buf.drain(..total).collect();
                    if status != 1 || setup.len() < 44 {
                        return Ok(false);
                    }
                    self.resource_id_base = u32::from_le_bytes(setup[12..16].try_into().unwrap());
                    let vendor_len =
                        u16::from_le_bytes(setup[24..26].try_into().unwrap()) as usize;
                    let num_formats = setup[29] as usize;
                    let vendor_pad = (vendor_len + 3) & !3;
                    let screen_off = 40 + vendor_pad + num_formats * 8;
                    if screen_off + 4 > setup.len() {
                        return Ok(false);
                    }
                    self.root_window = u32::from_le_bytes(
                        setup[screen_off..screen_off + 4].try_into().unwrap(),
                    );
                    if screen_off + 24 <= setup.len() {
                        self.screen_width = u16::from_le_bytes(
                            setup[screen_off + 20..screen_off + 22].try_into().unwrap(),
                        );
                        self.screen_height = u16::from_le_bytes(
                            setup[screen_off + 22..screen_off + 24].try_into().unwrap(),
                        );
                    }
                    self.send_init_queries();
                    self.phase = XwmPhase::InitReplies { received: 0 };
                }
                XwmPhase::InitReplies { received } => {
                    if self.rx_buf.len() < 32 {
                        break;
                    }
                    let msg_type = self.rx_buf[0] & 0x7F;
                    if msg_type == 1 {
                        let extra =
                            u32::from_le_bytes(self.rx_buf[4..8].try_into().unwrap()) as usize;
                        let total = 32 + extra * 4;
                        if self.rx_buf.len() < total {
                            break;
                        }
                        let reply: Vec<u8> = self.rx_buf.drain(..total).collect();
                        if received == 0 {
                            let present = reply[8];
                            if present != 0 {
                                self.composite_major = reply[9];
                            }
                        } else {
                            let atom = u32::from_le_bytes(reply[8..12].try_into().unwrap());
                            self.store_atom(received - 1, atom);
                        }
                        let next = received + 1;
                        if next == 1 + ATOM_NAMES.len() {
                            self.finish_wm_registration();
                            self.phase = XwmPhase::Running;
                        } else {
                            self.phase = XwmPhase::InitReplies { received: next };
                        }
                    } else {
                        // Error or early event (32 bytes): consume cleanly.
                        self.rx_buf.drain(..32);
                    }
                }
                XwmPhase::Running => {
                    if self.rx_buf.len() < 32 {
                        break;
                    }
                    let msg_type = self.rx_buf[0] & 0x7F;
                    if msg_type == 1 {
                        let extra =
                            u32::from_le_bytes(self.rx_buf[4..8].try_into().unwrap()) as usize;
                        let total = 32 + extra * 4;
                        if self.rx_buf.len() < total {
                            break;
                        }
                        self.rx_buf.drain(..total);
                        continue;
                    }
                    let ev: [u8; 32] = self.rx_buf[..32].try_into().unwrap();
                    self.rx_buf.drain(..32);
                    self.handle_event(&ev, out_actions);
                }
            }
        }

        if !self.flush_tx() {
            return Ok(false);
        }
        Ok(true)
    }

    fn send_init_queries(&mut self) {
        self.send_query_extension("Composite");
        for name in ATOM_NAMES {
            self.send_intern_atom(name);
        }
    }

    fn store_atom(&mut self, idx: usize, atom: u32) {
        match idx {
            0 => self.atoms.wm_protocols = atom,
            1 => self.atoms.wm_delete_window = atom,
            2 => self.atoms.wm_take_focus = atom,
            3 => self.atoms.wl_surface_id = atom,
            4 => self.atoms.wl_surface_serial = atom,
            5 => self.atoms.net_supported = atom,
            6 => self.atoms.net_supporting_wm_check = atom,
            7 => self.atoms.net_wm_name = atom,
            8 => self.atoms.utf8_string = atom,
            9 => self.atoms.net_active_window = atom,
            10 => self.atoms.net_wm_state = atom,
            11 => self.atoms.net_wm_state_fullscreen = atom,
            12 => self.atoms.net_wm_state_maximized_vert = atom,
            13 => self.atoms.net_wm_state_maximized_horz = atom,
            14 => self.atoms.net_close_window = atom,
            15 => self.atoms.xsettings_s0 = atom,
            16 => self.atoms.xsettings_settings = atom,
            _ => {}
        }
    }

    fn finish_wm_registration(&mut self) {
        // Redirect all X11 subwindows so Xwayland backs each window with its own wl_surface.
        if self.composite_major != 0 {
            let mut qv = [0u8; 12];
            qv[0] = self.composite_major;
            qv[1] = 0; // CompositeQueryVersion
            qv[2..4].copy_from_slice(&3u16.to_le_bytes());
            qv[4..8].copy_from_slice(&0u32.to_le_bytes());
            qv[8..12].copy_from_slice(&4u32.to_le_bytes());
            self.queue_tx(&qv);

            let mut redir = [0u8; 12];
            redir[0] = self.composite_major;
            redir[1] = 2; // CompositeRedirectSubwindows
            redir[2..4].copy_from_slice(&3u16.to_le_bytes());
            redir[4..8].copy_from_slice(&self.root_window.to_le_bytes());
            redir[8] = 1; // CompositeRedirectManual
            self.queue_tx(&redir);
        }

        // Select SubstructureRedirect + SubstructureNotify on the X11 root window.
        let mut cwa = [0u8; 16];
        cwa[0] = 2; // ChangeWindowAttributes
        cwa[2..4].copy_from_slice(&4u16.to_le_bytes());
        cwa[4..8].copy_from_slice(&self.root_window.to_le_bytes());
        cwa[8..12].copy_from_slice(&CW_EVENT_MASK.to_le_bytes());
        cwa[12..16].copy_from_slice(
            &(SUBSTRUCTURE_REDIRECT_MASK | SUBSTRUCTURE_NOTIFY_MASK).to_le_bytes(),
        );
        self.queue_tx(&cwa);

        // Publish EWMH root properties so Steam, SDL2, and games recognize a compliant WM.
        let wm_win = self.resource_id_base | 1;
        let mut cw = [0u8; 32];
        cw[0] = 1; // CreateWindow
        cw[2..4].copy_from_slice(&8u16.to_le_bytes());
        cw[4..8].copy_from_slice(&wm_win.to_le_bytes());
        cw[8..12].copy_from_slice(&self.root_window.to_le_bytes());
        cw[16..18].copy_from_slice(&1u16.to_le_bytes());
        cw[18..20].copy_from_slice(&1u16.to_le_bytes());
        cw[22..24].copy_from_slice(&2u16.to_le_bytes()); // InputOnly
        self.queue_tx(&cw);

        self.send_change_property_u32(
            wm_win,
            self.atoms.net_supporting_wm_check,
            X11_ATOM_WINDOW,
            &[wm_win],
        );
        self.send_change_property_u32(
            self.root_window,
            self.atoms.net_supporting_wm_check,
            X11_ATOM_WINDOW,
            &[wm_win],
        );
        self.send_change_property_bytes(
            wm_win,
            self.atoms.net_wm_name,
            self.atoms.utf8_string,
            b"aether-xwm",
        );
        let supported = [
            self.atoms.net_supported,
            self.atoms.net_supporting_wm_check,
            self.atoms.net_wm_name,
            self.atoms.net_active_window,
            self.atoms.net_wm_state,
            self.atoms.net_wm_state_fullscreen,
            self.atoms.net_wm_state_maximized_vert,
            self.atoms.net_wm_state_maximized_horz,
            self.atoms.net_close_window,
        ];
        self.send_change_property_u32(
            self.root_window,
            self.atoms.net_supported,
            X11_ATOM_ATOM,
            &supported,
        );
        if self.hidpi_scale == 0 {
            self.hidpi_scale = if self.screen_width >= 2560 || self.screen_height >= 1600 {
                2
            } else {
                1
            };
        }
        self.publish_hidpi_settings();
        eprintln!(
            "aether-xwm: ready root=0x{:x} composite_opcode={} hidpi_scale={} (Xft.dpi={})",
            self.root_window,
            self.composite_major,
            self.hidpi_scale,
            self.hidpi_scale * 96
        );
    }

    /// Publishes X11 HiDPI properties so Steam (`steamwebhelper`/CEF), GTK-X11, Qt-X11, and Xft
    /// applications scale cleanly on 4K displays even when EDID reports a large TV physical size.
    fn publish_hidpi_settings(&mut self) {
        let scale = self.hidpi_scale.max(1);
        let dpi = 96 * scale;
        let cursor_size = 24 * scale;
        let xrdb = format!(
            "Xft.dpi:\t{dpi}\nXcursor.size:\t{cursor_size}\nXTerm*renderFont:\ttrue\nXTerm*faceName:\tmonospace\nXTerm*faceSize:\t11\n"
        );
        self.send_change_property_bytes(
            self.root_window,
            X11_ATOM_RESOURCE_MANAGER,
            X11_ATOM_STRING,
            xrdb.as_bytes(),
        );

        let wm_win = self.resource_id_base | 1;
        if self.atoms.xsettings_s0 != 0 && self.atoms.xsettings_settings != 0 {
            self.xsettings_serial = self.xsettings_serial.wrapping_add(1);
            let serial = self.xsettings_serial;
            let blob = build_xsettings_blob(
                serial,
                &[
                    ("Gdk/UnscaledDPI", 96 * 1024),
                    ("Gdk/WindowScalingFactor", scale as i32),
                    ("Gtk/CursorThemeSize", cursor_size as i32),
                    ("Xft/DPI", (dpi * 1024) as i32),
                ],
            );
            self.send_change_property_bytes(
                wm_win,
                self.atoms.xsettings_settings,
                self.atoms.xsettings_settings,
                &blob,
            );
            self.send_set_selection_owner(wm_win, self.atoms.xsettings_s0);
        }
    }

    fn handle_event(&mut self, ev: &[u8; 32], out_actions: &mut Vec<XwmAction>) {
        let code = ev[0] & 0x7F;
        match code {
            // CreateNotify
            16 => {
                let win = u32::from_le_bytes(ev[8..12].try_into().unwrap());
                if win == self.root_window || win == (self.resource_id_base | 1) {
                    return;
                }
                let x = i16::from_le_bytes(ev[12..14].try_into().unwrap()) as i32;
                let y = i16::from_le_bytes(ev[14..16].try_into().unwrap()) as i32;
                let width = u16::from_le_bytes(ev[16..18].try_into().unwrap()).max(1) as u32;
                let height = u16::from_le_bytes(ev[18..20].try_into().unwrap()).max(1) as u32;
                let override_redirect = ev[22] != 0;
                self.windows.entry(win).or_insert(X11WinState {
                    id: win,
                    x,
                    y,
                    width,
                    height,
                    override_redirect,
                    mapped: false,
                    fullscreen: false,
                    surface_serial: None,
                    wl_surface_id: None,
                    aether_tiled_rect: None,
                });
            }
            // DestroyNotify
            17 => {
                let win = u32::from_le_bytes(ev[8..12].try_into().unwrap());
                if self.windows.remove(&win).is_some() {
                    if self.focused_win == Some(win) {
                        self.focused_win = None;
                    }
                    out_actions.push(XwmAction::WindowDestroyed { x11_win: win });
                }
            }
            // UnmapNotify
            18 => {
                let win = u32::from_le_bytes(ev[8..12].try_into().unwrap());
                if let Some(w) = self.windows.get_mut(&win) {
                    w.mapped = false;
                }
                out_actions.push(XwmAction::WindowUnmapped { x11_win: win });
            }
            // MapNotify
            19 => {
                let win = u32::from_le_bytes(ev[8..12].try_into().unwrap());
                let override_redirect = ev[12] != 0;
                if let Some(w) = self.windows.get_mut(&win) {
                    w.mapped = true;
                    w.override_redirect = override_redirect;
                }
            }
            // MapRequest
            20 => {
                let win = u32::from_le_bytes(ev[8..12].try_into().unwrap());
                let tiled_rect = self
                    .windows
                    .entry(win)
                    .or_insert(X11WinState {
                        id: win,
                        x: 0,
                        y: 0,
                        width: 640,
                        height: 480,
                        override_redirect: false,
                        mapped: false,
                        fullscreen: false,
                        surface_serial: None,
                        wl_surface_id: None,
                        aether_tiled_rect: None,
                    })
                    .aether_tiled_rect;
                if let Some(w) = self.windows.get_mut(&win) {
                    w.override_redirect = false;
                }
                if let Some(rect) = tiled_rect {
                    self.send_configure_window(win, rect.x, rect.y, rect.width, rect.height, true);
                } else {
                    self.send_configure_border_zero_above(win);
                }
                self.send_map_window(win);
            }
            // ConfigureNotify
            22 => {
                let win = u32::from_le_bytes(ev[8..12].try_into().unwrap());
                let x = i16::from_le_bytes(ev[16..18].try_into().unwrap()) as i32;
                let y = i16::from_le_bytes(ev[18..20].try_into().unwrap()) as i32;
                let width = u16::from_le_bytes(ev[20..22].try_into().unwrap()).max(1) as u32;
                let height = u16::from_le_bytes(ev[22..24].try_into().unwrap()).max(1) as u32;
                let override_redirect = ev[26] != 0;
                if let Some(w) = self.windows.get_mut(&win) {
                    w.x = x;
                    w.y = y;
                    w.width = width;
                    w.height = height;
                    w.override_redirect = override_redirect;
                }
                out_actions.push(XwmAction::WindowGeometry {
                    x11_win: win,
                    x,
                    y,
                    width,
                    height,
                    override_redirect,
                });
            }
            // ConfigureRequest
            23 => {
                let win = u32::from_le_bytes(ev[8..12].try_into().unwrap());
                let req_x = i16::from_le_bytes(ev[16..18].try_into().unwrap()) as i32;
                let req_y = i16::from_le_bytes(ev[18..20].try_into().unwrap()) as i32;
                let req_w = u16::from_le_bytes(ev[20..22].try_into().unwrap()).max(1) as u32;
                let req_h = u16::from_le_bytes(ev[22..24].try_into().unwrap()).max(1) as u32;
                let mask = u16::from_le_bytes(ev[26..28].try_into().unwrap());

                let (tiled_rect, new_geom, override_redirect) = {
                    let w = self.windows.entry(win).or_insert(X11WinState {
                        id: win,
                        x: 0,
                        y: 0,
                        width: 640,
                        height: 480,
                        override_redirect: false,
                        mapped: false,
                        fullscreen: false,
                        surface_serial: None,
                        wl_surface_id: None,
                        aether_tiled_rect: None,
                    });
                    if let Some(rect) = w.aether_tiled_rect {
                        (Some(rect), (rect.x, rect.y, rect.width, rect.height), false)
                    } else {
                        if (mask & CONFIG_X) != 0 {
                            w.x = req_x;
                        }
                        if (mask & CONFIG_Y) != 0 {
                            w.y = req_y;
                        }
                        if (mask & CONFIG_WIDTH) != 0 {
                            w.width = req_w;
                        }
                        if (mask & CONFIG_HEIGHT) != 0 {
                            w.height = req_h;
                        }
                        (None, (w.x, w.y, w.width, w.height), w.override_redirect)
                    }
                };

                if let Some(rect) = tiled_rect {
                    // Window is managed by Aether tiler: enforce tile rect via ConfigureWindow + ConfigureNotify.
                    self.send_configure_window(win, rect.x, rect.y, rect.width, rect.height, false);
                    self.send_synthetic_configure_notify(win, rect.x, rect.y, rect.width, rect.height);
                } else {
                    let (x, y, w, h) = new_geom;
                    self.send_configure_window(win, x, y, w, h, false);
                    out_actions.push(XwmAction::WindowGeometry {
                        x11_win: win,
                        x,
                        y,
                        width: w,
                        height: h,
                        override_redirect,
                    });
                }
            }
            // ClientMessage
            33 => {
                let win = u32::from_le_bytes(ev[4..8].try_into().unwrap());
                let msg_type = u32::from_le_bytes(ev[8..12].try_into().unwrap());
                let d0 = u32::from_le_bytes(ev[12..16].try_into().unwrap());
                let d1 = u32::from_le_bytes(ev[16..20].try_into().unwrap());
                let d2 = u32::from_le_bytes(ev[20..24].try_into().unwrap());

                if self.atoms.wl_surface_serial != 0 && msg_type == self.atoms.wl_surface_serial {
                    let serial = u64::from(d0) | (u64::from(d1) << 32);
                    let (or_flag, x, y) = {
                        let w = self.windows.entry(win).or_insert(X11WinState {
                            id: win,
                            x: 0,
                            y: 0,
                            width: 640,
                            height: 480,
                            override_redirect: false,
                            mapped: true,
                            fullscreen: false,
                            surface_serial: None,
                            wl_surface_id: None,
                            aether_tiled_rect: None,
                        });
                        w.surface_serial = Some(serial);
                        (w.override_redirect, w.x, w.y)
                    };
                    out_actions.push(XwmAction::PairSurfaceSerial {
                        x11_win: win,
                        serial,
                        override_redirect: or_flag,
                        x,
                        y,
                    });
                } else if self.atoms.wl_surface_id != 0 && msg_type == self.atoms.wl_surface_id {
                    let wl_sid = d0;
                    let (or_flag, x, y) = {
                        let w = self.windows.entry(win).or_insert(X11WinState {
                            id: win,
                            x: 0,
                            y: 0,
                            width: 640,
                            height: 480,
                            override_redirect: false,
                            mapped: true,
                            fullscreen: false,
                            surface_serial: None,
                            wl_surface_id: None,
                            aether_tiled_rect: None,
                        });
                        w.wl_surface_id = Some(wl_sid);
                        (w.override_redirect, w.x, w.y)
                    };
                    out_actions.push(XwmAction::PairSurfaceId {
                        x11_win: win,
                        wl_sid,
                        override_redirect: or_flag,
                        x,
                        y,
                    });
                } else if self.atoms.net_wm_state != 0 && msg_type == self.atoms.net_wm_state {
                    let fs_atom = self.atoms.net_wm_state_fullscreen;
                    if fs_atom != 0 && (d1 == fs_atom || d2 == fs_atom) {
                        if let Some(w) = self.windows.get_mut(&win) {
                            w.fullscreen = match d0 {
                                0 => false,
                                1 => true,
                                2 => !w.fullscreen,
                                _ => w.fullscreen,
                            };
                            let is_fs = w.fullscreen;
                            let state_atoms: &[u32] = if is_fs { &[fs_atom] } else { &[] };
                            self.send_change_property_u32(
                                win,
                                self.atoms.net_wm_state,
                                X11_ATOM_ATOM,
                                state_atoms,
                            );
                        }
                    }
                } else if self.atoms.net_active_window != 0
                    && msg_type == self.atoms.net_active_window
                {
                    self.focus_window(win);
                } else if self.atoms.net_close_window != 0
                    && msg_type == self.atoms.net_close_window
                {
                    self.close_window(win);
                }
            }
            _ => {}
        }
    }

    /// Configures a tiled X11 window to its exact Aether tile rectangle in global X11 root coords.
    pub fn configure_tiled_window(&mut self, x11_win: u32, rect: Rect) {
        if let Some(w) = self.windows.get_mut(&x11_win) {
            if w.override_redirect {
                return;
            }
            w.aether_tiled_rect = Some(rect);
            w.x = rect.x;
            w.y = rect.y;
            w.width = rect.width;
            w.height = rect.height;
        }
        self.send_configure_window(x11_win, rect.x, rect.y, rect.width, rect.height, false);
        self.send_synthetic_configure_notify(x11_win, rect.x, rect.y, rect.width, rect.height);
        let _ = self.flush_tx();
    }

    /// Sets X11 input focus, updates `_NET_ACTIVE_WINDOW`, and raises `x11_win`.
    pub fn focus_window(&mut self, x11_win: u32) {
        if self.focused_win == Some(x11_win) {
            return;
        }
        self.focused_win = Some(x11_win);
        let mut sif = [0u8; 12];
        sif[0] = 42; // SetInputFocus
        sif[1] = 2; // RevertToParent
        sif[2..4].copy_from_slice(&3u16.to_le_bytes());
        sif[4..8].copy_from_slice(&x11_win.to_le_bytes());
        sif[8..12].copy_from_slice(&0u32.to_le_bytes()); // CurrentTime
        self.queue_tx(&sif);

        if self.atoms.net_active_window != 0 && self.root_window != 0 {
            self.send_change_property_u32(
                self.root_window,
                self.atoms.net_active_window,
                X11_ATOM_WINDOW,
                &[x11_win],
            );
        }
        // Do not send unsolicited WM_TAKE_FOCUS: ICCCM requires checking WM_PROTOCOLS first,
        // and Xt clients like xterm bind all WM_PROTOCOLS ClientMessages to DeleteWindow().
        let _ = self.flush_tx();
    }

    /// Requests graceful close via `WM_DELETE_WINDOW` (fallback `DestroyWindow` if unsupported).
    pub fn close_window(&mut self, x11_win: u32) {
        if self.atoms.wm_protocols != 0 && self.atoms.wm_delete_window != 0 {
            self.send_wm_protocol_message(x11_win, self.atoms.wm_delete_window);
        } else {
            let mut dw = [0u8; 8];
            dw[0] = 4; // DestroyWindow
            dw[2..4].copy_from_slice(&2u16.to_le_bytes());
            dw[4..8].copy_from_slice(&x11_win.to_le_bytes());
            self.queue_tx(&dw);
        }
        let _ = self.flush_tx();
    }

    fn send_query_extension(&mut self, name: &str) {
        let bytes = name.as_bytes();
        let pad = (4 - (bytes.len() % 4)) % 4;
        let words = (8 + bytes.len() + pad) / 4;
        let mut req = Vec::with_capacity(words * 4);
        req.push(98); // QueryExtension
        req.push(0);
        req.extend_from_slice(&(words as u16).to_le_bytes());
        req.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes());
        req.extend_from_slice(bytes);
        req.resize(words * 4, 0);
        self.queue_tx(&req);
    }

    fn send_intern_atom(&mut self, name: &str) {
        let bytes = name.as_bytes();
        let pad = (4 - (bytes.len() % 4)) % 4;
        let words = (8 + bytes.len() + pad) / 4;
        let mut req = Vec::with_capacity(words * 4);
        req.push(16); // InternAtom
        req.push(0); // only_if_exists = false
        req.extend_from_slice(&(words as u16).to_le_bytes());
        req.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes());
        req.extend_from_slice(bytes);
        req.resize(words * 4, 0);
        self.queue_tx(&req);
    }

    fn send_change_property_u32(&mut self, win: u32, prop: u32, ty: u32, vals: &[u32]) {
        if prop == 0 || ty == 0 {
            return;
        }
        let words = 6 + vals.len();
        let mut req = Vec::with_capacity(words * 4);
        req.push(18); // ChangeProperty
        req.push(0); // Replace
        req.extend_from_slice(&(words as u16).to_le_bytes());
        req.extend_from_slice(&win.to_le_bytes());
        req.extend_from_slice(&prop.to_le_bytes());
        req.extend_from_slice(&ty.to_le_bytes());
        req.push(32); // format = 32-bit
        req.extend_from_slice(&[0u8; 3]);
        req.extend_from_slice(&(vals.len() as u32).to_le_bytes());
        for &v in vals {
            req.extend_from_slice(&v.to_le_bytes());
        }
        self.queue_tx(&req);
    }

    fn send_change_property_bytes(&mut self, win: u32, prop: u32, ty: u32, data: &[u8]) {
        if prop == 0 || ty == 0 {
            return;
        }
        let pad = (4 - (data.len() % 4)) % 4;
        let words = 6 + (data.len() + pad) / 4;
        let mut req = Vec::with_capacity(words * 4);
        req.push(18); // ChangeProperty
        req.push(0); // Replace
        req.extend_from_slice(&(words as u16).to_le_bytes());
        req.extend_from_slice(&win.to_le_bytes());
        req.extend_from_slice(&prop.to_le_bytes());
        req.extend_from_slice(&ty.to_le_bytes());
        req.push(8); // format = 8-bit
        req.extend_from_slice(&[0u8; 3]);
        req.extend_from_slice(&(data.len() as u32).to_le_bytes());
        req.extend_from_slice(data);
        req.resize(words * 4, 0);
        self.queue_tx(&req);
    }

    fn send_set_selection_owner(&mut self, owner: u32, selection: u32) {
        let mut req = [0u8; 16];
        req[0] = 22; // SetSelectionOwner
        req[2..4].copy_from_slice(&4u16.to_le_bytes());
        req[4..8].copy_from_slice(&owner.to_le_bytes());
        req[8..12].copy_from_slice(&selection.to_le_bytes());
        req[12..16].copy_from_slice(&0u32.to_le_bytes()); // CurrentTime
        self.queue_tx(&req);
    }

    fn send_map_window(&mut self, win: u32) {
        let mut req = [0u8; 8];
        req[0] = 8; // MapWindow
        req[2..4].copy_from_slice(&2u16.to_le_bytes());
        req[4..8].copy_from_slice(&win.to_le_bytes());
        self.queue_tx(&req);
    }

    fn send_configure_border_zero_above(&mut self, win: u32) {
        let mask = CONFIG_BORDER_WIDTH | CONFIG_STACK_MODE;
        let mut req = [0u8; 20];
        req[0] = 12; // ConfigureWindow
        req[2..4].copy_from_slice(&5u16.to_le_bytes());
        req[4..8].copy_from_slice(&win.to_le_bytes());
        req[8..10].copy_from_slice(&mask.to_le_bytes());
        req[12..16].copy_from_slice(&0u32.to_le_bytes()); // border_width = 0
        req[16..20].copy_from_slice(&0u32.to_le_bytes()); // stack_mode = Above
        self.queue_tx(&req);
    }

    fn send_configure_window(
        &mut self,
        win: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        raise: bool,
    ) {
        let mut mask = CONFIG_X | CONFIG_Y | CONFIG_WIDTH | CONFIG_HEIGHT | CONFIG_BORDER_WIDTH;
        if raise {
            mask |= CONFIG_STACK_MODE;
        }
        let words = if raise { 9u16 } else { 8u16 };
        let mut req = Vec::with_capacity((words as usize) * 4);
        req.push(12); // ConfigureWindow
        req.push(0);
        req.extend_from_slice(&words.to_le_bytes());
        req.extend_from_slice(&win.to_le_bytes());
        req.extend_from_slice(&mask.to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes());
        req.extend_from_slice(&x.to_le_bytes());
        req.extend_from_slice(&y.to_le_bytes());
        req.extend_from_slice(&width.max(1).to_le_bytes());
        req.extend_from_slice(&height.max(1).to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes()); // border_width = 0
        if raise {
            req.extend_from_slice(&0u32.to_le_bytes()); // stack_mode = Above
        }
        self.queue_tx(&req);
    }

    fn send_synthetic_configure_notify(
        &mut self,
        win: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) {
        let mut ev = [0u8; 32];
        ev[0] = 22; // ConfigureNotify
        ev[4..8].copy_from_slice(&win.to_le_bytes()); // event
        ev[8..12].copy_from_slice(&win.to_le_bytes()); // window
        ev[16..18].copy_from_slice(&(x.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes());
        ev[18..20].copy_from_slice(&(y.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes());
        ev[20..22].copy_from_slice(&(width.clamp(1, u16::MAX as u32) as u16).to_le_bytes());
        ev[22..24].copy_from_slice(&(height.clamp(1, u16::MAX as u32) as u16).to_le_bytes());
        self.send_event(win, STRUCTURE_NOTIFY_MASK, &ev);
    }

    fn send_wm_protocol_message(&mut self, win: u32, protocol_atom: u32) {
        let mut ev = [0u8; 32];
        ev[0] = 33; // ClientMessage
        ev[1] = 32; // format = 32-bit
        ev[4..8].copy_from_slice(&win.to_le_bytes());
        ev[8..12].copy_from_slice(&self.atoms.wm_protocols.to_le_bytes());
        ev[12..16].copy_from_slice(&protocol_atom.to_le_bytes());
        ev[16..20].copy_from_slice(&0u32.to_le_bytes()); // CurrentTime
        self.send_event(win, 0, &ev);
    }

    fn send_event(&mut self, dest: u32, event_mask: u32, ev: &[u8; 32]) {
        let mut req = Vec::with_capacity(44);
        req.push(25); // SendEvent
        req.push(0); // propagate = false
        req.extend_from_slice(&11u16.to_le_bytes());
        req.extend_from_slice(&dest.to_le_bytes());
        req.extend_from_slice(&event_mask.to_le_bytes());
        req.extend_from_slice(ev);
        self.queue_tx(&req);
    }
}

impl AsFd for XwmClient {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

/// Encodes a freedesktop XSETTINGS 0.5 little-endian (`byte_order = 0`) integer property payload.
fn build_xsettings_blob(serial: u32, settings: &[(&str, i32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + settings.len() * 32);
    out.push(0); // LSBFirst per XSETTINGS 0.5 spec
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&(settings.len() as u32).to_le_bytes());
    for &(name, val) in settings {
        let nb = name.as_bytes();
        out.push(0); // XSettingsTypeInteger
        out.push(0); // unused
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(nb);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&val.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_exact_nb(sock: &UnixStreamFd, n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n);
        let mut tmp = [0u8; 4096];
        let mut fds = Vec::new();
        for _ in 0..200 {
            if out.len() >= n {
                break;
            }
            match sock.recv_bytes(&mut tmp, &mut fds) {
                Ok(k) if k > 0 => out.extend_from_slice(&tmp[..k]),
                _ => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
        out
    }

    #[test]
    fn xwm_handshake_composite_redirect_and_wl_surface_serial_pairing() {
        let (wm_sock, srv_sock) = UnixStreamFd::pair().unwrap();
        srv_sock.set_nonblocking(true).unwrap();

        let mut xwm = XwmClient::from_stream(wm_sock).unwrap();

        // 1. Mock Xwayland receives 12-byte little-endian setup header.
        let setup_req = read_exact_nb(&srv_sock, 12);
        assert_eq!(&setup_req[..4], &[b'l', 0, 11, 0]);

        // Send minimal valid X11 setup reply with root_window = 0x100, res_base = 0x200000.
        let mut setup_rep = vec![0u8; 80];
        setup_rep[0] = 1; // Success
        setup_rep[6..8].copy_from_slice(&18u16.to_le_bytes()); // (80 - 8) / 4 = 18 words
        setup_rep[12..16].copy_from_slice(&0x0020_0000u32.to_le_bytes());
        setup_rep[28] = 1; // 1 screen
        setup_rep[29] = 0; // 0 formats
        setup_rep[40..44].copy_from_slice(&0x0000_0100u32.to_le_bytes()); // root_window
        srv_sock.send_bytes(&setup_rep, &[]).unwrap();

        let mut actions = Vec::new();
        assert!(xwm.poll_once(&mut actions).unwrap());

        // 2. Send 16 replies: QueryExtension("Composite") + 15 InternAtom replies.
        let mut comp_rep = [0u8; 32];
        comp_rep[0] = 1;
        comp_rep[8] = 1; // present
        comp_rep[9] = 142; // major_opcode
        srv_sock.send_bytes(&comp_rep, &[]).unwrap();
        for idx in 0..ATOM_NAMES.len() {
            let mut rep = [0u8; 32];
            rep[0] = 1;
            rep[8..12].copy_from_slice(&((100 + idx) as u32).to_le_bytes());
            srv_sock.send_bytes(&rep, &[]).unwrap();
        }
        assert!(xwm.poll_once(&mut actions).unwrap());
        assert!(xwm.is_ready());

        // 3. Mock Xwayland sends CreateNotify + WL_SURFACE_SERIAL ClientMessage for X11 window 0x4001.
        let mut create_ev = [0u8; 32];
        create_ev[0] = 16; // CreateNotify
        create_ev[8..12].copy_from_slice(&0x4001u32.to_le_bytes());
        create_ev[12..14].copy_from_slice(&10i16.to_le_bytes());
        create_ev[14..16].copy_from_slice(&20i16.to_le_bytes());
        create_ev[16..18].copy_from_slice(&800u16.to_le_bytes());
        create_ev[18..20].copy_from_slice(&600u16.to_le_bytes());
        create_ev[22] = 0; // managed (not override-redirect)
        srv_sock.send_bytes(&create_ev, &[]).unwrap();

        let mut cm_ev = [0u8; 32];
        cm_ev[0] = 33; // ClientMessage
        cm_ev[1] = 32;
        cm_ev[4..8].copy_from_slice(&0x4001u32.to_le_bytes());
        cm_ev[8..12].copy_from_slice(&104u32.to_le_bytes()); // WL_SURFACE_SERIAL (index 4 -> 104)
        cm_ev[12..16].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        cm_ev[16..20].copy_from_slice(&0x0000_0001u32.to_le_bytes());
        srv_sock.send_bytes(&cm_ev, &[]).unwrap();

        assert!(xwm.poll_once(&mut actions).unwrap());
        assert!(actions.contains(&XwmAction::PairSurfaceSerial {
            x11_win: 0x4001,
            serial: 0x0000_0001_1234_5678,
            override_redirect: false,
            x: 10,
            y: 20,
        }));

        // 4. Tiling configuration emits ConfigureWindow + ConfigureNotify and records tiled rect.
        let tile = Rect {
            x: 8,
            y: 56,
            width: 1908,
            height: 2096,
        };
        xwm.configure_tiled_window(0x4001, tile);
        assert_eq!(xwm.window(0x4001).unwrap().aether_tiled_rect, Some(tile));

        // 5. HiDPI XSETTINGS payload encodes LSBFirst header and 4-byte aligned integer entries.
        let blob = build_xsettings_blob(
            1,
            &[
                ("Gdk/WindowScalingFactor", 2),
                ("Xft/DPI", 192 * 1024),
            ],
        );
        assert_eq!(blob[0], 0); // LSBFirst
        assert_eq!(u32::from_le_bytes(blob[4..8].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(blob[8..12].try_into().unwrap()), 2);
        assert_eq!(blob.len() % 4, 0);
        xwm.set_hidpi_scale(2);
        let drained = read_exact_nb(&srv_sock, 16);
        assert!(!drained.is_empty());
    }
}
