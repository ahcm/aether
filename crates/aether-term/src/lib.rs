//! Native Aether Terminal Emulator library:
//! - Linux PTY process host (`pty`)
//! - Built-in crisp 8x12 ASCII bitmap font (`font`)
//! - VT100/ANSI/xterm screen buffer, SGR truecolor/256-color parser, and evdev input encoder (`vt`)

pub mod font;
pub mod pty;
pub mod vt;

pub use pty::PtyShell;
pub use vt::{KeyboardLayout, TerminalGrid, evdev_key_to_ansi, evdev_key_to_ansi_layout};
