#![forbid(unsafe_code)]

//! Terminal font rendering for `aether-term`:
//! - Dynamic FreeType2 TrueType/OpenType rasterizer (`FontRenderer::FreeType`) with Fontconfig
//!   lookup (`--font "Monaspace Neon NF"`, `"Adwaita Mono"`, `"monospace"`, or direct `.ttf`/`.otf`)
//!   and per-glyph alpha cache.
//! - Built-in crisp 8x12 monospace bitmap font (`--font bitmap` or automatic fallback).
//! - Pixel-exact cell-aligned geometric renderer for Unicode Box Drawing (`U+2500..=U+257F`),
//!   Block Elements (`U+2580..=U+259F`), and Braille Patterns (`U+2800..=U+28FF`) so `btop`
//!   borders, rounded corners, and graphs connect seamlessly at any font size.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::ft_sys::{FreeTypeFace, RasterGlyph};

pub const GLYPH_W: u32 = 8;
pub const GLYPH_H: u32 = 12;

/// Algorithmic 8x12 rendering for all 256 Unicode Braille Patterns (`U+2800..=U+28FF`).
fn braille_glyph(ch: char) -> [u8; 12] {
    let bits = (ch as u32) - 0x2800;
    let mut rows = [0u8; 12];
    // Left dot column: x = 1..=2 (0x60); right dot column: x = 5..=6 (0x06).
    let dot_specs: [(u32, usize, u8); 8] = [
        (0x01, 0, 0x60), // dot 1
        (0x02, 3, 0x60), // dot 2
        (0x04, 6, 0x60), // dot 3
        (0x40, 9, 0x60), // dot 7
        (0x08, 0, 0x06), // dot 4
        (0x10, 3, 0x06), // dot 5
        (0x20, 6, 0x06), // dot 6
        (0x80, 9, 0x06), // dot 8
    ];
    for (mask, y, col_bits) in dot_specs {
        if (bits & mask) != 0 {
            rows[y] |= col_bits;
            rows[y + 1] |= col_bits;
        }
    }
    rows
}

/// Algorithmic 8x12 rendering for all 32 Unicode Block Elements (`U+2580..=U+259F`).
fn block_element_glyph(ch: char) -> [u8; 12] {
    let mut rows = [0u8; 12];
    match ch as u32 {
        0x2580 => {
            // '▀' upper half
            rows[0..6].fill(0xFF);
        }
        0x2581..=0x2588 => {
            // '▁'..'█' lower 1/8..8/8
            let eigths = (ch as u32) - 0x2580;
            let count = ((eigths * 12 + 4) / 8).clamp(1, 12) as usize;
            rows[12 - count..12].fill(0xFF);
        }
        0x2589..=0x258F => {
            // '▉'..'▏' left 7/8..1/8
            let cols = (0x2590 - (ch as u32)) as u32;
            let mask = 0xFFu8 << (8 - cols);
            rows.fill(mask);
        }
        0x2590 => rows.fill(0x0F), // '▐' right half
        0x2591 => {
            // '░' light shade
            for (i, r) in rows.iter_mut().enumerate() {
                *r = if i % 4 == 0 { 0x88 } else if i % 4 == 2 { 0x22 } else { 0x00 };
            }
        }
        0x2592 => {
            // '▒' medium shade
            for (i, r) in rows.iter_mut().enumerate() {
                *r = if i % 2 == 0 { 0xAA } else { 0x55 };
            }
        }
        0x2593 => {
            // '▓' dark shade
            for (i, r) in rows.iter_mut().enumerate() {
                *r = if i % 2 == 0 { 0xEE } else { 0xBB };
            }
        }
        0x2594 => rows[0..2].fill(0xFF), // '▔' upper 1/8
        0x2595 => rows.fill(0x01),       // '▕' right 1/8
        0x2596..=0x259F => {
            // Quadrant combinations (UL, UR, LL, LR)
            let (ul, ur, ll, lr) = match ch as u32 {
                0x2596 => (false, false, true, false),  // ▖
                0x2597 => (false, false, false, true),  // ▗
                0x2598 => (true, false, false, false),  // ▘
                0x2599 => (true, false, true, true),    // ▙
                0x259A => (true, false, false, true),   // ▚
                0x259B => (true, true, true, false),    // ▛
                0x259C => (true, true, false, true),    // ▜
                0x259D => (false, true, false, false),  // ▝
                0x259E => (false, true, true, false),   // ▞
                _ => (false, true, true, true),         // ▟
            };
            let top = (if ul { 0xF0 } else { 0 }) | (if ur { 0x0F } else { 0 });
            let bot = (if ll { 0xF0 } else { 0 }) | (if lr { 0x0F } else { 0 });
            rows[0..6].fill(top);
            rows[6..12].fill(bot);
        }
        _ => {}
    }
    rows
}

/// Composes an 8x12 box-drawing glyph from 4 arm weights: 0=none, 1=light, 2=heavy, 3=double.
fn box_arms(up: u8, down: u8, left: u8, right: u8) -> [u8; 12] {
    let mut rows = [0u8; 12];
    // Horizontal center: y=5 (light), y=5..=6 (heavy), y=4 & y=6 (double).
    // Vertical center: x=3 (0x10 light), x=3..=4 (0x18 heavy), x=2 & x=5 (0x24 double).
    let draw_v = |rows: &mut [u8; 12], y0: usize, y1: usize, w: u8| {
        let mask = match w {
            1 => 0x10,
            2 => 0x18,
            3 => 0x24,
            _ => return,
        };
        for r in &mut rows[y0..y1] {
            *r |= mask;
        }
    };
    let draw_h = |rows: &mut [u8; 12], mask: u8, w: u8| match w {
        1 => rows[5] |= mask,
        2 => {
            rows[5] |= mask;
            rows[6] |= mask;
        }
        3 => {
            rows[4] |= mask;
            rows[6] |= mask;
        }
        _ => {}
    };
    let v_mid_top = if left == 3 || right == 3 { 7 } else if left == 2 || right == 2 { 7 } else { 6 };
    let v_mid_bot = if left == 3 || right == 3 { 4 } else { 5 };
    draw_v(&mut rows, 0, v_mid_top, up);
    draw_v(&mut rows, v_mid_bot, 12, down);
    let left_mask = if up == 3 || down == 3 { 0xFC } else if up == 2 || down == 2 { 0xF8 } else { 0xF0 };
    let right_mask = if up == 3 || down == 3 { 0x3F } else { 0x1F };
    draw_h(&mut rows, left_mask, left);
    draw_h(&mut rows, right_mask, right);
    rows
}

