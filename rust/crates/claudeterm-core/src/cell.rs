//! Cells and rows. A cell is 16 bytes; rare data (combining marks, underline color,
//! hyperlink) lives in a small per-row side list so the common case stays compact.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum Color {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

pub mod flags {
    pub const BOLD: u16 = 1;
    pub const DIM: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const BLINK: u16 = 1 << 3;
    pub const INVERSE: u16 = 1 << 4;
    pub const HIDDEN: u16 = 1 << 5;
    pub const STRIKE: u16 = 1 << 6;
    pub const OVERLINE: u16 = 1 << 7;
    /// Left half of a double-width character.
    pub const WIDE: u16 = 1 << 8;
    /// Right half of a double-width character (draw nothing).
    pub const SPACER: u16 = 1 << 9;
    /// Padding at the end of a row because the next wide char didn't fit (dropped on reflow).
    pub const LEAD: u16 = 1 << 10;
    /// Underline style lives in bits 12..15: see `Underline`.
    pub const UL_SHIFT: u16 = 12;
    pub const UL_MASK: u16 = 0x7 << UL_SHIFT;
    /// Flags SGR controls (as opposed to layout flags).
    pub const STYLE: u16 =
        BOLD | DIM | ITALIC | BLINK | INVERSE | HIDDEN | STRIKE | OVERLINE | UL_MASK;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Underline {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl Underline {
    pub fn from_flags(f: u16) -> Self {
        match (f & flags::UL_MASK) >> flags::UL_SHIFT {
            0 => Underline::None,
            1 => Underline::Single,
            2 => Underline::Double,
            3 => Underline::Curly,
            4 => Underline::Dotted,
            _ => Underline::Dashed,
        }
    }
    pub fn bits(n: u16) -> u16 {
        (n.min(5) << flags::UL_SHIFT) & flags::UL_MASK
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub c: char,
    pub fg: Color,
    pub bg: Color,
    pub flags: u16,
}

impl Default for Cell {
    fn default() -> Self {
        Cell::blank(Color::Default)
    }
}

impl Cell {
    pub const fn blank(bg: Color) -> Self {
        Cell {
            c: ' ',
            fg: Color::Default,
            bg,
            flags: 0,
        }
    }
    pub fn is_wide(&self) -> bool {
        self.flags & flags::WIDE != 0
    }
    pub fn is_spacer(&self) -> bool {
        self.flags & flags::SPACER != 0
    }
    /// Plain default blank: safe to trim.
    pub fn is_empty(&self) -> bool {
        self.c == ' ' && self.bg == Color::Default && self.flags & !flags::LEAD == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extra {
    /// Combining marks / ZWJ continuation appended to the cell's base char.
    pub text: Option<Box<str>>,
    pub ul_color: Option<Color>,
    /// Hyperlink id (0 = none), see `Term::link`.
    pub link: u32,
}

impl Extra {
    fn is_empty(&self) -> bool {
        self.text.is_none() && self.ul_color.is_none() && self.link == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// The line continues on the next row (soft wrap).
    pub wrapped: bool,
    /// Shell integration (OSC 133;A): a prompt starts on this row.
    pub prompt: bool,
    extras: Vec<(u16, Extra)>,
}

impl Row {
    pub fn new(cols: usize, bg: Color) -> Self {
        Row {
            cells: vec![Cell::blank(bg); cols],
            ..Default::default()
        }
    }
    pub fn extra(&self, col: usize) -> Option<&Extra> {
        if self.extras.is_empty() {
            return None;
        }
        self.extras
            .iter()
            .find(|(c, _)| *c as usize == col)
            .map(|(_, e)| e)
    }
    pub fn extra_mut(&mut self, col: usize) -> &mut Extra {
        let i = match self.extras.iter().position(|(c, _)| *c as usize == col) {
            Some(i) => i,
            None => {
                self.extras.push((col as u16, Extra::default()));
                self.extras.len() - 1
            }
        };
        &mut self.extras[i].1
    }
    pub fn has_extras(&self) -> bool {
        !self.extras.is_empty()
    }
    pub fn extras(&self) -> impl Iterator<Item = (usize, &Extra)> {
        self.extras.iter().map(|(c, e)| (*c as usize, e))
    }
    pub(crate) fn take_extras(&mut self) -> Vec<(u16, Extra)> {
        std::mem::take(&mut self.extras)
    }
    /// Drop extras in [a, b).
    pub fn clear_extras(&mut self, a: usize, b: usize) {
        if !self.extras.is_empty() {
            self.extras
                .retain(|(c, e)| !((a..b).contains(&(*c as usize))) && !e.is_empty());
        }
    }
    /// Shift extras at col >= `from` by `delta`, dropping any that leave [0, cols).
    pub(crate) fn shift_extras(&mut self, from: usize, delta: isize, cols: usize) {
        if self.extras.is_empty() {
            return;
        }
        self.extras.retain_mut(|(c, _)| {
            if (*c as usize) < from {
                return true;
            }
            let n = *c as isize + delta;
            if n < from as isize && delta < 0 || n < 0 || n as usize >= cols {
                return false;
            }
            *c = n as u16;
            true
        });
    }

    /// The text of one cell, base char plus any combining marks.
    pub fn grapheme(&self, col: usize) -> String {
        let mut s = String::new();
        if let Some(cell) = self.cells.get(col) {
            s.push(cell.c);
            if let Some(t) = self.extra(col).and_then(|e| e.text.as_deref()) {
                s.push_str(t);
            }
        }
        s
    }

    /// Row text with wide-char spacers skipped and trailing blanks trimmed.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for (i, c) in self.cells.iter().enumerate() {
            if c.is_spacer() || c.flags & flags::LEAD != 0 {
                continue;
            }
            s.push(c.c);
            if let Some(t) = self.extra(i).and_then(|e| e.text.as_deref()) {
                s.push_str(t);
            }
        }
        s.truncate(s.trim_end_matches(' ').len());
        s
    }

    /// Cells after the last non-empty one (for compact scrollback storage).
    pub fn used_len(&self) -> usize {
        let last_extra = self
            .extras
            .iter()
            .map(|(c, _)| *c as usize + 1)
            .max()
            .unwrap_or(0);
        let last = self
            .cells
            .iter()
            .rposition(|c| !c.is_empty())
            .map_or(0, |i| i + 1);
        last.max(last_extra)
    }
    pub fn is_blank(&self) -> bool {
        self.used_len() == 0
    }
}
