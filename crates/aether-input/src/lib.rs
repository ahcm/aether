#![forbid(unsafe_code)]

//! Linux `evdev` (`/dev/input/event*`) hardware input ingestion, pointer clamping,
//! modifier tracking, VT-switch chord detection, and US QWERTY keymap translation.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use aether_wire::{Epoll, InputEvent, SyncFence, evdev_get_key_state, evdev_set_grab};

/// Size of Linux 64-bit `struct input_event` (tv_sec: i64, tv_usec: i64, type: u16, code: u16, value: i32).
pub const EVDEV_EVENT_SIZE: usize = 24;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0x00;
pub const SYN_DROPPED: u16 = 0x03;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const REL_WHEEL_HI_RES: u16 = 0x0B;
pub const REL_HWHEEL_HI_RES: u16 = 0x0C;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;
pub const BTN_FORWARD: u16 = 0x115;
pub const BTN_BACK: u16 = 0x116;
pub const BTN_TASK: u16 = 0x117;
pub const BTN_TOUCH: u16 = 0x14A;

pub const KEY_BACKSPACE: u16 = 14;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_RIGHTSHIFT: u16 = 54;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_RIGHTCTRL: u16 = 97;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_RIGHTALT: u16 = 100;
pub const KEY_MUTE: u16 = 113;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_PAUSE: u16 = 119;
pub const KEY_LEFTMETA: u16 = 125;
pub const KEY_RIGHTMETA: u16 = 126;
pub const KEY_STOP: u16 = 128;
pub const KEY_SCREENLOCK: u16 = 152;
pub const KEY_NEXTSONG: u16 = 163;
pub const KEY_PLAYPAUSE: u16 = 164;
pub const KEY_PREVIOUSSONG: u16 = 165;
pub const KEY_STOPCD: u16 = 166;
pub const KEY_PLAY: u16 = 207;
pub const KEY_MICMUTE: u16 = 248;

pub const MOD_SHIFT: u16 = 1 << 0;
pub const MOD_CTRL: u16 = 1 << 1;
pub const MOD_ALT: u16 = 1 << 2;
pub const MOD_SUPER: u16 = 1 << 3;
pub const MOD_ALTGR: u16 = 1 << 4;
/// Wildcard modifier mask for `RegisterHotkey`: matches the keycode regardless of held modifiers.
pub const MOD_ANY: u16 = 0xFFFF;

const O_NONBLOCK: i32 = 0o4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEvdevEvent {
    pub tv_sec: i64,
    pub tv_usec: i64,
    pub ev_type: u16,
    pub code: u16,
    pub value: i32,
}

impl RawEvdevEvent {
    pub fn from_bytes(b: &[u8; EVDEV_EVENT_SIZE]) -> Self {
        Self {
            tv_sec: i64::from_ne_bytes(b[0..8].try_into().unwrap()),
            tv_usec: i64::from_ne_bytes(b[8..16].try_into().unwrap()),
            ev_type: u16::from_ne_bytes(b[16..18].try_into().unwrap()),
            code: u16::from_ne_bytes(b[18..20].try_into().unwrap()),
            value: i32::from_ne_bytes(b[20..24].try_into().unwrap()),
        }
    }

