//! The terminal state machine: what each escape sequence *does* to the screen.
//! xterm is the reference; where xterm and modern terminals differ we follow
//! Ghostty/kitty (which is what TUIs actually test against).
use std::collections::{BTreeMap, HashMap, VecDeque};

use unicode_width::UnicodeWidthChar;

use crate::cell::{Cell, Color, Row, Underline, flags};
use crate::parser::{Params, Parser, Perform};

pub const DEFAULT_SCROLLBACK: usize = 10_000;
const MAX_TITLE: usize = 1024;
const KITTY_STACK: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pen {
    pub fg: Color,
    pub bg: Color,
    pub flags: u16,
    pub ul_color: Option<Color>,
    pub link: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Charset {
    #[default]
    Ascii,
    /// DEC Special Graphics: line drawing for `ESC ( 0`.
    DecSpecial,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Cursor {
    pub row: usize,
    pub col: usize,
    /// xterm's "last column flag": the next printable char wraps first.
    pub wrap_pending: bool,
    pub pen: Pen,
}

#[derive(Clone, Copy, Debug, Default)]
struct Saved {
    cur: Cursor,
    origin: bool,
    charsets: [Charset; 4],
    gl: usize,
}

#[derive(Clone, Debug)]
pub struct Screen {
    pub rows: Vec<Row>,
    pub cur: Cursor,
    saved: Saved,
    pub top: usize,
    pub bot: usize,
    /// kitty keyboard protocol flags stack (separate per screen per the spec).
    kitty: Vec<u8>,
}

impl Screen {
    fn new(cols: usize, rows: usize) -> Self {
        Screen {
            rows: (0..rows).map(|_| Row::new(cols, Color::Default)).collect(),
            cur: Cursor::default(),
            saved: Saved::default(),
            top: 0,
            bot: rows - 1,
            kitty: Vec::new(),
        }
    }
    pub fn kitty_flags(&self) -> u8 {
        self.kitty.last().copied().unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseMode {
    #[default]
    Off,
    X10,
    Click,
    Drag,
    Motion,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseEncoding {
    #[default]
    Default,
    Utf8,
    Sgr,
    Urxvt,
    SgrPixels,
}

#[derive(Clone, Debug)]
pub struct Modes {
    pub autowrap: bool,
    pub origin: bool,
    pub insert: bool,
    pub newline: bool,
    pub cursor_visible: bool,
    pub cursor_blink: bool,
    pub app_cursor: bool,
    pub app_keypad: bool,
    pub bracketed_paste: bool,
    pub focus_events: bool,
    pub mouse: MouseMode,
    pub mouse_enc: MouseEncoding,
    pub alt_scroll: bool,
    pub reverse_video: bool,
    /// DEC 2026: app is mid-frame, hold rendering.
    pub sync: bool,
    pub color_scheme_reports: bool,
    pub in_band_resize: bool,
    /// xterm modifyOtherKeys level (CSI > 4 ; n m).
    pub modify_other_keys: u8,
}

impl Default for Modes {
    fn default() -> Self {
        Modes {
            autowrap: true,
            origin: false,
            insert: false,
            newline: false,
            cursor_visible: true,
            cursor_blink: true,
            app_cursor: false,
            app_keypad: false,
            bracketed_paste: false,
            focus_events: false,
            mouse: MouseMode::Off,
            mouse_enc: MouseEncoding::Default,
            alt_scroll: true,
            reverse_video: false,
            sync: false,
            color_scheme_reports: false,
            in_band_resize: false,
            modify_other_keys: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

#[derive(Clone, Debug)]
pub struct Palette {
    pub colors: [Rgb; 256],
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Rgb,
    defaults: Box<([Rgb; 256], Rgb, Rgb, Rgb)>,
}

impl Palette {
    /// xterm's default 256 colors; front ends pass their theme to `with`.
    pub fn xterm() -> Self {
        const BASE: [(u8, u8, u8); 16] = [
            (0, 0, 0),
            (205, 0, 0),
            (0, 205, 0),
            (205, 205, 0),
            (0, 0, 238),
            (205, 0, 205),
            (0, 205, 205),
            (229, 229, 229),
            (127, 127, 127),
            (255, 0, 0),
            (0, 255, 0),
            (255, 255, 0),
            (92, 92, 255),
            (255, 0, 255),
            (0, 255, 255),
            (255, 255, 255),
        ];
        let mut c = [Rgb(0, 0, 0); 256];
        for (i, &(r, g, b)) in BASE.iter().enumerate() {
            c[i] = Rgb(r, g, b);
        }
        let lvl = |v: usize| if v == 0 { 0 } else { (55 + v * 40) as u8 };
        for i in 0..216 {
            c[16 + i] = Rgb(lvl(i / 36), lvl((i / 6) % 6), lvl(i % 6));
        }
        for i in 0..24 {
            let v = (8 + i * 10) as u8;
            c[232 + i] = Rgb(v, v, v);
        }
        Self::with(c, Rgb(229, 229, 229), Rgb(0, 0, 0), Rgb(229, 229, 229))
    }
    pub fn with(colors: [Rgb; 256], fg: Rgb, bg: Rgb, cursor: Rgb) -> Self {
        Palette {
            colors,
            fg,
            bg,
            cursor,
            defaults: Box::new((colors, fg, bg, cursor)),
        }
    }
    pub fn is_dark(&self) -> bool {
        let Rgb(r, g, b) = self.bg;
        (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000 < 128
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Title(String),
    Bell,
    /// OSC 52 write. `targets` like "c" (clipboard) or "p" (primary).
    ClipboardWrite {
        targets: String,
        data: Vec<u8>,
    },
    /// OSC 52 read request: the front end decides (default should be deny/ask).
    ClipboardRead {
        targets: String,
    },
    Cwd(String),
    Notify {
        title: String,
        body: String,
    },
    /// OSC 133;D: a command finished.
    CommandDone(Option<i32>),
    /// The app changed the palette, or asked us to repaint for another reason.
    Redraw,
}

enum Dcs {
    Decrqss(Vec<u8>),
    Xtgettcap(Vec<u8>),
}

pub struct Core {
    cols: usize,
    rows: usize,
    pub primary: Screen,
    pub alt: Screen,
    pub alt_on: bool,
    pub scrollback: VecDeque<Row>,
    pub scrollback_limit: usize,
    /// How many lines the viewport is scrolled back (0 = live).
    pub display_offset: usize,
    pub modes: Modes,
    tabs: Vec<bool>,
    charsets: [Charset; 4],
    gl: usize,
    pub title: String,
    title_stack: Vec<String>,
    pub palette: Palette,
    /// DECSCUSR value (0/1 blinking block ... 6 steady bar).
    pub cursor_style: u8,
    pub cwd: Option<String>,
    /// Bytes the terminal must send back to the app (query replies).
    out: Vec<u8>,
    events: Vec<Event>,
    links: Vec<String>,
    link_ids: HashMap<(String, String), u32>,
    dcs: Option<Dcs>,
    last_char: Option<char>,
    /// Pixel size of one cell, from the renderer (for CSI 14/16 t).
    pub cell_px: (u16, u16),
    /// Sequences we parsed but don't implement, with counts: drives conformance work.
    pub unhandled: BTreeMap<String, u32>,
    /// Bumped on every change; the renderer compares it.
    pub generation: u64,
}

pub struct Term {
    parser: Parser,
    core: Core,
}

impl std::ops::Deref for Term {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}
impl std::ops::DerefMut for Term {
    fn deref_mut(&mut self) -> &mut Core {
        &mut self.core
    }
}

impl Term {
    pub fn new(cols: usize, rows: usize) -> Self {
        let (cols, rows) = (cols.max(2), rows.max(1));
        Term {
            parser: Parser::new(),
            core: Core {
                cols,
                rows,
                primary: Screen::new(cols, rows),
                alt: Screen::new(cols, rows),
                alt_on: false,
                scrollback: VecDeque::new(),
                scrollback_limit: DEFAULT_SCROLLBACK,
                display_offset: 0,
                modes: Modes::default(),
                tabs: tabs(cols),
                charsets: [Charset::Ascii; 4],
                gl: 0,
                title: String::new(),
                title_stack: Vec::new(),
                palette: Palette::xterm(),
                cursor_style: 0,
                cwd: None,
                out: Vec::new(),
                events: Vec::new(),
                links: Vec::new(),
                link_ids: HashMap::new(),
                dcs: None,
                last_char: None,
                cell_px: (8, 16),
                unhandled: BTreeMap::new(),
                generation: 0,
            },
        }
    }

    /// Feed output from the app.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.core, bytes);
        self.core.generation += 1;
    }
}

fn tabs(cols: usize) -> Vec<bool> {
    (0..cols).map(|i| i % 8 == 0 && i > 0).collect()
}

fn dec_special(c: char) -> char {
    match c {
        '`' => '◆',
        'a' => '▒',
        'b' => '␉',
        'c' => '␌',
        'd' => '␍',
        'e' => '␊',
        'f' => '°',
        'g' => '±',
        'h' => '␤',
        'i' => '␋',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        _ => c,
    }
}

// ---------------------------------------------------------------- public API
impl Core {
    pub fn cols(&self) -> usize {
        self.cols
    }
    pub fn rows(&self) -> usize {
        self.rows
    }
    pub fn screen(&self) -> &Screen {
        if self.alt_on {
            &self.alt
        } else {
            &self.primary
        }
    }
    fn scr(&mut self) -> &mut Screen {
        if self.alt_on {
            &mut self.alt
        } else {
            &mut self.primary
        }
    }
    pub fn cursor(&self) -> Cursor {
        self.screen().cur
    }
    /// Visible row `i` (0 = top of viewport), taking `display_offset` into account.
    /// Scrollback rows may be shorter than `cols()`: treat missing cells as blank.
    pub fn visible_row(&self, i: usize) -> &Row {
        let off = if self.alt_on {
            0
        } else {
            self.display_offset.min(self.scrollback.len())
        };
        if i < off {
            &self.scrollback[self.scrollback.len() - off + i]
        } else {
            &self.screen().rows[i - off]
        }
    }
    pub fn scroll_display(&mut self, delta: isize) {
        let max = if self.alt_on {
            0
        } else {
            self.scrollback.len()
        };
        self.display_offset =
            (self.display_offset as isize + delta).clamp(0, max as isize) as usize;
        self.generation += 1;
    }
    /// The live screen as text, one line per row (trailing blanks trimmed).
    pub fn screen_text(&self) -> String {
        let mut s: Vec<String> = self.screen().rows.iter().map(|r| r.text()).collect();
        while s.last().is_some_and(|l| l.is_empty()) {
            s.pop();
        }
        s.join("\n")
    }
    pub fn link(&self, id: u32) -> Option<&str> {
        self.links
            .get((id as usize).checked_sub(1)?)
            .map(|s| s.as_str())
    }
    pub fn kitty_flags(&self) -> u8 {
        self.screen().kitty_flags()
    }
    /// Replies for the app (write these to the PTY).
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.max(2), rows.max(1));
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        self.reflow_primary(cols, rows);
        resize_plain(&mut self.alt, cols, rows);
        self.cols = cols;
        self.rows = rows;
        self.tabs = tabs(cols);
        for s in [&mut self.primary, &mut self.alt] {
            s.top = 0;
            s.bot = rows - 1;
            s.cur.wrap_pending = false;
            s.cur.row = s.cur.row.min(rows - 1);
            s.cur.col = s.cur.col.min(cols - 1);
            s.saved.cur.row = s.saved.cur.row.min(rows - 1);
            s.saved.cur.col = s.saved.cur.col.min(cols - 1);
        }
        self.display_offset = self.display_offset.min(self.scrollback.len());
        if self.modes.in_band_resize {
            let (pw, ph) = self.cell_px;
            self.reply(format!(
                "\x1b[48;{rows};{cols};{};{}t",
                rows * ph as usize,
                cols * pw as usize
            ));
        }
        self.generation += 1;
    }
}

/// Alt screen: no reflow (full-screen apps redraw), just crop/pad.
fn resize_plain(s: &mut Screen, cols: usize, rows: usize) {
    for r in &mut s.rows {
        fit_row(r, cols);
    }
    while s.rows.len() > rows {
        if s.cur.row + 1 < s.rows.len() {
            s.rows.pop();
        } else {
            s.rows.remove(0);
            s.cur.row = s.cur.row.saturating_sub(1);
        }
    }
    while s.rows.len() < rows {
        s.rows.push(Row::new(cols, Color::Default));
    }
}

fn fit_row(r: &mut Row, cols: usize) {
    r.cells.resize(cols, Cell::default());
    if let Some(last) = r.cells.last_mut()
        && last.is_wide()
    {
        *last = Cell::default();
    }
    r.clear_extras(cols, usize::MAX);
}

// ---------------------------------------------------------------- reflow
impl Core {
    fn reflow_primary(&mut self, cols: usize, rows: usize) {
        let s = &mut self.primary;
        let cur = s.cur;
        let saved_rel = s.saved.cur.row as isize - cur.row as isize;
        let grid = std::mem::take(&mut s.rows);
        let last = grid
            .iter()
            .rposition(|r| !r.is_blank())
            .unwrap_or(0)
            .max(cur.row);
        let sb_len = self.scrollback.len();
        let mut all: Vec<Row> = self.scrollback.drain(..).collect();
        all.extend(grid.into_iter().take(last + 1));
        let cur_abs = sb_len + cur.row;
        // a pending wrap means the cursor is logically one past the last column
        let cur_col = cur.col + usize::from(cur.wrap_pending);

        let mut out: Vec<Row> = Vec::with_capacity(all.len());
        let mut new_cur = (0usize, 0usize);
        let mut i = 0;
        while i < all.len() {
            // one logical line = rows i..=j joined by soft wraps
            let mut j = i;
            while all[j].wrapped && j + 1 < all.len() {
                j += 1;
            }
            let prompt = all[i].prompt;
            let mut cells: Vec<Cell> = Vec::new();
            let mut extras = Vec::new();
            let mut cursor_off = None;
            for (k, row) in all[i..=j].iter_mut().enumerate() {
                let mut seg = std::mem::take(&mut row.cells);
                if k + i < j {
                    while seg.last().is_some_and(|c| c.flags & flags::LEAD != 0) {
                        seg.pop();
                    }
                }
                if i + k == cur_abs {
                    cursor_off = Some(cells.len() + cur_col);
                }
                let base = cells.len();
                for (c, e) in row.take_extras() {
                    extras.push((base + c as usize, e));
                }
                cells.extend(seg);
            }
            let used = cells
                .iter()
                .rposition(|c| !c.is_empty())
                .map_or(0, |p| p + 1)
                .max(extras.iter().map(|(c, _)| c + 1).max().unwrap_or(0));
            cells.truncate(used);

            // rewrap
            let mut row = Row::new(0, Color::Default);
            row.prompt = prompt;
            let mut pos_of = Vec::with_capacity(cells.len());
            for cell in cells {
                if row.cells.len() == cols || (cell.is_wide() && row.cells.len() == cols - 1) {
                    while row.cells.len() < cols {
                        row.cells.push(Cell {
                            flags: flags::LEAD,
                            ..Cell::default()
                        });
                    }
                    row.wrapped = true;
                    out.push(std::mem::replace(&mut row, Row::new(0, Color::Default)));
                }
                pos_of.push((out.len(), row.cells.len()));
                row.cells.push(cell);
            }
            out.push(row);
            // extras follow their cells
            for (abs, e) in extras {
                if let Some(&(r, c)) = pos_of.get(abs) {
                    out[r].extra_mut(c).clone_from(&e);
                }
            }
            if let Some(off) = cursor_off {
                new_cur = match pos_of.get(off) {
                    Some(&p) => p,
                    None => {
                        // cursor sits past the text: keep its distance from the end
                        let (lr, ll) = (out.len() - 1, out.last().map_or(0, |r| r.cells.len()));
                        let extra = off - pos_of.len();
                        let c = ll + extra;
                        (lr + c / cols, c % cols)
                    }
                };
            }
            i = j + 1;
        }
        // rows beyond the last line may be needed for the cursor
        while new_cur.0 >= out.len() {
            out.push(Row::new(0, Color::Default));
        }
        let end = out.len();
        let start = end.saturating_sub(rows);
        let mut grid: Vec<Row> = out.drain(start..).collect();
        for r in &mut grid {
            r.cells.resize(cols, Cell::default());
        }
        while grid.len() < rows {
            grid.push(Row::new(cols, Color::Default));
        }
        for r in &mut out {
            r.cells
                .truncate(r.used_len().max(if r.wrapped { r.cells.len() } else { 0 }));
        }
        self.scrollback = out.into();
        while self.scrollback.len() > self.scrollback_limit {
            self.scrollback.pop_front();
        }
        let s = &mut self.primary;
        s.rows = grid;
        s.cur.row = new_cur.0.saturating_sub(start).min(rows - 1);
        s.cur.col = new_cur.1.min(cols - 1);
        s.saved.cur.row = (s.cur.row as isize + saved_rel).clamp(0, rows as isize - 1) as usize;
    }
}

// ---------------------------------------------------------------- editing primitives
impl Core {
    fn reply(&mut self, s: impl AsRef<[u8]>) {
        self.out.extend_from_slice(s.as_ref());
    }
    fn blank(&self) -> Cell {
        Cell::blank(self.screen().cur.pen.bg)
    }
    fn blank_row(&self) -> Row {
        Row::new(self.cols, self.screen().cur.pen.bg)
    }

    /// Blank cells [a, b) of a row, repairing wide chars cut by the range edges.
    fn erase_cells(&mut self, row: usize, a: usize, b: usize) {
        let blank = self.blank();
        let cols = self.cols;
        let r = &mut self.scr().rows[row];
        let b = b.min(cols);
        if a >= b {
            return;
        }
        if a > 0 && r.cells[a].is_spacer() {
            r.cells[a - 1] = blank;
        }
        if b < cols && r.cells[b].is_spacer() {
            r.cells[b] = blank;
        }
        r.cells[a..b].fill(blank);
        r.clear_extras(a, b);
    }

    fn push_scrollback(&mut self, mut row: Row) {
        if self.scrollback_limit == 0 {
            return;
        }
        let keep = if row.wrapped {
            row.cells.len()
        } else {
            row.used_len()
        };
        row.cells.truncate(keep);
        row.cells.shrink_to_fit();
        self.scrollback.push_back(row);
        if self.display_offset > 0 {
            self.display_offset += 1;
        }
        while self.scrollback.len() > self.scrollback_limit {
            self.scrollback.pop_front();
        }
        self.display_offset = self.display_offset.min(self.scrollback.len());
    }

    /// Scroll the region up by n. `save`: lines leaving the top of the screen go to scrollback.
    fn scroll_up(&mut self, n: usize, save: bool) {
        let (top, bot) = (self.screen().top, self.screen().bot);
        let n = n.min(bot - top + 1);
        let keep = save && !self.alt_on && top == 0;
        for _ in 0..n {
            let blank = self.blank_row();
            let s = self.scr();
            let row = s.rows.remove(top);
            s.rows.insert(bot, blank);
            if keep {
                self.push_scrollback(row);
            }
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let (top, bot) = (self.screen().top, self.screen().bot);
        for _ in 0..n.min(bot - top + 1) {
            let blank = self.blank_row();
            let s = self.scr();
            s.rows.remove(bot);
            s.rows.insert(top, blank);
        }
    }

    fn index(&mut self) {
        let s = self.screen();
        if s.cur.row == s.bot {
            self.scroll_up(1, true);
        } else if s.cur.row + 1 < self.rows {
            self.scr().cur.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        let s = self.screen();
        if s.cur.row == s.top {
            self.scroll_down(1);
        } else if s.cur.row > 0 {
            self.scr().cur.row -= 1;
        }
        self.scr().cur.wrap_pending = false;
    }

    fn linefeed(&mut self) {
        self.index();
        if self.modes.newline {
            self.scr().cur.col = 0;
        }
        self.scr().cur.wrap_pending = false;
    }

    fn goto(&mut self, row: usize, col: usize) {
        let (top, bot, rows, cols, origin) = (
            self.screen().top,
            self.screen().bot,
            self.rows,
            self.cols,
            self.modes.origin,
        );
        let c = &mut self.scr().cur;
        c.row = if origin {
            (top + row).min(bot)
        } else {
            row.min(rows - 1)
        };
        c.col = col.min(cols - 1);
        c.wrap_pending = false;
    }

    fn insert_blanks(&mut self, n: usize) {
        let blank = self.blank();
        let cols = self.cols;
        let s = self.scr();
        let (row, col) = (s.cur.row, s.cur.col);
        let r = &mut s.rows[row];
        if r.cells[col].is_spacer() {
            r.cells[col - 1] = blank;
            r.cells[col] = blank;
        }
        let n = n.min(cols - col);
        r.cells.splice(col..col, std::iter::repeat_n(blank, n));
        r.cells.truncate(cols);
        if r.cells[cols - 1].is_wide() {
            r.cells[cols - 1] = blank;
        }
        r.shift_extras(col, n as isize, cols);
        s.cur.wrap_pending = false;
    }

    fn delete_chars(&mut self, n: usize) {
        let blank = self.blank();
        let cols = self.cols;
        let s = self.scr();
        let (row, col) = (s.cur.row, s.cur.col);
        let r = &mut s.rows[row];
        let n = n.min(cols - col);
        if r.cells[col].is_spacer() {
            r.cells[col - 1] = blank;
        }
        if col + n < cols && r.cells[col + n].is_spacer() {
            r.cells[col + n] = blank;
        }
        r.cells.drain(col..col + n);
        r.cells.extend(std::iter::repeat_n(blank, n));
        r.shift_extras(col, -(n as isize), cols);
        s.cur.wrap_pending = false;
    }

    fn insert_lines(&mut self, n: usize) {
        let s = self.screen();
        let (row, top, bot) = (s.cur.row, s.top, s.bot);
        if row < top || row > bot {
            return;
        }
        for _ in 0..n.min(bot - row + 1) {
            let blank = self.blank_row();
            let s = self.scr();
            s.rows.remove(bot);
            s.rows.insert(row, blank);
        }
        self.scr().cur.col = 0;
        self.scr().cur.wrap_pending = false;
    }

    fn delete_lines(&mut self, n: usize) {
        let s = self.screen();
        let (row, top, bot) = (s.cur.row, s.top, s.bot);
        if row < top || row > bot {
            return;
        }
        for _ in 0..n.min(bot - row + 1) {
            let blank = self.blank_row();
            let s = self.scr();
            s.rows.remove(row);
            s.rows.insert(bot, blank);
        }
        self.scr().cur.col = 0;
        self.scr().cur.wrap_pending = false;
    }

    fn erase_display(&mut self, mode: u16) {
        let (row, col, rows, cols) = (
            self.screen().cur.row,
            self.screen().cur.col,
            self.rows,
            self.cols,
        );
        match mode {
            0 => {
                self.erase_cells(row, col, cols);
                self.scr().rows[row].wrapped = false;
                for r in row + 1..rows {
                    self.erase_row(r);
                }
            }
            1 => {
                for r in 0..row {
                    self.erase_row(r);
                }
                self.erase_cells(row, 0, col + 1);
            }
            2 => {
                for r in 0..rows {
                    self.erase_row(r);
                }
            }
            3 => {
                self.scrollback.clear();
                self.display_offset = 0;
            }
            _ => {}
        }
        self.scr().cur.wrap_pending = false;
    }

    fn erase_row(&mut self, r: usize) {
        let blank = self.blank_row();
        self.scr().rows[r] = blank;
    }

    fn erase_line(&mut self, mode: u16) {
        let (row, col, cols) = (self.screen().cur.row, self.screen().cur.col, self.cols);
        match mode {
            0 => {
                self.erase_cells(row, col, cols);
                self.scr().rows[row].wrapped = false;
            }
            1 => self.erase_cells(row, 0, col + 1),
            2 => {
                self.erase_cells(row, 0, cols);
                self.scr().rows[row].wrapped = false;
            }
            _ => {}
        }
        self.scr().cur.wrap_pending = false;
    }

    fn save_cursor(&mut self) {
        let saved = Saved {
            cur: self.screen().cur,
            origin: self.modes.origin,
            charsets: self.charsets,
            gl: self.gl,
        };
        self.scr().saved = saved;
    }

    fn restore_cursor(&mut self) {
        let sv = self.screen().saved;
        self.modes.origin = sv.origin;
        self.charsets = sv.charsets;
        self.gl = sv.gl;
        let (rows, cols) = (self.rows, self.cols);
        let c = &mut self.scr().cur;
        *c = sv.cur;
        c.row = c.row.min(rows - 1);
        c.col = c.col.min(cols - 1);
    }

    fn enter_alt(&mut self, save: bool, clear: bool) {
        if self.alt_on {
            return;
        }
        if save {
            self.save_cursor();
        }
        let cur = self.primary.cur;
        self.alt_on = true;
        self.alt.cur = cur;
        if clear {
            let blank = Row::new(self.cols, cur.pen.bg);
            for r in &mut self.alt.rows {
                *r = blank.clone();
            }
        }
        self.display_offset = 0;
    }

    fn leave_alt(&mut self, restore: bool, clear: bool) {
        if !self.alt_on {
            return;
        }
        if clear {
            for r in &mut self.alt.rows {
                *r = Row::new(self.cols, Color::Default);
            }
        }
        self.alt_on = false;
        if restore {
            self.restore_cursor();
        }
    }

    fn reset(&mut self) {
        let (cols, rows) = (self.cols, self.rows);
        let palette = Palette::with(
            self.palette.defaults.0,
            self.palette.defaults.1,
            self.palette.defaults.2,
            self.palette.defaults.3,
        );
        let limit = self.scrollback_limit;
        let cell_px = self.cell_px;
        let mut fresh = Term::new(cols, rows).core;
        fresh.palette = palette;
        fresh.scrollback_limit = limit;
        fresh.cell_px = cell_px;
        fresh.out = std::mem::take(&mut self.out);
        fresh.events = std::mem::take(&mut self.events);
        fresh.unhandled = std::mem::take(&mut self.unhandled);
        fresh.generation = self.generation;
        *self = fresh;
    }

    fn soft_reset(&mut self) {
        let old = std::mem::take(&mut self.modes);
        self.modes.mouse = old.mouse;
        self.modes.mouse_enc = old.mouse_enc;
        self.modes.bracketed_paste = old.bracketed_paste;
        self.charsets = [Charset::Ascii; 4];
        self.gl = 0;
        let rows = self.rows;
        let s = self.scr();
        s.top = 0;
        s.bot = rows - 1;
        s.cur.pen = Pen::default();
        s.cur.wrap_pending = false;
        s.saved = Saved::default();
    }

    fn note(&mut self, what: String) {
        *self.unhandled.entry(what).or_insert(0) += 1;
    }
}

// ---------------------------------------------------------------- printing
impl Core {
    fn print_char(&mut self, c: char) {
        let c = if self.charsets[self.gl] == Charset::DecSpecial {
            dec_special(c)
        } else {
            c
        };
        let w = c.width().unwrap_or(1);
        if w == 0 || self.continues_zwj() {
            self.combine(c);
            return;
        }
        let cols = self.cols;
        let w = if cols < 2 { 1 } else { w };
        if self.screen().cur.wrap_pending && self.modes.autowrap {
            let row = self.screen().cur.row;
            self.scr().rows[row].wrapped = true;
            self.index();
            self.scr().cur.col = 0;
        }
        self.scr().cur.wrap_pending = false;
        if w == 2 && self.screen().cur.col == cols - 1 {
            if self.modes.autowrap {
                let row = self.screen().cur.row;
                self.erase_cells(row, cols - 1, cols);
                let r = &mut self.scr().rows[row];
                r.cells[cols - 1].flags |= flags::LEAD;
                r.wrapped = true;
                self.index();
                self.scr().cur.col = 0;
            } else {
                self.scr().cur.col = cols - 2;
            }
        }
        if self.modes.insert {
            self.insert_blanks(w);
        }
        let (row, col) = (self.screen().cur.row, self.screen().cur.col);
        self.erase_cells(row, col, col + w);
        let pen = self.screen().cur.pen;
        let r = &mut self.scr().rows[row];
        let base = pen.flags & flags::STYLE;
        r.cells[col] = Cell {
            c,
            fg: pen.fg,
            bg: pen.bg,
            flags: base | if w == 2 { flags::WIDE } else { 0 },
        };
        if w == 2 {
            r.cells[col + 1] = Cell {
                c: ' ',
                fg: pen.fg,
                bg: pen.bg,
                flags: base | flags::SPACER,
            };
        }
        if pen.ul_color.is_some() || pen.link != 0 {
            let e = r.extra_mut(col);
            e.ul_color = pen.ul_color;
            e.link = pen.link;
            if w == 2 {
                let e = r.extra_mut(col + 1);
                e.ul_color = pen.ul_color;
                e.link = pen.link;
            }
        }
        let c2 = &mut self.scr().cur;
        if col + w >= cols {
            c2.col = cols - 1;
            c2.wrap_pending = true;
        } else {
            c2.col = col + w;
        }
        self.last_char = Some(c);
    }

    /// Where the previous character sits, for combining marks.
    fn prev_cell(&self) -> Option<(usize, usize)> {
        let cur = self.screen().cur;
        let mut col = if cur.wrap_pending {
            cur.col
        } else {
            cur.col.checked_sub(1)?
        };
        if self.screen().rows[cur.row].cells[col].is_spacer() {
            col = col.checked_sub(1)?;
        }
        Some((cur.row, col))
    }

    fn continues_zwj(&self) -> bool {
        self.prev_cell()
            .and_then(|(r, c)| {
                self.screen().rows[r]
                    .extra(c)
                    .and_then(|e| e.text.as_deref())
                    .map(|t| t.ends_with('\u{200D}'))
            })
            .unwrap_or(false)
    }

    fn combine(&mut self, c: char) {
        let Some((row, col)) = self.prev_cell() else {
            return;
        };
        let r = &mut self.scr().rows[row];
        let e = r.extra_mut(col);
        let mut s = e.text.take().map(String::from).unwrap_or_default();
        if s.chars().count() < 16 {
            s.push(c);
        }
        e.text = Some(s.into_boxed_str());
    }
}

// ---------------------------------------------------------------- SGR
fn ext_color<'a>(g: &[u16], rest: &mut impl Iterator<Item = &'a [u16]>) -> Option<Color> {
    let pick = |v: &[u16]| -> Option<Color> {
        match *v.first()? {
            5 => Some(Color::Idx(*v.get(1)? as u8)),
            2 => {
                let rgb = if v.len() >= 5 {
                    &v[v.len() - 3..]
                } else {
                    return None;
                };
                Some(Color::Rgb(rgb[0] as u8, rgb[1] as u8, rgb[2] as u8))
            }
            _ => None,
        }
    };
    if g.len() > 1 {
        // colon form: 38:5:n, 38:2::r:g:b (colorspace slot), 38:2:r:g:b
        let v = &g[1..];
        if v[0] == 2 && v.len() == 4 {
            return Some(Color::Rgb(v[1] as u8, v[2] as u8, v[3] as u8));
        }
        return pick(v);
    }
    // semicolon form: 38;5;n / 38;2;r;g;b
    match rest.next()?.first()? {
        5 => Some(Color::Idx(rest.next()?[0] as u8)),
        2 => {
            let (r, g, b) = (rest.next()?[0], rest.next()?[0], rest.next()?[0]);
            Some(Color::Rgb(r as u8, g as u8, b as u8))
        }
        _ => None,
    }
}

impl Core {
    fn sgr(&mut self, ps: &Params) {
        let mut pen = self.screen().cur.pen;
        if ps.is_empty() {
            pen = Pen {
                link: pen.link,
                ..Pen::default()
            };
        }
        let mut it = ps.iter();
        while let Some(g) = it.next() {
            let f = &mut pen.flags;
            match g[0] {
                0 => {
                    pen = Pen {
                        link: pen.link,
                        ..Pen::default()
                    }
                }
                1 => *f |= flags::BOLD,
                2 => *f |= flags::DIM,
                3 => *f |= flags::ITALIC,
                4 => {
                    let style = g.get(1).copied().unwrap_or(1);
                    *f = (*f & !flags::UL_MASK) | Underline::bits(style);
                }
                5 | 6 => *f |= flags::BLINK,
                7 => *f |= flags::INVERSE,
                8 => *f |= flags::HIDDEN,
                9 => *f |= flags::STRIKE,
                21 => *f = (*f & !flags::UL_MASK) | Underline::bits(2),
                22 => *f &= !(flags::BOLD | flags::DIM),
                23 => *f &= !flags::ITALIC,
                24 => *f &= !flags::UL_MASK,
                25 => *f &= !flags::BLINK,
                27 => *f &= !flags::INVERSE,
                28 => *f &= !flags::HIDDEN,
                29 => *f &= !flags::STRIKE,
                53 => *f |= flags::OVERLINE,
                55 => *f &= !flags::OVERLINE,
                n @ 30..=37 => pen.fg = Color::Idx((n - 30) as u8),
                n @ 40..=47 => pen.bg = Color::Idx((n - 40) as u8),
                n @ 90..=97 => pen.fg = Color::Idx((n - 90 + 8) as u8),
                n @ 100..=107 => pen.bg = Color::Idx((n - 100 + 8) as u8),
                39 => pen.fg = Color::Default,
                49 => pen.bg = Color::Default,
                59 => pen.ul_color = None,
                38 => {
                    if let Some(c) = ext_color(g, &mut it) {
                        pen.fg = c
                    }
                }
                48 => {
                    if let Some(c) = ext_color(g, &mut it) {
                        pen.bg = c
                    }
                }
                58 => {
                    if let Some(c) = ext_color(g, &mut it) {
                        pen.ul_color = Some(c)
                    }
                }
                n => self.note(format!("SGR {n}")),
            }
        }
        self.scr().cur.pen = pen;
    }

    /// Current pen as SGR params, for DECRQSS.
    fn pen_sgr(&self) -> String {
        let p = self.screen().cur.pen;
        let mut v = vec!["0".to_string()];
        for (bit, code) in [
            (flags::BOLD, "1"),
            (flags::DIM, "2"),
            (flags::ITALIC, "3"),
            (flags::BLINK, "5"),
            (flags::INVERSE, "7"),
            (flags::HIDDEN, "8"),
            (flags::STRIKE, "9"),
            (flags::OVERLINE, "53"),
        ] {
            if p.flags & bit != 0 {
                v.push(code.into());
            }
        }
        match Underline::from_flags(p.flags) {
            Underline::None => {}
            Underline::Single => v.push("4".into()),
            u => v.push(format!("4:{}", u as u16)),
        }
        let col = |c: Color, base: u16, ext: u16| -> Option<String> {
            match c {
                Color::Default => None,
                Color::Idx(i) if i < 8 => Some(format!("{}", base + i as u16)),
                Color::Idx(i) if i < 16 && base != 0 => {
                    Some(format!("{}", base + 60 + i as u16 - 8))
                }
                Color::Idx(i) => Some(format!("{ext}:5:{i}")),
                Color::Rgb(r, g, b) => Some(format!("{ext}:2::{r}:{g}:{b}")),
            }
        };
        v.extend(col(p.fg, 30, 38));
        v.extend(col(p.bg, 40, 48));
        match p.ul_color {
            Some(Color::Idx(i)) => v.push(format!("58:5:{i}")),
            Some(Color::Rgb(r, g, b)) => v.push(format!("58:2::{r}:{g}:{b}")),
            _ => {}
        }
        v.join(";")
    }
}

// ---------------------------------------------------------------- modes
impl Core {
    fn dec_mode(&mut self, m: u16, on: bool) {
        match m {
            1 => self.modes.app_cursor = on,
            3 => {} // DECCOLM: we don't resize the window for apps
            5 => {
                self.modes.reverse_video = on;
                self.events.push(Event::Redraw);
            }
            6 => {
                self.modes.origin = on;
                self.goto(0, 0);
            }
            7 => self.modes.autowrap = on,
            12 => self.modes.cursor_blink = on,
            25 => self.modes.cursor_visible = on,
            9 => self.modes.mouse = if on { MouseMode::X10 } else { MouseMode::Off },
            1000 => self.modes.mouse = if on { MouseMode::Click } else { MouseMode::Off },
            1002 => self.modes.mouse = if on { MouseMode::Drag } else { MouseMode::Off },
            1003 => {
                self.modes.mouse = if on {
                    MouseMode::Motion
                } else {
                    MouseMode::Off
                }
            }
            1004 => self.modes.focus_events = on,
            1005 | 1006 | 1015 | 1016 => {
                let e = match m {
                    1005 => MouseEncoding::Utf8,
                    1006 => MouseEncoding::Sgr,
                    1015 => MouseEncoding::Urxvt,
                    _ => MouseEncoding::SgrPixels,
                };
                if on {
                    self.modes.mouse_enc = e;
                } else if self.modes.mouse_enc == e {
                    self.modes.mouse_enc = MouseEncoding::Default;
                }
            }
            1007 => self.modes.alt_scroll = on,
            47 => {
                if on {
                    self.enter_alt(false, false)
                } else {
                    self.leave_alt(false, false)
                }
            }
            1047 => {
                if on {
                    self.enter_alt(false, false)
                } else {
                    self.leave_alt(false, true)
                }
            }
            1048 => {
                if on {
                    self.save_cursor()
                } else {
                    self.restore_cursor()
                }
            }
            1049 => {
                if on {
                    self.enter_alt(true, true)
                } else {
                    self.leave_alt(true, false)
                }
            }
            2004 => self.modes.bracketed_paste = on,
            2026 => self.modes.sync = on,
            2031 => self.modes.color_scheme_reports = on,
            2048 => {
                self.modes.in_band_resize = on;
                if on {
                    let (r, c, (pw, ph)) = (self.rows, self.cols, self.cell_px);
                    self.reply(format!(
                        "\x1b[48;{r};{c};{};{}t",
                        r * ph as usize,
                        c * pw as usize
                    ));
                }
            }
            1036 | 1039 | 1034 | 45 | 4 | 8 => {} // meta/backarrow/reverse-wrap: input-side defaults are fine
            _ => self.note(format!("DECSET {m}")),
        }
    }

    /// DECRQM answer: 1 set, 2 reset, 0 unknown.
    fn dec_mode_state(&self, m: u16) -> u8 {
        let b = |v: bool| if v { 1 } else { 2 };
        let md = &self.modes;
        match m {
            1 => b(md.app_cursor),
            5 => b(md.reverse_video),
            6 => b(md.origin),
            7 => b(md.autowrap),
            12 => b(md.cursor_blink),
            25 => b(md.cursor_visible),
            9 => b(md.mouse == MouseMode::X10),
            1000 => b(md.mouse == MouseMode::Click),
            1002 => b(md.mouse == MouseMode::Drag),
            1003 => b(md.mouse == MouseMode::Motion),
            1004 => b(md.focus_events),
            1005 => b(md.mouse_enc == MouseEncoding::Utf8),
            1006 => b(md.mouse_enc == MouseEncoding::Sgr),
            1015 => b(md.mouse_enc == MouseEncoding::Urxvt),
            1016 => b(md.mouse_enc == MouseEncoding::SgrPixels),
            1007 => b(md.alt_scroll),
            47 | 1047 | 1049 => b(self.alt_on),
            2004 => b(md.bracketed_paste),
            2026 => b(md.sync),
            2031 => b(md.color_scheme_reports),
            2048 => b(md.in_band_resize),
            _ => 0,
        }
    }
}

// ---------------------------------------------------------------- OSC helpers
fn parse_color(spec: &[u8]) -> Option<Rgb> {
    let s = std::str::from_utf8(spec).ok()?;
    let scale = |h: &str| -> Option<u8> {
        if h.is_empty() || h.len() > 4 {
            return None;
        }
        let v = u32::from_str_radix(h, 16).ok()?;
        let max = (1u32 << (4 * h.len())) - 1;
        Some((v * 255 / max) as u8)
    };
    if let Some(rest) = s.strip_prefix("rgb:") {
        let mut it = rest.split('/');
        let (r, g, b) = (scale(it.next()?)?, scale(it.next()?)?, scale(it.next()?)?);
        return it.next().is_none().then_some(Rgb(r, g, b));
    }
    if let Some(hex) = s.strip_prefix('#') {
        let n = hex.len() / 3;
        if hex.len() % 3 != 0 || n == 0 || n > 4 {
            return None;
        }
        // #rgb means r0g0b0 (high nibbles), not a 0..f scale
        let ch = |i: usize| -> Option<u8> {
            let v = u32::from_str_radix(&hex[i * n..(i + 1) * n], 16).ok()?;
            Some(match n {
                1 => (v << 4) as u8,
                2 => v as u8,
                3 => (v >> 4) as u8,
                _ => (v >> 8) as u8,
            })
        };
        return Some(Rgb(ch(0)?, ch(1)?, ch(2)?));
    }
    None
}

fn color_reply(c: Rgb) -> String {
    format!(
        "rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}",
        c.0, c.1, c.2
    )
}

pub(crate) fn base64_decode(s: &[u8]) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in s {
        if c == b'=' {
            break;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn clean_text(b: &[u8]) -> String {
    let s: String = String::from_utf8_lossy(b)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    s.chars().take(MAX_TITLE).collect()
}

fn hex_decode(s: &[u8]) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok())
        .collect()
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

impl Core {
    fn osc_color(&mut self, which: u16, spec: &[u8], bell: bool) {
        let st = if bell { "\x07" } else { "\x1b\\" };
        let slot = match which {
            10 => &mut self.palette.fg,
            11 => &mut self.palette.bg,
            12 => &mut self.palette.cursor,
            _ => return,
        };
        if spec == b"?" {
            let r = color_reply(*slot);
            self.reply(format!("\x1b]{which};{r}{st}"));
        } else if let Some(c) = parse_color(spec) {
            *slot = c;
            self.events.push(Event::Redraw);
        }
    }

    fn hyperlink(&mut self, params: &[&[u8]]) {
        let uri = params
            .get(2..)
            .map(|p| {
                p.iter()
                    .map(|x| String::from_utf8_lossy(x))
                    .collect::<Vec<_>>()
                    .join(";")
            })
            .unwrap_or_default();
        if uri.is_empty() {
            self.scr().cur.pen.link = 0;
            return;
        }
        let id = params
            .get(1)
            .map(|p| {
                String::from_utf8_lossy(p)
                    .split(':')
                    .find_map(|kv| kv.strip_prefix("id=").map(String::from))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let key = (id, uri.clone());
        let n = match self.link_ids.get(&key) {
            Some(&n) => n,
            None => {
                self.links.push(uri);
                let n = self.links.len() as u32;
                // anonymous links get fresh ids each time; only named ones dedupe
                if !key.0.is_empty() {
                    self.link_ids.insert(key, n);
                }
                n
            }
        };
        self.scr().cur.pen.link = n;
    }
}

// ---------------------------------------------------------------- Perform
impl Perform for Core {
    fn print(&mut self, c: char) {
        self.print_char(c);
    }

    fn execute(&mut self, b: u8) {
        match b {
            0x07 => self.events.push(Event::Bell),
            0x08 => {
                let c = &mut self.scr().cur;
                if c.wrap_pending {
                    c.wrap_pending = false;
                } else {
                    c.col = c.col.saturating_sub(1);
                }
            }
            0x09 => {
                let cols = self.cols;
                let col = self.screen().cur.col;
                let next = (col + 1..cols).find(|&i| self.tabs[i]).unwrap_or(cols - 1);
                self.scr().cur.col = next;
            }
            0x0A..=0x0C => self.linefeed(),
            0x0D => {
                let c = &mut self.scr().cur;
                c.col = 0;
                c.wrap_pending = false;
            }
            0x0E => self.gl = 1,
            0x0F => self.gl = 0,
            _ => {}
        }
    }

    fn esc(&mut self, inter: &[u8], ignore: bool, b: u8) {
        if ignore {
            return;
        }
        match (inter, b) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'D') => self.index(),
            ([], b'E') => {
                self.index();
                self.scr().cur.col = 0;
            }
            ([], b'M') => self.reverse_index(),
            ([], b'H') => {
                let col = self.screen().cur.col;
                self.tabs[col] = true;
            }
            ([], b'c') => self.reset(),
            ([], b'=') => self.modes.app_keypad = true,
            ([], b'>') => self.modes.app_keypad = false,
            ([], b'\\') => {} // ST after a string
            ([i @ (b'(' | b')' | b'*' | b'+')], set) => {
                let slot = (*i - b'(') as usize;
                self.charsets[slot] = if set == b'0' {
                    Charset::DecSpecial
                } else {
                    Charset::Ascii
                };
            }
            ([b'#'], b'8') => {
                // DECALN: fill with E
                let cols = self.cols;
                let s = self.scr();
                for r in &mut s.rows {
                    *r = Row::new(cols, Color::Default);
                    r.cells.fill(Cell {
                        c: 'E',
                        ..Cell::default()
                    });
                }
                s.top = 0;
                s.bot = s.rows.len() - 1;
                self.goto(0, 0);
            }
            ([b'%'], _) | ([b' '], _) => {} // charset/announcer selection: UTF-8 always
            _ => self.note(format!(
                "ESC {}{}",
                String::from_utf8_lossy(inter),
                b as char
            )),
        }
    }

    fn csi(&mut self, ps: &Params, inter: &[u8], ignore: bool, action: u8) {
        if ignore {
            return;
        }
        let p = |i: usize| ps.get(i, 1) as usize;
        match (inter, action) {
            ([], b'@') => self.insert_blanks(p(0)),
            ([], b'A') => {
                let (row, top) = (self.screen().cur.row, self.screen().top);
                let min = if row >= top { top } else { 0 };
                let c = &mut self.scr().cur;
                c.row = row.saturating_sub(p(0)).max(min);
                c.wrap_pending = false;
            }
            ([], b'B' | b'e') => {
                let (row, bot, rows) = (self.screen().cur.row, self.screen().bot, self.rows);
                let max = if row <= bot { bot } else { rows - 1 };
                let c = &mut self.scr().cur;
                c.row = (row + p(0)).min(max);
                c.wrap_pending = false;
            }
            ([], b'C' | b'a') => {
                let cols = self.cols;
                let c = &mut self.scr().cur;
                c.col = (c.col + p(0)).min(cols - 1);
                c.wrap_pending = false;
            }
            ([], b'D') => {
                let c = &mut self.scr().cur;
                c.col = c.col.saturating_sub(p(0));
                c.wrap_pending = false;
            }
            ([], b'E') => {
                self.csi(ps, &[], false, b'B');
                self.scr().cur.col = 0;
            }
            ([], b'F') => {
                self.csi(ps, &[], false, b'A');
                self.scr().cur.col = 0;
            }
            ([], b'G' | b'`') => {
                let row = self.screen().cur.row
                    - if self.modes.origin {
                        self.screen().top
                    } else {
                        0
                    };
                self.goto(row, p(0) - 1);
            }
            ([], b'H' | b'f') => self.goto(p(0) - 1, p(1) - 1),
            ([], b'I') => {
                for _ in 0..p(0) {
                    self.execute(0x09);
                }
            }
            ([], b'J') => self.erase_display(ps.raw(0).unwrap_or(0)),
            ([b'?'], b'J') => self.erase_display(ps.raw(0).unwrap_or(0)), // DECSED: no protected cells
            ([], b'K') | ([b'?'], b'K') => self.erase_line(ps.raw(0).unwrap_or(0)),
            ([], b'L') => self.insert_lines(p(0)),
            ([], b'M') => self.delete_lines(p(0)),
            ([], b'P') => self.delete_chars(p(0)),
            ([], b'S') => self.scroll_up(p(0), false),
            ([], b'T') if ps.groups() <= 1 => self.scroll_down(p(0)),
            ([], b'X') => {
                let (row, col) = (self.screen().cur.row, self.screen().cur.col);
                self.erase_cells(row, col, col + p(0));
                self.scr().cur.wrap_pending = false;
            }
            ([], b'Z') => {
                let col = self.screen().cur.col;
                let mut c = col;
                for _ in 0..p(0) {
                    c = (0..c).rev().find(|&i| self.tabs[i]).unwrap_or(0);
                }
                self.scr().cur.col = c;
            }
            ([], b'b') => {
                if let Some(c) = self.last_char {
                    for _ in 0..p(0).min(65535) {
                        self.print_char(c);
                    }
                }
            }
            ([], b'c') if ps.raw(0).unwrap_or(0) == 0 => self.reply("\x1b[?62;22;52c"),
            ([b'>'], b'c') if ps.raw(0).unwrap_or(0) == 0 => self.reply("\x1b[>1;10;0c"),
            ([b'='], b'c') => self.reply("\x1bP!|00000000\x1b\\"),
            ([], b'd') => {
                let col = self.screen().cur.col;
                self.goto(p(0) - 1, col);
            }
            ([], b'g') => match ps.raw(0).unwrap_or(0) {
                0 => {
                    let col = self.screen().cur.col;
                    self.tabs[col] = false;
                }
                3 => self.tabs.fill(false),
                _ => {}
            },
            ([], b'h' | b'l') => {
                for g in ps.iter() {
                    match g[0] {
                        4 => self.modes.insert = action == b'h',
                        20 => self.modes.newline = action == b'h',
                        m => self.note(format!("SM {m}")),
                    }
                }
            }
            ([b'?'], b'h' | b'l') => {
                for g in ps.iter() {
                    self.dec_mode(g[0], action == b'h');
                }
            }
            ([], b'm') => self.sgr(ps),
            ([b'>'], b'm') => {
                // XTMODKEYS: only modifyOtherKeys (4) matters
                if ps.raw(0) == Some(4) {
                    self.modes.modify_other_keys = ps.raw(1).unwrap_or(0) as u8;
                } else if ps.is_empty() {
                    self.modes.modify_other_keys = 0;
                }
            }
            ([], b'n') => match ps.raw(0).unwrap_or(0) {
                5 => self.reply("\x1b[0n"),
                6 => {
                    let (c, top) = (
                        self.screen().cur,
                        if self.modes.origin {
                            self.screen().top
                        } else {
                            0
                        },
                    );
                    self.reply(format!("\x1b[{};{}R", c.row - top + 1, c.col + 1));
                }
                _ => {}
            },
            ([b'?'], b'n') => match ps.raw(0).unwrap_or(0) {
                6 => {
                    let (c, top) = (
                        self.screen().cur,
                        if self.modes.origin {
                            self.screen().top
                        } else {
                            0
                        },
                    );
                    self.reply(format!("\x1b[?{};{}R", c.row - top + 1, c.col + 1));
                }
                996 => {
                    let d = if self.palette.is_dark() { 1 } else { 2 };
                    self.reply(format!("\x1b[?997;{d}n"));
                }
                _ => {}
            },
            ([b'!'], b'p') => self.soft_reset(),
            ([b'?', b'$'], b'p') => {
                let m = ps.raw(0).unwrap_or(0);
                let st = self.dec_mode_state(m);
                self.reply(format!("\x1b[?{m};{st}$y"));
            }
            ([b'$'], b'p') => {
                let m = ps.raw(0).unwrap_or(0);
                let st = match m {
                    4 => 2 - self.modes.insert as u8,
                    20 => 2 - self.modes.newline as u8,
                    _ => 0,
                };
                self.reply(format!("\x1b[{m};{st}$y"));
            }
            ([b'>'], b'q') if ps.raw(0).unwrap_or(0) == 0 => self.reply(concat!(
                "\x1bP>|claudeterm ",
                env!("CARGO_PKG_VERSION"),
                "\x1b\\"
            )),
            ([b' '], b'q') => self.cursor_style = ps.raw(0).unwrap_or(0).min(6) as u8,
            ([], b'r') => {
                let rows = self.rows;
                let top = p(0) - 1;
                let bot = (ps.get(1, rows as u16) as usize).min(rows) - 1;
                if top < bot {
                    let s = self.scr();
                    s.top = top;
                    s.bot = bot;
                    self.goto(0, 0);
                }
            }
            ([], b's') => self.save_cursor(),
            ([], b'u') => self.restore_cursor(),
            ([], b't') => {
                let (pw, ph) = (self.cell_px.0 as usize, self.cell_px.1 as usize);
                match ps.raw(0).unwrap_or(0) {
                    14 => self.reply(format!("\x1b[4;{};{}t", self.rows * ph, self.cols * pw)),
                    16 => self.reply(format!("\x1b[6;{ph};{pw}t")),
                    18 => self.reply(format!("\x1b[8;{};{}t", self.rows, self.cols)),
                    22 => {
                        let t = self.title.clone();
                        if self.title_stack.len() < 16 {
                            self.title_stack.push(t);
                        }
                    }
                    23 => {
                        if let Some(t) = self.title_stack.pop() {
                            self.title = t.clone();
                            self.events.push(Event::Title(t));
                        }
                    }
                    _ => {} // window manipulation from apps: refused
                }
            }
            // kitty keyboard protocol
            ([b'?'], b'u') => {
                let f = self.kitty_flags();
                self.reply(format!("\x1b[?{f}u"));
            }
            ([b'>'], b'u') => {
                let f = ps.raw(0).unwrap_or(0) as u8 & 0x1F;
                let s = self.scr();
                if s.kitty.len() == KITTY_STACK {
                    s.kitty.remove(0);
                }
                s.kitty.push(f);
            }
            ([b'<'], b'u') => {
                let n = p(0);
                let s = self.scr();
                let keep = s.kitty.len().saturating_sub(n);
                s.kitty.truncate(keep);
            }
            ([b'='], b'u') => {
                let f = ps.raw(0).unwrap_or(0) as u8 & 0x1F;
                let mode = ps.get(1, 1);
                let s = self.scr();
                if s.kitty.is_empty() {
                    s.kitty.push(0);
                }
                let top = s.kitty.last_mut().unwrap();
                *top = match mode {
                    2 => *top | f,
                    3 => *top & !f,
                    _ => f,
                };
            }
            // kitty multiple-cursors query (nvim multicursor): unsupported = stay silent
            ([b'>', b' '], b'q') => {}
            _ => {
                let first = ps.raw(0).map(|v| format!(" ({v}…)")).unwrap_or_default();
                self.note(format!(
                    "CSI {}{}{first}",
                    String::from_utf8_lossy(inter),
                    action as char
                ))
            }
        }
    }

    fn osc(&mut self, params: &[&[u8]], bell: bool) {
        let Some(cmd) = params
            .first()
            .and_then(|c| std::str::from_utf8(c).ok())
            .and_then(|c| c.parse::<u16>().ok())
        else {
            return;
        };
        let arg = |i: usize| params.get(i).copied().unwrap_or(b"");
        let st = if bell { "\x07" } else { "\x1b\\" };
        match cmd {
            0 | 2 => {
                let rest = params[1..].join(&b';');
                self.title = clean_text(&rest);
                self.events.push(Event::Title(self.title.clone()));
            }
            1 => {}
            4 => {
                let mut i = 1;
                while i + 1 < params.len() {
                    let idx = std::str::from_utf8(params[i])
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok());
                    if let Some(idx) = idx.filter(|&n| n < 256) {
                        if params[i + 1] == b"?" {
                            let r = color_reply(self.palette.colors[idx]);
                            self.reply(format!("\x1b]4;{idx};{r}{st}"));
                        } else if let Some(c) = parse_color(params[i + 1]) {
                            self.palette.colors[idx] = c;
                            self.events.push(Event::Redraw);
                        }
                    }
                    i += 2;
                }
            }
            104 => {
                if params.len() <= 1 || arg(1).is_empty() {
                    self.palette.colors = self.palette.defaults.0;
                } else {
                    for p in &params[1..] {
                        if let Some(i) = std::str::from_utf8(p)
                            .ok()
                            .and_then(|s| s.parse::<usize>().ok())
                            .filter(|&n| n < 256)
                        {
                            self.palette.colors[i] = self.palette.defaults.0[i];
                        }
                    }
                }
                self.events.push(Event::Redraw);
            }
            10..=12 => {
                // "10;?;?" walks 10, 11, ...
                for (k, spec) in params[1..].iter().enumerate() {
                    self.osc_color(cmd + k as u16, spec, bell);
                }
            }
            110 => self.palette.fg = self.palette.defaults.1,
            111 => self.palette.bg = self.palette.defaults.2,
            112 => self.palette.cursor = self.palette.defaults.3,
            7 => {
                let s = String::from_utf8_lossy(&params[1..].join(&b';')).into_owned();
                let path = s
                    .strip_prefix("file://")
                    .map(|r| r.find('/').map_or(r, |i| &r[i..]))
                    .unwrap_or(&s);
                let p = percent_decode(path);
                self.cwd = Some(p.clone());
                self.events.push(Event::Cwd(p));
            }
            8 => self.hyperlink(params),
            9 => {
                // iTerm2 notification; ConEmu's "9;4;..." progress codes are numeric
                let body = clean_text(&params[1..].join(&b';'));
                let progress = !arg(1).is_empty() && arg(1).iter().all(|b| b.is_ascii_digit());
                if !progress && !body.is_empty() {
                    self.events.push(Event::Notify {
                        title: String::new(),
                        body,
                    });
                }
            }
            777 if arg(1) == b"notify" => self.events.push(Event::Notify {
                title: clean_text(arg(2)),
                body: clean_text(&params.get(3..).unwrap_or(&[]).join(&b';')),
            }),
            52 => {
                let targets = String::from_utf8_lossy(arg(1)).into_owned();
                let targets = if targets.is_empty() {
                    "c".to_string()
                } else {
                    targets
                };
                if arg(2) == b"?" {
                    self.events.push(Event::ClipboardRead { targets });
                } else if let Some(data) = base64_decode(arg(2)) {
                    self.events.push(Event::ClipboardWrite { targets, data });
                }
            }
            133 => match arg(1).first() {
                Some(b'A') => {
                    let row = self.screen().cur.row;
                    self.scr().rows[row].prompt = true;
                }
                Some(b'D') => {
                    let code = std::str::from_utf8(arg(2))
                        .ok()
                        .and_then(|s| s.parse().ok());
                    self.events.push(Event::CommandDone(code));
                }
                _ => {}
            },
            n => self.note(format!("OSC {n}")),
        }
    }

    fn dcs_hook(&mut self, _ps: &Params, inter: &[u8], ignore: bool, action: u8) {
        self.dcs = match (ignore, inter, action) {
            (false, [b'$'], b'q') => Some(Dcs::Decrqss(Vec::new())),
            (false, [b'+'], b'q') => Some(Dcs::Xtgettcap(Vec::new())),
            _ => {
                self.note(format!(
                    "DCS {}{}",
                    String::from_utf8_lossy(inter),
                    action as char
                ));
                None
            }
        };
    }

    fn dcs_put(&mut self, b: u8) {
        match &mut self.dcs {
            Some(Dcs::Decrqss(v) | Dcs::Xtgettcap(v)) if v.len() < 1024 => v.push(b),
            _ => {}
        }
    }

    fn dcs_unhook(&mut self) {
        match self.dcs.take() {
            Some(Dcs::Decrqss(q)) => {
                let r = match q.as_slice() {
                    b"m" => Some(format!("{}m", self.pen_sgr())),
                    b"r" => Some(format!(
                        "{};{}r",
                        self.screen().top + 1,
                        self.screen().bot + 1
                    )),
                    b" q" => Some(format!("{} q", self.cursor_style)),
                    _ => None,
                };
                match r {
                    Some(r) => self.reply(format!("\x1bP1$r{r}\x1b\\")),
                    None => self.reply("\x1bP0$r\x1b\\"),
                }
            }
            Some(Dcs::Xtgettcap(q)) => {
                for name in q.split(|&b| b == b';') {
                    let Some(n) = hex_decode(name) else { continue };
                    let val: Option<&str> = match n.as_slice() {
                        b"TN" | b"name" => Some("xterm-256color"),
                        b"Co" | b"colors" => Some("256"),
                        b"RGB" => Some("8/8/8"),
                        _ => None,
                    };
                    match val {
                        Some(v) => self.reply(format!(
                            "\x1bP1+r{}={}\x1b\\",
                            hex_encode(&n),
                            hex_encode(v.as_bytes())
                        )),
                        None => self.reply(format!("\x1bP0+r{}\x1b\\", hex_encode(&n))),
                    }
                }
            }
            None => {}
        }
    }

    fn apc(&mut self, data: &[u8]) {
        // kitty graphics (APC G ...) is parsed once there's a renderer to show images
        let k = data
            .first()
            .map_or(String::new(), |b| (*b as char).to_string());
        self.note(format!("APC {k}"));
    }
}
