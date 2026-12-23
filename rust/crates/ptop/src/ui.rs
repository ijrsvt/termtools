//! Drawing. Uses only the 16 ANSI colors, so it follows whatever terminal theme is active.
use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Axis, Block, BorderType, Borders, Cell, Chart, Clear, Dataset, GraphType, Paragraph,
    Row as TRow, Sparkline, Table, TableState, Wrap,
};

use crate::inspect::Inspector;
use crate::model::{Row, SortKey, View, ago, bytes, cpu_time};

pub struct Sys {
    pub host: String,
    pub cores: Vec<f32>,
    pub cpu: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub swap_used: u64,
    pub swap_total: u64,
    pub load: [f64; 3],
    pub uptime: u64,
    pub now: u64,
    pub rx: f64,
    pub tx: f64,
    pub cpu_hist: VecDeque<f64>,
    pub mem_hist: VecDeque<f64>,
    pub rx_hist: VecDeque<u64>,
    pub tx_hist: VecDeque<u64>,
}

pub enum Prompt {
    Filter,
    Kill { pid: u32, name: String, sig: i32 },
}

pub struct Ui {
    pub table: TableState,
    pub prompt: Option<Prompt>,
    pub detail: bool,
    pub paused: bool,
    pub interval_ms: u64,
    pub status: Option<(String, bool)>,
}

const EIGHTHS: [&str; 9] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];

