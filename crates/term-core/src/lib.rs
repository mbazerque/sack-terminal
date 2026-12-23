use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};
use thiserror::Error;
use vte::{Params, Parser, Perform};

const MAX_SCROLLBACK_LINES: usize = 1000;
const TAB_STOP_WIDTH: usize = 8;
const AGENT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const CWD_POLL_INTERVAL: Duration = Duration::from_millis(200);

pub const DEFAULT_FG_RGB: [u8; 3] = [0xE2, 0xE8, 0xF0];
pub const DEFAULT_BG_RGB: [u8; 3] = [0x11, 0x13, 0x15];

#[derive(Debug, Error)]
pub enum TermError {
    #[error("PTY error: {0}")]
    Pty(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("State lock poisoned")]
    LockPoisoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GridPos {
    pub row: usize,
    pub col: usize,
}

impl GridPos {
    pub const fn new(row: usize, col: usize) -> Self {
        Self { row, col }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    DefaultFg,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    pub fn from_ansi_index(idx: u8) -> Self {
        Self::Indexed(idx)
    }

    pub fn to_rgb(self, bold: bool) -> [u8; 3] {
        match self {
            Self::DefaultFg => {
                if bold {
                    [0xF8, 0xFA, 0xFC]
                } else {
                    DEFAULT_FG_RGB
                }
            }
            Self::Indexed(idx) => {
                let effective_idx = if bold && idx < 8 { idx + 8 } else { idx };
                ansi_256_to_rgb(effective_idx)
            }
            Self::Rgb(r, g, b) => [r, g, b],
        }
    }
}

fn ansi_256_to_rgb(idx: u8) -> [u8; 3] {
    match idx {
        0 => [0x1E, 0x22, 0x27],  // Black
        1 => [0xEF, 0x44, 0x44],  // Red
        2 => [0x10, 0xB9, 0x81],  // Green
        3 => [0xF5, 0x9E, 0x0B],  // Yellow
        4 => [0x3B, 0x82, 0xF6],  // Blue
        5 => [0xA8, 0x55, 0xF7],  // Magenta
        6 => [0x06, 0xB6, 0xD4],  // Cyan
        7 => [0xCB, 0xD5, 0xE1],  // White
        8 => [0x64, 0x74, 0x8B],  // BrightBlack
        9 => [0xF8, 0x71, 0x71],  // BrightRed
        10 => [0x34, 0xD3, 0x99], // BrightGreen
        11 => [0xFB, 0xBF, 0x24], // BrightYellow
        12 => [0x60, 0xA5, 0xFA], // BrightBlue
        13 => [0xC0, 0x84, 0xFC], // BrightMagenta
        14 => [0x22, 0xD3, 0xEE], // BrightCyan
        15 => [0xF8, 0xFA, 0xFC], // BrightWhite
        16..=231 => {
            let n = idx - 16;
            let r_idx = n / 36;
            let g_idx = (n % 36) / 6;
            let b_idx = n % 6;
            let to_comp = |v: u8| -> u8 {
                if v == 0 {
                    0
                } else {
                    55 + v * 40
                }
            };
            [to_comp(r_idx), to_comp(g_idx), to_comp(b_idx)]
        }
        232..=255 => {
            let gray = 8 + (idx - 232) * 10;
            [gray, gray, gray]
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub inverse: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Color::DefaultFg,
            bg: None,
            bold: false,
            dim: false,
            inverse: false,
        }
    }
}

impl Cell {
    pub fn effective_colors(&self) -> ([u8; 3], Option<[u8; 3]>) {
        let raw_fg = self.fg.to_rgb(self.bold);
        let raw_bg = self.bg.map(|c| c.to_rgb(false));

        let (mut fg_rgb, bg_rgb) = if self.inverse {
            let inv_fg = raw_bg.unwrap_or(DEFAULT_BG_RGB);
            let inv_bg = Some(raw_fg);
            (inv_fg, inv_bg)
        } else {
            (raw_fg, raw_bg)
        };

        if self.dim {
            fg_rgb = [
                (u16::from(fg_rgb[0]) * 65 / 100) as u8,
                (u16::from(fg_rgb[1]) * 65 / 100) as u8,
                (u16::from(fg_rgb[2]) * 65 / 100) as u8,
            ];
        }

        (fg_rgb, bg_rgb)
    }
}

pub struct TerminalGrid {
    rows: usize,
    cols: usize,
    screen: Vec<Vec<Cell>>,
    scrollback: VecDeque<Vec<Cell>>,
    scroll_offset: usize,
    cursor_row: usize,
    cursor_col: usize,
    saved_cursor: (usize, usize),
    scroll_top: usize,
    scroll_bottom: usize,
    current_fg: Color,
    current_bg: Option<Color>,
    current_bold: bool,
    current_dim: bool,
    current_inverse: bool,
    cursor_visible: bool,
    bracketed_paste: bool,
    pending_wrap: bool,
    last_printed_char: char,
    osc_title: Option<String>,
    osc_cwd: Option<PathBuf>,
}

impl TerminalGrid {
    pub fn new(rows: u16, cols: u16) -> Self {
        let r = usize::from(rows.max(1));
        let c = usize::from(cols.max(1));
        Self {
            rows: r,
            cols: c,
            screen: vec![vec![Cell::default(); c]; r],
            scrollback: VecDeque::new(),
            scroll_offset: 0,
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: (0, 0),
            scroll_top: 0,
            scroll_bottom: r.saturating_sub(1),
            current_fg: Color::DefaultFg,
            current_bg: None,
            current_bold: false,
            current_dim: false,
            current_inverse: false,
            cursor_visible: true,
            bracketed_paste: false,
            pending_wrap: false,
            last_printed_char: ' ',
            osc_title: None,
            osc_cwd: None,
        }
    }

    pub fn dimensions(&self) -> (u16, u16) {
        let rows = u16::try_from(self.rows).unwrap_or(24);
        let cols = u16::try_from(self.cols).unwrap_or(80);
        (rows, cols)
    }

    pub fn cursor_position(&self) -> (usize, usize) {
        (self.cursor_row, self.cursor_col)
    }

    pub fn is_cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    pub fn is_bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    pub fn is_pending_wrap(&self) -> bool {
        self.pending_wrap
    }

    pub fn osc_title(&self) -> Option<&str> {
        self.osc_title.as_deref()
    }

    pub fn osc_cwd(&self) -> Option<&Path> {
        self.osc_cwd.as_deref()
    }

    pub fn screen_rows(&self) -> &[Vec<Cell>] {
        &self.screen
    }

    pub fn scrollback_rows(&self) -> &VecDeque<Vec<Cell>> {
        &self.scrollback
    }

    pub fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    pub fn row_cells(&self, abs_row: usize) -> Option<&[Cell]> {
        let total_scrollback = self.scrollback.len();
        if abs_row < total_scrollback {
            self.scrollback.get(abs_row).map(Vec::as_slice)
        } else {
            self.screen
                .get(abs_row - total_scrollback)
                .map(Vec::as_slice)
        }
    }

