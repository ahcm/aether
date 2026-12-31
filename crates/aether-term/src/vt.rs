#![forbid(unsafe_code)]

//! VT100/ANSI/xterm terminal grid, escape parser, ARGB8888 HiDPI renderer,
//! and Linux evdev key-to-ANSI encoder.

use std::collections::VecDeque;

use aether_input::{MOD_ALT, MOD_ALTGR, MOD_CTRL, MOD_SHIFT};

use crate::font::FontRenderer;

pub const DEFAULT_BG: u32 = 0xFF0F_172A;
pub const DEFAULT_FG: u32 = 0xFFE2_E8F0;
pub const CURSOR_COLOR: u32 = 0xFF38_BDF8;
pub const SELECTION_BG: u32 = 0xFF25_63EB;
pub const SELECTION_FG: u32 = 0xFFFF_FFFF;
const MAX_SCROLLBACK_LINES: usize = 2000;

const ANSI_16: [u32; 16] = [
    0xFF1E_293B, // 0 black
    0xFFF8_7171, // 1 red
    0xFF4A_DE80, // 2 green
    0xFFFA_CC15, // 3 yellow
    0xFF60_A5FA, // 4 blue
    0xFFC0_84FC, // 5 magenta
    0xFF22_D3EE, // 6 cyan
    0xFFE2_E8F0, // 7 white
    0xFF64_748B, // 8 bright black
    0xFFFC_A5A5, // 9 bright red
    0xFF86_EFAC, // 10 bright green
    0xFFFD_E047, // 11 bright yellow
    0xFF93_C5FD, // 12 bright blue
    0xFFD8_B4FE, // 13 bright magenta
    0xFF67_E8F9, // 14 bright cyan
    0xFFFF_FFFF, // 15 bright white
];

fn xterm_256_color(idx: u8) -> u32 {
    if idx < 16 {
        return ANSI_16[idx as usize];
    }
    if idx < 232 {
        let v = idx - 16;
        let r = v / 36;
        let g = (v % 36) / 6;
        let b = v % 6;
        let ch = |c: u8| if c == 0 { 0u32 } else { 55 + u32::from(c) * 40 };
        return 0xFF00_0000 | (ch(r) << 16) | (ch(g) << 8) | ch(b);
    }
    let gray = 8 + u32::from(idx - 232) * 10;
    0xFF00_0000 | (gray << 16) | (gray << 8) | gray
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: u32,
    pub bg: u32,
    pub bold: bool,
    pub reverse: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            bold: false,
            reverse: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    Ground,
    Esc,
    EscCharset(u8),
    EscIgnoreOne,
    Csi,
    Osc,
    OscEsc,
    Dcs,
    DcsEsc,
    StringIgnore,
    StringIgnoreEsc,
}

fn dec_special_graphics(b: u8) -> char {
    match b {
        b'`' => '◆',
        b'a' => '▒',
        b'f' => '°',
        b'g' => '±',
        b'j' => '┘',
        b'k' => '┐',
        b'l' => '┌',
        b'm' => '└',
        b'n' => '┼',
        b'o' => '⎺',
        b'p' => '⎻',
        b'q' => '─',
        b'r' => '⎼',
        b's' => '⎽',
        b't' => '├',
        b'u' => '┤',
        b'v' => '┴',
        b'w' => '┬',
        b'x' => '│',
        b'y' => '≤',
        b'z' => '≥',
        b'{' => 'π',
        b'|' => '≠',
        b'}' => '£',
        b'~' => '·',
        _ => b as char,
    }
}

fn format_osc_rgb(argb: u32) -> String {
    let r = (argb >> 16) & 0xFF;
    let g = (argb >> 8) & 0xFF;
    let b = argb & 0xFF;
    format!("rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}")
}

pub struct TerminalGrid {
    pub cols: usize,
    pub rows: usize,
    cells: Vec<Cell>,
    scrollback: VecDeque<Vec<Cell>>,
    pub scroll_offset: usize,
    pub selection: Option<((usize, usize), (usize, usize))>,
    alt_cells: Option<(Vec<Cell>, usize, usize)>,
    pub cur_col: usize,
    pub cur_row: usize,
    saved_cursor: (usize, usize),
    scroll_top: usize,
    scroll_bottom: usize,
    wrap_next: bool,
    pub cursor_visible: bool,
    pub app_cursor_keys: bool,
    fg: u32,
    bg: u32,
    bold: bool,
    reverse: bool,
    state: ParserState,
    csi_buf: Vec<u8>,
    osc_buf: Vec<u8>,
    g0_dec_graphics: bool,
    g1_dec_graphics: bool,
    use_g1: bool,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
    replies: Vec<u8>,
    last_render_geom: Option<(u32, u32, u32, u32, u32, u64)>,
    last_render_cells: Vec<(Cell, bool, bool, bool)>,
}

