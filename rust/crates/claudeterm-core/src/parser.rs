//! Byte-stream parser: the DEC ANSI state machine (vt100.net/emu/dec_ansi_parser)
//! plus UTF-8, `:` sub-parameters (SGR 4:3, 38:2::r:g:b), OSC, DCS and APC strings.
//! It only classifies bytes; meaning lives in the `Perform` implementor.

pub const MAX_PARAMS: usize = 32;
const MAX_INTERMEDIATES: usize = 2;
/// OSC 52 clipboard payloads can be big; cap so a hostile stream can't eat RAM.
const MAX_STRING: usize = 8 << 20;

/// CSI/DCS parameters. Each group is one `;`-separated parameter with its `:` sub-parameters.
#[derive(Clone, Debug, Default)]
pub struct Params {
    vals: [u16; MAX_PARAMS],
    /// `sub[i]` = vals[i] continues the previous group (it followed a `:`).
    sub: [bool; MAX_PARAMS],
    len: usize,
}

impl Params {
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    fn push(&mut self, v: u16, sub: bool) -> bool {
        if self.len == MAX_PARAMS {
            return false;
        }
        self.vals[self.len] = v;
        self.sub[self.len] = sub;
        self.len += 1;
        true
    }
    fn clear(&mut self) {
        self.len = 0;
    }
    /// Groups: `CSI 38:2::1:2:3;1m` yields `[38,2,0,1,2,3]`, then `[1]`.
    pub fn iter(&self) -> impl Iterator<Item = &[u16]> {
        let mut i = 0;
        std::iter::from_fn(move || {
            if i >= self.len {
                return None;
            }
            let start = i;
            i += 1;
            while i < self.len && self.sub[i] {
                i += 1;
            }
            Some(&self.vals[start..i])
        })
    }
    /// First value of group `i`, or `default` if it's missing or 0 (the VT convention).
    pub fn get(&self, i: usize, default: u16) -> u16 {
        match self.iter().nth(i).map(|g| g[0]) {
            None | Some(0) => default,
            Some(v) => v,
        }
    }
    /// Like `get` but 0 is kept (for modes/selectors where 0 is meaningful).
    pub fn raw(&self, i: usize) -> Option<u16> {
        self.iter().nth(i).map(|g| g[0])
    }
    pub fn groups(&self) -> usize {
        self.iter().count()
    }
}

pub trait Perform {
    fn print(&mut self, c: char);
    fn execute(&mut self, byte: u8);
    /// `inter` holds a private marker (`?`, `>`, `<`, `=`) first, then intermediates (`$`, ` `, ...).
    fn csi(&mut self, params: &Params, inter: &[u8], ignore: bool, action: u8);
    fn esc(&mut self, inter: &[u8], ignore: bool, byte: u8);
    /// `params` are the `;`-split pieces; `bell` = terminated by BEL rather than ST (echo it back).
    fn osc(&mut self, params: &[&[u8]], bell: bool);
    fn dcs_hook(&mut self, _params: &Params, _inter: &[u8], _ignore: bool, _action: u8) {}
    fn dcs_put(&mut self, _byte: u8) {}
    fn dcs_unhook(&mut self) {}
    /// Application Program Command (`ESC _ ... ST`): kitty graphics rides on this.
    fn apc(&mut self, _data: &[u8]) {}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsPassthrough,
    DcsIgnore,
    Osc,
    Apc,
    /// SOS / PM: swallowed.
    Ignore,
}

#[derive(Default)]
pub struct Parser {
    state: State,
    params: Params,
    /// value being accumulated, and whether any param byte was seen
    cur: u32,
    param_started: bool,
    next_sub: bool,
    inter: [u8; MAX_INTERMEDIATES],
    inter_len: usize,
    ignore: bool,
    string: Vec<u8>,
    utf8_cp: u32,
    utf8_need: u8,
    utf8_min: u32,
}