    pub fn extract_text(&self, start: GridPos, end: GridPos) -> String {
        let (norm_start, norm_end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };

        let total_lines = self.scrollback.len() + self.screen.len();
        if total_lines == 0 || norm_start.row >= total_lines {
            return String::new();
        }

        let max_row = norm_end.row.min(total_lines.saturating_sub(1));
        let mut lines = Vec::with_capacity(max_row.saturating_sub(norm_start.row) + 1);

        for row_idx in norm_start.row..=max_row {
            let Some(cells) = self.row_cells(row_idx) else {
                lines.push(String::new());
                continue;
            };

            if cells.is_empty() {
                lines.push(String::new());
                continue;
            }

            let col_start = if row_idx == norm_start.row {
                norm_start.col.min(cells.len())
            } else {
                0
            };

            let col_end_inclusive = if row_idx == norm_end.row {
                norm_end.col.min(cells.len().saturating_sub(1))
            } else {
                cells.len().saturating_sub(1)
            };

            if col_start > col_end_inclusive || col_start >= cells.len() {
                lines.push(String::new());
                continue;
            }

            let mut line_str = String::with_capacity(col_end_inclusive - col_start + 1);
            for cell in &cells[col_start..=col_end_inclusive] {
                let ch = if cell.ch == '\0' { ' ' } else { cell.ch };
                line_str.push(ch);
            }
            lines.push(line_str.trim_end().to_string());
        }

        lines.join("\n")
    }

    pub fn scroll_by(&mut self, delta_lines: isize) {
        let max_scroll = self.scrollback.len();
        if delta_lines > 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_add(delta_lines as usize)
                .min(max_scroll);
        } else if delta_lines < 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_sub((-delta_lines) as usize);
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = 0;
    }

    pub fn resize(&mut self, new_rows: u16, new_cols: u16) {
        let r = usize::from(new_rows.max(1));
        let c = usize::from(new_cols.max(1));

        self.pending_wrap = false;

        if r == self.rows && c == self.cols {
            return;
        }

        // Asegurar que todas las filas existentes tengan exactamente `c` columnas
        for row in &mut self.screen {
            row.resize(c, Cell::default());
        }

        // Ajustar cantidad de filas limpiamente sin arrastrar filas de scrollback al ampliar
        if r < self.rows {
            while self.screen.len() > r && self.cursor_row >= r {
                let removed = self.screen.remove(0);
                self.push_scrollback(removed);
                self.cursor_row = self.cursor_row.saturating_sub(1);
            }
            self.screen.truncate(r);
        } else if r > self.rows {
            self.screen.resize(r, vec![Cell::default(); c]);
        }

        self.rows = r;
        self.cols = c;
        self.scroll_top = 0;
        self.scroll_bottom = r.saturating_sub(1);
        self.cursor_row = self.cursor_row.min(self.rows.saturating_sub(1));
        self.cursor_col = self.cursor_col.min(self.cols.saturating_sub(1));
        self.saved_cursor = (
            self.saved_cursor.0.min(self.rows.saturating_sub(1)),
            self.saved_cursor.1.min(self.cols.saturating_sub(1)),
        );
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
    }

    fn erased_cell(&self) -> Cell {
        Cell::default()
    }

    fn push_scrollback(&mut self, row: Vec<Cell>) {
        if self.scrollback.len() >= MAX_SCROLLBACK_LINES {
            self.scrollback.pop_front();
            self.scroll_offset = self.scroll_offset.saturating_sub(1);
        }
        self.scrollback.push_back(row);
    }

    fn scroll_up_region(&mut self, top: usize, bottom: usize, count: usize) {
        let top = top.min(self.rows.saturating_sub(1));
        let bottom = bottom.min(self.rows.saturating_sub(1));
        if top > bottom || self.screen.is_empty() {
            return;
        }
        let blank = self.erased_cell();
        for _ in 0..count {
            let removed = self.screen.remove(top);
            if top == 0 && bottom + 1 == self.rows {
                self.push_scrollback(removed);
            }
            self.screen.insert(bottom, vec![blank; self.cols]);
        }
    }

    fn scroll_down_region(&mut self, top: usize, bottom: usize, count: usize) {
        let top = top.min(self.rows.saturating_sub(1));
        let bottom = bottom.min(self.rows.saturating_sub(1));
        if top > bottom || self.screen.is_empty() {
            return;
        }
        let blank = self.erased_cell();
        for _ in 0..count {
            let _ = self.screen.remove(bottom);
            self.screen.insert(top, vec![blank; self.cols]);
        }
    }

    fn line_feed(&mut self) {
        self.pending_wrap = false;
        let bottom = self.scroll_bottom.min(self.rows.saturating_sub(1));
        if self.cursor_row == bottom {
            self.scroll_up_region(self.scroll_top, bottom, 1);
        } else if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        }
    }

    fn carriage_return(&mut self) {
        self.cursor_col = 0;
        self.pending_wrap = false;
    }

    fn clear_line(&mut self, mode: u16) {
        self.pending_wrap = false;
        let blank = self.erased_cell();
        let cols = self.cols;
        if cols == 0 {
            return;
        }
        let cur_col = self.cursor_col.min(cols.saturating_sub(1));
        if let Some(row) = self.screen.get_mut(self.cursor_row) {
            if row.len() != cols {
                row.resize(cols, Cell::default());
            }
            match mode {
                0 => {
                    for cell in &mut row[cur_col..cols] {
                        *cell = blank;
                    }
                }
                1 => {
                    let end = (cur_col + 1).min(cols);
                    for cell in &mut row[0..end] {
                        *cell = blank;
                    }
                }
                2 => {
                    row.fill(blank);
                }
                _ => {}
            }
        }
    }

    fn clear_display(&mut self, mode: u16) {
        self.pending_wrap = false;
        let blank = self.erased_cell();
        match mode {
            0 => {
                self.clear_line(0);
                for r in (self.cursor_row + 1)..self.rows {
                    if let Some(row) = self.screen.get_mut(r) {
                        row.fill(blank);
                    }
                }
            }
            1 => {
                for r in 0..self.cursor_row {
                    if let Some(row) = self.screen.get_mut(r) {
                        row.fill(blank);
                    }
                }
                self.clear_line(1);
            }
            2 | 3 => {
                for row in &mut self.screen {
                    row.fill(blank);
                }
                if mode == 3 {
                    self.scrollback.clear();
                    self.scrollback.shrink_to_fit();
                    self.scroll_offset = 0;
                }
            }
            _ => {}
        }
    }

    fn parse_extended_color<'a, I>(sub: &[u16], iter: &mut I) -> Option<Color>
    where
        I: Iterator<Item = &'a [u16]>,
    {
        if sub.len() >= 2 {
            match sub[1] {
                5 => {
                    let idx = sub.get(2).copied().unwrap_or(0) as u8;
                    return Some(Color::from_ansi_index(idx));
                }
                2 => {
                    let (r, g, b) = if sub.len() >= 6 {
                        (sub[3] as u8, sub[4] as u8, sub[5] as u8)
                    } else if sub.len() == 5 {
                        (sub[2] as u8, sub[3] as u8, sub[4] as u8)
                    } else {
                        return None;
                    };
                    return Some(Color::Rgb(r, g, b));
                }
                _ => return None,
            }
        }

        let mode = iter.next()?.first().copied().unwrap_or(0);
        match mode {
            5 => {
                let idx = iter.next()?.first().copied().unwrap_or(0) as u8;
                Some(Color::from_ansi_index(idx))
            }
            2 => {
                let r = iter.next()?.first().copied().unwrap_or(0) as u8;
                let g = iter.next()?.first().copied().unwrap_or(0) as u8;
                let b = iter.next()?.first().copied().unwrap_or(0) as u8;
                Some(Color::Rgb(r, g, b))
            }
            _ => None,
        }
    }

