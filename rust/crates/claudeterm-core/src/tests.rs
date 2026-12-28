//! Screen-model behaviour, checked against what xterm/Ghostty do.
use crate::cell::{Color, Underline, flags};
use crate::term::{Event, MouseEncoding, MouseMode, Term};

fn term(cols: usize, rows: usize, input: &str) -> Term {
    let mut t = Term::new(cols, rows);
    t.feed(input.as_bytes());
    t
}
fn lines(t: &Term) -> Vec<String> {
    (0..t.rows()).map(|i| t.screen().rows[i].text()).collect()
}
fn pos(t: &Term) -> (usize, usize) {
    (t.cursor().row, t.cursor().col)
}

#[test]
fn print_wrap_and_pending_wrap() {
    let t = term(5, 3, "abcde");
    assert_eq!(pos(&t), (0, 4));
    assert!(t.cursor().wrap_pending, "cursor parks on the last column");
    let t = term(5, 3, "abcdef");
    assert_eq!(lines(&t), ["abcde", "f", ""]);
    assert!(t.screen().rows[0].wrapped);
    // CR clears the pending wrap: no blank line
    let t = term(5, 3, "abcde\r\nx");
    assert_eq!(lines(&t), ["abcde", "x", ""]);
    // autowrap off overwrites the last column
    let t = term(5, 3, "\x1b[?7labcdefg");
    assert_eq!(lines(&t), ["abcdg", "", ""]);
}

#[test]
fn scrolling_and_scrollback() {
    let t = term(10, 3, "1\r\n2\r\n3\r\n4\r\n5");
    assert_eq!(lines(&t), ["3", "4", "5"]);
    assert_eq!(
        t.scrollback.iter().map(|r| r.text()).collect::<Vec<_>>(),
        ["1", "2"]
    );
    // scroll region: lines leaving a region that isn't at the top are not history
    let t = term(10, 4, "a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[3;1H\nX");
    assert_eq!(lines(&t), ["a", "c", "X", "d"]);
    assert!(t.scrollback.is_empty());
    // reverse index at the top scrolls down
    let t = term(10, 3, "a\r\nb\x1b[H\x1bM");
    assert_eq!(lines(&t), ["", "a", "b"]);
}

#[test]
fn viewport_stays_put_while_output_arrives() {
    let mut t = term(10, 2, "1\r\n2\r\n3\r\n4");
    t.scroll_display(1);
    assert_eq!(t.visible_row(0).text(), "2");
    t.feed(b"\r\n5");
    assert_eq!(
        t.visible_row(0).text(),
        "2",
        "new output doesn't yank a scrolled-back view"
    );
    t.scroll_display(-10);
    assert_eq!(t.visible_row(1).text(), "5");
}

#[test]
fn cursor_movement() {
    let t = term(10, 5, "\x1b[3;4Hx");
    assert_eq!(pos(&t), (2, 4));
    let t = term(10, 5, "\x1b[99;99H");
    assert_eq!(pos(&t), (4, 9));
    let t = term(10, 5, "\x1b[3;3H\x1b[A\x1b[2D\x1b[5C\x1b[B");
    assert_eq!(pos(&t), (2, 5));
    // origin mode: rows count from the scroll region
    let t = term(10, 5, "\x1b[2;4r\x1b[?6h\x1b[1;1Hx\x1b[9;1H");
    assert_eq!(t.screen().rows[1].text(), "x");
    assert_eq!(pos(&t), (3, 0));
    // CUU stops at the top margin
    let t = term(10, 5, "\x1b[2;4r\x1b[4;1H\x1b[9A");
    assert_eq!(pos(&t), (1, 0));
    // tabs
    let t = term(20, 2, "a\tb\x1b[3gc\td");
    assert_eq!(t.screen().rows[0].text(), "a       bc         d");
    let t = term(20, 2, "\x1b[1;12H\x1b[Zx");
    assert_eq!(pos(&t), (0, 9));
}

#[test]
fn erase_uses_background_color() {
    let t = term(6, 2, "abcdef\x1b[1;3H\x1b[44m\x1b[K");
    let r = &t.screen().rows[0];
    assert_eq!(r.text(), "ab");
    assert_eq!(
        r.cells[4].bg,
        Color::Idx(4),
        "BCE: erased cells take the current background"
    );
    let t = term(6, 3, "aaa\r\nbbb\r\nccc\x1b[2;2H\x1b[1J");
    assert_eq!(lines(&t), ["", "  b", "ccc"]);
    let t = term(6, 3, "abcdef\x1b[1;2H\x1b[2X");
    assert_eq!(t.screen().rows[0].text(), "a  def");
}