impl TerminalGrid {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            cells: vec![Cell::default(); cols * rows],
            scrollback: VecDeque::new(),
            scroll_offset: 0,
            selection: None,
            alt_cells: None,
            cur_col: 0,
            cur_row: 0,
            saved_cursor: (0, 0),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            wrap_next: false,
            cursor_visible: true,
            app_cursor_keys: false,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            bold: false,
            reverse: false,
            state: ParserState::Ground,
            csi_buf: Vec::with_capacity(32),
            osc_buf: Vec::with_capacity(64),
            g0_dec_graphics: false,
            g1_dec_graphics: false,
            use_g1: false,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            replies: Vec::new(),
            last_render_geom: None,
            last_render_cells: Vec::new(),
        }
    }

    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        let mut next = vec![Cell::default(); new_cols * new_rows];
        let copy_rows = self.rows.min(new_rows);
        let copy_cols = self.cols.min(new_cols);
        for r in 0..copy_rows {
            for c in 0..copy_cols {
                next[r * new_cols + c] = self.cells[r * self.cols + c];
            }
        }
        self.cells = next;
        self.cols = new_cols;
        self.rows = new_rows;
        self.cur_col = self.cur_col.min(new_cols - 1);
        self.cur_row = self.cur_row.min(new_rows - 1);
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.wrap_next = false;
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
        self.selection = None;
    }

    pub fn is_alt_screen(&self) -> bool {
        self.alt_cells.is_some()
    }

    pub fn scroll_view(&mut self, delta_lines: i32) {
        if self.alt_cells.is_some() {
            self.scroll_offset = 0;
            return;
        }
        let max_off = self.scrollback.len();
        let next = if delta_lines >= 0 {
            self.scroll_offset.saturating_add(delta_lines as usize).min(max_off)
        } else {
            self.scroll_offset.saturating_sub(delta_lines.unsigned_abs() as usize)
        };
        if next != self.scroll_offset {
            self.scroll_offset = next;
            self.selection = None;
        }
    }

    pub fn reset_scroll(&mut self) {
        self.scroll_offset = 0;
    }

    pub fn visible_cell(&self, col: usize, row: usize) -> Cell {
        if col >= self.cols || row >= self.rows {
            return Cell::default();
        }
        if self.alt_cells.is_some() || self.scroll_offset == 0 {
            return self.cells[row * self.cols + col];
        }
        let sb_len = self.scrollback.len();
        let off = self.scroll_offset.min(sb_len);
        let start = sb_len - off;
        let virt = start + row;
        if virt < sb_len {
            self.scrollback[virt].get(col).copied().unwrap_or_default()
        } else {
            let live_row = virt - sb_len;
            if live_row < self.rows {
                self.cells[live_row * self.cols + col]
            } else {
                Cell::default()
            }
        }
    }

    pub fn set_selection(&mut self, anchor: (usize, usize), end: (usize, usize)) {
        let a = (anchor.0.min(self.cols - 1), anchor.1.min(self.rows - 1));
        let b = (end.0.min(self.cols - 1), end.1.min(self.rows - 1));
        self.selection = Some((a, b));
    }

    pub fn select_word_at(&mut self, col: usize, row: usize) {
        let col = col.min(self.cols - 1);
        let row = row.min(self.rows - 1);
        let is_word = |c: char| !c.is_whitespace() && !matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | ',' | ';');
        let ch = self.visible_cell(col, row).ch;
        if !is_word(ch) {
            self.set_selection((col, row), (col, row));
            return;
        }
        let mut c0 = col;
        while c0 > 0 && is_word(self.visible_cell(c0 - 1, row).ch) {
            c0 -= 1;
        }
        let mut c1 = col;
        while c1 + 1 < self.cols && is_word(self.visible_cell(c1 + 1, row).ch) {
            c1 += 1;
        }
        self.set_selection((c0, row), (c1, row));
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    fn normalized_selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let (a, b) = self.selection?;
        if (a.1, a.0) <= (b.1, b.0) {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    pub fn is_selected(&self, col: usize, row: usize) -> bool {
        let Some(((c0, r0), (c1, r1))) = self.normalized_selection() else {
            return false;
        };
        if row < r0 || row > r1 {
            return false;
        }
        if r0 == r1 {
            col >= c0 && col <= c1
        } else if row == r0 {
            col >= c0
        } else if row == r1 {
            col <= c1
        } else {
            true
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let ((c0, r0), (c1, r1)) = self.normalized_selection()?;
        let mut lines = Vec::with_capacity(r1 - r0 + 1);
        for r in r0..=r1 {
            let start_c = if r == r0 { c0 } else { 0 };
            let end_c = if r == r1 { c1 } else { self.cols - 1 };
            let mut line = String::with_capacity(end_c.saturating_sub(start_c) + 1);
            for c in start_c..=end_c {
                line.push(self.visible_cell(c, r).ch);
            }
            lines.push(line.trim_end().to_owned());
        }
        let text = lines.join("\n");
        if text.is_empty() { None } else { Some(text) }
    }

    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    pub fn cell(&self, col: usize, row: usize) -> Cell {
        self.cells[row * self.cols + col]
    }

    pub fn row_text(&self, row: usize) -> String {
        let start = row * self.cols;
        self.cells[start..start + self.cols]
            .iter()
            .map(|c| c.ch)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.feed_byte(b);
        }
    }

    fn blank_cell(&self) -> Cell {
        Cell {
            ch: ' ',
            fg: self.fg,
            bg: self.bg,
            bold: false,
            reverse: false,
        }
    }

    fn feed_byte(&mut self, b: u8) {
        match self.state {
            ParserState::Ground => {
                if self.utf8_need > 0 {
                    if (b & 0xC0) == 0x80 {
                        self.utf8_buf[self.utf8_len] = b;
                        self.utf8_len += 1;
                        if self.utf8_len == self.utf8_need {
                            let s = std::str::from_utf8(&self.utf8_buf[..self.utf8_len])
                                .ok()
                                .and_then(|s| s.chars().next())
                                .unwrap_or('?');
                            self.utf8_len = 0;
                            self.utf8_need = 0;
                            self.put_char(s);
                        }
                        return;
                    } else {
                        self.utf8_len = 0;
                        self.utf8_need = 0;
                    }
                }
                match b {
                    0x1B => self.state = ParserState::Esc,
                    b'\r' => {
                        self.cur_col = 0;
                        self.wrap_next = false;
                    }
                    b'\n' | 0x0B | 0x0C => self.line_feed(),
                    0x08 => {
                        self.wrap_next = false;
                        self.cur_col = self.cur_col.saturating_sub(1);
                    }
                    b'\t' => {
                        self.wrap_next = false;
                        self.cur_col = ((self.cur_col / 8) + 1) * 8;
                        if self.cur_col >= self.cols {
                            self.cur_col = self.cols - 1;
                        }
                    }
                    0x0E => self.use_g1 = true,
                    0x0F => self.use_g1 = false,
                    0x07 | 0x00 => {}
                    0x20..=0x7E => {
                        let dec_active = if self.use_g1 {
                            self.g1_dec_graphics
                        } else {
                            self.g0_dec_graphics
                        };
                        let ch = if dec_active {
                            dec_special_graphics(b)
                        } else {
                            b as char
                        };
                        self.put_char(ch);
                    }
                    0xC0..=0xDF => {
                        self.utf8_buf[0] = b;
                        self.utf8_len = 1;
                        self.utf8_need = 2;
                    }
                    0xE0..=0xEF => {
                        self.utf8_buf[0] = b;
                        self.utf8_len = 1;
                        self.utf8_need = 3;
                    }
                    0xF0..=0xF7 => {
                        self.utf8_buf[0] = b;
                        self.utf8_len = 1;
                        self.utf8_need = 4;
                    }
                    _ => {}
                }
            }
            ParserState::Esc => match b {
                b'[' => {
                    self.csi_buf.clear();
                    self.state = ParserState::Csi;
                }
                b']' => {
                    self.osc_buf.clear();
                    self.state = ParserState::Osc;
                }
                b'P' => {
                    self.osc_buf.clear();
                    self.state = ParserState::Dcs;
                }
                b'X' | b'^' | b'_' => {
                    self.state = ParserState::StringIgnore;
                }
                b'(' | b')' => self.state = ParserState::EscCharset(b),
                b'*' | b'+' | b'#' => self.state = ParserState::EscIgnoreOne,
                b'7' => {
                    self.saved_cursor = (self.cur_col, self.cur_row);
                    self.state = ParserState::Ground;
                }
                b'8' => {
                    self.cur_col = self.saved_cursor.0.min(self.cols - 1);
                    self.cur_row = self.saved_cursor.1.min(self.rows - 1);
                    self.wrap_next = false;
                    self.state = ParserState::Ground;
                }
                b'D' => {
                    self.line_feed();
                    self.state = ParserState::Ground;
                }
                b'E' => {
                    self.cur_col = 0;
                    self.line_feed();
                    self.state = ParserState::Ground;
                }
                b'M' => {
                    self.reverse_index();
                    self.state = ParserState::Ground;
                }
                b'c' => {
                    let cols = self.cols;
                    let rows = self.rows;
                    *self = Self::new(cols, rows);
                }
                _ => self.state = ParserState::Ground,
            },
            ParserState::EscCharset(slot) => {
                let is_dec = b == b'0';
                if slot == b'(' {
                    self.g0_dec_graphics = is_dec;
                } else if slot == b')' {
                    self.g1_dec_graphics = is_dec;
                }
                self.state = ParserState::Ground;
            }
            ParserState::EscIgnoreOne => {
                self.state = ParserState::Ground;
            }
            ParserState::Csi => {
                if (0x40..=0x7E).contains(&b) {
                    let seq = std::mem::take(&mut self.csi_buf);
                    self.state = ParserState::Ground;
                    self.dispatch_csi(&seq, b);
                } else if self.csi_buf.len() < 64 {
                    self.csi_buf.push(b);
                }
            }
            ParserState::Osc => {
                if b == 0x07 {
                    let seq = std::mem::take(&mut self.osc_buf);
                    self.state = ParserState::Ground;
                    self.dispatch_osc(&seq, b"\x07");
                } else if b == 0x1B {
                    self.state = ParserState::OscEsc;
                } else if self.osc_buf.len() < 256 {
                    self.osc_buf.push(b);
                }
            }
            ParserState::OscEsc => {
                if b == b'\\' {
                    let seq = std::mem::take(&mut self.osc_buf);
                    self.dispatch_osc(&seq, b"\x1b\\");
                } else {
                    self.osc_buf.clear();
                }
                self.state = ParserState::Ground;
            }
            ParserState::Dcs => {
                if b == 0x1B {
                    self.state = ParserState::DcsEsc;
                } else if b == 0x18 || b == 0x1A {
                    self.osc_buf.clear();
                    self.state = ParserState::Ground;
                } else if self.osc_buf.len() < 256 {
                    self.osc_buf.push(b);
                }
            }
            ParserState::DcsEsc => {
                if b == b'\\' {
                    let seq = std::mem::take(&mut self.osc_buf);
                    self.dispatch_dcs(&seq);
                } else {
                    self.osc_buf.clear();
                }
                self.state = ParserState::Ground;
            }
            ParserState::StringIgnore => {
                if b == 0x1B {
                    self.state = ParserState::StringIgnoreEsc;
                } else if b == 0x18 || b == 0x1A {
                    self.state = ParserState::Ground;
                }
            }
            ParserState::StringIgnoreEsc => {
                self.state = ParserState::Ground;
            }
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.wrap_next {
            self.cur_col = 0;
            self.line_feed();
            self.wrap_next = false;
        }
        let idx = self.cur_row * self.cols + self.cur_col;
        self.cells[idx] = Cell {
            ch,
            fg: self.fg,
            bg: self.bg,
            bold: self.bold,
            reverse: self.reverse,
        };
        if self.cur_col + 1 >= self.cols {
            self.wrap_next = true;
        } else {
            self.cur_col += 1;
        }
    }

    fn line_feed(&mut self) {
        self.wrap_next = false;
        if self.cur_row == self.scroll_bottom {
            self.scroll_up(1);
        } else if self.cur_row + 1 < self.rows {
            self.cur_row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.wrap_next = false;
        if self.cur_row == self.scroll_top {
            self.scroll_down(1);
        } else {
            self.cur_row = self.cur_row.saturating_sub(1);
        }
    }

    fn scroll_up(&mut self, n: usize) {
        let top = self.scroll_top;
        let bot = self.scroll_bottom;
        if top > bot || bot >= self.rows {
            return;
        }
        let n = n.min(bot - top + 1);
        if self.alt_cells.is_none() && top == 0 && bot + 1 == self.rows {
            for r in 0..n {
                let off = r * self.cols;
                self.scrollback
                    .push_back(self.cells[off..off + self.cols].to_vec());
                if self.scrollback.len() > MAX_SCROLLBACK_LINES {
                    self.scrollback.pop_front();
                }
            }
            if self.scroll_offset > 0 {
                self.scroll_offset = (self.scroll_offset + n).min(self.scrollback.len());
            }
        }
        let blank = self.blank_cell();
        for r in top..=bot.saturating_sub(n) {
            let dst = r * self.cols;
            let src = (r + n) * self.cols;
            self.cells.copy_within(src..src + self.cols, dst);
        }
        for r in (bot + 1 - n)..=bot {
            let off = r * self.cols;
            self.cells[off..off + self.cols].fill(blank);
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let top = self.scroll_top;
        let bot = self.scroll_bottom;
        if top > bot || bot >= self.rows {
            return;
        }
        let n = n.min(bot - top + 1);
        let blank = self.blank_cell();
        for r in (top + n..=bot).rev() {
            let dst = r * self.cols;
            let src = (r - n) * self.cols;
            self.cells.copy_within(src..src + self.cols, dst);
        }
        for r in top..(top + n) {
            let off = r * self.cols;
            self.cells[off..off + self.cols].fill(blank);
        }
    }

    fn dispatch_dcs(&mut self, raw: &[u8]) {
        if raw.starts_with(b"+q") {
            // XTGETTCAP query (e.g. nvim `ESC P +q4D73 ESC \`): reply unsupported immediately.
            self.replies.extend_from_slice(b"\x1bP0+r\x1b\\");
        } else if raw.starts_with(b"$q") {
            // DECRQSS query: reply invalid/unsupported immediately.
            self.replies.extend_from_slice(b"\x1bP0$r\x1b\\");
        }
    }

    fn dispatch_osc(&mut self, raw: &[u8], terminator: &[u8]) {
        let Ok(text) = std::str::from_utf8(raw) else {
            return;
        };
        let Some((code, arg)) = text.split_once(';') else {
            return;
        };
        if arg != "?" {
            return;
        }
        let color = match code {
            "10" => DEFAULT_FG,
            "11" => DEFAULT_BG,
            "12" => CURSOR_COLOR,
            _ => return,
        };
        let resp = format!("\x1b]{code};{}", format_osc_rgb(color));
        self.replies.extend_from_slice(resp.as_bytes());
        self.replies.extend_from_slice(terminator);
    }

    fn dispatch_csi(&mut self, raw: &[u8], cmd: u8) {
        let text = std::str::from_utf8(raw).unwrap_or("");
        let private = text.starts_with('?');
        let secondary = text.starts_with('>');
        let decrqm = text.ends_with('$');
        let body = text
            .trim_start_matches(['?', '>', '!'])
            .trim_end_matches('$');
        let params: Vec<usize> = if body.is_empty() {
            Vec::new()
        } else {
            body.split(';')
                .map(|p| p.parse::<usize>().unwrap_or(0))
                .collect()
        };
        let p = |idx: usize, def: usize| -> usize {
            params
                .get(idx)
                .copied()
                .map(|v| if v == 0 { def } else { v })
                .unwrap_or(def)
        };

        if secondary {
            if cmd == b'c' {
                // DA2 secondary device attributes (VT220-compatible xterm response).
                self.replies.extend_from_slice(b"\x1b[>1;10;0c");
            }
            return;
        }

        if private {
            match cmd {
                b'n' => {
                    // CSI ? 996 n: color-scheme DSR query (1 = dark background, 2 = light).
                    if params.first().copied() == Some(996) {
                        self.replies.extend_from_slice(b"\x1b[?997;1n");
                    }
                }
                b'p' if decrqm => {
                    let mode = params.first().copied().unwrap_or(0);
                    let status = match mode {
                        1 => if self.app_cursor_keys { 1 } else { 2 },
                        25 => if self.cursor_visible { 1 } else { 2 },
                        47 | 1047 | 1049 => if self.alt_cells.is_some() { 1 } else { 2 },
                        2031 => 2,
                        _ => 0,
                    };
                    let resp = format!("\x1b[?{mode};{status}$y");
                    self.replies.extend_from_slice(resp.as_bytes());
                }
                b'h' | b'l' => {
                    let enable = cmd == b'h';
                    for &mode in &params {
                        match mode {
                            1 => self.app_cursor_keys = enable,
                            25 => self.cursor_visible = enable,
                            47 | 1047 | 1049 => {
                                if enable && self.alt_cells.is_none() {
                                    let old = std::mem::replace(
                                        &mut self.cells,
                                        vec![Cell::default(); self.cols * self.rows],
                                    );
                                    self.alt_cells = Some((old, self.cur_col, self.cur_row));
                                    self.cur_col = 0;
                                    self.cur_row = 0;
                                    self.wrap_next = false;
                                } else if !enable {
                                    if let Some((orig, oc, or)) = self.alt_cells.take() {
                                        if orig.len() == self.cols * self.rows {
                                            self.cells = orig;
                                        }
                                        self.cur_col = oc.min(self.cols - 1);
                                        self.cur_row = or.min(self.rows - 1);
                                        self.wrap_next = false;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        let blank = self.blank_cell();
        match cmd {
            b'A' => {
                self.wrap_next = false;
                self.cur_row = self.cur_row.saturating_sub(p(0, 1));
            }
            b'B' => {
                self.wrap_next = false;
                self.cur_row = (self.cur_row + p(0, 1)).min(self.rows - 1);
            }
            b'C' => {
                self.wrap_next = false;
                self.cur_col = (self.cur_col + p(0, 1)).min(self.cols - 1);
            }
            b'D' => {
                self.wrap_next = false;
                self.cur_col = self.cur_col.saturating_sub(p(0, 1));
            }
            b'E' => {
                self.wrap_next = false;
                self.cur_col = 0;
                self.cur_row = (self.cur_row + p(0, 1)).min(self.rows - 1);
            }
            b'F' => {
                self.wrap_next = false;
                self.cur_col = 0;
                self.cur_row = self.cur_row.saturating_sub(p(0, 1));
            }
            b'G' | b'`' => {
                self.wrap_next = false;
                self.cur_col = p(0, 1).saturating_sub(1).min(self.cols - 1);
            }
            b'd' => {
                self.wrap_next = false;
                self.cur_row = p(0, 1).saturating_sub(1).min(self.rows - 1);
            }
            b'H' | b'f' => {
                self.wrap_next = false;
                self.cur_row = p(0, 1).saturating_sub(1).min(self.rows - 1);
                self.cur_col = p(1, 1).saturating_sub(1).min(self.cols - 1);
            }
            b'J' => {
                let mode = params.first().copied().unwrap_or(0);
                let cur_idx = self.cur_row * self.cols + self.cur_col;
                match mode {
                    0 => self.cells[cur_idx..].fill(blank),
                    1 => {
                        let end = (cur_idx + 1).min(self.cells.len());
                        self.cells[..end].fill(blank);
                    }
                    2 | 3 => self.cells.fill(blank),
                    _ => {}
                }
            }
            b'K' => {
                let mode = params.first().copied().unwrap_or(0);
                let row_start = self.cur_row * self.cols;
                let row_end = row_start + self.cols;
                let cur_idx = row_start + self.cur_col;
                match mode {
                    0 => self.cells[cur_idx..row_end].fill(blank),
                    1 => self.cells[row_start..=(cur_idx.min(row_end - 1))].fill(blank),
                    2 => self.cells[row_start..row_end].fill(blank),
                    _ => {}
                }
            }
            b'P' => {
                let n = p(0, 1).min(self.cols - self.cur_col);
                let row_start = self.cur_row * self.cols;
                let dst = row_start + self.cur_col;
                let src = dst + n;
                let end = row_start + self.cols;
                self.cells.copy_within(src..end, dst);
                self.cells[end - n..end].fill(blank);
            }
            b'@' => {
                let n = p(0, 1).min(self.cols - self.cur_col);
                let row_start = self.cur_row * self.cols;
                let src = row_start + self.cur_col;
                let end = row_start + self.cols;
                self.cells.copy_within(src..end - n, src + n);
                self.cells[src..src + n].fill(blank);
            }
            b'X' => {
                let n = p(0, 1).min(self.cols - self.cur_col);
                let start = self.cur_row * self.cols + self.cur_col;
                self.cells[start..start + n].fill(blank);
            }
            b'L' => {
                let old_top = self.scroll_top;
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    self.scroll_top = self.cur_row;
                    self.scroll_down(p(0, 1));
                    self.scroll_top = old_top;
                }
            }
            b'M' => {
                let old_top = self.scroll_top;
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    self.scroll_top = self.cur_row;
                    self.scroll_up(p(0, 1));
                    self.scroll_top = old_top;
                }
            }
            b'S' => self.scroll_up(p(0, 1)),
            b'T' => self.scroll_down(p(0, 1)),
            b'r' => {
                let top = p(0, 1).saturating_sub(1).min(self.rows - 1);
                let bot = p(1, self.rows).saturating_sub(1).min(self.rows - 1);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows - 1;
                }
                self.cur_col = 0;
                self.cur_row = 0;
                self.wrap_next = false;
            }
            b's' => self.saved_cursor = (self.cur_col, self.cur_row),
            b'u' => {
                self.cur_col = self.saved_cursor.0.min(self.cols - 1);
                self.cur_row = self.saved_cursor.1.min(self.rows - 1);
                self.wrap_next = false;
            }
            b'c' => {
                // DA1 primary device attributes (VT220 + ANSI color).
                if params.first().copied().unwrap_or(0) == 0 {
                    self.replies.extend_from_slice(b"\x1b[?62;22c");
                }
            }
            b'n' => match params.first().copied() {
                Some(5) => self.replies.extend_from_slice(b"\x1b[0n"),
                Some(6) => {
                    let resp = format!("\x1b[{};{}R", self.cur_row + 1, self.cur_col + 1);
                    self.replies.extend_from_slice(resp.as_bytes());
                }
                _ => {}
            },
            b'm' => self.apply_sgr(&params),
            _ => {}
        }
    }

    fn apply_sgr(&mut self, params: &[usize]) {
        if params.is_empty() {
            self.fg = DEFAULT_FG;
            self.bg = DEFAULT_BG;
            self.bold = false;
            self.reverse = false;
            return;
        }
        let mut i = 0;
        while i < params.len() {
            match params[i] {
                0 => {
                    self.fg = DEFAULT_FG;
                    self.bg = DEFAULT_BG;
                    self.bold = false;
                    self.reverse = false;
                }
                1 => self.bold = true,
                22 => self.bold = false,
                7 => self.reverse = true,
                27 => self.reverse = false,
                30..=37 => self.fg = ANSI_16[params[i] - 30],
                39 => self.fg = DEFAULT_FG,
                40..=47 => self.bg = ANSI_16[params[i] - 40],
                49 => self.bg = DEFAULT_BG,
                90..=97 => self.fg = ANSI_16[8 + (params[i] - 90)],
                100..=107 => self.bg = ANSI_16[8 + (params[i] - 100)],
                38 | 48 => {
                    let is_fg = params[i] == 38;
                    if i + 2 < params.len() && params[i + 1] == 5 {
                        let c = xterm_256_color((params[i + 2] & 0xFF) as u8);
                        if is_fg {
                            self.fg = c;
                        } else {
                            self.bg = c;
                        }
                        i += 2;
                    } else if i + 4 < params.len() && params[i + 1] == 2 {
                        let r = (params[i + 2] & 0xFF) as u32;
                        let g = (params[i + 3] & 0xFF) as u32;
                        let b = (params[i + 4] & 0xFF) as u32;
                        let c = 0xFF00_0000 | (r << 16) | (g << 8) | b;
                        if is_fg {
                            self.fg = c;
                        } else {
                            self.bg = c;
                        }
                        i += 4;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Renders the terminal grid into an ARGB8888/XRGB8888 byte buffer using the built-in 8x12 font.
    pub fn render_argb8888(
        &self,
        out: &mut [u8],
        width: u32,
        height: u32,
        scale: u32,
        pad: u32,
        focused: bool,
    ) {
        let mut font = FontRenderer::bitmap(scale.max(1));
        self.render_argb8888_with_font(out, width, height, &mut font, pad, focused);
    }

    /// Renders the terminal grid into an ARGB8888/XRGB8888 byte buffer (`width * height * 4`)
    /// using the supplied `FontRenderer` (FreeType TrueType/OpenType or built-in bitmap).
    pub fn render_argb8888_with_font(
        &self,
        out: &mut [u8],
        width: u32,
        height: u32,
        font: &mut FontRenderer,
        pad: u32,
        focused: bool,
    ) {
        let w = width as usize;
        let h = height as usize;
        let (cw_u, ch_u) = font.cell_size();
        let cell_w = cw_u.max(1) as usize;
        let cell_h = ch_u.max(1) as usize;
        let pad_px = pad as usize;

        let bg_bytes = DEFAULT_BG.to_le_bytes();
        for chunk in out[..w * h * 4].chunks_exact_mut(4) {
            chunk.copy_from_slice(&bg_bytes);
        }

        for row in 0..self.rows {
            let y0 = pad_px + row * cell_h;
            if y0 >= h {
                break;
            }
            for col in 0..self.cols {
                let x0 = pad_px + col * cell_w;
                if x0 >= w {
                    break;
                }
                let cell = self.visible_cell(col, row);
                let is_cursor = self.cursor_visible
                    && self.scroll_offset == 0
                    && row == self.cur_row
                    && col == self.cur_col;
                let selected = self.is_selected(col, row);
                Self::draw_cell_with_font(
                    out, w, h, font, x0, y0, cell_w, cell_h, cell, is_cursor, focused, selected,
                    false,
                );
            }
        }
    }

    /// Incrementally renders only changed cells using the built-in 8x12 bitmap font.
    pub fn render_argb8888_incremental(
        &mut self,
        out: &mut [u8],
        width: u32,
        height: u32,
        scale: u32,
        pad: u32,
        focused: bool,
    ) -> Option<(i32, i32, u32, u32)> {
        let mut font = FontRenderer::bitmap(scale.max(1));
        self.render_argb8888_incremental_with_font(out, width, height, &mut font, pad, focused)
    }

    /// Incrementally renders only changed cells since the previous frame using `font` and returns
    /// the exact bounding damage rectangle `(x, y, width, height)`, or `None` if nothing changed.
    pub fn render_argb8888_incremental_with_font(
        &mut self,
        out: &mut [u8],
        width: u32,
        height: u32,
        font: &mut FontRenderer,
        pad: u32,
        focused: bool,
    ) -> Option<(i32, i32, u32, u32)> {
        let (cw_u, ch_u) = font.cell_size();
        let geom = (width, height, cw_u, ch_u, pad, font.generation());
        let total = self.rows * self.cols;
        let full_redraw = self.last_render_geom != Some(geom)
            || self.last_render_cells.len() != total;

        let w = width as usize;
        let h = height as usize;
        let cell_w = cw_u.max(1) as usize;
        let cell_h = ch_u.max(1) as usize;
        let pad_px = pad as usize;

        if full_redraw {
            let bg_bytes = DEFAULT_BG.to_le_bytes();
            for chunk in out[..w * h * 4].chunks_exact_mut(4) {
                chunk.copy_from_slice(&bg_bytes);
            }
            self.last_render_geom = Some(geom);
            self.last_render_cells.clear();
            self.last_render_cells.reserve(total);
            for row in 0..self.rows {
                let y0 = pad_px + row * cell_h;
                for col in 0..self.cols {
                    let cell = self.visible_cell(col, row);
                    let is_cursor = self.cursor_visible
                        && self.scroll_offset == 0
                        && row == self.cur_row
                        && col == self.cur_col;
                    let selected = self.is_selected(col, row);
                    self.last_render_cells
                        .push((cell, is_cursor, focused, selected));
                    let x0 = pad_px + col * cell_w;
                    if y0 < h && x0 < w {
                        Self::draw_cell_with_font(
                            out, w, h, font, x0, y0, cell_w, cell_h, cell, is_cursor, focused,
                            selected, false,
                        );
                    }
                }
            }
            return Some((0, 0, width, height));
        }

        let mut min_x = usize::MAX;
        let mut min_y = usize::MAX;
        let mut max_x = 0usize;
        let mut max_y = 0usize;

        for row in 0..self.rows {
            let y0 = pad_px + row * cell_h;
            if y0 >= h {
                break;
            }
            let y_end = (y0 + cell_h).min(h);
            for col in 0..self.cols {
                let x0 = pad_px + col * cell_w;
                if x0 >= w {
                    break;
                }
                let cell = self.visible_cell(col, row);
                let is_cursor = self.cursor_visible
                    && self.scroll_offset == 0
                    && row == self.cur_row
                    && col == self.cur_col;
                let selected = self.is_selected(col, row);
                let snap = (cell, is_cursor, focused, selected);
                let idx = row * self.cols + col;
                if self.last_render_cells[idx] == snap {
                    continue;
                }
                self.last_render_cells[idx] = snap;
                Self::draw_cell_with_font(
                    out, w, h, font, x0, y0, cell_w, cell_h, cell, is_cursor, focused, selected,
                    true,
                );
                let x_end = (x0 + cell_w).min(w);
                min_x = min_x.min(x0);
                min_y = min_y.min(y0);
                max_x = max_x.max(x_end);
                max_y = max_y.max(y_end);
            }
        }

        if min_x < max_x && min_y < max_y {
            Some((
                min_x as i32,
                min_y as i32,
                (max_x - min_x) as u32,
                (max_y - min_y) as u32,
            ))
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_cell_with_font(
        out: &mut [u8],
        w: usize,
        h: usize,
        font: &mut FontRenderer,
        x0: usize,
        y0: usize,
        cell_w: usize,
        cell_h: usize,
        cell: Cell,
        is_cursor: bool,
        focused: bool,
        selected: bool,
        clear_default_bg: bool,
    ) {
        let (mut fg, mut bg) = if selected {
            (SELECTION_FG, SELECTION_BG)
        } else if cell.reverse {
            (cell.bg, cell.fg)
        } else {
            (cell.fg, cell.bg)
        };
        if is_cursor && focused && !selected {
            bg = CURSOR_COLOR;
            fg = DEFAULT_BG;
        }

        let bg_px = bg.to_le_bytes();

        if clear_default_bg || bg != DEFAULT_BG {
            let y_end = (y0 + cell_h).min(h);
            let x_end = (x0 + cell_w).min(w);
            for py in y0..y_end {
                let row_off = py * w * 4;
                for px in x0..x_end {
                    out[row_off + px * 4..row_off + px * 4 + 4].copy_from_slice(&bg_px);
                }
            }
        }

        if cell.ch != ' ' {
            font.draw_glyph(out, w, h, x0, y0, cell.ch, cell.bold, fg, bg);
        }

        // Unfocused hollow cursor box.
        if is_cursor && !focused {
            let cur_px = CURSOR_COLOR.to_le_bytes();
            let edge_px = (cell_w / 8).clamp(1, 3);
            let y_end = (y0 + cell_h).min(h);
            let x_end = (x0 + cell_w).min(w);
            for py in y0..y_end {
                let row_off = py * w * 4;
                for px in x0..x_end {
                    let edge = py < y0 + edge_px
                        || py + edge_px >= y_end
                        || px < x0 + edge_px
                        || px + edge_px >= x_end;
                    if edge {
                        out[row_off + px * 4..row_off + px * 4 + 4].copy_from_slice(&cur_px);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardLayout {
    Us,
    DeNodeadkeys,
}

impl KeyboardLayout {
    pub fn from_name(layout: &str) -> Self {
        let primary = layout.split(',').next().unwrap_or("").trim();
        if primary.eq_ignore_ascii_case("de") {
            Self::DeNodeadkeys
        } else {
            Self::Us
        }
    }

    pub fn from_env() -> Self {
        let layout = std::env::var("XKB_DEFAULT_LAYOUT").unwrap_or_default();
        Self::from_name(&layout)
    }
}

/// Translates Linux `evdev` keycodes + Aether modifier mask into ANSI/UTF-8 byte sequences (US).
pub fn evdev_key_to_ansi(keycode: u32, modifiers: u16, app_cursor: bool) -> Option<Vec<u8>> {
    evdev_key_to_ansi_layout(keycode, modifiers, app_cursor, KeyboardLayout::Us)
}

/// Translates Linux `evdev` keycodes + Aether modifier mask into ANSI/UTF-8 byte sequences
/// for the selected keyboard layout (US QWERTY or German `de(nodeadkeys)` with AltGr).
pub fn evdev_key_to_ansi_layout(
    keycode: u32,
    modifiers: u16,
    app_cursor: bool,
    layout: KeyboardLayout,
) -> Option<Vec<u8>> {
    let shift = (modifiers & MOD_SHIFT) != 0;
    let ctrl = (modifiers & MOD_CTRL) != 0;
    let alt = (modifiers & MOD_ALT) != 0;
    let altgr = (modifiers & MOD_ALTGR) != 0;

    let special: Option<&[u8]> = match keycode {
        1 => Some(b"\x1b"),    // ESC
        14 => Some(b"\x7f"),   // BackSpace
        15 => Some(if shift { b"\x1b[Z" } else { b"\t" }),
        28 | 96 => Some(b"\r"), // Enter / KP Enter
        102 => Some(b"\x1b[H"), // Home
        103 => Some(if app_cursor { b"\x1bOA" } else { b"\x1b[A" }), // Up
        104 => Some(b"\x1b[5~"), // PgUp
        105 => Some(if app_cursor { b"\x1bOD" } else { b"\x1b[D" }), // Left
        106 => Some(if app_cursor { b"\x1bOC" } else { b"\x1b[C" }), // Right
        107 => Some(b"\x1b[F"), // End
        108 => Some(if app_cursor { b"\x1bOB" } else { b"\x1b[B" }), // Down
        109 => Some(b"\x1b[6~"), // PgDn
        110 => Some(b"\x1b[2~"), // Insert
        111 => Some(b"\x1b[3~"), // Delete
        59 => Some(b"\x1bOP"),   // F1
        60 => Some(b"\x1bOQ"),   // F2
        61 => Some(b"\x1bOR"),   // F3
        62 => Some(b"\x1bOS"),   // F4
        63 => Some(b"\x1b[15~"), // F5
        64 => Some(b"\x1b[17~"), // F6
        65 => Some(b"\x1b[18~"), // F7
        66 => Some(b"\x1b[19~"), // F8
        67 => Some(b"\x1b[20~"), // F9
        68 => Some(b"\x1b[21~"), // F10
        87 => Some(b"\x1b[23~"), // F11
        88 => Some(b"\x1b[24~"), // F12
        _ => None,
    };
    if let Some(seq) = special {
        return Some(seq.to_vec());
    }

    let (normal, shifted, level3): (char, char, Option<char>) = match layout {
        KeyboardLayout::Us => match keycode {
            2 => ('1', '!', None),
            3 => ('2', '@', None),
            4 => ('3', '#', None),
            5 => ('4', '$', None),
            6 => ('5', '%', None),
            7 => ('6', '^', None),
            8 => ('7', '&', None),
            9 => ('8', '*', None),
            10 => ('9', '(', None),
            11 => ('0', ')', None),
            12 => ('-', '_', None),
            13 => ('=', '+', None),
            16 => ('q', 'Q', None),
            17 => ('w', 'W', None),
            18 => ('e', 'E', None),
            19 => ('r', 'R', None),
            20 => ('t', 'T', None),
            21 => ('y', 'Y', None),
            22 => ('u', 'U', None),
            23 => ('i', 'I', None),
            24 => ('o', 'O', None),
            25 => ('p', 'P', None),
            26 => ('[', '{', None),
            27 => (']', '}', None),
            30 => ('a', 'A', None),
            31 => ('s', 'S', None),
            32 => ('d', 'D', None),
            33 => ('f', 'F', None),
            34 => ('g', 'G', None),
            35 => ('h', 'H', None),
            36 => ('j', 'J', None),
            37 => ('k', 'K', None),
            38 => ('l', 'L', None),
            39 => (';', ':', None),
            40 => ('\'', '"', None),
            41 => ('`', '~', None),
            43 => ('\\', '|', None),
            44 => ('z', 'Z', None),
            45 => ('x', 'X', None),
            46 => ('c', 'C', None),
            47 => ('v', 'V', None),
            48 => ('b', 'B', None),
            49 => ('n', 'N', None),
            50 => ('m', 'M', None),
            51 => (',', '<', None),
            52 => ('.', '>', None),
            53 => ('/', '?', None),
            57 => (' ', ' ', None),
            86 => ('<', '>', None),
            _ => return None,
        },
        KeyboardLayout::DeNodeadkeys => match keycode {
            2 => ('1', '!', None),
            3 => ('2', '"', Some('²')),
            4 => ('3', '§', Some('³')),
            5 => ('4', '$', None),
            6 => ('5', '%', None),
            7 => ('6', '&', None),
            8 => ('7', '/', Some('{')),
            9 => ('8', '(', Some('[')),
            10 => ('9', ')', Some(']')),
            11 => ('0', '=', Some('}')),
            12 => ('ß', '?', Some('\\')),
            13 => ('\'', '`', None),
            16 => ('q', 'Q', Some('@')),
            17 => ('w', 'W', None),
            18 => ('e', 'E', Some('€')),
            19 => ('r', 'R', None),
            20 => ('t', 'T', None),
            21 => ('z', 'Z', None),
            22 => ('u', 'U', None),
            23 => ('i', 'I', None),
            24 => ('o', 'O', None),
            25 => ('p', 'P', None),
            26 => ('ü', 'Ü', None),
            27 => ('+', '*', Some('~')),
            30 => ('a', 'A', None),
            31 => ('s', 'S', None),
            32 => ('d', 'D', None),
            33 => ('f', 'F', None),
            34 => ('g', 'G', None),
            35 => ('h', 'H', None),
            36 => ('j', 'J', None),
            37 => ('k', 'K', None),
            38 => ('l', 'L', None),
            39 => ('ö', 'Ö', None),
            40 => ('ä', 'Ä', None),
            41 => ('^', '°', None),
            43 => ('#', '\'', None),
            44 => ('y', 'Y', None),
            45 => ('x', 'X', None),
            46 => ('c', 'C', None),
            47 => ('v', 'V', None),
            48 => ('b', 'B', None),
            49 => ('n', 'N', None),
            50 => ('m', 'M', Some('µ')),
            51 => (',', ';', None),
            52 => ('.', ':', None),
            53 => ('-', '_', None),
            57 => (' ', ' ', None),
            86 => ('<', '>', Some('|')),
            _ => return None,
        },
    };

    if ctrl {
        let byte = match normal {
            'a'..='z' => (normal as u8) - b'a' + 1,
            '[' | '3' => 0x1B,
            '\\' | '4' => 0x1C,
            ']' | '5' => 0x1D,
            '6' => 0x1E,
            '-' | '/' | '7' => 0x1F,
            ' ' | '2' => 0x00,
            _ => normal as u8,
        };
        return Some(if alt { vec![0x1B, byte] } else { vec![byte] });
    }

    let ch = if altgr {
        level3.unwrap_or(normal)
    } else if shift {
        shifted
    } else {
        normal
    };

    let mut out = Vec::with_capacity(5);
    if alt && !altgr {
        out.push(0x1B);
    }
    let mut utf8 = [0u8; 4];
    out.extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vt_grid_handles_csi_sgr_scrolling_and_alt_screen() {
        let mut grid = TerminalGrid::new(20, 4);
        grid.feed(b"hello \x1b[32mworld\x1b[0m\r\nline2\r\nline3\r\nline4\r\nline5");
        assert_eq!(grid.row_text(0), "line2");
        assert_eq!(grid.row_text(3), "line5");

        // Alternate screen preserves primary contents.
        grid.feed(b"\x1b[?1049hALT SCREEN");
        assert_eq!(grid.row_text(0), "ALT SCREEN");
        grid.feed(b"\x1b[?1049l");
        assert_eq!(grid.row_text(0), "line2");
        assert_eq!(grid.row_text(3), "line5");

        // Evdev Ctrl+C and arrows.
        assert_eq!(evdev_key_to_ansi(46, MOD_CTRL, false), Some(vec![0x03]));
        assert_eq!(evdev_key_to_ansi(103, 0, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(evdev_key_to_ansi(30, MOD_SHIFT, false), Some(vec![b'A']));

        // German de(nodeadkeys): Y/Z swap, AltGr @ { | \, umlauts, no dead accent.
        let de = KeyboardLayout::DeNodeadkeys;
        assert_eq!(evdev_key_to_ansi_layout(21, 0, false, de), Some(b"z".to_vec()));
        assert_eq!(evdev_key_to_ansi_layout(44, 0, false, de), Some(b"y".to_vec()));
        assert_eq!(evdev_key_to_ansi_layout(16, MOD_ALTGR, false, de), Some(b"@".to_vec()));
        assert_eq!(evdev_key_to_ansi_layout(8, MOD_ALTGR, false, de), Some(b"{".to_vec()));
        assert_eq!(evdev_key_to_ansi_layout(86, MOD_ALTGR, false, de), Some(b"|".to_vec()));
        assert_eq!(evdev_key_to_ansi_layout(12, MOD_ALTGR, false, de), Some(b"\\".to_vec()));
        assert_eq!(
            evdev_key_to_ansi_layout(26, 0, false, de),
            Some("ü".as_bytes().to_vec())
        );

        // Scrollback history + mouse selection extraction.
        assert_eq!(grid.scroll_offset, 0);
        grid.scroll_view(1);
        assert_eq!(grid.scroll_offset, 1);
        grid.set_selection((0, 0), (10, 0));
        assert_eq!(grid.selected_text().as_deref(), Some("hello world"));
        grid.select_word_at(7, 0);
        assert_eq!(grid.selected_text().as_deref(), Some("world"));
        grid.reset_scroll();
        grid.set_selection((0, 0), (4, 1));
        assert_eq!(grid.selected_text().as_deref(), Some("line2\nline3"));
    }

    #[test]
    fn dec_special_graphics_and_osc_dsr_queries() {
        let mut grid = TerminalGrid::new(20, 4);
        // ncdu / ncurses DEC line drawing via G0 ESC(0 / ESC(B and G1 ESC)0 + SO/SI.
        grid.feed(b"\x1b(0lqqk\r\nx  x\r\nmqqj\x1b(Bq");
        assert_eq!(grid.row_text(0), "┌──┐");
        assert_eq!(grid.row_text(1), "│  │");
        assert_eq!(grid.row_text(2), "└──┘q");

        grid.feed(b"\r\n\x1b)0\x0eqq\x0fq");
        assert_eq!(grid.row_text(3), "──q");

        // Neovim OSC 10/11 background/foreground queries, CSI ? 996 n color scheme DSR, DA1/DA2,
        // and DCS XTGETTCAP (+q4D73) + APC strings (must not render raw text onto the grid).
        grid.feed(b"\x1b]11;?\x07\x1b]10;?\x1b\\\x1b[?996n\x1b[c\x1b[>c\x1b[5n\x1bP+q4D73\x1b\\\x1b_Gi=1\x1b\\");
        assert_eq!(grid.row_text(3), "──q");
        let rep = String::from_utf8(grid.take_replies()).unwrap();
        assert_eq!(
            rep,
            "\x1b]11;rgb:0f0f/1717/2a2a\x07\x1b]10;rgb:e2e2/e8e8/f0f0\x1b\\\x1b[?997;1n\x1b[?62;22c\x1b[>1;10;0c\x1b[0n\x1bP0+r\x1b\\"
        );
    }
}