    fn apply_sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.reset_sgr();
            return;
        }

        let mut iter = params.iter();
        while let Some(sub) = iter.next() {
            let code = sub.first().copied().unwrap_or(0);
            match code {
                0 => self.reset_sgr(),
                1 => self.current_bold = true,
                2 => self.current_dim = true,
                7 => self.current_inverse = true,
                22 => {
                    self.current_bold = false;
                    self.current_dim = false;
                }
                27 => self.current_inverse = false,
                30..=37 => {
                    self.current_fg = Color::from_ansi_index((code - 30) as u8);
                }
                38 => {
                    if let Some(color) = Self::parse_extended_color(sub, &mut iter) {
                        self.current_fg = color;
                    }
                }
                39 => self.current_fg = Color::DefaultFg,
                40..=47 => {
                    self.current_bg = Some(Color::from_ansi_index((code - 40) as u8));
                }
                48 => {
                    if let Some(color) = Self::parse_extended_color(sub, &mut iter) {
                        self.current_bg = Some(color);
                    }
                }
                49 => self.current_bg = None,
                90..=97 => {
                    self.current_fg = Color::from_ansi_index((code - 90 + 8) as u8);
                }
                100..=107 => {
                    self.current_bg = Some(Color::from_ansi_index((code - 100 + 8) as u8));
                }
                _ => {}
            }
        }
    }

    fn reset_sgr(&mut self) {
        self.current_fg = Color::DefaultFg;
        self.current_bg = None;
        self.current_bold = false;
        self.current_dim = false;
        self.current_inverse = false;
    }

    pub fn release_memory(&mut self) {
        self.screen.clear();
        self.screen.shrink_to_fit();
        self.scrollback.clear();
        self.scrollback.shrink_to_fit();
        self.osc_title = None;
        self.osc_cwd = None;
        self.rows = 0;
        self.cols = 0;
        self.scroll_offset = 0;
    }
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_percent_encoded(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) =
                (from_hex_digit(bytes[idx + 1]), from_hex_digit(bytes[idx + 2]))
            {
                out.push((hi << 4) | lo);
                idx += 3;
                continue;
            }
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8(out).ok()
}

// OSC 7 carries `file://<host>/<percent-encoded-path>`. On Windows terminals,
// the path portion starts with `/<drive>:/...` and must strip the leading slash.
fn parse_osc7_cwd(raw: &str) -> Option<PathBuf> {
    let rest = raw.trim().strip_prefix("file://")?;
    let slash_idx = rest.find('/')?;
    let decoded = decode_percent_encoded(&rest[slash_idx..])?;
    if decoded.is_empty() {
        return None;
    }

    let bytes = decoded.as_bytes();
    if cfg!(windows)
        && bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        return Some(PathBuf::from(decoded[1..].replace('/', "\\")));
    }

    Some(PathBuf::from(decoded))
}

fn is_zero_width_char(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
            | 0xE0100..=0xE01EF
    )
}