/// Algorithmic 8x12 rendering for Unicode Box Drawing (`U+2500..=U+257F`).
fn box_drawing_glyph(ch: char) -> [u8; 12] {
    match ch {
        // Rounded corners (heavily used by btop); vertical stems aligned to x=3 (0x10) matching '│'.
        '╭' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x08, 0x10, 0x10, 0x10, 0x10, 0x10],
        '╮' => [0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x20, 0x10, 0x10, 0x10, 0x10, 0x10],
        '╯' => [0x10, 0x10, 0x10, 0x10, 0x20, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '╰' => [0x10, 0x10, 0x10, 0x10, 0x08, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        // Diagonals
        '╱' => [0x01, 0x01, 0x02, 0x04, 0x04, 0x08, 0x10, 0x10, 0x20, 0x40, 0x40, 0x80],
        '╲' => [0x80, 0x80, 0x40, 0x20, 0x20, 0x10, 0x08, 0x08, 0x04, 0x02, 0x02, 0x01],
        '╳' => [0x81, 0x81, 0x42, 0x24, 0x24, 0x18, 0x18, 0x18, 0x24, 0x42, 0x42, 0x81],
        // Dashed horizontals / verticals
        '┄' | '┈' => [0x00, 0x00, 0x00, 0x00, 0x00, 0xCC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '┅' | '┉' => [0x00, 0x00, 0x00, 0x00, 0x00, 0xCC, 0xCC, 0x00, 0x00, 0x00, 0x00, 0x00],
        '┆' | '┊' => [0x10, 0x10, 0x00, 0x10, 0x10, 0x00, 0x10, 0x10, 0x00, 0x10, 0x10, 0x00],
        '┇' | '┋' => [0x18, 0x18, 0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00],
        // Lines & corners & tees
        '─' => box_arms(0, 0, 1, 1),
        '━' => box_arms(0, 0, 2, 2),
        '│' => box_arms(1, 1, 0, 0),
        '┃' => box_arms(2, 2, 0, 0),
        '┌' => box_arms(0, 1, 0, 1),
        '┍' => box_arms(0, 1, 0, 2),
        '┎' => box_arms(0, 2, 0, 1),
        '┏' => box_arms(0, 2, 0, 2),
        '┐' => box_arms(0, 1, 1, 0),
        '┑' => box_arms(0, 1, 2, 0),
        '┒' => box_arms(0, 2, 1, 0),
        '┓' => box_arms(0, 2, 2, 0),
        '└' => box_arms(1, 0, 0, 1),
        '┕' => box_arms(1, 0, 0, 2),
        '┖' => box_arms(2, 0, 0, 1),
        '┗' => box_arms(2, 0, 0, 2),
        '┘' => box_arms(1, 0, 1, 0),
        '┙' => box_arms(1, 0, 2, 0),
        '┚' => box_arms(2, 0, 1, 0),
        '┛' => box_arms(2, 0, 2, 0),
        '├' => box_arms(1, 1, 0, 1),
        '┝' => box_arms(1, 1, 0, 2),
        '┞' => box_arms(2, 1, 0, 1),
        '┟' => box_arms(1, 2, 0, 1),
        '┠' => box_arms(2, 2, 0, 1),
        '┡' => box_arms(2, 1, 0, 2),
        '┢' => box_arms(1, 2, 0, 2),
        '┣' => box_arms(2, 2, 0, 2),
        '┤' => box_arms(1, 1, 1, 0),
        '┥' => box_arms(1, 1, 2, 0),
        '┦' => box_arms(2, 1, 1, 0),
        '┧' => box_arms(1, 2, 1, 0),
        '┨' => box_arms(2, 2, 1, 0),
        '┩' => box_arms(2, 1, 2, 0),
        '┪' => box_arms(1, 2, 2, 0),
        '┫' => box_arms(2, 2, 2, 0),
        '┬' => box_arms(0, 1, 1, 1),
        '┭' => box_arms(0, 1, 2, 1),
        '┮' => box_arms(0, 1, 1, 2),
        '┯' => box_arms(0, 1, 2, 2),
        '┰' => box_arms(0, 2, 1, 1),
        '┱' => box_arms(0, 2, 2, 1),
        '┲' => box_arms(0, 2, 1, 2),
        '┳' => box_arms(0, 2, 2, 2),
        '┴' => box_arms(1, 0, 1, 1),
        '┵' => box_arms(1, 0, 2, 1),
        '┶' => box_arms(1, 0, 1, 2),
        '┷' => box_arms(1, 0, 2, 2),
        '┸' => box_arms(2, 0, 1, 1),
        '┹' => box_arms(2, 0, 2, 1),
        '┺' => box_arms(2, 0, 1, 2),
        '┻' => box_arms(2, 0, 2, 2),
        '┼' => box_arms(1, 1, 1, 1),
        '┽' => box_arms(1, 1, 2, 1),
        '┾' => box_arms(1, 1, 1, 2),
        '┿' => box_arms(1, 1, 2, 2),
        '╀' => box_arms(2, 1, 1, 1),
        '╁' => box_arms(1, 2, 1, 1),
        '╂' => box_arms(2, 2, 1, 1),
        '╃' => box_arms(2, 1, 2, 1),
        '╄' => box_arms(2, 1, 1, 2),
        '╅' => box_arms(1, 2, 2, 1),
        '╆' => box_arms(1, 2, 1, 2),
        '╇' => box_arms(2, 1, 2, 2),
        '╈' => box_arms(1, 2, 2, 2),
        '╉' => box_arms(2, 2, 2, 1),
        '╊' => box_arms(2, 2, 1, 2),
        '╋' => box_arms(2, 2, 2, 2),
        // Double lines & mixed double/single
        '═' => box_arms(0, 0, 3, 3),
        '║' => box_arms(3, 3, 0, 0),
        '╒' => box_arms(0, 1, 0, 3),
        '╓' => box_arms(0, 3, 0, 1),
        '╔' => box_arms(0, 3, 0, 3),
        '╕' => box_arms(0, 1, 3, 0),
        '╖' => box_arms(0, 3, 1, 0),
        '╗' => box_arms(0, 3, 3, 0),
        '╘' => box_arms(1, 0, 0, 3),
        '╙' => box_arms(3, 0, 0, 1),
        '╚' => box_arms(3, 0, 0, 3),
        '╛' => box_arms(1, 0, 3, 0),
        '╜' => box_arms(3, 0, 1, 0),
        '╝' => box_arms(3, 0, 3, 0),
        '╞' => box_arms(1, 1, 0, 3),
        '╟' => box_arms(3, 3, 0, 1),
        '╠' => box_arms(3, 3, 0, 3),
        '╡' => box_arms(1, 1, 3, 0),
        '╢' => box_arms(3, 3, 1, 0),
        '╣' => box_arms(3, 3, 3, 0),
        '╤' => box_arms(0, 1, 3, 3),
        '╥' => box_arms(0, 3, 1, 1),
        '╦' => box_arms(0, 3, 3, 3),
        '╧' => box_arms(1, 0, 3, 3),
        '╨' => box_arms(3, 0, 1, 1),
        '╩' => box_arms(3, 0, 3, 3),
        '╪' => box_arms(1, 1, 3, 3),
        '╫' => box_arms(3, 3, 1, 1),
        '╬' => box_arms(3, 3, 3, 3),
        // Half arms
        '╴' => box_arms(0, 0, 1, 0),
        '╵' => box_arms(1, 0, 0, 0),
        '╶' => box_arms(0, 0, 0, 1),
        '╷' => box_arms(0, 1, 0, 0),
        '╸' => box_arms(0, 0, 2, 0),
        '╹' => box_arms(2, 0, 0, 0),
        '╺' => box_arms(0, 0, 0, 2),
        '╻' => box_arms(0, 2, 0, 0),
        '╼' => box_arms(0, 0, 1, 2),
        '╽' => box_arms(1, 2, 0, 0),
        '╾' => box_arms(0, 0, 2, 1),
        '╿' => box_arms(2, 1, 0, 0),
        _ => box_arms(1, 1, 1, 1),
    }
}

/// Returns the 8x12 bitmap rows for a Unicode scalar value.
pub fn glyph_8x12(ch: char) -> [u8; 12] {
    if ('\u{2800}'..='\u{28FF}').contains(&ch) {
        return braille_glyph(ch);
    }
    if ('\u{2580}'..='\u{259F}').contains(&ch) {
        return block_element_glyph(ch);
    }
    if ('\u{2500}'..='\u{257F}').contains(&ch) {
        return box_drawing_glyph(ch);
    }
    match ch {
        'ä' => return [0x00, 0x00, 0x66, 0x00, 0x3C, 0x06, 0x3E, 0x66, 0x66, 0x3E, 0x00, 0x00],
        'ö' => return [0x00, 0x00, 0x66, 0x00, 0x3C, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
        'ü' => return [0x00, 0x00, 0x66, 0x00, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3E, 0x00, 0x00],
        'Ä' => return [0x66, 0x00, 0x18, 0x3C, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00, 0x00],
        'Ö' => return [0x66, 0x00, 0x3C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
        'Ü' => return [0x66, 0x00, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
        'ß' => return [0x00, 0x3C, 0x66, 0x66, 0x6C, 0x66, 0x66, 0x66, 0x6C, 0x60, 0x60, 0x00],
        '§' => return [0x00, 0x3C, 0x66, 0x30, 0x58, 0x66, 0x1A, 0x0C, 0x66, 0x3C, 0x00, 0x00],
        '°' => return [0x00, 0x38, 0x6C, 0x6C, 0x38, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '€' => return [0x00, 0x1C, 0x36, 0x60, 0xFC, 0x60, 0xFC, 0x60, 0x36, 0x1C, 0x00, 0x00],
        'µ' => return [0x00, 0x00, 0x00, 0x00, 0x66, 0x66, 0x66, 0x66, 0x7C, 0x60, 0x60, 0x60],
        '²' => return [0x00, 0x38, 0x0C, 0x18, 0x3C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '³' => return [0x00, 0x38, 0x0C, 0x18, 0x0C, 0x38, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        // Arrows & triangles & TUI indicators
        '↑' => return [0x00, 0x18, 0x3C, 0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x00],
        '↓' => return [0x00, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x3C, 0x18, 0x00, 0x00],
        '←' => return [0x00, 0x00, 0x10, 0x30, 0x7E, 0xFF, 0x7E, 0x30, 0x10, 0x00, 0x00, 0x00],
        '→' | '➜' => return [0x00, 0x00, 0x08, 0x0C, 0x7E, 0xFF, 0x7E, 0x0C, 0x08, 0x00, 0x00, 0x00],
        '↔' => return [0x00, 0x00, 0x18, 0x3C, 0x7E, 0xFF, 0x7E, 0x3C, 0x18, 0x00, 0x00, 0x00],
        '▲' | '▴' => return [0x00, 0x00, 0x18, 0x18, 0x3C, 0x3C, 0x7E, 0x7E, 0xFF, 0x00, 0x00, 0x00],
        '▼' | '▾' => return [0x00, 0x00, 0xFF, 0x7E, 0x7E, 0x3C, 0x3C, 0x18, 0x18, 0x00, 0x00, 0x00],
        '▶' | '▸' | '►' | '' => return [0x00, 0x40, 0x60, 0x70, 0x78, 0x7C, 0x78, 0x70, 0x60, 0x40, 0x00, 0x00],
        '◀' | '◂' | '◄' | '' => return [0x00, 0x02, 0x06, 0x0E, 0x1E, 0x3E, 0x1E, 0x0E, 0x06, 0x02, 0x00, 0x00],
        '■' => return [0x00, 0x00, 0x7E, 0x7E, 0x7E, 0x7E, 0x7E, 0x7E, 0x7E, 0x00, 0x00, 0x00],
        '□' => return [0x00, 0x00, 0x7E, 0x42, 0x42, 0x42, 0x42, 0x42, 0x7E, 0x00, 0x00, 0x00],
        '▪' => return [0x00, 0x00, 0x00, 0x3C, 0x3C, 0x3C, 0x3C, 0x00, 0x00, 0x00, 0x00, 0x00],
        '▫' => return [0x00, 0x00, 0x00, 0x3C, 0x24, 0x24, 0x3C, 0x00, 0x00, 0x00, 0x00, 0x00],
        '●' => return [0x00, 0x00, 0x3C, 0x7E, 0x7E, 0x7E, 0x7E, 0x7E, 0x3C, 0x00, 0x00, 0x00],
        '○' => return [0x00, 0x00, 0x3C, 0x42, 0x42, 0x42, 0x42, 0x42, 0x3C, 0x00, 0x00, 0x00],
        '•' => return [0x00, 0x00, 0x00, 0x00, 0x3C, 0x3C, 0x3C, 0x00, 0x00, 0x00, 0x00, 0x00],
        '·' => return [0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '◆' => return [0x00, 0x00, 0x18, 0x3C, 0x7E, 0xFF, 0x7E, 0x3C, 0x18, 0x00, 0x00, 0x00],
        '◇' => return [0x00, 0x00, 0x18, 0x24, 0x42, 0x81, 0x42, 0x24, 0x18, 0x00, 0x00, 0x00],
        '…' => return [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xDB, 0xDB, 0x00, 0x00],
        '±' => return [0x00, 0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x7E, 0x00, 0x00, 0x00],
        '×' => return [0x00, 0x00, 0x00, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x00, 0x00, 0x00, 0x00],
        '÷' => return [0x00, 0x00, 0x18, 0x18, 0x00, 0x7E, 0x00, 0x18, 0x18, 0x00, 0x00, 0x00],
        '✓' | '✔' => return [0x00, 0x00, 0x02, 0x06, 0x0C, 0x18, 0xB0, 0xE0, 0x40, 0x00, 0x00, 0x00],
        '✗' | '✘' => return [0x00, 0x00, 0x66, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x66, 0x00, 0x00, 0x00],
        _ => {}
    }
    let ascii = match ch {
        ' '..='~' => ch as u8,
        '\u{276F}' => b'>',
        '\u{2018}' | '\u{2019}' => b'\'',
        '\u{201C}' | '\u{201D}' => b'"',
        '\u{2013}' | '\u{2014}' => b'-',
        '\u{00A0}' => b' ',
        _ => b'?',
    };
    FONT_8X12[(ascii - 0x20) as usize]
}

const FONT_8X12: [[u8; 12]; 95] = [
    // 0x20 ' '
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    // 0x21 '!'
    [0x00, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00, 0x00],
    // 0x22 '"'
    [0x00, 0x66, 0x66, 0x66, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    // 0x23 '#'
    [0x00, 0x00, 0x24, 0x24, 0x7E, 0x24, 0x24, 0x7E, 0x24, 0x24, 0x00, 0x00],
    // 0x24 '$'
    [0x00, 0x18, 0x3E, 0x60, 0x60, 0x3C, 0x06, 0x06, 0x7C, 0x18, 0x00, 0x00],
    // 0x25 '%'
    [0x00, 0x00, 0x62, 0x64, 0x08, 0x10, 0x20, 0x4C, 0x8C, 0x00, 0x00, 0x00],
    // 0x26 '&'
    [0x00, 0x38, 0x6C, 0x6C, 0x38, 0x76, 0xCC, 0xCC, 0xCC, 0x76, 0x00, 0x00],
    // 0x27 '\''
    [0x00, 0x18, 0x18, 0x18, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    // 0x28 '('
    [0x00, 0x0C, 0x18, 0x30, 0x30, 0x30, 0x30, 0x30, 0x18, 0x0C, 0x00, 0x00],
    // 0x29 ')'
    [0x00, 0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x18, 0x30, 0x00, 0x00],
    // 0x2A '*'
    [0x00, 0x00, 0x00, 0x66, 0x3C, 0xFF, 0x3C, 0x66, 0x00, 0x00, 0x00, 0x00],
    // 0x2B '+'
    [0x00, 0x00, 0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00, 0x00, 0x00],
    // 0x2C ','
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x30, 0x00],
    // 0x2D '-'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    // 0x2E '.'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00],
    // 0x2F '/'
    [0x00, 0x02, 0x04, 0x08, 0x08, 0x10, 0x20, 0x20, 0x40, 0x80, 0x00, 0x00],
    // 0x30 '0'
    [0x00, 0x3C, 0x66, 0x6E, 0x76, 0x76, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
    // 0x31 '1'
    [0x00, 0x18, 0x38, 0x78, 0x18, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00, 0x00],
    // 0x32 '2'
    [0x00, 0x3C, 0x66, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x66, 0x7E, 0x00, 0x00],
    // 0x33 '3'
    [0x00, 0x3C, 0x66, 0x06, 0x06, 0x1C, 0x06, 0x06, 0x66, 0x3C, 0x00, 0x00],
    // 0x34 '4'
    [0x00, 0x0C, 0x1C, 0x3C, 0x6C, 0xCC, 0xFE, 0x0C, 0x0C, 0x0C, 0x00, 0x00],
    // 0x35 '5'
    [0x00, 0x7E, 0x60, 0x60, 0x7C, 0x06, 0x06, 0x06, 0x66, 0x3C, 0x00, 0x00],
    // 0x36 '6'
    [0x00, 0x3C, 0x66, 0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
    // 0x37 '7'
    [0x00, 0x7E, 0x66, 0x06, 0x0C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x00],
    // 0x38 '8'
    [0x00, 0x3C, 0x66, 0x66, 0x66, 0x3C, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
    // 0x39 '9'
    [0x00, 0x3C, 0x66, 0x66, 0x66, 0x3E, 0x06, 0x06, 0x66, 0x3C, 0x00, 0x00],
    // 0x3A ':'
    [0x00, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00, 0x00],
    // 0x3B ';'
    [0x00, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x30, 0x00, 0x00],
    // 0x3C '<'
    [0x00, 0x00, 0x06, 0x0C, 0x18, 0x30, 0x18, 0x0C, 0x06, 0x00, 0x00, 0x00],
    // 0x3D '='
    [0x00, 0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00],
    // 0x3E '>'
    [0x00, 0x00, 0x60, 0x30, 0x18, 0x0C, 0x18, 0x30, 0x60, 0x00, 0x00, 0x00],
    // 0x3F '?'
    [0x00, 0x3C, 0x66, 0x66, 0x0C, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00, 0x00],
    // 0x40 '@'
    [0x00, 0x3C, 0x66, 0x6E, 0x6A, 0x6E, 0x6C, 0x60, 0x66, 0x3C, 0x00, 0x00],
    // 0x41 'A'
    [0x00, 0x18, 0x3C, 0x66, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00, 0x00],
    // 0x42 'B'
    [0x00, 0x7C, 0x66, 0x66, 0x66, 0x7C, 0x66, 0x66, 0x66, 0x7C, 0x00, 0x00],
    // 0x43 'C'
    [0x00, 0x3C, 0x66, 0x60, 0x60, 0x60, 0x60, 0x60, 0x66, 0x3C, 0x00, 0x00],
    // 0x44 'D'
    [0x00, 0x78, 0x6C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x6C, 0x78, 0x00, 0x00],
    // 0x45 'E'
    [0x00, 0x7E, 0x60, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x60, 0x7E, 0x00, 0x00],
    // 0x46 'F'
    [0x00, 0x7E, 0x60, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x60, 0x60, 0x00, 0x00],
    // 0x47 'G'
    [0x00, 0x3C, 0x66, 0x60, 0x60, 0x6E, 0x66, 0x66, 0x66, 0x3E, 0x00, 0x00],
    // 0x48 'H'
    [0x00, 0x66, 0x66, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x66, 0x00, 0x00],
    // 0x49 'I'
    [0x00, 0x3C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00, 0x00],
    // 0x4A 'J'
    [0x00, 0x1E, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x6C, 0x6C, 0x38, 0x00, 0x00],
    // 0x4B 'K'
    [0x00, 0x66, 0x6C, 0x78, 0x70, 0x78, 0x6C, 0x66, 0x66, 0x66, 0x00, 0x00],
    // 0x4C 'L'
    [0x00, 0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7E, 0x00, 0x00],
    // 0x4D 'M'
    [0x00, 0xC6, 0xEE, 0xFE, 0xD6, 0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0x00, 0x00],
    // 0x4E 'N'
    [0x00, 0x66, 0x76, 0x7E, 0x7E, 0x6E, 0x66, 0x66, 0x66, 0x66, 0x00, 0x00],
    // 0x4F 'O'
    [0x00, 0x3C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
    // 0x50 'P'
    [0x00, 0x7C, 0x66, 0x66, 0x66, 0x7C, 0x60, 0x60, 0x60, 0x60, 0x00, 0x00],
    // 0x51 'Q'
    [0x00, 0x3C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x6E, 0x3C, 0x0E, 0x00, 0x00],
    // 0x52 'R'
    [0x00, 0x7C, 0x66, 0x66, 0x66, 0x7C, 0x6C, 0x66, 0x66, 0x66, 0x00, 0x00],
    // 0x53 'S'
    [0x00, 0x3C, 0x66, 0x60, 0x30, 0x1C, 0x06, 0x06, 0x66, 0x3C, 0x00, 0x00],
    // 0x54 'T'
    [0x00, 0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x00],
    // 0x55 'U'
    [0x00, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
    // 0x56 'V'
    [0x00, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x3C, 0x18, 0x00, 0x00],
    // 0x57 'W'
    [0x00, 0xC6, 0xC6, 0xC6, 0xC6, 0xD6, 0xFE, 0xEE, 0xC6, 0xC6, 0x00, 0x00],
    // 0x58 'X'
    [0x00, 0x66, 0x66, 0x3C, 0x18, 0x18, 0x3C, 0x66, 0x66, 0x66, 0x00, 0x00],
    // 0x59 'Y'
    [0x00, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x00],
    // 0x5A 'Z'
    [0x00, 0x7E, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x60, 0x60, 0x7E, 0x00, 0x00],
    // 0x5B '['
    [0x00, 0x3C, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x3C, 0x00, 0x00],
    // 0x5C '\\'
    [0x00, 0x80, 0x40, 0x20, 0x20, 0x10, 0x08, 0x08, 0x04, 0x02, 0x00, 0x00],
    // 0x5D ']'
    [0x00, 0x3C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3C, 0x00, 0x00],
    // 0x5E '^'
    [0x00, 0x18, 0x3C, 0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    // 0x5F '_'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00],
    // 0x60 '`'
    [0x00, 0x30, 0x18, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    // 0x61 'a'
    [0x00, 0x00, 0x00, 0x00, 0x3C, 0x06, 0x3E, 0x66, 0x66, 0x3E, 0x00, 0x00],
    // 0x62 'b'
    [0x00, 0x60, 0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x7C, 0x00, 0x00],
    // 0x63 'c'
    [0x00, 0x00, 0x00, 0x00, 0x3C, 0x66, 0x60, 0x60, 0x66, 0x3C, 0x00, 0x00],
    // 0x64 'd'
    [0x00, 0x06, 0x06, 0x06, 0x3E, 0x66, 0x66, 0x66, 0x66, 0x3E, 0x00, 0x00],
    // 0x65 'e'
    [0x00, 0x00, 0x00, 0x00, 0x3C, 0x66, 0x7E, 0x60, 0x66, 0x3C, 0x00, 0x00],
    // 0x66 'f'
    [0x00, 0x1C, 0x30, 0x30, 0x7C, 0x30, 0x30, 0x30, 0x30, 0x30, 0x00, 0x00],
    // 0x67 'g'
    [0x00, 0x00, 0x00, 0x00, 0x3E, 0x66, 0x66, 0x66, 0x3E, 0x06, 0x66, 0x3C],
    // 0x68 'h'
    [0x00, 0x60, 0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x00, 0x00],
    // 0x69 'i'
    [0x00, 0x18, 0x18, 0x00, 0x38, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00, 0x00],
    // 0x6A 'j'
    [0x00, 0x0C, 0x0C, 0x00, 0x1C, 0x0C, 0x0C, 0x0C, 0x0C, 0x6C, 0x6C, 0x38],
    // 0x6B 'k'
    [0x00, 0x60, 0x60, 0x60, 0x66, 0x6C, 0x78, 0x6C, 0x66, 0x66, 0x00, 0x00],
    // 0x6C 'l'
    [0x00, 0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00, 0x00],
    // 0x6D 'm'
    [0x00, 0x00, 0x00, 0x00, 0xEC, 0xFE, 0xD6, 0xD6, 0xC6, 0xC6, 0x00, 0x00],
    // 0x6E 'n'
    [0x00, 0x00, 0x00, 0x00, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x00, 0x00],
    // 0x6F 'o'
    [0x00, 0x00, 0x00, 0x00, 0x3C, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00, 0x00],
    // 0x70 'p'
    [0x00, 0x00, 0x00, 0x00, 0x7C, 0x66, 0x66, 0x66, 0x7C, 0x60, 0x60, 0x60],
    // 0x71 'q'
    [0x00, 0x00, 0x00, 0x00, 0x3E, 0x66, 0x66, 0x66, 0x3E, 0x06, 0x06, 0x06],
    // 0x72 'r'
    [0x00, 0x00, 0x00, 0x00, 0x7C, 0x66, 0x60, 0x60, 0x60, 0x60, 0x00, 0x00],
    // 0x73 's'
    [0x00, 0x00, 0x00, 0x00, 0x3E, 0x60, 0x3C, 0x06, 0x66, 0x3C, 0x00, 0x00],
    // 0x74 't'
    [0x00, 0x30, 0x30, 0x30, 0x7C, 0x30, 0x30, 0x30, 0x36, 0x1C, 0x00, 0x00],
    // 0x75 'u'
    [0x00, 0x00, 0x00, 0x00, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3E, 0x00, 0x00],
    // 0x76 'v'
    [0x00, 0x00, 0x00, 0x00, 0x66, 0x66, 0x66, 0x3C, 0x3C, 0x18, 0x00, 0x00],
    // 0x77 'w'
    [0x00, 0x00, 0x00, 0x00, 0xC6, 0xC6, 0xD6, 0xFE, 0x6C, 0x44, 0x00, 0x00],
    // 0x78 'x'
    [0x00, 0x00, 0x00, 0x00, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x66, 0x00, 0x00],
    // 0x79 'y'
    [0x00, 0x00, 0x00, 0x00, 0x66, 0x66, 0x66, 0x66, 0x3E, 0x06, 0x66, 0x3C],
    // 0x7A 'z'
    [0x00, 0x00, 0x00, 0x00, 0x7E, 0x0C, 0x18, 0x30, 0x60, 0x7E, 0x00, 0x00],
    // 0x7B '{'
    [0x00, 0x0E, 0x18, 0x18, 0x18, 0x70, 0x18, 0x18, 0x18, 0x0E, 0x00, 0x00],
    // 0x7C '|'
    [0x00, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x00],
    // 0x7D '}'
    [0x00, 0x70, 0x18, 0x18, 0x18, 0x0E, 0x18, 0x18, 0x18, 0x70, 0x00, 0x00],
    // 0x7E '~'
    [0x00, 0x00, 0x00, 0x00, 0x36, 0x6C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
];

#[inline]
fn blend_px(fg: u32, bg: u32, alpha: u8) -> [u8; 4] {
    if alpha == 255 {
        return fg.to_le_bytes();
    }
    if alpha == 0 {
        return bg.to_le_bytes();
    }
    let a = u32::from(alpha);
    let inv = 255 - a;
    let fr = (fg >> 16) & 0xFF;
    let fg_g = (fg >> 8) & 0xFF;
    let fb = fg & 0xFF;
    let br = (bg >> 16) & 0xFF;
    let bg_g = (bg >> 8) & 0xFF;
    let bb = bg & 0xFF;
    let r = (br * inv + fr * a + 127) / 255;
    let g = (bg_g * inv + fg_g * a + 127) / 255;
    let b = (bb * inv + fb * a + 127) / 255;
    (0xFF00_0000 | (r << 16) | (g << 8) | b).to_le_bytes()
}

#[inline]
fn put_cell_px(
    out: &mut [u8],
    stride_px: usize,
    fb_h: usize,
    x0: usize,
    y0: usize,
    lx: usize,
    ly: usize,
    px: [u8; 4],
) {
    let gx = x0 + lx;
    let gy = y0 + ly;
    if gx < stride_px && gy < fb_h {
        let off = (gy * stride_px + gx) * 4;
        out[off..off + 4].copy_from_slice(&px);
    }
}

fn fill_cell_rect(
    out: &mut [u8],
    stride_px: usize,
    fb_h: usize,
    x0: usize,
    y0: usize,
    rx0: usize,
    ry0: usize,
    rx1: usize,
    ry1: usize,
    px: [u8; 4],
) {
    let gx0 = (x0 + rx0).min(stride_px);
    let gx1 = (x0 + rx1).min(stride_px);
    let gy0 = (y0 + ry0).min(fb_h);
    let gy1 = (y0 + ry1).min(fb_h);
    if gx0 >= gx1 || gy0 >= gy1 {
        return;
    }
    for gy in gy0..gy1 {
        let row_off = gy * stride_px * 4;
        for gx in gx0..gx1 {
            out[row_off + gx * 4..row_off + gx * 4 + 4].copy_from_slice(&px);
        }
    }
}

/// Decodes arm weights `(up, down, left, right)` for standard Unicode Box Drawing characters:
/// 0=none, 1=light, 2=heavy, 3=double.
fn box_drawing_arms(ch: char) -> Option<(u8, u8, u8, u8)> {
    let arms = match ch {
        '─' => (0, 0, 1, 1),
        '━' => (0, 0, 2, 2),
        '│' => (1, 1, 0, 0),
        '┃' => (2, 2, 0, 0),
        '┌' => (0, 1, 0, 1),
        '┍' => (0, 1, 0, 2),
        '┎' => (0, 2, 0, 1),
        '┏' => (0, 2, 0, 2),
        '┐' => (0, 1, 1, 0),
        '┑' => (0, 1, 2, 0),
        '┒' => (0, 2, 1, 0),
        '┓' => (0, 2, 2, 0),
        '└' => (1, 0, 0, 1),
        '┕' => (1, 0, 0, 2),
        '┖' => (2, 0, 0, 1),
        '┗' => (2, 0, 0, 2),
        '┘' => (1, 0, 1, 0),
        '┙' => (1, 0, 2, 0),
        '┚' => (2, 0, 1, 0),
        '┛' => (2, 0, 2, 0),
        '├' => (1, 1, 0, 1),
        '┝' => (1, 1, 0, 2),
        '┞' => (2, 1, 0, 1),
        '┟' => (1, 2, 0, 1),
        '┠' => (2, 2, 0, 1),
        '┡' => (2, 1, 0, 2),
        '┢' => (1, 2, 0, 2),
        '┣' => (2, 2, 0, 2),
        '┤' => (1, 1, 1, 0),
        '┥' => (1, 1, 2, 0),
        '┦' => (2, 1, 1, 0),
        '┧' => (1, 2, 1, 0),
        '┨' => (2, 2, 1, 0),
        '┩' => (2, 1, 2, 0),
        '┪' => (1, 2, 2, 0),
        '┫' => (2, 2, 2, 0),
        '┬' => (0, 1, 1, 1),
        '┭' => (0, 1, 2, 1),
        '┮' => (0, 1, 1, 2),
        '┯' => (0, 1, 2, 2),
        '┰' => (0, 2, 1, 1),
        '┱' => (0, 2, 2, 1),
        '┲' => (0, 2, 1, 2),
        '┳' => (0, 2, 2, 2),
        '┴' => (1, 0, 1, 1),
        '┵' => (1, 0, 2, 1),
        '┶' => (1, 0, 1, 2),
        '┷' => (1, 0, 2, 2),
        '┸' => (2, 0, 1, 1),
        '┹' => (2, 0, 2, 1),
        '┺' => (2, 0, 1, 2),
        '┻' => (2, 0, 2, 2),
        '┼' => (1, 1, 1, 1),
        '┽' => (1, 1, 2, 1),
        '┾' => (1, 1, 1, 2),
        '┿' => (1, 1, 2, 2),
        '╀' => (2, 1, 1, 1),
        '╁' => (1, 2, 1, 1),
        '╂' => (2, 2, 1, 1),
        '╃' => (2, 1, 2, 1),
        '╄' => (2, 1, 1, 2),
        '╅' => (1, 2, 2, 1),
        '╆' => (1, 2, 1, 2),
        '╇' => (2, 1, 2, 2),
        '╈' => (1, 2, 2, 2),
        '╉' => (2, 2, 2, 1),
        '╊' => (2, 2, 1, 2),
        '╋' => (2, 2, 2, 2),
        '═' => (0, 0, 3, 3),
        '║' => (3, 3, 0, 0),
        '╒' => (0, 1, 0, 3),
        '╓' => (0, 3, 0, 1),
        '╔' => (0, 3, 0, 3),
        '╕' => (0, 1, 3, 0),
        '╖' => (0, 3, 1, 0),
        '╗' => (0, 3, 3, 0),
        '╘' => (1, 0, 0, 3),
        '╙' => (3, 0, 0, 1),
        '╚' => (3, 0, 0, 3),
        '╛' => (1, 0, 3, 0),
        '╜' => (3, 0, 1, 0),
        '╝' => (3, 0, 3, 0),
        '╞' => (1, 1, 0, 3),
        '╟' => (3, 3, 0, 1),
        '╠' => (3, 3, 0, 3),
        '╡' => (1, 1, 3, 0),
        '╢' => (3, 3, 1, 0),
        '╣' => (3, 3, 3, 0),
        '╤' => (0, 1, 3, 3),
        '╥' => (0, 3, 1, 1),
        '╦' => (0, 3, 3, 3),
        '╧' => (1, 0, 3, 3),
        '╨' => (3, 0, 1, 1),
        '╩' => (3, 0, 3, 3),
        '╪' => (1, 1, 3, 3),
        '╫' => (3, 3, 1, 1),
        '╬' => (3, 3, 3, 3),
        '╴' => (0, 0, 1, 0),
        '╵' => (1, 0, 0, 0),
        '╶' => (0, 0, 0, 1),
        '╷' => (0, 1, 0, 0),
        '╸' => (0, 0, 2, 0),
        '╹' => (2, 0, 0, 0),
        '╺' => (0, 0, 0, 2),
        '╻' => (0, 2, 0, 0),
        '╼' => (0, 0, 1, 2),
        '╽' => (1, 2, 0, 0),
        '╾' => (0, 0, 2, 1),
        '╿' => (2, 1, 0, 0),
        _ => return None,
    };
    Some(arms)
}

/// Renders Unicode Box Drawing, Block Elements, and Braille Patterns at exact `(cell_w, cell_h)`
/// pixel coordinates so all borders, rounded corners, bars, and graphs connect with zero gaps.
#[allow(clippy::too_many_arguments)]
fn draw_geometric_cell(
    out: &mut [u8],
    stride_px: usize,
    fb_h: usize,
    x0: usize,
    y0: usize,
    cell_w: usize,
    cell_h: usize,
    ch: char,
    fg: u32,
    bg: u32,
) -> bool {
    let fg_px = fg.to_le_bytes();
    if ('\u{2800}'..='\u{28FF}').contains(&ch) {
        let bits = (ch as u32) - 0x2800;
        if bits == 0 {
            return true;
        }
        let col_x = |c: usize| -> (usize, usize) {
            let a = c * cell_w / 2;
            let b = (c + 1) * cell_w / 2;
            let span = b.saturating_sub(a);
            let pad = (span / 6).min(1);
            (a + pad, (b - pad).max(a + 1))
        };
        let row_y = |r: usize| -> (usize, usize) {
            let a = r * cell_h / 4;
            let b = (r + 1) * cell_h / 4;
            let span = b.saturating_sub(a);
            let pad = (span / 6).min(1);
            (a + pad, (b - pad).max(a + 1))
        };
        let specs: [(u32, usize, usize); 8] = [
            (0x01, 0, 0),
            (0x02, 0, 1),
            (0x04, 0, 2),
            (0x40, 0, 3),
            (0x08, 1, 0),
            (0x10, 1, 1),
            (0x20, 1, 2),
            (0x80, 1, 3),
        ];
        for (mask, c, r) in specs {
            if (bits & mask) != 0 {
                let (rx0, rx1) = col_x(c);
                let (ry0, ry1) = row_y(r);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, rx0, ry0, rx1, ry1, fg_px);
            }
        }
        return true;
    }

    if ('\u{2580}'..='\u{259F}').contains(&ch) {
        match ch as u32 {
            0x2580 => fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, 0, cell_w, cell_h / 2, fg_px),
            0x2581..=0x2588 => {
                let eighths = ((ch as u32) - 0x2580) as usize;
                let h = ((eighths * cell_h + 4) / 8).clamp(1, cell_h);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, cell_h - h, cell_w, cell_h, fg_px);
            }
            0x2589..=0x258F => {
                let eighths = (0x2590 - (ch as u32)) as usize;
                let w = ((eighths * cell_w + 4) / 8).clamp(1, cell_w);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, 0, w, cell_h, fg_px);
            }
            0x2590 => fill_cell_rect(out, stride_px, fb_h, x0, y0, cell_w / 2, 0, cell_w, cell_h, fg_px),
            0x2591 => {
                let px = blend_px(fg, bg, 64);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, 0, cell_w, cell_h, px);
            }
            0x2592 => {
                let px = blend_px(fg, bg, 128);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, 0, cell_w, cell_h, px);
            }
            0x2593 => {
                let px = blend_px(fg, bg, 192);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, 0, cell_w, cell_h, px);
            }
            0x2594 => {
                let h = (cell_h / 8).max(1);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, 0, cell_w, h, fg_px);
            }
            0x2595 => {
                let w = (cell_w / 8).max(1);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, cell_w - w, 0, cell_w, cell_h, fg_px);
            }
            0x2596..=0x259F => {
                let (ul, ur, ll, lr) = match ch as u32 {
                    0x2596 => (false, false, true, false),
                    0x2597 => (false, false, false, true),
                    0x2598 => (true, false, false, false),
                    0x2599 => (true, false, true, true),
                    0x259A => (true, false, false, true),
                    0x259B => (true, true, true, false),
                    0x259C => (true, true, false, true),
                    0x259D => (false, true, false, false),
                    0x259E => (false, true, true, false),
                    _ => (false, true, true, true),
                };
                let mx = cell_w / 2;
                let my = cell_h / 2;
                if ul {
                    fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, 0, mx, my, fg_px);
                }
                if ur {
                    fill_cell_rect(out, stride_px, fb_h, x0, y0, mx, 0, cell_w, my, fg_px);
                }
                if ll {
                    fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, my, mx, cell_h, fg_px);
                }
                if lr {
                    fill_cell_rect(out, stride_px, fb_h, x0, y0, mx, my, cell_w, cell_h, fg_px);
                }
            }
            _ => {}
        }
        return true;
    }

    if !('\u{2500}'..='\u{257F}').contains(&ch) {
        return false;
    }

    let t = (cell_w / 10).max(1);
    let heavy = (t * 2).max(2).min(cell_w / 2);
    let vx0 = cell_w.saturating_sub(t) / 2;
    let vx1 = (vx0 + t).min(cell_w);
    let hy0 = cell_h.saturating_sub(t) / 2;
    let hy1 = (hy0 + t).min(cell_h);

    if matches!(ch, '╭' | '╮' | '╯' | '╰') {
        let cx = vx0 as f32 + (t as f32) * 0.5;
        let cy = hy0 as f32 + (t as f32) * 0.5;
        let r_max_x = vx0.min(cell_w.saturating_sub(vx1));
        let r_max_y = hy0.min(cell_h.saturating_sub(hy1));
        let r = r_max_x.min(r_max_y).min(cell_w / 2).min(cell_h / 3).max(2) as f32;
        let (acx, acy, go_right, go_down) = match ch {
            '╭' => (cx + r, cy + r, true, true),
            '╮' => (cx - r, cy + r, false, true),
            '╯' => (cx - r, cy - r, false, false),
            _ => (cx + r, cy - r, true, false), // '╰'
        };
        // Straight horizontal tail aligned to hy0..hy1.
        if go_right {
            let sx = (acx.floor() as usize).min(cell_w);
            fill_cell_rect(out, stride_px, fb_h, x0, y0, sx, hy0, cell_w, hy1, fg_px);
        } else {
            let ex = (acx.ceil() as usize).min(cell_w);
            fill_cell_rect(out, stride_px, fb_h, x0, y0, 0, hy0, ex, hy1, fg_px);
        }
        // Straight vertical tail aligned to vx0..vx1 (exact match to '│').
        if go_down {
            let sy = (acy.floor() as usize).min(cell_h);
            fill_cell_rect(out, stride_px, fb_h, x0, y0, vx0, sy, vx1, cell_h, fg_px);
        } else {
            let ey = (acy.ceil() as usize).min(cell_h);
            fill_cell_rect(out, stride_px, fb_h, x0, y0, vx0, 0, vx1, ey, fg_px);
        }
        // Antialiased quarter-circle arc connecting the two tails.
        let hs = (t as f32) * 0.5;
        for ly in 0..cell_h {
            let py = ly as f32 + 0.5;
            if (go_down && py > acy) || (!go_down && py < acy) {
                continue;
            }
            for lx in 0..cell_w {
                let px = lx as f32 + 0.5;
                if (go_right && px > acx) || (!go_right && px < acx) {
                    continue;
                }
                let d = ((px - acx).powi(2) + (py - acy).powi(2)).sqrt();
                let cov = (hs + 0.5 - (d - r).abs()).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let a = (cov * 255.0).round() as u8;
                    put_cell_px(out, stride_px, fb_h, x0, y0, lx, ly, blend_px(fg, bg, a));
                }
            }
        }
        return true;
    }

    if let Some((up, down, left, right)) = box_drawing_arms(ch) {
        let hvx0 = cell_w.saturating_sub(heavy) / 2;
        let hvx1 = (hvx0 + heavy).min(cell_w);
        let hhy0 = cell_h.saturating_sub(heavy) / 2;
        let hhy1 = (hhy0 + heavy).min(cell_h);
        let dgap = (t * 2).max(2);
        let dvx_l = vx0.saturating_sub(dgap / 2 + t / 2);
        let dvx_r = (vx1 + dgap / 2).min(cell_w.saturating_sub(t));
        let dhy_t = hy0.saturating_sub(dgap / 2 + t / 2);
        let dhy_b = (hy1 + dgap / 2).min(cell_h.saturating_sub(t));

        let mid_y_top = if left == 3 || right == 3 {
            (dhy_b + t).min(cell_h)
        } else if left == 2 || right == 2 {
            hhy1
        } else {
            hy1
        };
        let mid_y_bot = if left == 3 || right == 3 {
            dhy_t
        } else if left == 2 || right == 2 {
            hhy0
        } else {
            hy0
        };
        let mid_x_left = if up == 3 || down == 3 {
            (dvx_r + t).min(cell_w)
        } else if up == 2 || down == 2 {
            hvx1
        } else {
            vx1
        };
        let mid_x_right = if up == 3 || down == 3 {
            dvx_l
        } else if up == 2 || down == 2 {
            hvx0
        } else {
            vx0
        };

        let draw_v = |out: &mut [u8], ry0: usize, ry1: usize, w: u8| match w {
            1 => fill_cell_rect(out, stride_px, fb_h, x0, y0, vx0, ry0, vx1, ry1, fg_px),
            2 => fill_cell_rect(out, stride_px, fb_h, x0, y0, hvx0, ry0, hvx1, ry1, fg_px),
            3 => {
                fill_cell_rect(out, stride_px, fb_h, x0, y0, dvx_l, ry0, dvx_l + t, ry1, fg_px);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, dvx_r, ry0, dvx_r + t, ry1, fg_px);
            }
            _ => {}
        };
        let draw_h = |out: &mut [u8], rx0: usize, rx1: usize, w: u8| match w {
            1 => fill_cell_rect(out, stride_px, fb_h, x0, y0, rx0, hy0, rx1, hy1, fg_px),
            2 => fill_cell_rect(out, stride_px, fb_h, x0, y0, rx0, hhy0, rx1, hhy1, fg_px),
            3 => {
                fill_cell_rect(out, stride_px, fb_h, x0, y0, rx0, dhy_t, rx1, dhy_t + t, fg_px);
                fill_cell_rect(out, stride_px, fb_h, x0, y0, rx0, dhy_b, rx1, dhy_b + t, fg_px);
            }
            _ => {}
        };
        draw_v(out, 0, mid_y_top, up);
        draw_v(out, mid_y_bot, cell_h, down);
        draw_h(out, 0, mid_x_left, left);
        draw_h(out, mid_x_right, cell_w, right);
        return true;
    }

    // Dashed lines & diagonals: scale 8x12 bitmap cleanly into cell.
    draw_scaled_8x12(out, stride_px, fb_h, x0, y0, cell_w, cell_h, ch, false, fg_px);
    true
}

#[allow(clippy::too_many_arguments)]
fn draw_scaled_8x12(
    out: &mut [u8],
    stride_px: usize,
    fb_h: usize,
    x0: usize,
    y0: usize,
    cell_w: usize,
    cell_h: usize,
    ch: char,
    bold: bool,
    fg_px: [u8; 4],
) {
    let glyph = glyph_8x12(ch);
    for ly in 0..cell_h {
        let gy = (ly * 12) / cell_h.max(1);
        let bits = glyph[gy.min(11)];
        if bits == 0 {
            continue;
        }
        let py = y0 + ly;
        if py >= fb_h {
            break;
        }
        let row_off = py * stride_px * 4;
        for lx in 0..cell_w {
            let gx = (lx * 8) / cell_w.max(1);
            let set = (bits & (1 << (7 - gx))) != 0
                || (bold && gx > 0 && (bits & (1 << (8 - gx))) != 0);
            if set {
                let px = x0 + lx;
                if px < stride_px {
                    out[row_off + px * 4..row_off + px * 4 + 4].copy_from_slice(&fg_px);
                }
            }
        }
    }
}

/// Resolves a font specification (`"monospace"`, `"Monaspace Neon NF"`, `"/path/to/font.ttf"`)
/// into `(regular_path, optional_bold_path, display_name)`. Returns `None` for `"bitmap"` or error.
pub fn resolve_font_paths(spec: &str) -> Option<(PathBuf, Option<PathBuf>, String)> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("bitmap") {
        return None;
    }
    let direct = Path::new(trimmed);
    if !trimmed.is_empty() && direct.is_file() {
        let label = direct
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(trimmed)
            .to_owned();
        return Some((direct.to_path_buf(), None, label));
    }

    let query = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        "monospace"
    } else {
        trimmed
    };
    let out = Command::new("fc-match")
        .args(["-f", "%{file}\n%{family}", query])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let reg_str = lines.next()?.trim();
    if reg_str.is_empty() || !Path::new(reg_str).is_file() {
        return None;
    }
    let family = lines
        .next()
        .and_then(|f| f.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(query)
        .to_owned();

    let bold_query = format!("{query}:weight=bold");
    let bold_path = Command::new("fc-match")
        .args(["-f", "%{file}", &bold_query])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|p| !p.is_empty() && p != reg_str && Path::new(p).is_file())
        .map(PathBuf::from);

    Some((PathBuf::from(reg_str), bold_path, family))
}

/// Lists installed monospace font families (via `fc-list`) plus the built-in `"bitmap"` font.
pub fn discover_monospace_fonts() -> Vec<String> {
    let mut families = Vec::new();
    for pattern in [":mono:style=Regular", ":mono"] {
        if let Ok(out) = Command::new("fc-list").args([pattern, "family"]).output() {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    if let Some(primary) = line.split(',').next().map(str::trim) {
                        if !primary.is_empty() {
                            families.push(primary.to_owned());
                        }
                    }
                }
                if !families.is_empty() {
                    break;
                }
            }
        }
    }
    families.sort();
    families.dedup();
    families.push("bitmap".to_owned());
    families
}

enum FontBackend {
    Bitmap {
        scale: u32,
    },
    FreeType {
        face: FreeTypeFace,
        cache: HashMap<(char, bool), Option<RasterGlyph>>,
    },
}

/// Unified terminal font renderer supporting FreeType2 TrueType/OpenType fonts and
/// the built-in crisp 8x12 bitmap fallback.
pub struct FontRenderer {
    name: String,
    generation: u64,
    backend: FontBackend,
}

impl FontRenderer {
    /// Opens a font by family name, file path, `"monospace"` / `"auto"`, or `"bitmap"`.
    /// Automatically falls back to the built-in 8x12 bitmap font if FreeType or the font
    /// cannot be loaded.
    pub fn open(spec: &str, pixel_size: u32) -> Self {
        let px = pixel_size.clamp(8, 96);
        if let Some((reg, bold, family)) = resolve_font_paths(spec) {
            if let Some(face) = FreeTypeFace::open(&reg, bold.as_deref(), px) {
                return Self {
                    name: family,
                    generation: 1,
                    backend: FontBackend::FreeType {
                        face,
                        cache: HashMap::with_capacity(256),
                    },
                };
            }
        }
        let scale = ((px + GLYPH_H / 2) / GLYPH_H).clamp(1, 6);
        Self::bitmap(scale)
    }

    pub fn bitmap(scale: u32) -> Self {
        Self {
            name: "bitmap".to_owned(),
            generation: 1,
            backend: FontBackend::Bitmap {
                scale: scale.clamp(1, 6),
            },
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_freetype(&self) -> bool {
        matches!(self.backend, FontBackend::FreeType { .. })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn pixel_size(&self) -> u32 {
        match &self.backend {
            FontBackend::Bitmap { scale } => *scale * GLYPH_H,
            FontBackend::FreeType { face, .. } => face.pixel_size(),
        }
    }

    pub fn cell_size(&self) -> (u32, u32) {
        match &self.backend {
            FontBackend::Bitmap { scale } => (GLYPH_W * *scale, GLYPH_H * *scale),
            FontBackend::FreeType { face, .. } => {
                let m = face.metrics();
                (m.cell_w, m.cell_h)
            }
        }
    }

    pub fn set_pixel_size(&mut self, pixel_size: u32) -> bool {
        let px = pixel_size.clamp(8, 96);
        match &mut self.backend {
            FontBackend::Bitmap { scale } => {
                let next = ((px + GLYPH_H / 2) / GLYPH_H).clamp(1, 6);
                if next != *scale {
                    *scale = next;
                    self.generation = self.generation.wrapping_add(1);
                    true
                } else {
                    false
                }
            }
            FontBackend::FreeType { face, cache } => {
                if px != face.pixel_size() && face.set_pixel_size(px) {
                    cache.clear();
                    self.generation = self.generation.wrapping_add(1);
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn zoom_in(&mut self) -> bool {
        match &mut self.backend {
            FontBackend::Bitmap { scale } => {
                let next = (*scale + 1).min(6);
                if next != *scale {
                    *scale = next;
                    self.generation = self.generation.wrapping_add(1);
                    true
                } else {
                    false
                }
            }
            FontBackend::FreeType { face, .. } => {
                let next = (face.pixel_size() + 2).min(96);
                self.set_pixel_size(next)
            }
        }
    }

    pub fn zoom_out(&mut self) -> bool {
        match &mut self.backend {
            FontBackend::Bitmap { scale } => {
                let next = scale.saturating_sub(1).max(1);
                if next != *scale {
                    *scale = next;
                    self.generation = self.generation.wrapping_add(1);
                    true
                } else {
                    false
                }
            }
            FontBackend::FreeType { face, .. } => {
                let next = face.pixel_size().saturating_sub(2).max(10);
                self.set_pixel_size(next)
            }
        }
    }

    /// Switches to a new font spec while preserving the current pixel size.
    pub fn switch_font(&mut self, spec: &str) {
        let px = self.pixel_size();
        let next_gen = self.generation.wrapping_add(1);
        let mut next = Self::open(spec, px);
        next.generation = next_gen;
        *self = next;
    }

    /// Draws `ch` strictly inside `[x0, x0 + cell_w) × [y0, y0 + cell_h)` so incremental
    /// cell-diffed redraws never bleed into adjacent cells.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_glyph(
        &mut self,
        out: &mut [u8],
        stride_px: usize,
        fb_h: usize,
        x0: usize,
        y0: usize,
        ch: char,
        bold: bool,
        fg: u32,
        bg: u32,
    ) {
        if ch == ' ' {
            return;
        }
        let (cw_u, ch_u) = self.cell_size();
        let cell_w = cw_u as usize;
        let cell_h = ch_u as usize;

        match &mut self.backend {
            FontBackend::Bitmap { scale } => {
                let s = (*scale).max(1) as usize;
                let fg_px = fg.to_le_bytes();
                let glyph = glyph_8x12(ch);
                for (gy, &bits) in glyph.iter().enumerate() {
                    if bits == 0 {
                        continue;
                    }
                    for sy in 0..s {
                        let py = y0 + gy * s + sy;
                        if py >= fb_h {
                            break;
                        }
                        let row_off = py * stride_px * 4;
                        for gx in 0..8usize {
                            let set = (bits & (1 << (7 - gx))) != 0
                                || (bold && gx > 0 && (bits & (1 << (8 - gx))) != 0);
                            if set {
                                for sx in 0..s {
                                    let px = x0 + gx * s + sx;
                                    if px < stride_px {
                                        out[row_off + px * 4..row_off + px * 4 + 4]
                                            .copy_from_slice(&fg_px);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            FontBackend::FreeType { face, cache } => {
                if draw_geometric_cell(out, stride_px, fb_h, x0, y0, cell_w, cell_h, ch, fg, bg) {
                    return;
                }
                let synthetic_bold = bold && !face.has_bold_face();
                let baseline = face.metrics().baseline;
                let key = (ch, bold && face.has_bold_face());
                let entry = cache
                    .entry(key)
                    .or_insert_with(|| face.rasterize(ch, key.1));
                let Some(glyph) = entry.as_ref() else {
                    draw_scaled_8x12(
                        out,
                        stride_px,
                        fb_h,
                        x0,
                        y0,
                        cell_w,
                        cell_h,
                        ch,
                        bold,
                        fg.to_le_bytes(),
                    );
                    return;
                };
                let gw = glyph.width as usize;
                let gh = glyph.height as usize;
                if gw == 0 || gh == 0 {
                    return;
                }
                let dst_x0 = glyph.left;
                let dst_y0 = baseline - glyph.top;
                let x_limit = (x0 + cell_w).min(stride_px);
                let y_limit = (y0 + cell_h).min(fb_h);
                for gy in 0..gh {
                    let ly = dst_y0 + gy as i32;
                    if ly < 0 || ly >= cell_h as i32 {
                        continue;
                    }
                    let py = y0 + ly as usize;
                    if py >= y_limit {
                        break;
                    }
                    let row_off = py * stride_px * 4;
                    let src_row = gy * gw;
                    for gx in 0..gw {
                        let mut a = glyph.alpha[src_row + gx];
                        if synthetic_bold && gx > 0 {
                            a = a.max(glyph.alpha[src_row + gx - 1]);
                        }
                        if a == 0 {
                            continue;
                        }
                        let lx = dst_x0 + gx as i32;
                        if lx < 0 || lx >= cell_w as i32 {
                            continue;
                        }
                        let px = x0 + lx as usize;
                        if px < x_limit {
                            let c = blend_px(fg, bg, a);
                            out[row_off + px * 4..row_off + px * 4 + 4].copy_from_slice(&c);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_braille_box_drawing_and_block_elements() {
        assert_eq!(glyph_8x12('\u{2800}'), [0u8; 12]);
        assert_eq!(glyph_8x12('\u{28FF}')[0], 0x66);
        assert_eq!(glyph_8x12('\u{28FF}')[9], 0x66);
        assert_eq!(glyph_8x12('█'), [0xFF; 12]);
        assert_eq!(glyph_8x12('▀')[0], 0xFF);
        assert_eq!(glyph_8x12('▀')[11], 0x00);
        assert_eq!(glyph_8x12('─')[5], 0xFF);
        assert_eq!(glyph_8x12('│')[0], 0x10);
        // Rounded corners must align vertically with '│' (0x10) and horizontally on row 5.
        assert_eq!(glyph_8x12('╭')[11], glyph_8x12('│')[0]);
        assert_eq!(glyph_8x12('╮')[11], glyph_8x12('│')[0]);
        assert_eq!(glyph_8x12('╯')[0], glyph_8x12('│')[11]);
        assert_eq!(glyph_8x12('╰')[0], glyph_8x12('│')[11]);
        assert_ne!(glyph_8x12('╭')[5] & 0x01, 0);
        assert_ne!(glyph_8x12('╮')[5] & 0x80, 0);
        assert_ne!(glyph_8x12('╯')[5] & 0x80, 0);
        assert_ne!(glyph_8x12('╰')[5] & 0x01, 0);
        assert_ne!(glyph_8x12('▲'), glyph_8x12('?'));
    }

    #[test]
    fn geometric_rounded_corners_align_with_vertical_line() {
        let cell_w = 18usize;
        let cell_h = 34usize;
        let fg = 0xFFFF_FFFFu32;
        let bg = 0xFF00_0000u32;
        let render = |ch: char| -> Vec<u8> {
            let mut buf = vec![0u8; cell_w * cell_h * 4];
            assert!(draw_geometric_cell(
                &mut buf, cell_w, cell_h, 0, 0, cell_w, cell_h, ch, fg, bg
            ));
            buf
        };
        let vline = render('│');
        let tr = render('╮');
        let br = render('╯');
        let tl = render('╭');
        let bl = render('╰');
        let row_slice = |b: &[u8], y: usize| -> Vec<u8> {
            b[y * cell_w * 4..(y + 1) * cell_w * 4].to_vec()
        };
        assert_eq!(row_slice(&tr, cell_h - 1), row_slice(&vline, 0));
        assert_eq!(row_slice(&tl, cell_h - 1), row_slice(&vline, 0));
        assert_eq!(row_slice(&br, 0), row_slice(&vline, cell_h - 1));
        assert_eq!(row_slice(&bl, 0), row_slice(&vline, cell_h - 1));
    }

    #[test]
    fn font_renderer_opens_bitmap_and_system_monospace() {
        let mut bm = FontRenderer::open("bitmap", 24);
        assert!(!bm.is_freetype());
        assert_eq!(bm.cell_size(), (16, 24));
        assert!(bm.zoom_in());
        assert_eq!(bm.cell_size(), (24, 36));

        let mut sys = FontRenderer::open("monospace", 24);
        let (cw, ch) = sys.cell_size();
        assert!(cw >= 6 && ch >= 12);
        let mut buf = vec![0u8; (cw as usize) * (ch as usize) * 4];
        sys.draw_glyph(&mut buf, cw as usize, ch as usize, 0, 0, 'A', false, 0xFFFF_FFFF, 0xFF00_0000);
        assert!(buf.iter().any(|&b| b != 0));
    }
}
