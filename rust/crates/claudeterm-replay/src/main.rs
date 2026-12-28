//! ctreplay: run a program (or a recorded byte stream) through claudeterm's core,
//! headless, and print the resulting screen. The test harness for the terminal.
use std::io::{Read, Write};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use clap::Parser;
use claudeterm_core::cell::{Color, Underline, flags};
use claudeterm_core::pty::Pty;
use claudeterm_core::{Row, Term};

#[derive(Parser, Debug)]
#[command(
    name = "ctreplay",
    version,
    about = "Run a program (or replay a recording) through claudeterm's emulator, headless, and print the screen",
    after_help = "Examples:\n  ctreplay -- ptop                         # what ptop draws after 1.5s\n  ctreplay -w 2 -k ':q\\r' -- nvim README.md\n  ctreplay --color -- ls --color=always\n  ctreplay session.typescript              # replay bytes recorded with `script`\n\nKey escapes in -k: \\r \\n \\t \\e \\xNN, \\u{...}"
)]
struct Args {
    /// Columns
    #[arg(short, long, default_value_t = 100)]
    cols: u16,
    /// Rows
    #[arg(short, long, default_value_t = 30)]
    rows: u16,
    /// Seconds to let the program run before sending keys / dumping
    #[arg(short, long, default_value_t = 1.5)]
    wait: f64,
    /// Keys to send (repeatable; each followed by --step seconds)
    #[arg(short, long)]
    keys: Vec<String>,
    /// Seconds after each -k
    #[arg(long, default_value_t = 0.5)]
    step: f64,
    /// Re-render colors and styles as ANSI
    #[arg(long)]
    color: bool,
    /// Print sequences the emulator doesn't implement yet (stderr)
    #[arg(short, long)]
    unhandled: bool,
    /// Also print scrollback above the screen
    #[arg(long)]
    scrollback: bool,
    /// Recorded byte stream to replay instead of running a program
    file: Option<std::path::PathBuf>,
    /// Program and args (after --)
    #[arg(last = true)]
    cmd: Vec<String>,
}

fn unescape(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            let mut b = [0; 4];
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            continue;
        }
        match it.next() {
            Some('r') => out.push(b'\r'),
            Some('n') => out.push(b'\n'),
            Some('t') => out.push(b'\t'),
            Some('e') => out.push(0x1b),
            Some('\\') => out.push(b'\\'),
            Some('x') => {
                let h: String = it.by_ref().take(2).collect();
                out.push(u8::from_str_radix(&h, 16).unwrap_or(b'?'));
            }
            Some('u') if it.peek() == Some(&'{') => {
                it.next();
                let h: String = it.by_ref().take_while(|&c| c != '}').collect();
                if let Some(c) = u32::from_str_radix(&h, 16).ok().and_then(char::from_u32) {
                    let mut b = [0; 4];
                    out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                }
            }
            Some(o) => {
                out.push(b'\\');
                let mut b = [0; 4];
                out.extend_from_slice(o.encode_utf8(&mut b).as_bytes());
            }
            None => out.push(b'\\'),
        }
    }
    out
}

fn sgr_color(c: Color, base: u8, ext: u8) -> String {
    match c {
        Color::Default => format!("{}", base + 9),
        Color::Idx(i) if i < 8 => format!("{}", base + i),
        Color::Idx(i) if i < 16 => format!("{}", base + 60 + i - 8),
        Color::Idx(i) => format!("{ext};5;{i}"),
        Color::Rgb(r, g, b) => format!("{ext};2;{r};{g};{b}"),
    }
}

fn render_row(r: &Row, color: bool) -> String {
    if !color {
        return r.text();
    }
    let mut s = String::new();
    let mut last: Option<(Color, Color, u16)> = None;
    let used = r.used_len();
    for (i, c) in r.cells.iter().enumerate().take(used) {
        if c.is_spacer() || c.flags & flags::LEAD != 0 {
            continue;
        }
        let style = (c.fg, c.bg, c.flags & flags::STYLE);
        if last != Some(style) {
            let mut p = vec!["0".to_string()];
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
                if c.flags & bit != 0 {
                    p.push(code.into());
                }
            }
            match Underline::from_flags(c.flags) {
                Underline::None => {}
                Underline::Single => p.push("4".into()),
                u => p.push(format!("4:{}", u as u8)),
            }
            if c.fg != Color::Default {
                p.push(sgr_color(c.fg, 30, 38));
            }
            if c.bg != Color::Default {
                p.push(sgr_color(c.bg, 40, 48));
            }
            s.push_str(&format!("\x1b[{}m", p.join(";")));
            last = Some(style);
        }
        s.push_str(&r.grapheme(i));
    }
    s.push_str("\x1b[0m");
    s
}