impl Perform for TerminalGrid {
    fn print(&mut self, c: char) {
        if is_zero_width_char(c) {
            return;
        }

        if self.pending_wrap {
            self.carriage_return();
            self.line_feed();
        }

        self.last_printed_char = c;

        let cell = Cell {
            ch: c,
            fg: self.current_fg,
            bg: self.current_bg,
            bold: self.current_bold,
            dim: self.current_dim,
            inverse: self.current_inverse,
        };

        let cur_col = self.cursor_col.min(self.cols.saturating_sub(1));
        if let Some(row) = self.screen.get_mut(self.cursor_row) {
            if let Some(slot) = row.get_mut(cur_col) {
                *slot = cell;
            }
        }

        if cur_col + 1 >= self.cols {
            self.cursor_col = self.cols.saturating_sub(1);
            self.pending_wrap = true;
        } else {
            self.cursor_col = cur_col + 1;
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' | 0x0B | 0x0C => self.line_feed(),
            b'\r' => self.carriage_return(),
            0x08 => {
                self.pending_wrap = false;
                self.cursor_col = self.cursor_col.saturating_sub(1);
            }
            b'\t' => {
                self.pending_wrap = false;
                let next_tab = ((self.cursor_col / TAB_STOP_WIDTH) + 1) * TAB_STOP_WIDTH;
                self.cursor_col = next_tab.min(self.cols.saturating_sub(1));
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.len() >= 2 {
            let cmd = params[0];
            if cmd == b"0" || cmd == b"2" {
                if let Ok(title) = std::str::from_utf8(params[1]) {
                    let trimmed = title.trim();
                    if !trimmed.is_empty() {
                        self.osc_title = Some(trimmed.to_string());
                    }
                }
            } else if cmd == b"7" {
                if let Ok(uri) = std::str::from_utf8(params[1]) {
                    if let Some(path) = parse_osc7_cwd(uri) {
                        self.osc_cwd = Some(path);
                    }
                }
            } else if cmd == b"9" && params.len() >= 3 && params[1] == b"9" {
                // OSC 9;9;<path> (ConEmu / Windows Terminal working-directory reporting)
                if let Ok(raw_path) = std::str::from_utf8(params[2]) {
                    let cleaned = raw_path.trim().trim_matches('"');
                    if !cleaned.is_empty() {
                        self.osc_cwd = Some(PathBuf::from(cleaned));
                    }
                }
            }
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        let first_param = |default: u16| -> u16 {
            params
                .iter()
                .next()
                .and_then(|s| s.first().copied())
                .filter(|&v| v != 0)
                .unwrap_or(default)
        };

        let first_param_zero = |default: u16| -> u16 {
            params
                .iter()
                .next()
                .and_then(|s| s.first().copied())
                .unwrap_or(default)
        };

        if intermediates == [b'?'] {
            for sub in params.iter() {
                let mode = sub.first().copied().unwrap_or(0);
                match (mode, action) {
                    (25, 'h') => self.cursor_visible = true,
                    (25, 'l') => self.cursor_visible = false,
                    (2004, 'h') => self.bracketed_paste = true,
                    (2004, 'l') => self.bracketed_paste = false,
                    (1049 | 1047 | 47, 'h') => {
                        self.saved_cursor = (self.cursor_row, self.cursor_col);
                        self.clear_display(2);
                        self.scroll_top = 0;
                        self.scroll_bottom = self.rows.saturating_sub(1);
                        self.cursor_row = 0;
                        self.cursor_col = 0;
                        self.pending_wrap = false;
                    }
                    (1049 | 1047 | 47, 'l') => {
                        self.clear_display(2);
                        self.scroll_top = 0;
                        self.scroll_bottom = self.rows.saturating_sub(1);
                        self.cursor_row = self.saved_cursor.0.min(self.rows.saturating_sub(1));
                        self.cursor_col = self.saved_cursor.1.min(self.cols.saturating_sub(1));
                        self.pending_wrap = false;
                    }
                    _ => {}
                }
            }
            return;
        }

        if !intermediates.is_empty() {
            return;
        }

        match action {
            'A' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                self.cursor_row = self.cursor_row.saturating_sub(n);
            }
            'B' | 'e' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                self.cursor_row = (self.cursor_row + n).min(self.rows.saturating_sub(1));
            }
            'C' | 'a' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                self.cursor_col = (self.cursor_col + n).min(self.cols.saturating_sub(1));
            }
            'D' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                self.cursor_col = self.cursor_col.saturating_sub(n);
            }
            'E' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                self.cursor_row = (self.cursor_row + n).min(self.rows.saturating_sub(1));
                self.cursor_col = 0;
            }
            'F' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                self.cursor_row = self.cursor_row.saturating_sub(n);
                self.cursor_col = 0;
            }
            'G' | '`' | '\'' => {
                self.pending_wrap = false;
                let col_1based = usize::from(first_param(1));
                let col_0based = col_1based.saturating_sub(1);
                self.cursor_col = col_0based.min(self.cols.saturating_sub(1));
            }
            'd' => {
                self.pending_wrap = false;
                let row_1based = usize::from(first_param(1));
                let row_0based = row_1based.saturating_sub(1);
                self.cursor_row = row_0based.min(self.rows.saturating_sub(1));
            }
            'H' | 'f' => {
                self.pending_wrap = false;
                let mut iter = params.iter();
                let r_1based = iter
                    .next()
                    .and_then(|s| s.first().copied())
                    .filter(|&v| v != 0)
                    .unwrap_or(1);
                let c_1based = iter
                    .next()
                    .and_then(|s| s.first().copied())
                    .filter(|&v| v != 0)
                    .unwrap_or(1);

                self.cursor_row = usize::from(r_1based)
                    .saturating_sub(1)
                    .min(self.rows.saturating_sub(1));
                self.cursor_col = usize::from(c_1based)
                    .saturating_sub(1)
                    .min(self.cols.saturating_sub(1));
            }
            'I' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                for _ in 0..n {
                    let next_tab = ((self.cursor_col / TAB_STOP_WIDTH) + 1) * TAB_STOP_WIDTH;
                    self.cursor_col = next_tab.min(self.cols.saturating_sub(1));
                }
            }
            'Z' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                for _ in 0..n {
                    if self.cursor_col == 0 {
                        break;
                    }
                    self.cursor_col = ((self.cursor_col.saturating_sub(1)) / TAB_STOP_WIDTH)
                        * TAB_STOP_WIDTH;
                }
            }
            'b' => {
                let count = usize::from(first_param(1)).min(self.cols * 2);
                let ch = self.last_printed_char;
                for _ in 0..count {
                    self.print(ch);
                }
            }
            'J' => {
                self.pending_wrap = false;
                let mode = first_param_zero(0);
                self.clear_display(mode);
            }
            'K' => {
                self.pending_wrap = false;
                let mode = first_param_zero(0);
                self.clear_line(mode);
            }
            'L' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                let top = self.cursor_row;
                let bottom = self.scroll_bottom.min(self.rows.saturating_sub(1));
                self.scroll_down_region(top, bottom, n);
            }
            'M' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                let top = self.cursor_row;
                let bottom = self.scroll_bottom.min(self.rows.saturating_sub(1));
                self.scroll_up_region(top, bottom, n);
            }
            'P' => {
                // DCH: Delete Character — desplaza a la izquierda desde cursor_col y rellena el final con espacios limpios
                self.pending_wrap = false;
                let count = usize::from(first_param(1));
                let blank = self.erased_cell();
                let cols = self.cols;
                let cur_col = self.cursor_col.min(cols.saturating_sub(1));
                if let Some(row) = self.screen.get_mut(self.cursor_row) {
                    if row.len() != cols {
                        row.resize(cols, Cell::default());
                    }
                    let available = cols.saturating_sub(cur_col);
                    let remove_cnt = count.min(available);
                    if remove_cnt > 0 {
                        row.drain(cur_col..(cur_col + remove_cnt));
                        row.resize(cols, blank);
                    }
                }
            }
            '@' => {
                // ICH: Insert Character — inserta espacios limpios en cursor_col desplazando a la derecha
                self.pending_wrap = false;
                let count = usize::from(first_param(1));
                let blank = self.erased_cell();
                let cols = self.cols;
                let cur_col = self.cursor_col.min(cols.saturating_sub(1));
                if let Some(row) = self.screen.get_mut(self.cursor_row) {
                    if row.len() != cols {
                        row.resize(cols, Cell::default());
                    }
                    let available = cols.saturating_sub(cur_col);
                    let insert_cnt = count.min(available);
                    if insert_cnt > 0 {
                        for _ in 0..insert_cnt {
                            row.insert(cur_col, blank);
                        }
                        row.truncate(cols);
                    }
                }
            }
            'S' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                let top = self.scroll_top;
                let bottom = self.scroll_bottom.min(self.rows.saturating_sub(1));
                self.scroll_up_region(top, bottom, n);
            }
            'T' => {
                self.pending_wrap = false;
                let n = usize::from(first_param(1));
                let top = self.scroll_top;
                let bottom = self.scroll_bottom.min(self.rows.saturating_sub(1));
                self.scroll_down_region(top, bottom, n);
            }
            'X' => {
                // ECH: Erase Character — limpia N celdas desde cursor_col sin mover el cursor
                self.pending_wrap = false;
                let count = usize::from(first_param(1)).max(1);
                let blank = self.erased_cell();
                let cols = self.cols;
                let cur_col = self.cursor_col.min(cols.saturating_sub(1));
                if let Some(row) = self.screen.get_mut(self.cursor_row) {
                    if row.len() != cols {
                        row.resize(cols, Cell::default());
                    }
                    let end = (cur_col + count).min(cols);
                    for cell in &mut row[cur_col..end] {
                        *cell = blank;
                    }
                }
            }
            'r' => {
                let mut iter = params.iter();
                let top = iter
                    .next()
                    .and_then(|s| s.first().copied())
                    .filter(|&v| v != 0)
                    .unwrap_or(1);
                let bottom = iter
                    .next()
                    .and_then(|s| s.first().copied())
                    .filter(|&v| v != 0)
                    .unwrap_or(self.rows as u16);

                let t = usize::from(top).saturating_sub(1).min(self.rows.saturating_sub(1));
                let b = usize::from(bottom)
                    .saturating_sub(1)
                    .min(self.rows.saturating_sub(1));
                if t < b {
                    self.scroll_top = t;
                    self.scroll_bottom = b;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows.saturating_sub(1);
                }
                self.cursor_row = 0;
                self.cursor_col = 0;
                self.pending_wrap = false;
            }
            'm' => {
                self.apply_sgr(params);
            }
            's' => {
                self.pending_wrap = false;
                self.saved_cursor = (self.cursor_row, self.cursor_col);
            }
            'u' => {
                self.cursor_row = self.saved_cursor.0.min(self.rows.saturating_sub(1));
                self.cursor_col = self.saved_cursor.1.min(self.cols.saturating_sub(1));
                self.pending_wrap = false;
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        if !intermediates.is_empty() {
            return;
        }
        match byte {
            b'7' => {
                self.pending_wrap = false;
                self.saved_cursor = (self.cursor_row, self.cursor_col);
            }
            b'8' => {
                self.cursor_row = self.saved_cursor.0.min(self.rows.saturating_sub(1));
                self.cursor_col = self.saved_cursor.1.min(self.cols.saturating_sub(1));
                self.pending_wrap = false;
            }
            b'c' => {
                self.reset_sgr();
                self.clear_display(2);
                self.scroll_offset = 0;
                self.cursor_row = 0;
                self.cursor_col = 0;
                self.scroll_top = 0;
                self.scroll_bottom = self.rows.saturating_sub(1);
                self.bracketed_paste = false;
                self.pending_wrap = false;
            }
            b'M' => {
                self.pending_wrap = false;
                if self.cursor_row == self.scroll_top {
                    let top = self.scroll_top;
                    let bottom = self.scroll_bottom.min(self.rows.saturating_sub(1));
                    self.scroll_down_region(top, bottom, 1);
                } else {
                    self.cursor_row = self.cursor_row.saturating_sub(1);
                }
            }
            b'D' => {
                self.line_feed();
            }
            b'E' => {
                self.carriage_return();
                self.line_feed();
            }
            _ => {}
        }
    }
}

const KNOWN_AGENTS: &[(&str, &str)] = &[
    ("agy", "agy"),
    ("antigravity", "agy"),
    ("claude", "Claude"),
    ("codex", "codex"),
    ("opencode", "opencode"),
    ("gemini", "gemini"),
    ("cargo", "cargo"),
    ("node", "node"),
];

fn match_known_agent_token(token: &str) -> Option<&'static str> {
    let lower = token
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".ps1"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);

    for &(needle, display) in KNOWN_AGENTS {
        if stem == needle {
            return Some(display);
        }
    }
    None
}

