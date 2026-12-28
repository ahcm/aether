//! Native Aether Terminal Emulator library:
//! - Linux PTY process host (`pty`)
//! - Dynamic FreeType2 TrueType/OpenType rasterizer (`ft_sys`) + built-in 8x12 bitmap font (`font`)
//! - VT100/ANSI/xterm screen buffer, SGR truecolor/256-color parser, and evdev input encoder (`vt`)

pub mod font;
pub mod ft_sys;
pub mod pty;
pub mod vt;

pub use font::{FontRenderer, discover_monospace_fonts};
pub use pty::PtyShell;
pub use vt::{KeyboardLayout, TerminalGrid, evdev_key_to_ansi, evdev_key_to_ansi_layout};