const REPLACEMENT: char = '\u{FFFD}';

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    fn clear(&mut self) {
        self.params.clear();
        self.cur = 0;
        self.param_started = false;
        self.next_sub = false;
        self.inter_len = 0;
        self.ignore = false;
    }

    fn collect(&mut self, b: u8) {
        if self.inter_len == MAX_INTERMEDIATES {
            self.ignore = true;
        } else {
            self.inter[self.inter_len] = b;
            self.inter_len += 1;
        }
    }

    fn param(&mut self, b: u8) {
        self.param_started = true;
        match b {
            b'0'..=b'9' => self.cur = (self.cur * 10 + (b - b'0') as u32).min(u16::MAX as u32),
            _ => {
                // ';' or ':' closes the current value
                if !self.params.push(self.cur as u16, self.next_sub) {
                    self.ignore = true;
                }
                self.cur = 0;
                self.next_sub = b == b':';
            }
        }
    }

    fn finish_params(&mut self) {
        if self.param_started && !self.params.push(self.cur as u16, self.next_sub) {
            self.ignore = true;
        }
    }

    fn osc_dispatch<P: Perform>(&mut self, p: &mut P, bell: bool) {
        let mut parts: [&[u8]; 16] = [&[]; 16];
        let mut n = 0;
        for piece in self.string.split(|&b| b == b';') {
            if n == parts.len() {
                break;
            }
            parts[n] = piece;
            n += 1;
        }
        p.osc(&parts[..n], bell);
    }

    /// ESC / CAN / SUB arriving inside a string ends (or aborts) it.
    fn leave_string<P: Perform>(&mut self, p: &mut P, terminated: bool) {
        match self.state {
            State::Osc if terminated => self.osc_dispatch(p, false),
            State::Apc if terminated => p.apc(&self.string),
            State::DcsPassthrough => p.dcs_unhook(),
            _ => {}
        }
        self.string.clear();
    }

    fn flush_utf8<P: Perform>(&mut self, p: &mut P) {
        if self.utf8_need > 0 {
            self.utf8_need = 0;
            p.print(REPLACEMENT);
        }
    }

    fn utf8<P: Perform>(&mut self, p: &mut P, b: u8) {
        if self.utf8_need > 0 {
            if b & 0xC0 == 0x80 {
                self.utf8_cp = (self.utf8_cp << 6) | (b & 0x3F) as u32;
                self.utf8_need -= 1;
                if self.utf8_need == 0 {
                    let ok = self.utf8_cp >= self.utf8_min;
                    p.print(if ok {
                        char::from_u32(self.utf8_cp).unwrap_or(REPLACEMENT)
                    } else {
                        REPLACEMENT
                    });
                }
                return;
            }
            // truncated sequence: replace it, then treat this byte afresh
            self.flush_utf8(p);
        }
        let (need, cp, min) = match b {
            0xC2..=0xDF => (1, b & 0x1F, 0x80),
            0xE0..=0xEF => (2, b & 0x0F, 0x800),
            0xF0..=0xF4 => (3, b & 0x07, 0x10000),
            _ => {
                p.print(REPLACEMENT);
                return;
            }
        };
        self.utf8_need = need;
        self.utf8_cp = cp as u32;
        self.utf8_min = min;
    }

    pub fn advance<P: Perform>(&mut self, p: &mut P, bytes: &[u8]) {
        for &b in bytes {
            self.byte(p, b);
        }
    }

    fn byte<P: Perform>(&mut self, p: &mut P, b: u8) {
        use State::*;
        // "anywhere" transitions
        match b {
            0x18 | 0x1A => {
                self.flush_utf8(p);
                self.leave_string(p, false);
                p.execute(b);
                self.state = Ground;
                return;
            }
            0x1B => {
                self.flush_utf8(p);
                self.leave_string(p, true);
                self.clear();
                self.state = Escape;
                return;
            }
            _ => {}
        }
        let c0 = matches!(b, 0x00..=0x17 | 0x19 | 0x1C..=0x1F);
        match self.state {
            Ground => match b {
                0x80..=0xFF => self.utf8(p, b),
                _ if self.utf8_need > 0 => {
                    self.flush_utf8(p);
                    self.byte(p, b);
                }
                _ if c0 => p.execute(b),
                0x7F => {}
                _ => p.print(b as char),
            },
            Escape | EscapeIntermediate => match b {
                _ if c0 => p.execute(b),
                0x20..=0x2F => {
                    self.collect(b);
                    self.state = EscapeIntermediate;
                }
                0x7F..=0xFF => {}
                _ if self.state == EscapeIntermediate => {
                    p.esc(&self.inter[..self.inter_len], self.ignore, b);
                    self.state = Ground;
                }
                b'[' => self.state = CsiEntry,
                b']' => {
                    self.string.clear();
                    self.state = Osc;
                }
                b'P' => self.state = DcsEntry,
                b'_' => {
                    self.string.clear();
                    self.state = Apc;
                }
                b'X' | b'^' => self.state = Ignore,
                _ => {
                    p.esc(&[], false, b);
                    self.state = Ground;
                }
            },
            CsiEntry | CsiParam | CsiIntermediate => match b {
                _ if c0 => p.execute(b),
                0x30..=0x3B if self.state != CsiIntermediate => {
                    self.param(b);
                    self.state = CsiParam;
                }
                0x3C..=0x3F if self.state == CsiEntry => {
                    self.collect(b);
                    self.state = CsiParam;
                }
                0x30..=0x3F => self.state = CsiIgnore,
                0x20..=0x2F => {
                    self.collect(b);
                    self.state = CsiIntermediate;
                }
                0x40..=0x7E => {
                    self.finish_params();
                    p.csi(&self.params, &self.inter[..self.inter_len], self.ignore, b);
                    self.state = Ground;
                }
                _ => {}
            },
            CsiIgnore => {
                if c0 {
                    p.execute(b)
                } else if (0x40..=0x7E).contains(&b) {
                    self.state = Ground
                }
            }
            DcsEntry | DcsParam | DcsIntermediate => match b {
                0x30..=0x3B if self.state != DcsIntermediate => {
                    self.param(b);
                    self.state = DcsParam;
                }
                0x3C..=0x3F if self.state == DcsEntry => {
                    self.collect(b);
                    self.state = DcsParam;
                }
                0x30..=0x3F => self.state = DcsIgnore,
                0x20..=0x2F => {
                    self.collect(b);
                    self.state = DcsIntermediate;
                }
                0x40..=0x7E => {
                    self.finish_params();
                    p.dcs_hook(&self.params, &self.inter[..self.inter_len], self.ignore, b);
                    self.state = DcsPassthrough;
                }
                _ => {}
            },
            DcsPassthrough => {
                if b != 0x7F {
                    p.dcs_put(b)
                }
            }
            DcsIgnore | Ignore => {}
            Osc => match b {
                0x07 => {
                    self.osc_dispatch(p, true);
                    self.string.clear();
                    self.state = Ground;
                }
                _ if c0 => {}
                _ if self.string.len() < MAX_STRING => self.string.push(b),
                _ => {}
            },
            Apc => match b {
                0x07 => {
                    p.apc(&self.string);
                    self.string.clear();
                    self.state = Ground;
                }
                _ if c0 => {}
                _ if self.string.len() < MAX_STRING => self.string.push(b),
                _ => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Log(Vec<String>);
    impl Perform for Log {
        fn print(&mut self, c: char) {
            self.0.push(format!("p{c}"));
        }
        fn execute(&mut self, b: u8) {
            self.0.push(format!("x{b:02x}"));
        }
        fn csi(&mut self, ps: &Params, inter: &[u8], ignore: bool, a: u8) {
            let groups: Vec<String> = ps
                .iter()
                .map(|g| {
                    g.iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(":")
                })
                .collect();
            self.0.push(format!(
                "csi{}{}{}{}",
                String::from_utf8_lossy(inter),
                groups.join(";"),
                a as char,
                if ignore { "!" } else { "" }
            ));
        }
        fn esc(&mut self, inter: &[u8], _: bool, b: u8) {
            self.0.push(format!(
                "esc{}{}",
                String::from_utf8_lossy(inter),
                b as char
            ));
        }
        fn osc(&mut self, ps: &[&[u8]], bell: bool) {
            let s: Vec<_> = ps
                .iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect();
            self.0.push(format!(
                "osc[{}]{}",
                s.join("|"),
                if bell { "bel" } else { "st" }
            ));
        }
        fn dcs_hook(&mut self, ps: &Params, inter: &[u8], _: bool, a: u8) {
            self.0.push(format!(
                "hook{}{}{}",
                String::from_utf8_lossy(inter),
                ps.get(0, 0),
                a as char
            ));
        }
        fn dcs_put(&mut self, b: u8) {
            self.0.push(format!("put{}", b as char));
        }
        fn dcs_unhook(&mut self) {
            self.0.push("unhook".into());
        }
        fn apc(&mut self, d: &[u8]) {
            self.0.push(format!("apc{}", String::from_utf8_lossy(d)));
        }
    }
    fn run(bytes: &[u8]) -> Vec<String> {
        let mut l = Log::default();
        Parser::new().advance(&mut l, bytes);
        l.0
    }

    #[test]
    fn text_and_controls() {
        assert_eq!(run(b"a\r\n\x7fb"), ["pa", "x0d", "x0a", "pb"]);
    }

    #[test]
    fn utf8() {
        assert_eq!(run("é漢🦊".as_bytes()), ["pé", "p漢", "p🦊"]);
        // truncated sequence then ASCII, an overlong encoding, a stray continuation byte
        assert_eq!(
            run(b"\xe6\xbca\xc0\xaf\x80"),
            ["p\u{fffd}", "pa", "p\u{fffd}", "p\u{fffd}", "p\u{fffd}"]
        );
        // split across advance() calls
        let mut l = Log::default();
        let mut p = Parser::new();
        p.advance(&mut l, &"🦊".as_bytes()[..2]);
        p.advance(&mut l, &"🦊".as_bytes()[2..]);
        assert_eq!(l.0, ["p🦊"]);
    }

    #[test]
    fn csi() {
        assert_eq!(run(b"\x1b[1;35m"), ["csi1;35m"]);
        assert_eq!(run(b"\x1b[m\x1b[;5H"), ["csim", "csi0;5H"]);
        assert_eq!(
            run(b"\x1b[?1049h\x1b[>1u\x1b[2 q\x1b[?2026$p"),
            ["csi?1049h", "csi>1u", "csi 2q", "csi?$2026p"]
        );
        assert_eq!(
            run(b"\x1b[38:2::10:20:30;4:3m"),
            ["csi38:2:0:10:20:30;4:3m"]
        );
        // C0 inside CSI executes without breaking it
        assert_eq!(run(b"\x1b[1\n2H"), ["x0a", "csi12H"]);
        // private marker after params = malformed -> ignored
        assert_eq!(run(b"\x1b[1?hX"), ["pX"]);
        // CAN aborts
        assert_eq!(run(b"\x1b[12\x18H"), ["x18", "pH"]);
        let many = format!("\x1b[{}m", vec!["1"; 40].join(";"));
        assert!(run(many.as_bytes())[0].ends_with("m!"));
    }

    #[test]
    fn esc() {
        assert_eq!(
            run(b"\x1b7\x1b(0\x1b#8\x1bM"),
            ["esc7", "esc(0", "esc#8", "escM"]
        );
    }

    #[test]
    fn strings() {
        assert_eq!(run(b"\x1b]0;hi there\x07x"), ["osc[0|hi there]bel", "px"]);
        assert_eq!(
            run(b"\x1b]8;id=1;https://a.b/c;d\x1b\\"),
            ["osc[8|id=1|https://a.b/c|d]st", "esc\\"]
        );
        assert_eq!(run("\x1b]2;🦊\x07".as_bytes()), ["osc[2|🦊]bel"]);
        assert_eq!(
            run(b"\x1bP$qm\x1b\\"),
            ["hook$0q", "putm", "unhook", "esc\\"]
        );
        assert_eq!(
            run(b"\x1b_Ga=q,i=1;AAAA\x1b\\"),
            ["apcGa=q,i=1;AAAA", "esc\\"]
        );
        assert_eq!(run(b"\x1b^private\x1b\\z"), ["esc\\", "pz"]);
        assert_eq!(run(b"\x1b]0;abort\x18z"), ["x18", "pz"]);
    }

    #[test]
    fn params_api() {
        struct P(Option<Params>);
        impl Perform for P {
            fn print(&mut self, _: char) {}
            fn execute(&mut self, _: u8) {}
            fn csi(&mut self, ps: &Params, _: &[u8], _: bool, _: u8) {
                self.0 = Some(ps.clone());
            }
            fn esc(&mut self, _: &[u8], _: bool, _: u8) {}
            fn osc(&mut self, _: &[&[u8]], _: bool) {}
        }
        let mut p = P(None);
        Parser::new().advance(&mut p, b"\x1b[0;7;99999H");
        let ps = p.0.unwrap();
        assert_eq!(
            (ps.get(0, 1), ps.get(1, 1), ps.get(2, 1), ps.get(3, 1)),
            (1, 7, 65535, 1)
        );
        assert_eq!((ps.raw(0), ps.groups()), (Some(0), 3));
    }
}