#[test]
fn insert_delete() {
    let t = term(6, 1, "abcdef\x1b[1;2H\x1b[2@");
    assert_eq!(t.screen().rows[0].text(), "a  bcd");
    let t = term(6, 1, "abcdef\x1b[1;2H\x1b[2P");
    assert_eq!(t.screen().rows[0].text(), "adef");
    let t = term(6, 1, "abcdef\x1b[1;2H\x1b[4hXY");
    assert_eq!(t.screen().rows[0].text(), "aXYbcd", "insert mode");
    let t = term(4, 4, "1\r\n2\r\n3\r\n4\x1b[2;1H\x1b[L");
    assert_eq!(lines(&t), ["1", "", "2", "3"]);
    let t = term(4, 4, "1\r\n2\r\n3\r\n4\x1b[2;1H\x1b[2M");
    assert_eq!(lines(&t), ["1", "4", "", ""]);
    let t = term(10, 1, "x\x1b[3b");
    assert_eq!(t.screen().rows[0].text(), "xxxx", "REP");
}

#[test]
fn wide_and_combining() {
    let t = term(6, 2, "a漢b");
    let r = &t.screen().rows[0];
    assert!(r.cells[1].is_wide() && r.cells[2].is_spacer());
    assert_eq!(r.text(), "a漢b");
    assert_eq!(pos(&t), (0, 4));
    // a wide char that doesn't fit wraps whole, leaving padding
    let t = term(4, 2, "abc漢");
    assert_eq!(lines(&t), ["abc", "漢"]);
    assert!(t.screen().rows[0].cells[3].flags & flags::LEAD != 0);
    // overwriting half of a wide char clears the other half
    let t = term(6, 1, "漢字\x1b[1;2Hx");
    assert_eq!(t.screen().rows[0].text(), " x字");
    // combining mark and ZWJ family stay in one cell
    let t = term(10, 1, "e\u{301}x");
    assert_eq!(t.screen().rows[0].text(), "e\u{301}x");
    assert_eq!(pos(&t), (0, 2));
    let fam = "👨\u{200D}👩\u{200D}👧";
    let t = term(10, 1, fam);
    assert_eq!(t.screen().rows[0].grapheme(0), fam);
    assert_eq!(pos(&t), (0, 2));
}

#[test]
fn dec_line_drawing() {
    let t = term(10, 1, "\x1b(0lqk\x1b(Bq");
    assert_eq!(t.screen().rows[0].text(), "┌─┐q");
    let t = term(10, 1, "\x1b)0a\x0eq\x0fq");
    assert_eq!(t.screen().rows[0].text(), "a─q");
}

#[test]
fn sgr() {
    let t = term(
        20,
        1,
        "\x1b[1;3;4:3;38;5;196;48:2::1:2:3;58:2::9:8:7mX\x1b[0mY\x1b[38:2:4:5:6;91mZ",
    );
    let r = &t.screen().rows[0];
    let x = r.cells[0];
    assert_eq!(
        x.flags & (flags::BOLD | flags::ITALIC),
        flags::BOLD | flags::ITALIC
    );
    assert_eq!(Underline::from_flags(x.flags), Underline::Curly);
    assert_eq!((x.fg, x.bg), (Color::Idx(196), Color::Rgb(1, 2, 3)));
    assert_eq!(r.extra(0).unwrap().ul_color, Some(Color::Rgb(9, 8, 7)));
    assert_eq!(r.cells[1].flags & flags::STYLE, 0);
    assert_eq!(r.cells[2].fg, Color::Idx(9), "91 overrides the earlier rgb");
    let t = term(20, 1, "\x1b[38;2;10;20;30m\x1b[4mA\x1b[24;22mB");
    assert_eq!(t.screen().rows[0].cells[0].fg, Color::Rgb(10, 20, 30));
    assert_eq!(
        Underline::from_flags(t.screen().rows[0].cells[1].flags),
        Underline::None
    );
}

#[test]
fn alt_screen() {
    let mut t = term(10, 3, "shell$ \x1b[?1049h\x1b[Hvim stuff");
    assert!(t.alt_on);
    assert_eq!(t.screen().rows[0].text(), "vim stuff");
    t.feed(b"\x1b[?1049l");
    assert!(!t.alt_on);
    assert_eq!(lines(&t), ["shell$", "", ""]);
    assert_eq!(pos(&t), (0, 7), "1049 restores the cursor");
    // full-screen apps don't pollute scrollback
    let t = term(10, 2, "\x1b[?1049h1\r\n2\r\n3\r\n4");
    assert!(t.scrollback.is_empty());
}