fn match_known_agent_in_text(text: &str) -> Option<&'static str> {
    for part in text.split(|c: char| {
        c.is_whitespace() || matches!(c, '/' | '\\' | ':' | ';' | '|' | '-' | '(' | ')' | '[' | ']')
    }) {
        if !part.is_empty() {
            if let Some(agent) = match_known_agent_token(part) {
                return Some(agent);
            }
        }
    }
    None
}

#[cfg(windows)]
mod proc_inspector {
    use std::collections::{HashMap, HashSet};

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
        fn Process32FirstW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    pub fn list_descendant_executables(root_pid: u32) -> Vec<String> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE || snapshot == 0 {
            return Vec::new();
        }

        let mut children_by_parent: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
        let mut entry = ProcessEntry32W {
            dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0u16; 260],
        };

        let first_ok = unsafe { Process32FirstW(snapshot, &mut entry) };
        if first_ok != 0 {
            loop {
                let len = entry
                    .sz_exe_file
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.sz_exe_file.len());
                let exe_name = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
                children_by_parent
                    .entry(entry.th32_parent_process_id)
                    .or_default()
                    .push((entry.th32_process_id, exe_name));

                let next_ok = unsafe { Process32NextW(snapshot, &mut entry) };
                if next_ok == 0 {
                    break;
                }
            }
        }

        unsafe {
            let _ = CloseHandle(snapshot);
        }

        let mut result = Vec::new();
        let mut queue = Vec::new();
        let mut visited = HashSet::new();
        queue.push(root_pid);
        visited.insert(root_pid);

        while let Some(pid) = queue.pop() {
            if let Some(children) = children_by_parent.get(&pid) {
                for (child_pid, exe) in children {
                    if visited.insert(*child_pid) {
                        let lower = exe.to_ascii_lowercase();
                        if lower != "conhost.exe" && lower != "openconsole.exe" {
                            result.push(exe.clone());
                        }
                        queue.push(*child_pid);
                    }
                }
            }
        }

        result
    }

    pub fn extract_prompt_cwd(grid: &super::TerminalGrid) -> Option<std::path::PathBuf> {
        let row = grid.screen.get(grid.cursor_row)?;
        let limit = grid.cursor_col.min(row.len());
        let mut prefix = String::with_capacity(limit);
        for cell in &row[..limit] {
            prefix.push(if cell.ch == '\0' { ' ' } else { cell.ch });
        }
        let before_gt = prefix.rsplit_once('>')?.0.trim();
        let candidate = before_gt.strip_prefix("PS ").unwrap_or(before_gt).trim();
        let bytes = candidate.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            let path = std::path::PathBuf::from(candidate);
            if path.is_dir() {
                return Some(path);
            }
        }
        None
    }
}

#[cfg(not(windows))]
mod proc_inspector {
    use std::path::PathBuf;
    use std::process::Command;

    #[cfg(target_os = "linux")]
    pub fn read_process_cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    #[cfg(target_os = "macos")]
    pub fn read_process_cwd(pid: u32) -> Option<PathBuf> {
        let output = Command::new("lsof")
            .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines()
            .find_map(|line| line.strip_prefix('n'))
            .map(PathBuf::from)
    }

    #[cfg(all(not(target_os = "linux"), not(target_os = "macos")))]
    pub fn read_process_cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    pub fn list_descendant_executables(root_pid: u32) -> Vec<String> {
        let Ok(output) = Command::new("ps").args(["-e", "-o", "pid=,ppid=,comm="]).output() else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let mut pairs: Vec<(u32, u32, String)> = Vec::new();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let (Some(pid_s), Some(ppid_s), Some(comm)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if let (Ok(pid), Ok(ppid)) = (pid_s.parse::<u32>(), ppid_s.parse::<u32>()) {
                pairs.push((pid, ppid, comm.to_string()));
            }
        }

        let mut result = Vec::new();
        let mut queue = vec![root_pid];
        while let Some(parent) = queue.pop() {
            for (pid, ppid, comm) in &pairs {
                if *ppid == parent && *pid != parent {
                    result.push(comm.clone());
                    queue.push(*pid);
                }
            }
        }
        result
    }
}

fn detect_foreground_agent(
    root_pid: Option<u32>,
    osc_title: Option<&str>,
    command_hint: Option<&str>,
) -> Option<String> {
    let Some(pid) = root_pid else {
        return None;
    };

    let descendants = proc_inspector::list_descendant_executables(pid);
    if descendants.is_empty() {
        return None;
    }

    // 1. Buscar agentes específicos (agy, Claude, codex, opencode, gemini, cargo) en los procesos hijos
    let mut has_node = false;
    for exe in &descendants {
        if let Some(agent) = match_known_agent_token(exe) {
            if agent == "node" {
                has_node = true;
            } else {
                return Some(agent.to_string());
            }
        }
    }

    // 2. Si el proceso hijo es node (común en CLIs como claude, codex, gemini, agy) o hay un proceso hijo corriendo,
    //    verificar el comando invocado por el usuario o el título OSC
    if let Some(hint) = command_hint {
        if let Some(agent) = match_known_agent_token(hint) {
            return Some(agent.to_string());
        }
    }

    if let Some(title) = osc_title {
        if let Some(agent) = match_known_agent_in_text(title) {
            return Some(agent.to_string());
        }
    }

    if has_node {
        return Some(String::from("node"));
    }

    None
}

pub struct TerminalSession {
    id: SessionId,
    grid: Arc<Mutex<TerminalGrid>>,
    resize_tx: Option<Sender<(u16, u16)>>,
    writer: Option<Box<dyn Write + Send>>,
    child: Box<dyn Child + Send + Sync>,
    dirty: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    stop_monitor: Arc<AtomicBool>,
    active_agent: Arc<Mutex<Option<String>>>,
    current_dir: Arc<Mutex<PathBuf>>,
    command_hint: Arc<Mutex<Option<String>>>,
    input_line_buf: String,
    reader_handle: Option<JoinHandle<()>>,
    resize_handle: Option<JoinHandle<()>>,
    monitor_handle: Option<JoinHandle<()>>,
}

impl TerminalSession {
    pub fn spawn(
        id: SessionId,
        shell: &str,
        cwd: &Path,
        rows: u16,
        cols: u16,
        on_output: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, TermError> {
        let safe_rows = rows.max(2);
        let safe_cols = cols.max(10);

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: safe_rows,
                cols: safe_cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| TermError::Pty(e.to_string()))?;

        let mut cmd = CommandBuilder::new(shell);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| TermError::Pty(e.to_string()))?;
        let shell_pid = child.process_id();
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| TermError::Pty(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| TermError::Pty(e.to_string()))?;

