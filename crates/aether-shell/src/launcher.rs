//! Builtin zero-dependency application & command runner (`LauncherState` + HiDPI overlay renderer).
//!
//! Discovers `.desktop` applications (`/usr/share/applications`, `~/.local/share/applications`)
//! and `$PATH` executables, supports live prefix/substring/fuzzy filtering, and renders an
//! ARGB8888 modal overlay card using the shell's built-in bitmap font.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::{draw_text_5x7_clipped, fill_bar_rect};

pub const LAUNCHER_BG: u32 = 0xFF14_1923;
pub const LAUNCHER_BORDER: u32 = 0xFF47_6A8A;
pub const LAUNCHER_INPUT_BG: u32 = 0xFF1E_2636;
pub const LAUNCHER_ROW_SEL: u32 = 0xFF2B_4159;
pub const LAUNCHER_FG: u32 = 0xFFE2_E8F0;
pub const LAUNCHER_FG_BRIGHT: u32 = 0xFFF8_FAFC;
pub const LAUNCHER_FG_DIM: u32 = 0xFF7B_8FA6;
pub const LAUNCHER_ACCENT: u32 = 0xFF56_82A3;

pub const LAUNCHER_VISIBLE_ROWS: usize = 9;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherEntry {
    pub name: String,
    pub exec: String,
    pub is_desktop: bool,
}

/// Discovers runnable applications from XDG `.desktop` directories, sibling Aether binaries,
/// and `$PATH` executables.
pub fn discover_entries(sibling_dir: Option<&Path>) -> Vec<LauncherEntry> {
    let mut entries = Vec::new();
    let mut seen_exec_key: HashSet<String> = HashSet::new();

    // 1. Desktop applications (.desktop files).
    let mut desktop_dirs = Vec::new();
    if let Ok(home) = env::var("HOME") {
        if !home.is_empty() {
            desktop_dirs.push(PathBuf::from(home).join(".local/share/applications"));
        }
    }
    desktop_dirs.push(PathBuf::from("/usr/local/share/applications"));
    desktop_dirs.push(PathBuf::from("/usr/share/applications"));

    for dir in desktop_dirs {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for item in rd.flatten() {
            let path = item.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            if let Ok(content) = fs::read_to_string(&path) {
                if let Some(entry) = parse_desktop_entry(&content) {
                    let key = entry.name.to_ascii_lowercase();
                    if seen_exec_key.insert(key) {
                        if let Some(bin) = exec_basename(&entry.exec) {
                            seen_exec_key.insert(bin.to_ascii_lowercase());
                        }
                        entries.push(entry);
                    }
                }
            }
        }
    }

    // 2. Sibling Aether binaries (e.g. aether-term, aether-demo-app).
    if let Some(dir) = sibling_dir {
        for bin in ["aether-term", "aether-demo-app"] {
            let full = dir.join(bin);
            if is_executable_file(&full) && seen_exec_key.insert(bin.to_owned()) {
                entries.push(LauncherEntry {
                    name: bin.to_owned(),
                    exec: full.to_string_lossy().into_owned(),
                    is_desktop: false,
                });
            }
        }
    }

    // 3. Executables in $PATH.
    if let Some(path_env) = env::var_os("PATH") {
        for dir in env::split_paths(&path_env) {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for item in rd.flatten() {
                let name = item.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if name_str.is_empty() || name_str.starts_with('.') {
                    continue;
                }
                let key = name_str.to_ascii_lowercase();
                if seen_exec_key.contains(&key) {
                    continue;
                }
                if is_executable_file(&item.path()) {
                    seen_exec_key.insert(key);
                    entries.push(LauncherEntry {
                        name: name_str.to_owned(),
                        exec: name_str.to_owned(),
                        is_desktop: false,
                    });
                }
            }
        }
    }

    entries.sort_by(|a, b| {
        b.is_desktop
            .cmp(&a.is_desktop)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    entries
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn exec_basename(exec: &str) -> Option<&str> {
    let first = exec.split_whitespace().next()?;
    let trimmed = first.trim_matches('"').trim_matches('\'');
    Path::new(trimmed).file_name().and_then(|s| s.to_str())
}

/// Parses the `[Desktop Entry]` section of an XDG `.desktop` file.
pub fn parse_desktop_entry(content: &str) -> Option<LauncherEntry> {
    let mut in_main = false;
    let mut name: Option<String> = None;
    let mut exec: Option<String> = None;
    let mut entry_type: Option<&str> = None;
    let mut hidden = false;
    let mut no_display = false;
    let mut terminal = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "Type" => entry_type = Some(v.trim()),
            "Name" if name.is_none() => name = Some(v.trim().to_owned()),
            "Exec" if exec.is_none() => exec = Some(strip_desktop_field_codes(v.trim())),
            "Hidden" => hidden = v.trim().eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = v.trim().eq_ignore_ascii_case("true"),
            "Terminal" => terminal = v.trim().eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if hidden || no_display || terminal || entry_type != Some("Application") {
        return None;
    }
    let name = name.filter(|s| !s.is_empty())?;
    let exec = exec.filter(|s| !s.is_empty())?;
    Some(LauncherEntry {
        name,
        exec,
        is_desktop: true,
    })
}

/// Strips freedesktop `Exec=` placeholder tokens (`%u`, `%U`, `%f`, `%F`, `%i`, `%c`, `%k`, etc.).
pub fn strip_desktop_field_codes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            if let Some(&next) = chars.peek() {
                chars.next();
                if next == '%' {
                    out.push('%');
                }
                continue;
            }
        }
        out.push(c);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone)]