#[test]
fn save_restore_cursor() {
    let t = term(10, 3, "\x1b[2;3H\x1b[31m\x1b7\x1b[H\x1b[0m\x1b8x");
    assert_eq!(pos(&t), (1, 3));
    assert_eq!(t.screen().rows[1].cells[2].fg, Color::Idx(1));
}

#[test]
fn replies() {
    let mut t = term(
        80,
        24,
        "\x1b[5;10H\x1b[6n\x1b[c\x1b[>c\x1b[5n\x1b[18t\x1b[>q",
    );
    let out = String::from_utf8(t.take_output()).unwrap();
    assert!(
        out.starts_with(
            "\x1b[5;10R\x1b[?62;22;52c\x1b[>1;10;0c\x1b[0n\x1b[8;24;80t\x1bP>|claudeterm "
        ),
        "{out:?}"
    );
    // DECRQM
    let mut t = term(
        10,
        2,
        "\x1b[?2004h\x1b[?2004$p\x1b[?25$p\x1b[?9999$p\x1b[?2026$p",
    );
    assert_eq!(
        t.take_output(),
        b"\x1b[?2004;1$y\x1b[?25;1$y\x1b[?9999;0$y\x1b[?2026;2$y"
    );
    // OSC 11 query (nvim asks this to pick light/dark), echoing the terminator
    let mut t = term(10, 2, "\x1b]11;?\x07\x1b]10;?\x1b\\");
    assert_eq!(
        t.take_output(),
        b"\x1b]11;rgb:0000/0000/0000\x07\x1b]10;rgb:e5e5/e5e5/e5e5\x1b\\"
    );
    // DECRQSS for SGR and margins
    let mut t = term(
        10,
        5,
        "\x1b[1;38:2::1:2:3m\x1b[2;4r\x1bP$qm\x1b\\\x1bP$qr\x1b\\\x1bP$qz\x1b\\",
    );
    assert_eq!(
        t.take_output(),
        b"\x1bP1$r0;1;38:2::1:2:3m\x1b\\\x1bP1$r2;4r\x1b\\\x1bP0$r\x1b\\"
    );
    // XTGETTCAP "TN" and an unknown cap
    let mut t = term(10, 2, "\x1bP+q544E;5A5A\x1b\\");
    let out = String::from_utf8(t.take_output()).unwrap();
    assert_eq!(
        out,
        format!(
            "\x1bP1+r544E={}\x1b\\\x1bP0+r5A5A\x1b\\",
            "787465726D2D323536636F6C6F72"
        )
    );
}

#[test]
fn kitty_keyboard_stack() {
    let mut t = term(10, 2, "\x1b[>1u\x1b[>3u\x1b[?u");
    assert_eq!(t.take_output(), b"\x1b[?3u");
    t.feed(b"\x1b[<u\x1b[?u\x1b[=4;2u\x1b[?u\x1b[<5u\x1b[?u");
    assert_eq!(t.take_output(), b"\x1b[?1u\x1b[?5u\x1b[?0u");
    // separate stack on the alt screen
    t.feed(b"\x1b[>1u\x1b[?1049h\x1b[?u");
    assert_eq!(t.take_output(), b"\x1b[?0u");
}

#[test]
fn modes() {
    let t = term(
        10,
        2,
        "\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?25l\x1b[?1h\x1b=\x1b[5 q",
    );
    let m = &t.modes;
    assert_eq!(
        (m.mouse, m.mouse_enc),
        (MouseMode::Drag, MouseEncoding::Sgr)
    );
    assert!(m.bracketed_paste && !m.cursor_visible && m.app_cursor && m.app_keypad);
    assert_eq!(t.cursor_style, 5);
    let t = term(10, 2, "\x1b[?1002h\x1b[?1002l");
    assert_eq!(t.modes.mouse, MouseMode::Off);
}

#[test]
fn osc_events_and_links() {
    let mut t = term(
        20,
        2,
        "\x1b]0;my \x01title\x07\x1b]7;file://host/Users/me/a%20b\x07\x1b]52;c;aGVsbG8=\x07\x1b]52;c;?\x07\x1b]777;notify;Hi;there\x07\x07",
    );
    assert_eq!(
        t.take_events(),
        [
            Event::Title("my title".into()),
            Event::Cwd("/Users/me/a b".into()),
            Event::ClipboardWrite {
                targets: "c".into(),
                data: b"hello".to_vec()
            },
            Event::ClipboardRead {
                targets: "c".into()
            },
            Event::Notify {
                title: "Hi".into(),
                body: "there".into()
            },
            Event::Bell,
        ]
    );
    let t = term(20, 1, "\x1b]8;;https://x.y/a;b\x1b\\link\x1b]8;;\x1b\\ no");
    let r = &t.screen().rows[0];
    let id = r.extra(0).unwrap().link;
    assert_eq!(t.link(id), Some("https://x.y/a;b"));
    assert_eq!(r.extra(3).unwrap().link, id);
    assert!(r.extra(5).is_none());
    // shell integration marks the prompt row
    let mut t = term(20, 3, "out\r\n\x1b]133;A\x07$ ls\x1b]133;D;1\x07");
    assert!(t.screen().rows[1].prompt && !t.screen().rows[0].prompt);
    assert_eq!(t.take_events(), [Event::CommandDone(Some(1))]);
}