    pub fn to_bytes(self) -> [u8; EVDEV_EVENT_SIZE] {
        let mut out = [0u8; EVDEV_EVENT_SIZE];
        out[0..8].copy_from_slice(&self.tv_sec.to_ne_bytes());
        out[8..16].copy_from_slice(&self.tv_usec.to_ne_bytes());
        out[16..18].copy_from_slice(&self.ev_type.to_ne_bytes());
        out[18..20].copy_from_slice(&self.code.to_ne_bytes());
        out[20..24].copy_from_slice(&self.value.to_ne_bytes());
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputAction {
    Compositor(InputEvent),
    SwitchVt(u8),
    TerminateSession,
}

/// Stateful translator converting Linux `evdev` streams into clamped Aether `InputEvent`s
/// and compositor VT-switch chords.
pub struct EvdevTranslator {
    output_width: i32,
    output_height: i32,
    pointer_x: i32,
    pointer_y: i32,
    pending_dx: i32,
    pending_dy: i32,
    pending_wheel_v: i32,
    pending_wheel_h: i32,
    pending_hi_res_v: bool,
    pending_hi_res_h: bool,
    abs_max_x: i32,
    abs_max_y: i32,
    touch_active: bool,
    mt_last_x: Option<i32>,
    mt_last_y: Option<i32>,
    /// Tracks left/right modifier keys individually so releasing one side does not clear the other.
    mod_keys: u8,
    modifiers: u16,
    /// Per-device pressed keyboard keycodes so a mouse `SYN_DROPPED` never clears keyboard state.
    dev_held_keys: HashMap<usize, Vec<u16>>,
    natural_scroll: bool,
}

impl EvdevTranslator {
    pub fn new(output_width: u32, output_height: u32) -> Self {
        Self {
            output_width: output_width.max(1) as i32,
            output_height: output_height.max(1) as i32,
            pointer_x: (output_width / 2) as i32,
            pointer_y: (output_height / 2) as i32,
            pending_dx: 0,
            pending_dy: 0,
            pending_wheel_v: 0,
            pending_wheel_h: 0,
            pending_hi_res_v: false,
            pending_hi_res_h: false,
            abs_max_x: 32767,
            abs_max_y: 32767,
            touch_active: false,
            mt_last_x: None,
            mt_last_y: None,
            mod_keys: 0,
            modifiers: 0,
            dev_held_keys: HashMap::new(),
            natural_scroll: false,
        }
    }

    pub fn set_natural_scroll(&mut self, enabled: bool) {
        self.natural_scroll = enabled;
    }

    pub fn natural_scroll(&self) -> bool {
        self.natural_scroll
    }

    pub fn reset_modifiers(&mut self) {
        self.mod_keys = 0;
        self.modifiers = 0;
        self.dev_held_keys.clear();
    }

    /// Synthesizes key-up actions for all currently held keys across all devices and resets modifiers.
    pub fn release_all_keys(&mut self, out: &mut Vec<InputAction>) {
        let mut released: Vec<u16> = Vec::new();
        for keys in self.dev_held_keys.values_mut() {
            for code in keys.drain(..) {
                if !released.contains(&code) {
                    released.push(code);
                }
            }
        }
        self.mod_keys = 0;
        self.modifiers = 0;
        for code in released {
            out.push(InputAction::Compositor(InputEvent::Key {
                keycode: u32::from(code),
                modifiers: 0,
                pressed: false,
            }));
        }
    }

    fn key_held_on_other_device(&self, exclude_dev: usize, code: u16) -> bool {
        self.dev_held_keys
            .iter()
            .any(|(&did, keys)| did != exclude_dev && keys.contains(&code))
    }

    fn recompute_modifiers_from_held(&mut self) {
        let mut bits = 0u8;
        for keys in self.dev_held_keys.values() {
            for &code in keys {
                bits |= modifier_key_bit(code);
            }
        }
        self.mod_keys = bits;
        self.modifiers = mod_bits_to_mask(bits);
    }

    /// Reconciles one device's held keyboard keys after `SYN_DROPPED` without disturbing other devices.
    /// When `kernel_keybits` (`EVIOCGKEY`) is available, synchronizes to exact kernel state; otherwise
    /// releases only keys previously held on `dev_id`.
    pub fn reconcile_device_keys(
        &mut self,
        dev_id: usize,
        kernel_keybits: Option<&[u8; 96]>,
        out: &mut Vec<InputAction>,
    ) {
        let prev = self.dev_held_keys.remove(&dev_id).unwrap_or_default();
        let mut next_held = Vec::new();
        let mut to_release = Vec::new();
        let mut to_press = Vec::new();

        if let Some(bits) = kernel_keybits {
            for &code in &prev {
                let idx = usize::from(code);
                let still_down = idx < bits.len() * 8 && (bits[idx / 8] & (1u8 << (idx % 8))) != 0;
                if still_down {
                    next_held.push(code);
                } else {
                    to_release.push(code);
                }
            }
            // Scan standard keyboard keycodes (1..248) for newly pressed keys missed during drop.
            for code in 1u16..248 {
                let idx = usize::from(code);
                let is_down = (bits[idx / 8] & (1u8 << (idx % 8))) != 0;
                if is_down && !next_held.contains(&code) {
                    next_held.push(code);
                    to_press.push(code);
                }
            }
        } else {
            to_release = prev;
        }

        if !next_held.is_empty() {
            self.dev_held_keys.insert(dev_id, next_held);
        }
        self.recompute_modifiers_from_held();

        for code in to_release {
            if !self.key_held_on_other_device(dev_id, code) {
                out.push(InputAction::Compositor(InputEvent::Key {
                    keycode: u32::from(code),
                    modifiers: self.modifiers,
                    pressed: false,
                }));
            }
        }
        for code in to_press {
            if !self.key_held_on_other_device(dev_id, code) {
                out.push(InputAction::Compositor(InputEvent::Key {
                    keycode: u32::from(code),
                    modifiers: self.modifiers,
                    pressed: true,
                }));
            }
        }
    }

    pub fn pointer_pos(&self) -> (i32, i32) {
        (self.pointer_x, self.pointer_y)
    }

    pub fn modifiers(&self) -> u16 {
        self.modifiers
    }

    pub fn feed_event(&mut self, ev: RawEvdevEvent, out: &mut Vec<InputAction>) {
        self.feed_event_from(0, ev, None, out);
    }

    /// Translates one evdev event tagged with source device index `dev_id`.
    /// When `SYN_DROPPED` is observed, reconciles only `dev_id` using `kernel_keybits` (if given).
    pub fn feed_event_from(
        &mut self,
        dev_id: usize,
        ev: RawEvdevEvent,
        kernel_keybits: Option<&[u8; 96]>,
        out: &mut Vec<InputAction>,
    ) {
        match ev.ev_type {
            EV_REL => match ev.code {
                REL_X => self.pending_dx = self.pending_dx.saturating_add(ev.value),
                REL_Y => self.pending_dy = self.pending_dy.saturating_add(ev.value),
                // Linux evdev +REL_WHEEL is up; negate to Wayland sign (+vertical = down).
                REL_WHEEL_HI_RES => {
                    if !self.pending_hi_res_v {
                        self.pending_wheel_v = 0;
                        self.pending_hi_res_v = true;
                    }
                    self.pending_wheel_v = self.pending_wheel_v.saturating_sub(ev.value);
                }
                REL_WHEEL if !self.pending_hi_res_v => {
                    self.pending_wheel_v =
                        self.pending_wheel_v.saturating_sub(ev.value.saturating_mul(120));
                }
                REL_HWHEEL_HI_RES => {
                    if !self.pending_hi_res_h {
                        self.pending_wheel_h = 0;
                        self.pending_hi_res_h = true;
                    }
                    self.pending_wheel_h = self.pending_wheel_h.saturating_add(ev.value);
                }
                REL_HWHEEL if !self.pending_hi_res_h => {
                    self.pending_wheel_h =
                        self.pending_wheel_h.saturating_add(ev.value.saturating_mul(120));
                }
                _ => {}
            },
            EV_ABS => match ev.code {
                ABS_MT_TRACKING_ID => {
                    if ev.value < 0 {
                        self.touch_active = false;
                        self.mt_last_x = None;
                        self.mt_last_y = None;
                    } else {
                        self.touch_active = true;
                        self.mt_last_x = None;
                        self.mt_last_y = None;
                    }
                }
                ABS_MT_POSITION_X => {
                    if let Some(prev) = self.mt_last_x {
                        // Relative touchpad movement with gentle divisor for smooth cursor motion.
                        self.pending_dx = self.pending_dx.saturating_add((ev.value - prev) / 2);
                    }
                    self.mt_last_x = Some(ev.value);
                }
                ABS_MT_POSITION_Y => {
                    if let Some(prev) = self.mt_last_y {
                        self.pending_dy = self.pending_dy.saturating_add((ev.value - prev) / 2);
                    }
                    self.mt_last_y = Some(ev.value);
                }
                ABS_X if !self.touch_active => {
                    let scaled = ((ev.value.max(0) as i64) * (self.output_width as i64))
                        / (self.abs_max_x.max(1) as i64);
                    self.pointer_x = (scaled as i32).clamp(0, self.output_width - 1);
                    out.push(InputAction::Compositor(InputEvent::PointerMove {
                        x: self.pointer_x,
                        y: self.pointer_y,
                    }));
                }
                ABS_Y if !self.touch_active => {
                    let scaled = ((ev.value.max(0) as i64) * (self.output_height as i64))
                        / (self.abs_max_y.max(1) as i64);
                    self.pointer_y = (scaled as i32).clamp(0, self.output_height - 1);
                    out.push(InputAction::Compositor(InputEvent::PointerMove {
                        x: self.pointer_x,
                        y: self.pointer_y,
                    }));
                }
                _ => {}
            },
            EV_SYN => {
                if ev.code == SYN_DROPPED {
                    self.pending_dx = 0;
                    self.pending_dy = 0;
                    self.pending_wheel_v = 0;
                    self.pending_wheel_h = 0;
                    self.pending_hi_res_v = false;
                    self.pending_hi_res_h = false;
                    self.reconcile_device_keys(dev_id, kernel_keybits, out);
                    return;
                }
                if self.pending_dx != 0 || self.pending_dy != 0 {
                    self.pointer_x = (self.pointer_x + self.pending_dx).clamp(0, self.output_width - 1);
                    self.pointer_y = (self.pointer_y + self.pending_dy).clamp(0, self.output_height - 1);
                    self.pending_dx = 0;
                    self.pending_dy = 0;
                    out.push(InputAction::Compositor(InputEvent::PointerMove {
                        x: self.pointer_x,
                        y: self.pointer_y,
                    }));
                }
                if self.pending_wheel_v != 0 || self.pending_wheel_h != 0 {
                    let (vertical, horizontal) = if self.natural_scroll {
                        (
                            self.pending_wheel_v.saturating_neg(),
                            self.pending_wheel_h.saturating_neg(),
                        )
                    } else {
                        (self.pending_wheel_v, self.pending_wheel_h)
                    };
                    self.pending_wheel_v = 0;
                    self.pending_wheel_h = 0;
                    out.push(InputAction::Compositor(InputEvent::PointerAxis {
                        vertical,
                        horizontal,
                    }));
                }
                self.pending_hi_res_v = false;
                self.pending_hi_res_h = false;
            }
            EV_KEY => {
                // Ignore kernel autorepeat (value == 2); Wayland clients handle repeat via repeat_info.
                if ev.value == 2 {
                    return;
                }
                let pressed = ev.value != 0;
                if ev.code == BTN_TOUCH {
                    self.touch_active = pressed;
                    if !pressed {
                        self.mt_last_x = None;
                        self.mt_last_y = None;
                    }
                    return;
                }
                if (BTN_LEFT..=BTN_TASK).contains(&ev.code) {
                    out.push(InputAction::Compositor(InputEvent::PointerButton {
                        button: u32::from(ev.code),
                        pressed,
                    }));
                    return;
                }
                if pressed {
                    let dev_keys = self.dev_held_keys.entry(dev_id).or_default();
                    if !dev_keys.contains(&ev.code) {
                        dev_keys.push(ev.code);
                    }
                } else if let Some(dev_keys) = self.dev_held_keys.get_mut(&dev_id) {
                    dev_keys.retain(|&k| k != ev.code);
                }
                self.recompute_modifiers_from_held();

                // Detect Ctrl+Alt+Backspace (session kill) and Ctrl+Alt+F1..F12 (VT switch).
                let has_ctrl = (self.modifiers & MOD_CTRL) != 0;
                let has_alt = (self.modifiers & (MOD_ALT | MOD_ALTGR)) != 0;
                if pressed && has_ctrl && has_alt {
                    if ev.code == KEY_BACKSPACE {
                        out.push(InputAction::TerminateSession);
                        return;
                    }
                    if let Some(vt) = fn_key_to_vt(ev.code) {
                        out.push(InputAction::SwitchVt(vt));
                        return;
                    }
                }
                out.push(InputAction::Compositor(InputEvent::Key {
                    keycode: u32::from(ev.code),
                    modifiers: self.modifiers,
                    pressed,
                }));
            }
            _ => {}
        }
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) -> Vec<InputAction> {
        let mut out = Vec::new();
        for chunk in bytes.chunks_exact(EVDEV_EVENT_SIZE) {
            let arr: &[u8; EVDEV_EVENT_SIZE] = chunk.try_into().unwrap();
            self.feed_event(RawEvdevEvent::from_bytes(arr), &mut out);
        }
        out
    }
}

fn modifier_key_bit(code: u16) -> u8 {
    match code {
        KEY_LEFTSHIFT => 1 << 0,
        KEY_RIGHTSHIFT => 1 << 1,
        KEY_LEFTCTRL => 1 << 2,
        KEY_RIGHTCTRL => 1 << 3,
        KEY_LEFTALT => 1 << 4,
        KEY_RIGHTALT => 1 << 5,
        KEY_LEFTMETA => 1 << 6,
        KEY_RIGHTMETA => 1 << 7,
        _ => 0,
    }
}

fn mod_bits_to_mask(bits: u8) -> u16 {
    let mut m = 0u16;
    if (bits & ((1 << 0) | (1 << 1))) != 0 {
        m |= MOD_SHIFT;
    }
    if (bits & ((1 << 2) | (1 << 3))) != 0 {
        m |= MOD_CTRL;
    }
    if (bits & (1 << 4)) != 0 {
        m |= MOD_ALT;
    }
    if (bits & (1 << 5)) != 0 {
        m |= MOD_ALTGR;
    }
    if (bits & ((1 << 6) | (1 << 7))) != 0 {
        m |= MOD_SUPER;
    }
    m
}

fn fn_key_to_vt(code: u16) -> Option<u8> {
    match code {
        59..=68 => Some((code - 58) as u8), // F1..F10 -> VT 1..10
        87 => Some(11),
        88 => Some(12),
        _ => None,
    }
}

/// Manages a set of non-blocking `/dev/input/event*` devices for `epoll` integration.
pub struct EvdevHub {
    devices: Vec<File>,
    mice_fallback: Option<File>,
    mice_prev_buttons: u8,
    translator: EvdevTranslator,
}

impl EvdevHub {
    pub fn new(output_width: u32, output_height: u32) -> Self {
        Self {
            devices: Vec::new(),
            mice_fallback: None,
            mice_prev_buttons: 0,
            translator: EvdevTranslator::new(output_width, output_height),
        }
    }

    pub fn add_device(&mut self, path: &Path) -> io::Result<()> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(path)?;
        self.devices.push(file);
        Ok(())
    }

    /// Scans `/dev/input/event*` and attaches all readable input devices.
    /// Falls back to `/dev/input/mice` if no `event*` devices are readable.
    pub fn add_all_readable(&mut self) -> (usize, usize) {
        let mut added = 0usize;
        let mut denied = 0usize;
        if let Ok(entries) = std::fs::read_dir("/dev/input") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("event") {
                    match self.add_device(&entry.path()) {
                        Ok(()) => added += 1,
                        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => denied += 1,
                        Err(_) => {}
                    }
                }
            }
        }
        if added == 0 {
            if let Ok(f) = OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open("/dev/input/mice")
            {
                self.mice_fallback = Some(f);
                added += 1;
            }
        }
        (added, denied)
    }

    pub fn fds(&self) -> Vec<BorrowedFd<'_>> {
        let mut out: Vec<BorrowedFd<'_>> = self.devices.iter().map(|f| f.as_fd()).collect();
        if let Some(ref m) = self.mice_fallback {
            out.push(m.as_fd());
        }
        out
    }

    pub fn reset_modifiers(&mut self) {
        self.translator.reset_modifiers();
    }

    pub fn release_all_keys(&mut self) -> Vec<InputAction> {
        let mut out = Vec::new();
        self.translator.release_all_keys(&mut out);
        out
    }

    pub fn set_natural_scroll(&mut self, enabled: bool) {
        self.translator.set_natural_scroll(enabled);
    }

    /// Acquires or releases exclusive `EVIOCGRAB` on all opened `/dev/input/event*` devices.
    /// Returns the number of devices updated successfully.
    pub fn set_grab(&self, grab: bool) -> usize {
        let mut count = 0usize;
        for dev in &self.devices {
            if evdev_set_grab(dev.as_fd(), grab).is_ok() {
                count += 1;
            }
        }
        count
    }

    pub fn poll_actions(&mut self) -> Vec<InputAction> {
        let mut actions = Vec::new();
        let mut buf = [0u8; EVDEV_EVENT_SIZE * 64];
        let mut keybits = [0u8; 96];
        for (dev_idx, dev) in self.devices.iter_mut().enumerate() {
            loop {
                match dev.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for chunk in buf[..n].chunks_exact(EVDEV_EVENT_SIZE) {
                            let arr: &[u8; EVDEV_EVENT_SIZE] = chunk.try_into().unwrap();
                            let ev = RawEvdevEvent::from_bytes(arr);
                            let live_bits = if ev.ev_type == EV_SYN && ev.code == SYN_DROPPED {
                                evdev_get_key_state(dev.as_fd(), &mut keybits)
                                    .ok()
                                    .map(|()| &keybits)
                            } else {
                                None
                            };
                            self.translator
                                .feed_event_from(dev_idx, ev, live_bits, &mut actions);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        if let Some(ref mut mice) = self.mice_fallback {
            let mut pkt = [0u8; 3 * 16];
            loop {
                match mice.read(&mut pkt) {
                    Ok(0) => break,
                    Ok(n) => {
                        for chunk in pkt[..n].chunks_exact(3) {
                            let btns = chunk[0] & 0x07;
                            let dx = chunk[1] as i8 as i32;
                            // PS/2 Y axis is inverted relative to screen coordinates.
                            let dy = -(chunk[2] as i8 as i32);
                            if dx != 0 || dy != 0 {
                                self.translator.feed_event(
                                    RawEvdevEvent {
                                        tv_sec: 0,
                                        tv_usec: 0,
                                        ev_type: EV_REL,
                                        code: REL_X,
                                        value: dx,
                                    },
                                    &mut actions,
                                );
                                self.translator.feed_event(
                                    RawEvdevEvent {
                                        tv_sec: 0,
                                        tv_usec: 0,
                                        ev_type: EV_REL,
                                        code: REL_Y,
                                        value: dy,
                                    },
                                    &mut actions,
                                );
                                self.translator.feed_event(
                                    RawEvdevEvent {
                                        tv_sec: 0,
                                        tv_usec: 0,
                                        ev_type: EV_SYN,
                                        code: 0,
                                        value: 0,
                                    },
                                    &mut actions,
                                );
                            }
                            for (bit, code) in [(1u8, BTN_LEFT), (2, BTN_RIGHT), (4, BTN_MIDDLE)] {
                                let was = (self.mice_prev_buttons & bit) != 0;
                                let now = (btns & bit) != 0;
                                if was != now {
                                    actions.push(InputAction::Compositor(
                                        InputEvent::PointerButton {
                                            button: u32::from(code),
                                            pressed: now,
                                        },
                                    ));
                                }
                            }
                            self.mice_prev_buttons = btns;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        actions
    }
}

enum EvdevCmd {
    SetGrab(bool),
    ResetModifiers,
    ReleaseAllKeys,
}

fn push_coalesced_action(queue: &mut VecDeque<InputAction>, action: InputAction) {
    match action {
        InputAction::Compositor(InputEvent::PointerMove { x, y }) => {
            if let Some(InputAction::Compositor(InputEvent::PointerMove { x: bx, y: by })) =
                queue.back_mut()
            {
                *bx = x;
                *by = y;
                return;
            }
            if queue.len() < 512 {
                queue.push_back(action);
            }
        }
        InputAction::Compositor(InputEvent::PointerAxis {
            vertical,
            horizontal,
        }) => {
            if let Some(InputAction::Compositor(InputEvent::PointerAxis {
                vertical: bv,
                horizontal: bh,
            })) = queue.back_mut()
            {
                *bv = bv.saturating_add(vertical);
                *bh = bh.saturating_add(horizontal);
                return;
            }
            if queue.len() < 512 {
                queue.push_back(action);
            }
        }
        _ => {
            if queue.len() >= 512 {
                if let Some(pos) = queue
                    .iter()
                    .position(|a| matches!(a, InputAction::Compositor(InputEvent::PointerMove { .. })))
                {
                    queue.remove(pos);
                }
            }
            if queue.len() < 2048 {
                queue.push_back(action);
            }
        }
    }
}

/// Real-time background `evdev` reader thread isolated from Vulkan/KMS present stalls.
///
/// Continuously drains `/dev/input/event*` via its own `epoll` instance so 4000–8000 Hz gaming
/// mice and keyboards never overflow the kernel 64-event ring buffer during 4K frame composition.
pub struct ThreadedEvdevHub {
    queue: Arc<Mutex<VecDeque<InputAction>>>,
    cmds: Arc<Mutex<VecDeque<EvdevCmd>>>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    cmd_wake: Arc<SyncFence>,
    out_wake: Arc<SyncFence>,
    has_devices: bool,
    worker: Option<JoinHandle<()>>,
}

impl ThreadedEvdevHub {
    pub fn start(mut hub: EvdevHub) -> io::Result<Self> {
        let has_devices = !hub.fds().is_empty();
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(64)));
        let cmds = Arc::new(Mutex::new(VecDeque::new()));
        let paused = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let cmd_wake = Arc::new(SyncFence::create()?);
        let out_wake = Arc::new(SyncFence::create()?);

        let q_bg = Arc::clone(&queue);
        let cmds_bg = Arc::clone(&cmds);
        let paused_bg = Arc::clone(&paused);
        let stop_bg = Arc::clone(&stop);
        let cmd_wake_bg = Arc::clone(&cmd_wake);
        let out_wake_bg = Arc::clone(&out_wake);

        let worker = thread::Builder::new()
            .name("aether-evdev".to_owned())
            .spawn(move || {
                let Ok(mut epoll) = Epoll::create() else {
                    return;
                };
                {
                    let mut fds = hub.fds();
                    fds.push(cmd_wake_bg.as_fd());
                    let _ = epoll.sync_fds(&fds);
                }
                while !stop_bg.load(Ordering::Acquire) {
                    let _ = epoll.wait(25);
                    let _ = cmd_wake_bg.drain();

                    let pending_cmds: Vec<EvdevCmd> = cmds_bg
                        .lock()
                        .map(|mut c| c.drain(..).collect())
                        .unwrap_or_default();
                    let mut emitted = Vec::new();
                    for cmd in pending_cmds {
                        match cmd {
                            EvdevCmd::SetGrab(g) => {
                                let _ = hub.set_grab(g);
                            }
                            EvdevCmd::ResetModifiers => hub.reset_modifiers(),
                            EvdevCmd::ReleaseAllKeys => {
                                emitted.extend(hub.release_all_keys());
                            }
                        }
                    }

                    let polled = hub.poll_actions();
                    if !paused_bg.load(Ordering::Acquire) {
                        emitted.extend(polled);
                    }

                    if !emitted.is_empty() {
                        if let Ok(mut q) = q_bg.lock() {
                            for act in emitted {
                                push_coalesced_action(&mut q, act);
                            }
                        }
                        let _ = out_wake_bg.signal();
                    }
                }
            })?;

        Ok(Self {
            queue,
            cmds,
            paused,
            stop,
            cmd_wake,
            out_wake,
            has_devices,
            worker: Some(worker),
        })
    }

    pub fn has_devices(&self) -> bool {
        self.has_devices
    }

    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.out_wake.as_fd()
    }

    /// When paused (e.g., while switched to another VT), evdev devices continue to be drained
    /// and discarded so foreign VT keystrokes do not queue into Aether.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn set_grab(&self, grab: bool) {
        if let Ok(mut c) = self.cmds.lock() {
            c.push_back(EvdevCmd::SetGrab(grab));
        }
        let _ = self.cmd_wake.signal();
    }

    pub fn reset_modifiers(&self) {
        if let Ok(mut c) = self.cmds.lock() {
            c.push_back(EvdevCmd::ResetModifiers);
        }
        let _ = self.cmd_wake.signal();
    }

    pub fn release_all_keys(&self) {
        if let Ok(mut c) = self.cmds.lock() {
            c.push_back(EvdevCmd::ReleaseAllKeys);
        }
        let _ = self.cmd_wake.signal();
    }

    pub fn drain_actions(&self) -> Vec<InputAction> {
        let _ = self.out_wake.drain();
        self.queue
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }
}

impl Drop for ThreadedEvdevHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.cmd_wake.signal();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// US QWERTY `evdev` keycode to ASCII character translator.
pub fn evdev_to_char(keycode: u32, modifiers: u16) -> Option<char> {
    let shift = (modifiers & MOD_SHIFT) != 0;
    let c = match keycode {
        2 => if shift { '!' } else { '1' },
        3 => if shift { '@' } else { '2' },
        4 => if shift { '#' } else { '3' },
        5 => if shift { '$' } else { '4' },
        6 => if shift { '%' } else { '5' },
        7 => if shift { '^' } else { '6' },
        8 => if shift { '&' } else { '7' },
        9 => if shift { '*' } else { '8' },
        10 => if shift { '(' } else { '9' },
        11 => if shift { ')' } else { '0' },
        12 => if shift { '_' } else { '-' },
        13 => if shift { '+' } else { '=' },
        16 => if shift { 'Q' } else { 'q' },
        17 => if shift { 'W' } else { 'w' },
        18 => if shift { 'E' } else { 'e' },
        19 => if shift { 'R' } else { 'r' },
        20 => if shift { 'T' } else { 't' },
        21 => if shift { 'Y' } else { 'y' },
        22 => if shift { 'U' } else { 'u' },
        23 => if shift { 'I' } else { 'i' },
        24 => if shift { 'O' } else { 'o' },
        25 => if shift { 'P' } else { 'p' },
        28 => '\n',
        30 => if shift { 'A' } else { 'a' },
        31 => if shift { 'S' } else { 's' },
        32 => if shift { 'D' } else { 'd' },
        33 => if shift { 'F' } else { 'f' },
        34 => if shift { 'G' } else { 'g' },
        35 => if shift { 'H' } else { 'h' },
        36 => if shift { 'J' } else { 'j' },
        37 => if shift { 'K' } else { 'k' },
        38 => if shift { 'L' } else { 'l' },
        44 => if shift { 'Z' } else { 'z' },
        45 => if shift { 'X' } else { 'x' },
        46 => if shift { 'C' } else { 'c' },
        47 => if shift { 'V' } else { 'v' },
        48 => if shift { 'B' } else { 'b' },
        49 => if shift { 'N' } else { 'n' },
        50 => if shift { 'M' } else { 'm' },
        57 => ' ',
        _ => return None,
    };
    Some(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_pointer_clamping_modifiers_keymap_and_vt_switch() {
        let mut tr = EvdevTranslator::new(800, 600);
        let events = [
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_REL,
                code: REL_X,
                value: 1000,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_REL,
                code: REL_Y,
                value: -900,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_SYN,
                code: 0,
                value: 0,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 1,
                ev_type: EV_KEY,
                code: BTN_LEFT,
                value: 1,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 2,
                ev_type: EV_KEY,
                code: KEY_LEFTCTRL,
                value: 1,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 3,
                ev_type: EV_KEY,
                code: KEY_LEFTALT,
                value: 1,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 4,
                ev_type: EV_KEY,
                code: 60, // F2
                value: 1,
            },
        ];

        let mut raw = Vec::new();
        for ev in events {
            raw.extend_from_slice(&ev.to_bytes());
        }
        let actions = tr.feed_bytes(&raw);
        assert_eq!(
            actions[0],
            InputAction::Compositor(InputEvent::PointerMove { x: 799, y: 0 })
        );
        assert_eq!(
            actions[1],
            InputAction::Compositor(InputEvent::PointerButton {
                button: u32::from(BTN_LEFT),
                pressed: true
            })
        );
        assert_eq!(*actions.last().unwrap(), InputAction::SwitchVt(2));

        assert_eq!(evdev_to_char(30, 0), Some('a'));
        assert_eq!(evdev_to_char(30, MOD_SHIFT), Some('A'));
    }

    #[test]
    fn evdev_multitouch_touchpad_moves_cursor_relatively() {
        let mut tr = EvdevTranslator::new(800, 600);
        let events = [
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_ABS,
                code: ABS_MT_TRACKING_ID,
                value: 1,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_ABS,
                code: ABS_MT_POSITION_X,
                value: 100,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_ABS,
                code: ABS_MT_POSITION_Y,
                value: 200,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_SYN,
                code: 0,
                value: 0,
            },
            // Slide finger +40 in X, -20 in Y -> cursor shifts (+20, -10) from center (400, 300).
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 1,
                ev_type: EV_ABS,
                code: ABS_MT_POSITION_X,
                value: 140,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 1,
                ev_type: EV_ABS,
                code: ABS_MT_POSITION_Y,
                value: 180,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 1,
                ev_type: EV_SYN,
                code: 0,
                value: 0,
            },
        ];
        let mut raw = Vec::new();
        for ev in events {
            raw.extend_from_slice(&ev.to_bytes());
        }
        let actions = tr.feed_bytes(&raw);
        assert_eq!(
            actions,
            vec![InputAction::Compositor(InputEvent::PointerMove {
                x: 420,
                y: 290
            })]
        );
    }

    #[test]
    fn evdev_ctrl_alt_backspace_terminates_and_repeat_is_filtered() {
        let mut tr = EvdevTranslator::new(800, 600);
        let events = [
            // Kernel autorepeat (value == 2) must be ignored.
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_KEY,
                code: 30,
                value: 2,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 1,
                ev_type: EV_KEY,
                code: KEY_LEFTCTRL,
                value: 1,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 2,
                ev_type: EV_KEY,
                code: KEY_LEFTALT,
                value: 1,
            },
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 3,
                ev_type: EV_KEY,
                code: KEY_BACKSPACE,
                value: 1,
            },
        ];
        let mut raw = Vec::new();
        for ev in events {
            raw.extend_from_slice(&ev.to_bytes());
        }
        let actions = tr.feed_bytes(&raw);
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[2], InputAction::TerminateSession);
    }

    #[test]
    fn evdev_tracks_left_and_right_modifiers_independently() {
        let mut tr = EvdevTranslator::new(800, 600);
        let mut out = Vec::new();
        tr.feed_event(
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 0,
                ev_type: EV_KEY,
                code: KEY_LEFTCTRL,
                value: 1,
            },
            &mut out,
        );
        tr.feed_event(
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 1,
                ev_type: EV_KEY,
                code: KEY_RIGHTCTRL,
                value: 1,
            },
            &mut out,
        );
        // Releasing left Ctrl while right Ctrl stays held must preserve MOD_CTRL.
        tr.feed_event(
            RawEvdevEvent {
                tv_sec: 1,
                tv_usec: 2,
                ev_type: EV_KEY,
                code: KEY_LEFTCTRL,
                value: 0,
            },
            &mut out,
        );
        assert_eq!(tr.modifiers(), MOD_CTRL);
        tr.reset_modifiers();
        assert_eq!(tr.modifiers(), 0);
    }

    #[test]
    fn evdev_wheel_hi_res_deduplicates_legacy_and_supports_side_buttons() {
        let mut tr = EvdevTranslator::new(3840, 2160);
        let mut out = Vec::new();
        // Kernel emits both REL_WHEEL (-1 = down) and REL_WHEEL_HI_RES (-120 = down) before SYN.
        for (ty, code, val) in [
            (EV_REL, REL_WHEEL, -1),
            (EV_REL, REL_WHEEL_HI_RES, -120),
            (EV_REL, REL_HWHEEL_HI_RES, 60),
            (EV_SYN, 0, 0),
            (EV_KEY, BTN_SIDE, 1),
        ] {
            tr.feed_event(
                RawEvdevEvent {
                    tv_sec: 1,
                    tv_usec: 0,
                    ev_type: ty,
                    code,
                    value: val,
                },
                &mut out,
            );
        }
        assert_eq!(
            out[0],
            InputAction::Compositor(InputEvent::PointerAxis {
                vertical: 120,
                horizontal: 60,
            })
        );
        assert_eq!(
            out[1],
            InputAction::Compositor(InputEvent::PointerButton {
                button: u32::from(BTN_SIDE),
                pressed: true,
            })
        );

        // Natural (reversed) scrolling negates both vertical and horizontal axis deltas.
        tr.set_natural_scroll(true);
        out.clear();
        for (ty, code, val) in [
            (EV_REL, REL_WHEEL_HI_RES, -120),
            (EV_REL, REL_HWHEEL_HI_RES, 60),
            (EV_SYN, 0, 0),
        ] {
            tr.feed_event(
                RawEvdevEvent {
                    tv_sec: 1,
                    tv_usec: 1,
                    ev_type: ty,
                    code,
                    value: val,
                },
                &mut out,
            );
        }
        assert_eq!(
            out[0],
            InputAction::Compositor(InputEvent::PointerAxis {
                vertical: -120,
                horizontal: -60,
            })
        );

        // Zero-sum hi-res packet must still clear pending_hi_res_v on EV_SYN so legacy REL_WHEEL works.
        tr.set_natural_scroll(false);
        out.clear();
        for (ty, code, val) in [
            (EV_REL, REL_WHEEL_HI_RES, 15),
            (EV_REL, REL_WHEEL_HI_RES, -15),
            (EV_SYN, 0, 0),
            (EV_REL, REL_WHEEL, -1),
            (EV_SYN, 0, 0),
        ] {
            tr.feed_event(
                RawEvdevEvent {
                    tv_sec: 1,
                    tv_usec: 2,
                    ev_type: ty,
                    code,
                    value: val,
                },
                &mut out,
            );
        }
        assert_eq!(
            out,
            vec![InputAction::Compositor(InputEvent::PointerAxis {
                vertical: 120,
                horizontal: 0,
            })]
        );
    }

    #[test]
    fn syn_dropped_releases_all_held_keys_and_clears_modifiers() {
        let mut tr = EvdevTranslator::new(1920, 1080);
        let mut out = Vec::new();
        for (ty, code, val) in [
            (EV_KEY, 17, 1),          // W down
            (EV_KEY, KEY_LEFTALT, 1), // Alt down
            (EV_SYN, SYN_DROPPED, 0), // kernel queue overflow
        ] {
            tr.feed_event(
                RawEvdevEvent {
                    tv_sec: 1,
                    tv_usec: 0,
                    ev_type: ty,
                    code,
                    value: val,
                },
                &mut out,
            );
        }
        assert_eq!(tr.modifiers(), 0);
        assert!(out.contains(&InputAction::Compositor(InputEvent::Key {
            keycode: 17,
            modifiers: 0,
            pressed: false,
        })));
        assert!(out.contains(&InputAction::Compositor(InputEvent::Key {
            keycode: u32::from(KEY_LEFTALT),
            modifiers: 0,
            pressed: false,
        })));
    }

    #[test]
    fn mouse_syn_dropped_does_not_release_keyboard_keys_and_eviocgkey_resyncs_precisely() {
        let mut tr = EvdevTranslator::new(3840, 2160);
        let mut out = Vec::new();
        let mk = |ev_type, code, value| RawEvdevEvent {
            tv_sec: 1,
            tv_usec: 0,
            ev_type,
            code,
            value,
        };
        // Device 0 (keyboard) presses Super + W.
        tr.feed_event_from(0, mk(EV_KEY, KEY_LEFTMETA, 1), None, &mut out);
        tr.feed_event_from(0, mk(EV_KEY, 17, 1), None, &mut out);
        assert_eq!(tr.modifiers(), MOD_SUPER);
        out.clear();

        // Device 1 (8000Hz mouse) overflows with SYN_DROPPED -> must NOT release keyboard's Super or W!
        tr.feed_event_from(1, mk(EV_SYN, SYN_DROPPED, 0), None, &mut out);
        assert!(out.is_empty(), "mouse SYN_DROPPED must not synthesize keyboard key-up");
        assert_eq!(tr.modifiers(), MOD_SUPER, "keyboard MOD_SUPER must survive mouse SYN_DROPPED");

        // Device 0 (keyboard) overflows with SYN_DROPPED while EVIOCGKEY shows Super still down, W released.
        let mut bits = [0u8; 96];
        bits[usize::from(KEY_LEFTMETA) / 8] |= 1u8 << (usize::from(KEY_LEFTMETA) % 8);
        tr.feed_event_from(0, mk(EV_SYN, SYN_DROPPED, 0), Some(&bits), &mut out);
        assert_eq!(tr.modifiers(), MOD_SUPER);
        assert_eq!(
            out,
            vec![InputAction::Compositor(InputEvent::Key {
                keycode: 17,
                modifiers: MOD_SUPER,
                pressed: false,
            })]
        );
    }
}