        let grid = Arc::new(Mutex::new(TerminalGrid::new(safe_rows, safe_cols)));
        let dirty = Arc::new(AtomicBool::new(true));
        let alive = Arc::new(AtomicBool::new(true));
        let stop_monitor = Arc::new(AtomicBool::new(false));
        let active_agent: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let current_dir = Arc::new(Mutex::new(cwd.to_path_buf()));
        let command_hint: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let master = pair.master;
        let (resize_tx, resize_rx) = mpsc::channel::<(u16, u16)>();
        let grid_resize = Arc::clone(&grid);
        let dirty_resize = Arc::clone(&dirty);
        let on_output_resize = on_output.clone();
        let resize_handle = thread::spawn(move || {
            let mut applied = (safe_rows, safe_cols);
            while let Ok((mut latest_rows, mut latest_cols)) = resize_rx.recv() {
                while let Ok((r, c)) = resize_rx.try_recv() {
                    latest_rows = r;
                    latest_cols = c;
                }
                if (latest_rows, latest_cols) != applied {
                    let _ = master.resize(PtySize {
                        rows: latest_rows,
                        cols: latest_cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                    if let Ok(mut guard) = grid_resize.lock() {
                        guard.resize(latest_rows, latest_cols);
                    }
                    applied = (latest_rows, latest_cols);
                    dirty_resize.store(true, Ordering::SeqCst);
                    if let Some(ref notify) = on_output_resize {
                        notify();
                    }
                }
            }
        });

        let grid_clone = Arc::clone(&grid);
        let dirty_clone = Arc::clone(&dirty);
        let alive_clone = Arc::clone(&alive);
        let on_output_reader = on_output.clone();

        let reader_handle = thread::spawn(move || {
            let mut parser = Parser::new();
            let mut buf = [0u8; 4096];

            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        alive_clone.store(false, Ordering::SeqCst);
                        dirty_clone.store(true, Ordering::SeqCst);
                        if let Some(ref notify) = on_output_reader {
                            notify();
                        }
                        break;
                    }
                    Ok(n) => {
                        if let Ok(mut guard) = grid_clone.lock() {
                            guard.scroll_to_bottom();
                            for &byte in &buf[..n] {
                                parser.advance(&mut *guard, byte);
                            }
                        }
                        dirty_clone.store(true, Ordering::SeqCst);
                        if let Some(ref notify) = on_output_reader {
                            notify();
                        }
                    }
                    Err(_) => {
                        alive_clone.store(false, Ordering::SeqCst);
                        dirty_clone.store(true, Ordering::SeqCst);
                        if let Some(ref notify) = on_output_reader {
                            notify();
                        }
                        break;
                    }
                }
            }
        });

        let monitor_grid = Arc::clone(&grid);
        let monitor_alive = Arc::clone(&alive);
        let monitor_stop = Arc::clone(&stop_monitor);
        let monitor_agent = Arc::clone(&active_agent);
        let monitor_cwd = Arc::clone(&current_dir);
        let monitor_hint = Arc::clone(&command_hint);
        let monitor_notify = on_output;

        let monitor_handle = thread::spawn(move || {
            // Keep subprocess-heavy agent polling on AGENT_POLL_INTERVAL while allowing
            // lightweight CWD checks (e.g. Linux /proc/<pid>/cwd readlink) at CWD_POLL_INTERVAL.
            let mut last_heavy_poll = Instant::now()
                .checked_sub(AGENT_POLL_INTERVAL)
                .unwrap_or_else(Instant::now);

            while !monitor_stop.load(Ordering::SeqCst) && monitor_alive.load(Ordering::SeqCst) {
                let now = Instant::now();
                let run_heavy_poll = now.duration_since(last_heavy_poll) >= AGENT_POLL_INTERVAL;
                if run_heavy_poll {
                    last_heavy_poll = now;
                }

                let (osc_title, osc_cwd, win_prompt_cwd) = match monitor_grid.lock() {
                    Ok(g) => {
                        #[cfg(windows)]
                        let prompt_cwd = proc_inspector::extract_prompt_cwd(&g);
                        #[cfg(not(windows))]
                        let prompt_cwd: Option<PathBuf> = None;

                        (
                            g.osc_title().map(ToOwned::to_owned),
                            g.osc_cwd().map(Path::to_path_buf),
                            prompt_cwd,
                        )
                    }
                    Err(_) => (None, None, None),
                };

                #[cfg(target_os = "linux")]
                let os_cwd = shell_pid.and_then(proc_inspector::read_process_cwd);

                #[cfg(all(not(windows), not(target_os = "linux")))]
                let os_cwd = if run_heavy_poll {
                    shell_pid.and_then(proc_inspector::read_process_cwd)
                } else {
                    None
                };

                #[cfg(windows)]
                let os_cwd: Option<PathBuf> = None;

                let candidate_cwd = os_cwd.or(osc_cwd).or(win_prompt_cwd);
                let mut cwd_changed = false;
                if let Some(next_dir) = candidate_cwd {
                    if next_dir.is_dir() {
                        if let Ok(mut guard) = monitor_cwd.lock() {
                            if *guard != next_dir {
                                *guard = next_dir;
                                cwd_changed = true;
                            }
                        }
                    }
                }

                let mut agent_changed = false;
                if run_heavy_poll {
                    let hint = monitor_hint.lock().ok().and_then(|h| h.clone());
                    let detected =
                        detect_foreground_agent(shell_pid, osc_title.as_deref(), hint.as_deref());

                    if detected.is_none() {
                        if let Ok(mut h) = monitor_hint.lock() {
                            *h = None;
                        }
                    }

                    if let Ok(mut guard) = monitor_agent.lock() {
                        if *guard != detected {
                            *guard = detected;
                            agent_changed = true;
                        }
                    }
                }

                if cwd_changed || agent_changed {
                    if let Some(ref notify) = monitor_notify {
                        notify();
                    }
                }

                thread::sleep(CWD_POLL_INTERVAL);
            }
        });

        Ok(Self {
            id,
            grid,
            resize_tx: Some(resize_tx),
            writer: Some(writer),
            child,
            dirty,
            alive,
            stop_monitor,
            active_agent,
            current_dir,
            command_hint,
            input_line_buf: String::new(),
            reader_handle: Some(reader_handle),
            resize_handle: Some(resize_handle),
            monitor_handle: Some(monitor_handle),
        })
    }

    pub fn id(&self) -> SessionId {
        self.id
    }

    pub fn grid(&self) -> &Arc<Mutex<TerminalGrid>> {
        &self.grid
    }

    pub fn active_agent(&self) -> Option<String> {
        self.active_agent.lock().ok().and_then(|g| g.clone())
    }

    pub fn current_dir(&self) -> Option<PathBuf> {
        self.current_dir.lock().ok().map(|g| g.clone())
    }

    fn track_input_for_command_hint(&mut self, bytes: &[u8]) {
        for &b in bytes {
            match b {
                b'\r' | b'\n' => {
                    let first_word = self
                        .input_line_buf
                        .split_whitespace()
                        .next()
                        .unwrap_or("");
                    if let Some(agent) = match_known_agent_token(first_word) {
                        if let Ok(mut h) = self.command_hint.lock() {
                            *h = Some(agent.to_string());
                        }
                        if let Ok(mut a) = self.active_agent.lock() {
                            *a = Some(agent.to_string());
                        }
                    }
                    self.input_line_buf.clear();
                }
                0x03 | 0x04 | 0x15 => {
                    self.input_line_buf.clear();
                }
                0x08 | 0x7F => {
                    let _ = self.input_line_buf.pop();
                }
                0x17 => {
                    let trimmed_len = self.input_line_buf.trim_end().len();
                    self.input_line_buf.truncate(trimmed_len);
                    if let Some(pos) = self.input_line_buf.rfind(char::is_whitespace) {
                        self.input_line_buf.truncate(pos + 1);
                    } else {
                        self.input_line_buf.clear();
                    }
                }
                0x20..=0x7E => {
                    if self.input_line_buf.len() < 128 {
                        self.input_line_buf.push(b as char);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn scroll_offset(&self) -> usize {
        self.grid.lock().map(|g| g.scroll_offset()).unwrap_or(0)
    }

    pub fn scroll_by(&self, delta_lines: isize) {
        if let Ok(mut guard) = self.grid.lock() {
            guard.scroll_by(delta_lines);
            self.dirty.store(true, Ordering::SeqCst);
        }
    }

    pub fn scroll_to_bottom(&self) {
        if let Ok(mut guard) = self.grid.lock() {
            guard.scroll_to_bottom();
            self.dirty.store(true, Ordering::SeqCst);
        }
    }

    pub fn extract_text(&self, start: GridPos, end: GridPos) -> String {
        self.grid
            .lock()
            .map(|g| g.extract_text(start, end))
            .unwrap_or_default()
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), TermError> {
        self.scroll_to_bottom();
        self.track_input_for_command_hint(bytes);
        let Some(ref mut writer) = self.writer else {
            return Err(TermError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Terminal session is closed",
            )));
        };
        writer.write_all(bytes)?;
        writer.flush()?;
        Ok(())
    }

    pub fn paste_text(&mut self, text: &str) -> Result<(), TermError> {
        if text.is_empty() {
            return Ok(());
        }

        self.scroll_to_bottom();
        self.track_input_for_command_hint(text.as_bytes());

        let bracketed = self
            .grid
            .lock()
            .map_err(|_| TermError::LockPoisoned)?
            .is_bracketed_paste();

        let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
        let mut payload = Vec::with_capacity(normalized.len() + 16);

        if bracketed {
            payload.extend_from_slice(b"\x1b[200~");
            payload.extend_from_slice(normalized.as_bytes());
            payload.extend_from_slice(b"\x1b[201~");
        } else {
            payload.extend_from_slice(normalized.as_bytes());
        }

        let Some(ref mut writer) = self.writer else {
            return Err(TermError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Terminal session is closed",
            )));
        };

        writer.write_all(&payload)?;
        writer.flush()?;
        Ok(())
    }

    pub fn close(&mut self) -> Result<(), TermError> {
        self.alive.store(false, Ordering::SeqCst);
        self.stop_monitor.store(true, Ordering::SeqCst);
        let _ = self.resize_tx.take();
        let _ = self.writer.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = self.reader_handle.take();
        let _ = self.resize_handle.take();
        let _ = self.monitor_handle.take();
        self.input_line_buf.clear();
        self.input_line_buf.shrink_to_fit();
        if let Ok(mut guard) = self.grid.lock() {
            guard.release_memory();
        }
        if let Ok(mut guard) = self.active_agent.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.command_hint.lock() {
            *guard = None;
        }
        Ok(())
    }

    pub fn resize_grid_only(&mut self, rows: u16, cols: u16) -> Result<(), TermError> {
        let safe_rows = rows.max(2);
        let safe_cols = cols.max(10);
        let mut guard = self.grid.lock().map_err(|_| TermError::LockPoisoned)?;
        guard.resize(safe_rows, safe_cols);
        Ok(())
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), TermError> {
        let safe_rows = rows.max(2);
        let safe_cols = cols.max(10);

        {
            let mut guard = self.grid.lock().map_err(|_| TermError::LockPoisoned)?;
            guard.resize(safe_rows, safe_cols);
        }

        if let Some(ref tx) = self.resize_tx {
            let _ = tx.send((safe_rows, safe_cols));
        }

        self.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn is_alive(&mut self) -> Result<bool, TermError> {
        if !self.alive.load(Ordering::SeqCst) {
            return Ok(false);
        }
        match self.child.try_wait() {
            Ok(Some(_status)) => {
                self.alive.store(false, Ordering::SeqCst);
                Ok(false)
            }
            Ok(None) => Ok(true),
            Err(e) => Err(TermError::Io(e)),
        }
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::SeqCst)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_spawn_and_close() -> Result<(), Box<dyn std::error::Error>> {
        let shell = if cfg!(windows) { "powershell.exe" } else { "sh" };
        let mut session = TerminalSession::spawn(
            SessionId(100),
            shell,
            Path::new("."),
            24,
            80,
            None,
        )?;
        assert!(session.is_alive()?);
        session.close()?;
        assert!(!session.is_alive()?);
        Ok(())
    }

    #[test]
    fn test_grid_scrollback_and_offset() {
        let mut grid = TerminalGrid::new(4, 10);
        let mut parser = Parser::new();

        // Print lines with \r\n so columns don't overflow the 10-col grid
        for byte in b"L1\r\nL2\r\nL3\r\nL4\r\nL5\r\nL6" {
            parser.advance(&mut grid, *byte);
        }

        assert_eq!(grid.scrollback_rows().len(), 2);
        assert_eq!(grid.scroll_offset(), 0);

        grid.scroll_by(1);
        assert_eq!(grid.scroll_offset(), 1);

        grid.scroll_by(5); // saturates at scrollback.len() = 2
        assert_eq!(grid.scroll_offset(), 2);

        grid.scroll_by(-1);
        assert_eq!(grid.scroll_offset(), 1);

        grid.scroll_to_bottom();
        assert_eq!(grid.scroll_offset(), 0);
    }

    #[test]
    fn test_grid_hpa_and_erased_cells() {
        let mut grid = TerminalGrid::new(5, 20);
        let mut parser = Parser::new();

        // HPA / CHA sequence: CSI 8 G
        for byte in b"\x1b[8G" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.cursor_position(), (0, 7)); // 1-based col 8 is 0-based col 7

        // Erase character: CSI 4 X
        for byte in b"\x1b[1G\x1b[4X" {
            parser.advance(&mut grid, *byte);
        }
        let row = &grid.screen_rows()[0];
        assert_eq!(row[0], Cell::default());
        assert_eq!(row[3], Cell::default());
    }

    #[test]
    fn test_grid_resize_preserves_clamped_cursor() {
        let mut grid = TerminalGrid::new(24, 80);
        let mut parser = Parser::new();

        // Position cursor at bottom right
        for byte in b"\x1b[24;80H" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.cursor_position(), (23, 79));

        // Resize down to 10x30
        grid.resize(10, 30);
        let (r, c) = grid.cursor_position();
        assert!(r < 10);
        assert!(c < 30);
    }

    #[test]
    fn test_pending_wrap_cleared_on_movements_and_el() {
        let mut grid = TerminalGrid::new(5, 10);
        let mut parser = Parser::new();

        // Print exactly 10 characters to reach the right margin and trigger pending_wrap
        for byte in b"0123456789" {
            parser.advance(&mut grid, *byte);
        }
        assert!(grid.is_pending_wrap());
        assert_eq!(grid.cursor_position(), (0, 9));

        // 1. Carriage return clears pending_wrap
        parser.advance(&mut grid, b'\r');
        assert!(!grid.is_pending_wrap());
        assert_eq!(grid.cursor_position(), (0, 0));

        // Re-trigger pending_wrap
        for byte in b"0123456789" {
            parser.advance(&mut grid, *byte);
        }
        assert!(grid.is_pending_wrap());

        // 2. Line feed clears pending_wrap
        parser.advance(&mut grid, b'\n');
        assert!(!grid.is_pending_wrap());

        // Re-trigger pending_wrap from col 0
        for byte in b"\r0123456789" {
            parser.advance(&mut grid, *byte);
        }
        assert!(grid.is_pending_wrap());

        // 3. CUP (CSI 2;5H) clears pending_wrap
        for byte in b"\x1b[2;5H" {
            parser.advance(&mut grid, *byte);
        }
        assert!(!grid.is_pending_wrap());
        assert_eq!(grid.cursor_position(), (1, 4));

        // Re-trigger pending_wrap from col 0
        for byte in b"\r0123456789" {
            parser.advance(&mut grid, *byte);
        }
        assert!(grid.is_pending_wrap());

        // 4. CHA / HPA (CSI 3G) clears pending_wrap
        for byte in b"\x1b[3G" {
            parser.advance(&mut grid, *byte);
        }
        assert!(!grid.is_pending_wrap());
        assert_eq!(grid.cursor_position(), (1, 2));

        // Re-trigger pending_wrap from col 0
        for byte in b"\r0123456789" {
            parser.advance(&mut grid, *byte);
        }
        assert!(grid.is_pending_wrap());

        // 5. EL (CSI K) clears pending_wrap
        for byte in b"\x1b[K" {
            parser.advance(&mut grid, *byte);
        }
        assert!(!grid.is_pending_wrap());

        // Re-trigger pending_wrap from col 0
        for byte in b"\r0123456789" {
            parser.advance(&mut grid, *byte);
        }
        assert!(grid.is_pending_wrap());

        // 6. Resize clears pending_wrap
        grid.resize(5, 10);
        assert!(!grid.is_pending_wrap());
    }

    #[test]
    fn test_el_modes_0_1_2() {
        let mut grid = TerminalGrid::new(3, 10);
        let mut parser = Parser::new();

        // Fill line 0 with ABCDEFGHIJ
        for byte in b"ABCDEFGHIJ" {
            parser.advance(&mut grid, *byte);
        }

        // Move to column 5 (1-based 6 -> 0-based 5)
        for byte in b"\x1b[6G" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.cursor_position(), (0, 5));

        // EL Mode 0 (default): clear from cursor to end of row
        for byte in b"\x1b[K" {
            parser.advance(&mut grid, *byte);
        }
        let row = &grid.screen_rows()[0];
        assert_eq!(row[0].ch, 'A');
        assert_eq!(row[4].ch, 'E');
        assert_eq!(row[5], Cell::default());
        assert_eq!(row[9], Cell::default());

        // Refill line
        for byte in b"\x1b[1GABCDEFGHIJ" {
            parser.advance(&mut grid, *byte);
        }

        // Move to column 3 (1-based 4 -> 0-based 3)
        for byte in b"\x1b[4G" {
            parser.advance(&mut grid, *byte);
        }

        // EL Mode 1: clear from start of row up to cursor (inclusive)
        for byte in b"\x1b[1K" {
            parser.advance(&mut grid, *byte);
        }
        let row = &grid.screen_rows()[0];
        assert_eq!(row[0], Cell::default());
        assert_eq!(row[3], Cell::default());
        assert_eq!(row[4].ch, 'E');
        assert_eq!(row[9].ch, 'J');

        // EL Mode 2: clear entire row
        for byte in b"\x1b[2K" {
            parser.advance(&mut grid, *byte);
        }
        let row = &grid.screen_rows()[0];
        for cell in row {
            assert_eq!(*cell, Cell::default());
        }
    }

    #[test]
    fn test_ech_count_and_cursor() {
        let mut grid = TerminalGrid::new(2, 10);
        let mut parser = Parser::new();

        for byte in b"0123456789" {
            parser.advance(&mut grid, *byte);
        }

        // Move to column 2 (1-based 3 -> 0-based 2)
        for byte in b"\x1b[3G" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.cursor_position(), (0, 2));

        // ECH: erase 3 chars without moving cursor
        for byte in b"\x1b[3X" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.cursor_position(), (0, 2));
        let row = &grid.screen_rows()[0];
        assert_eq!(row[0].ch, '0');
        assert_eq!(row[1].ch, '1');
        assert_eq!(row[2], Cell::default());
        assert_eq!(row[3], Cell::default());
        assert_eq!(row[4], Cell::default());
        assert_eq!(row[5].ch, '5');

        // ECH with 0 (should default to count 1)
        for byte in b"\x1b[0X" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.cursor_position(), (0, 2));
    }

    #[test]
    fn test_resize_does_not_pull_scrollback_and_inits_clean_cells() {
        let mut grid = TerminalGrid::new(3, 10);
        let mut parser = Parser::new();

        // Print 5 lines in a 3-row terminal: L1 and L2 will be in scrollback
        for byte in b"L1\r\nL2\r\nL3\r\nL4\r\nL5" {
            parser.advance(&mut grid, *byte);
        }

        assert_eq!(grid.scrollback_rows().len(), 2);
        // Visible screen rows are L3, L4, L5
        assert_eq!(grid.screen_rows()[0][0].ch, 'L');
        assert_eq!(grid.screen_rows()[0][1].ch, '3');

        // Resize larger (5 rows, 15 cols)
        grid.resize(5, 15);

        // Row 0 must STILL be L3, NOT old L1/L2 pulled from scrollback!
        assert_eq!(grid.screen_rows()[0][0].ch, 'L');
        assert_eq!(grid.screen_rows()[0][1].ch, '3');
        assert_eq!(grid.screen_rows().len(), 5);

        // All rows must have exactly 15 cols, newly expanded cols are Cell::default()
        for row in grid.screen_rows() {
            assert_eq!(row.len(), 15);
            for cell in &row[10..15] {
                assert_eq!(*cell, Cell::default());
            }
        }

        // New rows at the bottom (indices 3 and 4) are completely clean
        for cell in &grid.screen_rows()[3] {
            assert_eq!(*cell, Cell::default());
        }
        for cell in &grid.screen_rows()[4] {
            assert_eq!(*cell, Cell::default());
        }

        let (r, c) = grid.cursor_position();
        assert!(r < 5);
        assert!(c < 15);
        assert!(!grid.is_pending_wrap());
    }

    #[test]
    fn test_kitty_keyboard_and_intermediate_sequences_do_not_corrupt_cursor() {
        let mut grid = TerminalGrid::new(5, 80);
        let mut parser = Parser::new();

        // Save cursor at col 18 (e.g. after "> Accept-edits mod")
        for byte in b"> Accept-edits mod\x1b[se (shift+tab to cycle)" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.cursor_position(), (0, 40));

        // TUI enables Kitty keyboard protocol (\x1b[>1u) or pops it (\x1b[<u)
        // These must NOT be mistaken for SCORC (\x1b[u) and must not jump cursor back to col 18
        for byte in b"\x1b[>1u\x1b[<u\x1b[>4;2m\x1b#8" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.cursor_position(), (0, 40));
    }

    #[test]
    fn test_osc7_and_osc9_cwd_parsing() {
        let mut grid = TerminalGrid::new(4, 40);
        let mut parser = Parser::new();

        for byte in b"\x1b]7;file://localhost/tmp/my%20project\x07" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.osc_cwd(), Some(Path::new("/tmp/my project")));

        for byte in b"\x1b]9;9;\"/var/tmp\"\x07" {
            parser.advance(&mut grid, *byte);
        }
        assert_eq!(grid.osc_cwd(), Some(Path::new("/var/tmp")));
    }

    #[test]
    fn test_session_tracks_directory_change() -> Result<(), Box<dyn std::error::Error>> {
        let base_temp = std::env::temp_dir().join(format!(
            "sack_term_cwd_test_{}",
            std::process::id()
        ));
        let sub_dir = base_temp.join("nested_folder");
        std::fs::create_dir_all(&sub_dir)?;

        let canonical_sub = std::fs::canonicalize(&sub_dir).unwrap_or_else(|_| sub_dir.clone());
        let shell = if cfg!(windows) { "powershell.exe" } else { "sh" };
        let mut session = TerminalSession::spawn(
            SessionId(201),
            shell,
            &base_temp,
            24,
            80,
            None,
        )?;

        let cd_cmd = format!("cd \"{}\"\r", sub_dir.display());
        session.write_bytes(cd_cmd.as_bytes())?;

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut observed = session.current_dir();
        while Instant::now() < deadline {
            observed = session.current_dir();
            if let Some(ref cur) = observed {
                let canon_cur = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.clone());
                if canon_cur == canonical_sub {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }

        session.close()?;
        let _ = std::fs::remove_dir_all(&base_temp);

        let final_canon = observed
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
        assert_eq!(final_canon, Some(canonical_sub));
        Ok(())
    }
}