#[test]
fn palette() {
    let mut t = term(
        10,
        1,
        "\x1b]4;1;#ff8000\x07\x1b]4;1;?\x07\x1b]11;rgb:12/34/56\x07\x1b[?996n",
    );
    assert_eq!(
        t.take_output(),
        b"\x1b]4;1;rgb:ffff/8080/0000\x07\x1b[?997;1n"
    );
    assert_eq!(t.palette.bg.0, 0x12);
    t.feed(b"\x1b]104\x07\x1b]111\x07");
    assert_eq!((t.palette.colors[1].0, t.palette.bg.0), (205, 0));
}

#[test]
fn reflow_shrink_and_grow() {
    let mut t = term(10, 3, "0123456789abc\r\nnext");
    assert_eq!(lines(&t), ["0123456789", "abc", "next"]);
    t.resize(5, 3);
    // the long line rewraps; "0123456789abc" is three rows now, oldest goes to history
    assert_eq!(lines(&t), ["56789", "abc", "next"]);
    assert_eq!(t.scrollback[0].text(), "01234");
    assert_eq!(pos(&t), (2, 4));
    t.resize(20, 3);
    assert_eq!(
        lines(&t),
        ["0123456789abc", "next", ""],
        "growing pulls history back and unwraps"
    );
    assert!(t.scrollback.is_empty());
    assert_eq!(pos(&t), (1, 4));
}

#[test]
fn reflow_keeps_cursor_on_shell_prompt() {
    let mut t = term(20, 5, "$ echo hello\r\nhello\r\n$ ");
    t.resize(8, 5);
    assert_eq!(lines(&t), ["$ echo h", "ello", "hello", "$", ""]);
    assert_eq!(pos(&t), (3, 2));
    t.resize(8, 2);
    assert_eq!(lines(&t), ["hello", "$"]);
    assert_eq!(pos(&t), (1, 2));
}

#[test]
fn reflow_wide_chars() {
    let mut t = term(5, 2, "ab漢字");
    assert_eq!(lines(&t), ["ab漢", "字"]);
    t.resize(3, 3);
    assert_eq!(lines(&t), ["ab", "漢", "字"]);
    t.resize(10, 3);
    assert_eq!(lines(&t), ["ab漢字", "", ""]);
}

#[test]
fn reset() {
    let mut t = term(10, 2, "\x1b[31m\x1b[?1049h\x1b[2;2rhi\x1bc");
    assert!(!t.alt_on);
    assert_eq!(lines(&t), ["", ""]);
    assert_eq!(t.cursor().pen.fg, Color::Default);
    t.feed(b"\x1b#8");
    assert_eq!(lines(&t), ["EEEEEEEEEE", "EEEEEEEEEE"]);
}

#[test]
fn unhandled_is_tracked() {
    let t = term(10, 2, "\x1b[?31337h\x1b[8;1;1y\x1b_Gfoo\x1b\\");
    let keys: Vec<_> = t.unhandled.keys().cloned().collect();
    assert_eq!(keys, ["APC G", "CSI y (8…)", "DECSET 31337"]);
}

#[test]
fn hostile_input_doesnt_panic() {
    // pseudo-random bytes with lots of escapes; must never panic or desync dimensions
    let mut t = Term::new(13, 7);
    let mut x: u64 = 0x9E3779B97F4A7C15;
    let mut buf = Vec::new();
    for _ in 0..200_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = (x & 0xFF) as u8;
        buf.push(match x % 7 {
            0 => 0x1B,
            1 => b'[',
            2 => b'0' + (b % 10),
            3 => b';',
            _ => b,
        });
    }
    for chunk in buf.chunks(997) {
        t.feed(chunk);
        if x.is_multiple_of(3) {
            t.resize(3 + (x % 20) as usize, 1 + (x % 9) as usize);
        }
        x = x.rotate_left(7);
    }
    assert_eq!(t.screen().rows.len(), t.rows());
    assert!(t.screen().rows.iter().all(|r| r.cells.len() == t.cols()));
}