fn run(a: &Args, t: &mut Term) -> Result<(), String> {
    let pty = Pty::spawn(&a.cmd, a.cols, a.rows, t.cell_px, None)
        .map_err(|e| format!("{}: {e}", a.cmd[0]))?;
    let mut reader = pty.reader().map_err(|e| e.to_string())?;
    let mut writer = pty.writer().map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let pump = |t: &mut Term, w: &mut std::fs::File, until: Instant| -> bool {
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left.max(Duration::from_millis(1))) {
                Ok(b) => {
                    t.feed(&b);
                    let out = t.take_output();
                    if !out.is_empty() {
                        let _ = w.write_all(&out);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= until {
                        return true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }
    };
    let mut alive = pump(
        t,
        &mut writer,
        Instant::now() + Duration::from_secs_f64(a.wait),
    );
    for k in &a.keys {
        if !alive {
            break;
        }
        let _ = writer.write_all(&unescape(k));
        alive = pump(
            t,
            &mut writer,
            Instant::now() + Duration::from_secs_f64(a.step),
        );
    }
    drop(pty);
    Ok(())
}

fn main() -> ExitCode {
    let a = Args::parse();
    let mut t = Term::new(a.cols as usize, a.rows as usize);
    let res = match (&a.file, a.cmd.is_empty()) {
        (Some(f), true) => std::fs::read(f)
            .map(|b| t.feed(&b))
            .map_err(|e| format!("{}: {e}", f.display())),
        (None, false) => run(&a, &mut t),
        _ => Err("give a FILE to replay or a program after --".into()),
    };
    if let Err(e) = res {
        eprintln!("ctreplay: {e}");
        return ExitCode::from(2);
    }

    let mut out = String::new();
    if a.scrollback && !t.alt_on {
        for r in &t.scrollback {
            out.push_str(&render_row(r, a.color));
            out.push('\n');
        }
    }
    let rows: Vec<String> = (0..t.rows())
        .map(|i| render_row(&t.screen().rows[i], a.color))
        .collect();
    let keep = if a.color {
        rows.len()
    } else {
        rows.iter()
            .rposition(|l| !l.is_empty())
            .map_or(0, |i| i + 1)
    };
    for r in &rows[..keep] {
        out.push_str(r);
        out.push('\n');
    }
    print!("{out}");
    let c = t.cursor();
    eprintln!(
        "── {}x{} cursor {},{}{}{} title {:?}",
        t.cols(),
        t.rows(),
        c.row + 1,
        c.col + 1,
        if t.alt_on { " · alt screen" } else { "" },
        if t.modes.cursor_visible {
            ""
        } else {
            " · cursor hidden"
        },
        t.title
    );
    if a.unhandled {
        if t.unhandled.is_empty() {
            eprintln!("── unhandled: none");
        }
        for (k, n) in &t.unhandled {
            eprintln!("── unhandled {k} ×{n}");
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(
            unescape(r":q\r\e[A\x41\u{1F98A}\\"),
            b":q\r\x1b[AA\xf0\x9f\xa6\x8a\\"
        );
    }

    #[test]
    fn color_roundtrip() {
        let mut t = Term::new(20, 1);
        t.feed(b"\x1b[1;31mred\x1b[0m \x1b[38;2;1;2;3mrgb");
        let s = render_row(&t.screen().rows[0], true);
        assert_eq!(s, "\x1b[0;1;31mred\x1b[0m \x1b[0;38;2;1;2;3mrgb\x1b[0m");
        // feeding our own rendering back reproduces the same cells
        let mut t2 = Term::new(20, 1);
        t2.feed(s.as_bytes());
        assert_eq!(t.screen().rows[0].cells, t2.screen().rows[0].cells);
    }
}