pub struct LauncherState {
    pub query: String,
    pub entries: Vec<LauncherEntry>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub scroll_offset: usize,
}

impl LauncherState {
    pub fn new(entries: Vec<LauncherEntry>) -> Self {
        let mut s = Self {
            query: String::new(),
            entries,
            filtered: Vec::new(),
            selected: 0,
            scroll_offset: 0,
        };
        s.refilter();
        s
    }

    pub fn push_char(&mut self, c: char) {
        if !c.is_control() && self.query.len() < 128 {
            self.query.push(c);
            self.refilter();
        }
    }

    pub fn backspace(&mut self) {
        if self.query.pop().is_some() {
            self.refilter();
        }
    }

    pub fn clear(&mut self) {
        if !self.query.is_empty() {
            self.query.clear();
            self.refilter();
        }
    }

    pub fn move_down(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.filtered.len();
        self.ensure_selected_visible();
    }

    pub fn move_up(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.filtered.len() - 1
        } else {
            self.selected - 1
        };
        self.ensure_selected_visible();
    }

    pub fn select_visible_row(&mut self, vis_row: usize) -> bool {
        let idx = self.scroll_offset + vis_row;
        if idx < self.filtered.len() {
            self.selected = idx;
            true
        } else {
            false
        }
    }

    fn ensure_selected_visible(&mut self) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + LAUNCHER_VISIBLE_ROWS {
            self.scroll_offset = self.selected + 1 - LAUNCHER_VISIBLE_ROWS;
        }
    }

    pub fn refilter(&mut self) {
        let q = self.query.trim().to_ascii_lowercase();
        if q.is_empty() {
            self.filtered = (0..self.entries.len()).collect();
        } else {
            let mut scored: Vec<(u8, bool, usize)> = Vec::new();
            for (idx, e) in self.entries.iter().enumerate() {
                let name_l = e.name.to_ascii_lowercase();
                let exec_l = exec_basename(&e.exec)
                    .unwrap_or(&e.exec)
                    .to_ascii_lowercase();
                let score = if name_l == q || exec_l == q {
                    Some(0)
                } else if name_l.starts_with(&q) || exec_l.starts_with(&q) {
                    Some(1)
                } else if name_l.contains(&q) || exec_l.contains(&q) {
                    Some(2)
                } else if is_subsequence(&q, &name_l) {
                    Some(3)
                } else {
                    None
                };
                if let Some(sc) = score {
                    scored.push((sc, !e.is_desktop, idx));
                }
            }
            scored.sort_by(|a, b| {
                a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| {
                    self.entries[a.2]
                        .name
                        .to_ascii_lowercase()
                        .cmp(&self.entries[b.2].name.to_ascii_lowercase())
                })
            });
            self.filtered = scored.into_iter().map(|(_, _, idx)| idx).collect();
        }
        self.selected = 0;
        self.scroll_offset = 0;
    }

    /// Resolves `(display_label, shell_command)` to run when the user confirms with Enter.
    pub fn resolve_command(&self) -> Option<(String, String)> {
        let trimmed = self.query.trim();
        if let Some(&idx) = self.filtered.get(self.selected) {
            let entry = &self.entries[idx];
            // If the user explicitly typed arguments (e.g. `mpv /path/file.mkv`) that don't match
            // the desktop entry name, run the raw command string directly.
            if trimmed.contains(' ')
                && !entry
                    .name
                    .to_ascii_lowercase()
                    .contains(&trimmed.to_ascii_lowercase())
            {
                return Some((trimmed.to_owned(), trimmed.to_owned()));
            }
            return Some((entry.name.clone(), entry.exec.clone()));
        }
        if !trimmed.is_empty() {
            return Some((trimmed.to_owned(), trimmed.to_owned()));
        }
        None
    }
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut h = haystack.chars();
    for nc in needle.chars() {
        if !h.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

/// Computes `(width, height, pos_x, pos_y)` for a centered HiDPI launcher overlay card.
pub fn launcher_geometry(out_w: u32, out_h: u32, scale: u32) -> (u32, u32, i32, i32) {
    let s = scale.max(1);
    let w = (640 * s).min(out_w.saturating_sub(32 * s)).max(320);
    let h = (410 * s).min(out_h.saturating_sub(64 * s)).max(220);
    let x = ((out_w.saturating_sub(w)) / 2) as i32;
    let y = ((out_h.saturating_sub(h)) / 3) as i32;
    (w, h, x, y)
}

/// Hit-tests a surface-local Y coordinate against visible launcher rows (`0..LAUNCHER_VISIBLE_ROWS`).
pub fn hit_test_launcher_row(local_y: i32, scale: u32) -> Option<usize> {
    if local_y < 0 {
        return None;
    }
    let s = scale.max(1);
    let list_y0 = (82 * s) as i32;
    let row_h = (34 * s) as i32;
    if local_y < list_y0 {
        return None;
    }
    let row = ((local_y - list_y0) / row_h) as usize;
    (row < LAUNCHER_VISIBLE_ROWS).then_some(row)
}

/// Renders the builtin launcher modal into an ARGB8888 buffer (`width * height * 4` bytes).
pub fn render_launcher(
    state: &LauncherState,
    width: u32,
    height: u32,
    scale: u32,
    out_bytes: &mut [u8],
) {
    let s = scale.max(1);
    let glyph_scale = if s >= 2 { 3 } else { 2 };
    let text_h = 7 * glyph_scale;

    // Fill background.
    fill_bar_rect(out_bytes, width, height, 0, 0, width, height, LAUNCHER_BG);

    // Outer border.
    let bw = 2 * s;
    fill_bar_rect(out_bytes, width, height, 0, 0, width, bw, LAUNCHER_BORDER);
    fill_bar_rect(
        out_bytes,
        width,
        height,
        0,
        height.saturating_sub(bw),
        width,
        height,
        LAUNCHER_BORDER,
    );
    fill_bar_rect(out_bytes, width, height, 0, 0, bw, height, LAUNCHER_BORDER);
    fill_bar_rect(
        out_bytes,
        width,
        height,
        width.saturating_sub(bw),
        0,
        width,
        height,
        LAUNCHER_BORDER,
    );

    let pad_x = 14 * s;
    let header_y = 10 * s;
    draw_text_5x7_clipped(
        out_bytes,
        width,
        height,
        pad_x,
        header_y,
        glyph_scale,
        "RUN",
        LAUNCHER_ACCENT,
        width.saturating_sub(pad_x),
    );
    let count_str = format!("{}/{}", state.filtered.len(), state.entries.len());
    let count_w = (count_str.len() as u32) * 6 * glyph_scale;
    draw_text_5x7_clipped(
        out_bytes,
        width,
        height,
        width.saturating_sub(count_w + pad_x),
        header_y,
        glyph_scale,
        &count_str,
        LAUNCHER_FG_DIM,
        width.saturating_sub(pad_x),
    );

    // Input field box.
    let input_y0 = 36 * s;
    let input_h = 34 * s;
    fill_bar_rect(
        out_bytes,
        width,
        height,
        pad_x,
        input_y0,
        width.saturating_sub(pad_x),
        input_y0 + input_h,
        LAUNCHER_INPUT_BG,
    );
    let prompt_text = format!("> {}_", state.query);
    let input_text_y = input_y0 + input_h.saturating_sub(text_h) / 2;
    draw_text_5x7_clipped(
        out_bytes,
        width,
        height,
        pad_x + 8 * s,
        input_text_y,
        glyph_scale,
        &prompt_text,
        LAUNCHER_FG_BRIGHT,
        width.saturating_sub(pad_x + 6 * s),
    );

    // Results list.
    let list_y0 = 82 * s;
    let row_h = 34 * s;
    let end = (state.scroll_offset + LAUNCHER_VISIBLE_ROWS).min(state.filtered.len());
    if state.filtered.is_empty() {
        let msg = if state.query.trim().is_empty() {
            "NO ENTRIES"
        } else {
            "PRESS ENTER TO RUN COMMAND"
        };
        draw_text_5x7_clipped(
            out_bytes,
            width,
            height,
            pad_x + 8 * s,
            list_y0 + row_h.saturating_sub(text_h) / 2,
            glyph_scale,
            msg,
            LAUNCHER_FG_DIM,
            width.saturating_sub(pad_x),
        );
        return;
    }

    let exec_col_x = width * 62 / 100;
    for (vis_idx, &entry_idx) in state.filtered[state.scroll_offset..end].iter().enumerate() {
        let row_idx = state.scroll_offset + vis_idx;
        let is_sel = row_idx == state.selected;
        let ry0 = list_y0 + (vis_idx as u32) * row_h;
        if ry0 + row_h > height.saturating_sub(bw) {
            break;
        }
        if is_sel {
            fill_bar_rect(
                out_bytes,
                width,
                height,
                pad_x,
                ry0,
                width.saturating_sub(pad_x),
                ry0 + row_h - s,
                LAUNCHER_ROW_SEL,
            );
            fill_bar_rect(
                out_bytes,
                width,
                height,
                pad_x,
                ry0,
                pad_x + 3 * s,
                ry0 + row_h - s,
                LAUNCHER_ACCENT,
            );
        }
        let entry = &state.entries[entry_idx];
        let ty = ry0 + row_h.saturating_sub(text_h) / 2;
        draw_text_5x7_clipped(
            out_bytes,
            width,
            height,
            pad_x + 10 * s,
            ty,
            glyph_scale,
            &entry.name,
            if is_sel {
                LAUNCHER_FG_BRIGHT
            } else {
                LAUNCHER_FG
            },
            exec_col_x.saturating_sub(8 * s),
        );
        if let Some(cmd_hint) = exec_basename(&entry.exec) {
            if !cmd_hint.eq_ignore_ascii_case(&entry.name) {
                draw_text_5x7_clipped(
                    out_bytes,
                    width,
                    height,
                    exec_col_x,
                    ty,
                    glyph_scale,
                    cmd_hint,
                    LAUNCHER_FG_DIM,
                    width.saturating_sub(pad_x + 4 * s),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desktop_entry_and_strips_field_codes() {
        let desktop = "\
[Desktop Entry]
Type=Application
Name=Firefox Web Browser
Exec=/usr/lib/firefox/firefox %u --new-window %F
Terminal=false
";
        let e = parse_desktop_entry(desktop).unwrap();
        assert_eq!(e.name, "Firefox Web Browser");
        assert_eq!(e.exec, "/usr/lib/firefox/firefox --new-window");
        assert!(e.is_desktop);

        let hidden = "[Desktop Entry]\nType=Application\nName=Hidden\nExec=foo\nNoDisplay=true\n";
        assert!(parse_desktop_entry(hidden).is_none());
    }

    #[test]
    fn launcher_ranks_exact_prefix_substring_and_allows_raw_command() {
        let entries = vec![
            LauncherEntry {
                name: "aether-term".to_owned(),
                exec: "aether-term".to_owned(),
                is_desktop: false,
            },
            LauncherEntry {
                name: "Firefox".to_owned(),
                exec: "firefox".to_owned(),
                is_desktop: true,
            },
            LauncherEntry {
                name: "Steam".to_owned(),
                exec: "steam".to_owned(),
                is_desktop: true,
            },
        ];
        let mut st = LauncherState::new(entries);
        assert_eq!(st.filtered.len(), 3);
        for c in "fire".chars() {
            st.push_char(c);
        }
        assert_eq!(
            st.resolve_command(),
            Some(("Firefox".to_owned(), "firefox".to_owned()))
        );
        st.clear();
        for c in "mpv /tmp/clip.mkv".chars() {
            st.push_char(c);
        }
        assert_eq!(
            st.resolve_command(),
            Some(("mpv /tmp/clip.mkv".to_owned(), "mpv /tmp/clip.mkv".to_owned()))
        );
    }
}