fn heat(pct: f64) -> Color {
    if pct < 50.0 {
        Color::Green
    } else if pct < 80.0 {
        Color::Yellow
    } else {
        Color::Red
    }
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn block(title: impl Into<Line<'static>>) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(dim())
        .title(
            title
                .into()
                .style(Style::default().add_modifier(Modifier::BOLD)),
        )
}

/// Smooth bar using eighth-blocks, `w` cells wide.
fn bar(pct: f64, w: usize) -> String {
    let units = ((pct.clamp(0.0, 100.0) / 100.0) * (w * 8) as f64).round() as usize;
    let mut s = "█".repeat(units / 8);
    s.push_str(EIGHTHS[units % 8]);
    let used = units / 8 + usize::from(!units.is_multiple_of(8));
    s.push_str(&" ".repeat(w.saturating_sub(used)));
    s
}

fn rate(b: f64) -> String {
    format!("{}/s", bytes(b as u64))
}

pub fn draw(
    f: &mut Frame,
    sys: &Sys,
    rows: &[Row],
    all: &[Row],
    v: &View,
    ui: &mut Ui,
    insp: &Inspector,
) {
    let ncores = sys.cores.len().max(1);
    let cols = if ncores > 8 { 2 } else { 1 };
    let core_rows = ncores.div_ceil(cols) as u16;
    let top_h = (core_rows + 2).clamp(6, 12);
    let [top, stats, main, foot] = Layout::vertical([
        Constraint::Length(top_h),
        Constraint::Length(2),
        Constraint::Min(6),
        Constraint::Length(1),
    ])
    .areas(f.area());

    // --- cores + history chart ---
    let [cores_a, chart_a] =
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(top);
    let title = Line::from(vec![
        Span::raw(format!(" {} ", sys.host)),
        Span::styled(format!("{} cores ", ncores), dim()),
    ]);
    let cb = block(title);
    let inner = cb.inner(cores_a);
    f.render_widget(cb, cores_a);
    let col_w = (inner.width as usize / cols).max(10);
    let bar_w = col_w.saturating_sub(10).max(1);
    let mut lines = Vec::new();
    for r in 0..core_rows as usize {
        let mut spans = Vec::new();
        for c in 0..cols {
            let i = c * core_rows as usize + r;
            let Some(&u) = sys.cores.get(i) else { continue };
            spans.push(Span::styled(format!("{i:>2} "), dim()));
            spans.push(Span::styled(
                bar(u as f64, bar_w),
                Style::default().fg(heat(u as f64)),
            ));
            spans.push(Span::raw(format!("{:>4.0}% ", u)));
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), inner);

    let pts = |h: &VecDeque<f64>| -> Vec<(f64, f64)> {
        h.iter().enumerate().map(|(i, &y)| (i as f64, y)).collect()
    };
    let (cpu_pts, mem_pts) = (pts(&sys.cpu_hist), pts(&sys.mem_hist));
    let n = sys.cpu_hist.len().max(2) as f64;
    let mem_pct = 100.0 * sys.mem_used as f64 / sys.mem_total.max(1) as f64;
    let chart = Chart::new(vec![
        Dataset::default()
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(Style::default().fg(Color::Cyan))
            .data(&mem_pts),
        Dataset::default()
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(Style::default().fg(heat(sys.cpu as f64)))
            .data(&cpu_pts),
    ])
    .block(block(Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!("cpu {:.0}%", sys.cpu),
            Style::default().fg(heat(sys.cpu as f64)),
        ),
        Span::styled("  ·  ", dim()),
        Span::styled(
            format!("mem {mem_pct:.0}% ",),
            Style::default().fg(Color::Cyan),
        ),
    ])))
    .x_axis(Axis::default().bounds([0.0, n - 1.0]))
    .y_axis(
        Axis::default()
            .bounds([0.0, 100.0])
            .labels(["0", "50", "100"])
            .style(dim()),
    );
    f.render_widget(chart, chart_a);

    // --- stats strip ---
    let mbar = |used: u64, total: u64, w: usize, c: Color| -> Vec<Span<'static>> {
        let pct = 100.0 * used as f64 / total.max(1) as f64;
        vec![
            Span::styled(bar(pct, w), Style::default().fg(c).bg(Color::Black)),
            Span::raw(format!(" {}/{}  ", bytes(used), bytes(total))),
        ]
    };
    let mut l1 = vec![Span::styled(
        " MEM ",
        Style::default().add_modifier(Modifier::BOLD),
    )];
    l1.extend(mbar(
        sys.mem_used,
        sys.mem_total,
        16,
        if mem_pct > 85.0 {
            Color::Red
        } else {
            Color::Cyan
        },
    ));
    l1.push(Span::styled(
        "SWP ",
        Style::default().add_modifier(Modifier::BOLD),
    ));
    l1.extend(mbar(sys.swap_used, sys.swap_total, 8, Color::Magenta));
    l1.push(Span::styled(
        "LOAD ",
        Style::default().add_modifier(Modifier::BOLD),
    ));
    let lc = if sys.load[0] > ncores as f64 {
        Color::Red
    } else if sys.load[0] > ncores as f64 * 0.7 {
        Color::Yellow
    } else {
        Color::Green
    };
    l1.push(Span::styled(
        format!("{:.2} {:.2} {:.2}  ", sys.load[0], sys.load[1], sys.load[2]),
        Style::default().fg(lc),
    ));
    l1.push(Span::styled(
        "UP ",
        Style::default().add_modifier(Modifier::BOLD),
    ));
    l1.push(Span::raw(ago(sys.uptime)));
    let running = all.iter().filter(|r| r.state == 'R').count();
    let l2 = Line::from(vec![
        Span::styled(" NET ", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(
            format!("↓ {:>9}  ", rate(sys.rx)),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(
            format!("↑ {:>9}  ", rate(sys.tx)),
            Style::default().fg(Color::Magenta),
        ),
        Span::styled("PROCS ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(format!("{} ", all.len())),
        Span::styled(format!("({running} running, {} shown)", rows.len()), dim()),
    ]);
    let [s1, s2] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(stats);
    f.render_widget(Paragraph::new(Line::from(l1)), s1);
    let [s2a, s2b] = Layout::horizontal([Constraint::Min(50), Constraint::Length(30)]).areas(s2);
    f.render_widget(Paragraph::new(l2), s2a);
    let w = s2b.width as usize / 2;
    let tail = |h: &VecDeque<u64>| {
        h.iter()
            .skip(h.len().saturating_sub(w))
            .copied()
            .collect::<Vec<u64>>()
    };
    let [sa, sb] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(s2b);
    f.render_widget(
        Sparkline::default()
            .data(tail(&sys.rx_hist))
            .style(Style::default().fg(Color::Cyan)),
        sa,
    );
    f.render_widget(
        Sparkline::default()
            .data(tail(&sys.tx_hist))
            .style(Style::default().fg(Color::Magenta)),
        sb,
    );

    // --- table (+ detail) ---
    let (table_a, detail_a) = if ui.detail {
        let [a, b] = Layout::horizontal([Constraint::Percentage(58), Constraint::Percentage(42)])
            .areas(main);
        (a, Some(b))
    } else {
        (main, None)
    };
    draw_table(f, table_a, rows, v, ui, sys.cores.len());
    if let Some(d) = detail_a
        && let Some(sel) = ui.table.selected().and_then(|i| rows.get(i))
    {
        draw_detail(f, d, sel, all, sys, insp);
    }

    // --- footer / prompts ---
    let footer = match &ui.prompt {
        Some(Prompt::Filter) => Line::from(vec![
            Span::styled(
                " filter ",
                Style::default().fg(Color::Black).bg(Color::Yellow),
            ),
            Span::raw(format!(" {}█", v.filter)),
            Span::styled("   enter keep · esc clear", dim()),
        ]),
        Some(Prompt::Kill { pid, name, sig }) => {
            let s = if *sig == libc::SIGKILL {
                "SIGKILL"
            } else {
                "SIGTERM"
            };
            Line::from(vec![
                Span::styled(
                    format!(" send {s} to {name} ({pid})? "),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Red)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  y / n"),
            ])
        }
        None => match &ui.status {
            Some((m, bad)) => Line::styled(
                format!(" {m}"),
                Style::default().fg(if *bad { Color::Red } else { Color::Green }),
            ),
            None => Line::styled(
                format!(
                    " q quit · / filter · t tree{} · c m p n T i sort · enter details · k/K kill · u mine{} · space {} · +/- {}ms",
                    if v.tree { "✓" } else { "" },
                    if v.only_mine { "✓" } else { "" },
                    if ui.paused { "resume" } else { "pause" },
                    ui.interval_ms
                ),
                dim(),
            ),
        },
    };
    f.render_widget(Paragraph::new(footer), foot);
    if ui.paused {
        let r = Rect {
            x: f.area().width.saturating_sub(10),
            y: 0,
            width: 9.min(f.area().width),
            height: 1,
        };
        f.render_widget(Clear, r);
        f.render_widget(
            Paragraph::new(Span::styled(
                " PAUSED ",
                Style::default().fg(Color::Black).bg(Color::Yellow),
            )),
            r,
        );
    }
}

fn draw_table(f: &mut Frame, area: Rect, rows: &[Row], v: &View, ui: &mut Ui, ncores: usize) {
    let arrow = if v.reverse { "▲" } else { "▼" };
    let h = |label: &'static str, k: Option<SortKey>| {
        if k == Some(v.sort) {
            Cell::from(format!("{label}{arrow}"))
                .style(Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED))
        } else {
            Cell::from(label)
        }
    };
    let header = TRow::new([
        h("PID", Some(SortKey::Pid)),
        h("USER", None),
        h("CPU%", Some(SortKey::Cpu)),
        h("", None),
        h("MEM", Some(SortKey::Mem)),
        h("IO/s", Some(SortKey::Io)),
        h("S", None),
        h("TIME", Some(SortKey::Time)),
        h("COMMAND", Some(SortKey::Name)),
    ])
    .style(dim());
    let max_cpu = 100.0 * ncores.max(1) as f64;
    let body: Vec<TRow> = rows
        .iter()
        .map(|r| {
            let cpu = r.cpu as f64;
            let uc = if r.root {
                Color::Red
            } else if r.mine {
                Color::Green
            } else {
                Color::DarkGray
            };
            let sc = match r.state {
                'R' => Color::Green,
                'Z' => Color::Red,
                'T' => Color::Yellow,
                _ => Color::DarkGray,
            };
            let args = r.cmd.split_once(' ').map(|(_, a)| a).unwrap_or("");
            let cmd = Line::from(vec![
                Span::styled(r.prefix.clone(), dim()),
                Span::styled(
                    r.name.clone(),
                    Style::default().add_modifier(if cpu > 50.0 {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
                Span::styled(
                    if args.is_empty() {
                        String::new()
                    } else {
                        format!(" {args}")
                    },
                    dim(),
                ),
            ]);
            TRow::new(vec![
                Cell::from(format!("{:>6}", r.pid)),
                Cell::from(r.user.clone()).style(Style::default().fg(uc)),
                Cell::from(format!("{cpu:>5.1}")).style(Style::default().fg(if cpu < 1.0 {
                    Color::DarkGray
                } else {
                    heat(cpu.min(100.0))
                })),
                // log-ish so 5% is visible next to 400%
                Cell::from(bar(
                    ((cpu + 1.0).ln() / (max_cpu + 1.0).ln() * 100.0).min(100.0),
                    5,
                ))
                .style(Style::default().fg(heat(cpu.min(100.0)))),
                Cell::from(format!("{:>6}", bytes(r.mem))),
                Cell::from(if r.io == 0 {
                    "     ·".to_string()
                } else {
                    format!("{:>6}", bytes(r.io))
                })
                .style(if r.io == 0 {
                    dim()
                } else {
                    Style::default().fg(Color::Yellow)
                }),
                Cell::from(r.state.to_string()).style(Style::default().fg(sc)),
                Cell::from(format!("{:>9}", cpu_time(r.cpu_time))).style(dim()),
                Cell::from(cmd),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(6),
        Constraint::Length(10),
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(1),
        Constraint::Length(9),
        Constraint::Fill(1),
    ];
    let title = if v.filter.is_empty() {
        " processes ".to_string()
    } else {
        format!(" processes matching “{}” ", v.filter)
    };
    let t = Table::new(body, widths)
        .header(header)
        .block(block(title))
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▌");
    f.render_stateful_widget(t, area, &mut ui.table);
}

fn draw_detail(f: &mut Frame, area: Rect, r: &Row, all: &[Row], sys: &Sys, insp: &Inspector) {
    let lbl = |s: &str| Span::styled(format!("{s:<9}"), dim());
    let mut l: Vec<Line> = vec![
        Line::from(vec![
            Span::styled(
                r.name.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  pid {}", r.pid), dim()),
        ]),
        Line::from(vec![
            lbl("parents"),
            Span::raw(crate::model::ancestry(all, r.pid)),
        ]),
        Line::from(vec![lbl("user"), Span::raw(r.user.clone())]),
        Line::from(vec![
            lbl("started"),
            Span::raw(format!("{} ago", ago(sys.now.saturating_sub(r.start)))),
        ]),
        Line::from(vec![lbl("cpu time"), Span::raw(cpu_time(r.cpu_time))]),
        Line::from(vec![
            lbl("exe"),
            Span::raw(
                r.exe
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "?".into()),
            ),
        ]),
    ];
    let sig = match r.exe.as_ref() {
        None => Span::styled("(can't see exe; another user's process)", dim()),
        Some(p) => match insp.sigs.get(p) {
            None => Span::styled("checking…", dim()),
            Some(s) => {
                let c = [Color::Green, Color::Yellow, Color::Red][s.level() as usize];
                Span::styled(
                    s.text(),
                    Style::default().fg(c).add_modifier(if s.level() == 2 {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                )
            }
        },
    };
    l.push(Line::from(vec![lbl("signed"), sig]));
    l.push(Line::from(vec![lbl("cmd"), Span::raw(r.cmd.clone())]));
    l.push(Line::raw(""));
    match insp.socks.get(&r.pid) {
        None => l.push(Line::styled("sockets  checking…", dim())),
        Some((_, s)) if s.empty => l.push(Line::from(vec![
            lbl("sockets"),
            Span::styled(
                if r.mine {
                    "none"
                } else {
                    "none visible (run with sudo for other users)"
                },
                dim(),
            ),
        ])),
        Some((_, s)) => {
            l.push(Line::from(vec![
                lbl("listens"),
                Span::styled(
                    if s.listen.is_empty() {
                        "-".to_string()
                    } else {
                        s.listen.join("  ")
                    },
                    Style::default().fg(if s.listen.is_empty() {
                        Color::DarkGray
                    } else {
                        Color::Yellow
                    }),
                ),
            ]));
            l.push(Line::from(vec![
                lbl("conns"),
                Span::raw(format!("{}", s.conns.len())),
            ]));
            for (p, ep, st) in s.conns.iter().take(12) {
                let c = if st == "ESTABLISHED" {
                    Color::Green
                } else {
                    Color::DarkGray
                };
                l.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(format!("{p} "), dim()),
                    Span::raw(ep.clone()),
                    Span::styled(format!(" {st}"), Style::default().fg(c)),
                ]));
            }
            if s.conns.len() > 12 {
                l.push(Line::styled(
                    format!("  … {} more", s.conns.len() - 12),
                    dim(),
                ));
            }
        }
    }
    f.render_widget(
        Paragraph::new(l)
            .block(block(" details "))
            .wrap(Wrap { trim: false }),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn bars() {
        assert_eq!(bar(0.0, 4), "    ");
        assert_eq!(bar(100.0, 4), "████");
        assert_eq!(bar(50.0, 4), "██  ");
        assert_eq!(bar(12.5, 1), "▏");
    }

    /// `cargo test -p ptop render -- --nocapture` to eyeball a frame.
    #[test]
    fn render() {
        let rows: Vec<Row> = (0..30)
            .map(|i| Row {
                pid: 100 + i,
                ppid: Some(1),
                name: format!("proc{i}"),
                cmd: format!("/usr/bin/proc{i} --flag {i}"),
                exe: Some(format!("/usr/bin/proc{i}").into()),
                user: if i % 3 == 0 {
                    "root".into()
                } else {
                    "ianr".into()
                },
                mine: i % 3 != 0,
                root: i % 3 == 0,
                cpu: (30 - i) as f32 * 7.0,
                mem: ((i as u64 + 1) * 50) << 20,
                state: if i < 3 { 'R' } else { 'S' },
                cpu_time: i as u64 * 7_000,
                start: 1_000,
                io: if i == 2 { 4 << 20 } else { 0 },
                prefix: String::new(),
            })
            .collect();
        let sys = Sys {
            host: "Ians-14-MBP".into(),
            cores: (0..12).map(|i| (i * 9) as f32).collect(),
            cpu: 42.0,
            mem_used: 20 << 30,
            mem_total: 36 << 30,
            swap_used: 0,
            swap_total: 0,
            load: [3.1, 2.5, 2.0],
            uptime: 200_000,
            now: 5_000,
            rx: 1.5e6,
            tx: 2e4,
            cpu_hist: (0..120)
                .map(|i| 30.0 + 20.0 * ((i as f64) / 8.0).sin())
                .collect(),
            mem_hist: (0..120).map(|_| 55.0).collect(),
            rx_hist: (0..60).map(|i| i * 100).collect(),
            tx_hist: (0..60).map(|i| 6000 - i * 100).collect(),
        };
        let mut ui = Ui {
            table: TableState::default().with_selected(Some(0)),
            prompt: None,
            detail: true,
            paused: false,
            interval_ms: 1000,
            status: None,
        };
        let mut insp = Inspector::new();
        insp.sigs
            .insert("/usr/bin/proc0".into(), crate::inspect::Sig::Unsigned);
        insp.socks.insert(
            100,
            (
                std::time::Instant::now(),
                crate::inspect::parse_lsof("f3\nPTCP\nn127.0.0.1:8765\nTST=LISTEN\nf4\nPTCP\nn10.0.0.2:5000->1.1.1.1:443\nTST=ESTABLISHED\n"),
            ),
        );
        let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
        term.draw(|f| draw(f, &sys, &rows, &rows, &View::default(), &mut ui, &insp))
            .unwrap();
        let buf = term.backend().buffer();
        let text: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        println!("{text}");
        assert!(text.contains("UNSIGNED") && text.contains("proc0") && text.contains("12 cores"));
        assert!(
            text.contains("TCP 127.0.0.1:8765") && text.contains("1.1.1.1:443 ESTABLISHED"),
            "{text}"
        );
    }
}
