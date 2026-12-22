//! `vt`: the seed of a from-scratch terminal emulator.
//!
//! Roadmap (each step is useful on its own):
//! 1. [x] byte-stream state machine skeleton (this file): print / C0 controls / CSI
//! 2. [ ] full DEC ANSI parser (see vt100.net/emu/dec_ansi_parser), OSC, DCS, UTF-8
//! 3. [ ] screen model: grid, cursor, SGR attributes, scroll regions, alt screen
//! 4. [ ] PTY + headless "term replay" tool (render a recorded session to text)
//! 5. [ ] GPU renderer (wgpu) + font shaping (swash/cosmic-text) + macOS window
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Action {
    Print(char),
    Execute(u8),
    Csi {
        params: Vec<u16>,
        intermediates: Vec<u8>,
        final_byte: u8,
    },
}

#[derive(Default)]
enum State {
    #[default]
    Ground,
    Escape,
    CsiParam,
}

#[derive(Default)]
pub struct Parser {
    state: State,
    params: Vec<u16>,
    cur: Option<u16>,
    inter: Vec<u8>,
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes (ASCII subset for now), collecting actions.
    pub fn advance(&mut self, bytes: &[u8], out: &mut Vec<Action>) {
        for &b in bytes {
            match self.state {
                State::Ground => match b {
                    0x1b => self.state = State::Escape,
                    0x00..=0x1f => out.push(Action::Execute(b)),
                    _ => out.push(Action::Print(b as char)),
                },
                State::Escape => match b {
                    b'[' => {
                        self.params.clear();
                        self.inter.clear();
                        self.cur = None;
                        self.state = State::CsiParam;
                    }
                    _ => self.state = State::Ground,
                },
                State::CsiParam => match b {
                    b'0'..=b'9' => {
                        self.cur = Some(
                            self.cur
                                .unwrap_or(0)
                                .saturating_mul(10)
                                .saturating_add((b - b'0') as u16),
                        )
                    }
                    b';' => self.params.push(self.cur.take().unwrap_or(0)),
                    0x20..=0x2f => self.inter.push(b),
                    0x40..=0x7e => {
                        if let Some(c) = self.cur.take() {
                            self.params.push(c);
                        }
                        out.push(Action::Csi {
                            params: std::mem::take(&mut self.params),
                            intermediates: std::mem::take(&mut self.inter),
                            final_byte: b,
                        });
                        self.state = State::Ground;
                    }
                    _ => self.state = State::Ground,
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_sgr() {
        let mut p = Parser::new();
        let mut out = vec![];
        p.advance(b"a\x1b[1;35mb\n", &mut out);
        assert_eq!(
            out,
            vec![
                Action::Print('a'),
                Action::Csi {
                    params: vec![1, 35],
                    intermediates: vec![],
                    final_byte: b'm'
                },
                Action::Print('b'),
                Action::Execute(b'\n'),
            ]
        );
    }
}
