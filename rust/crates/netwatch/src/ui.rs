//! The dashboard.
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Paragraph, Row, Table, TableState, Wrap};

use crate::state::{HIGH_MS, Health, SLOW_MS, Series, State, Verdict};
use netprobe::ms;

pub struct Ui {
    pub table: TableState,
    pub input: Option<String>,
    pub paused: bool,
    pub clock: String,
}

const BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

pub fn color(h: Health) -> Color {
    match h {
        Health::Good => Color::Green,
        Health::Warn => Color::Yellow,
        Health::Bad => Color::Red,
        Health::Unknown => Color::DarkGray,
    }
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn block(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(dim())
        .title(Span::styled(
            format!(" {title} "),
            Style::default().add_modifier(Modifier::BOLD),
        ))
}

fn lat_color(v: f64, good: f64, warn: f64) -> Color {
    if v < good {
        Color::Green
    } else if v < warn {
        Color::Yellow
    } else {
        Color::Red
    }
}

/// One char per sample, height = log latency, color = quality, red × = lost.
fn strip(s: &Series, w: usize, good: f64, warn: f64) -> Vec<Span<'static>> {
    let n = s.v.len().min(w);
    let mut out = vec![Span::raw(" ".repeat(w - n))];
    for x in s.v.iter().skip(s.v.len() - n) {
        out.push(match x {
            None => Span::styled(
                "×",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Some(v) => {
                let lvl = ((v.max(1.0).ln() / 2000f64.ln()) * 7.0)
                    .round()
                    .clamp(0.0, 7.0) as usize;
                Span::styled(BARS[lvl], Style::default().fg(lat_color(*v, good, warn)))
            }
        });
    }
    out
}

fn rate_strip(v: &std::collections::VecDeque<f64>, w: usize, c: Color) -> Vec<Span<'static>> {
    let n = v.len().min(w);
    let tail: Vec<f64> = v.iter().skip(v.len() - n).copied().collect();
    let max = tail.iter().copied().fold(1024.0, f64::max);
    let mut s = " ".repeat(w - n);
    for x in tail {
        let lvl = if x <= 0.0 {
            0
        } else {
            ((x.ln() / max.ln()).clamp(0.0, 1.0) * 7.0).round() as usize
        };
        s.push_str(BARS[lvl]);
    }
    vec![Span::styled(s, Style::default().fg(c))]
}

pub fn rate(b: f64) -> String {
    const U: [&str; 4] = ["B/s", "KB/s", "MB/s", "GB/s"];
    let (mut v, mut i) = (b, 0);
    while v >= 1000.0 && i < 3 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{v:.0} {}", U[i])
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn fmt_ms(x: Option<f64>) -> String {
    x.map(|v| {
        if v >= 10000.0 {
            format!("{:.0}s", v / 1000.0)
        } else {
            format!("{v:.0}")
        }
    })
    .unwrap_or_else(|| "–".into())
}

pub fn draw(f: &mut Frame, st: &State, vd: &Verdict, ui: &mut Ui) {
    let lat_rows = 1 + 1 + st.anchors.len() + 2;
    let [banner, chain, lat, sites, bottom, foot] = Layout::vertical([
        Constraint::Length(5),
        Constraint::Length(4),
        Constraint::Length(lat_rows as u16 + 2),
        Constraint::Min(5),
        Constraint::Length(7),
        Constraint::Length(1),
    ])
    .areas(f.area());

    // --- verdict banner ---
    let c = color(vd.h);
    let head = Line::from(vec![
        Span::styled(
            format!(" ██ {} ", vd.head),
            Style::default()
                .fg(Color::Black)
                .bg(c)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            if ui.paused { "PAUSED" } else { "" },
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    let b = block("netwatch")
        .border_style(Style::default().fg(c))
        .title_top(Line::from(format!(" {} ", ui.clock)).right_aligned());
    f.render_widget(
        Paragraph::new(vec![
            head,
            Line::styled(vd.detail.clone(), Style::default().fg(c)),
        ])
        .block(b)
        .wrap(Wrap { trim: true }),
        banner,
    );

    // --- layer chain ---
    let mut spans = Vec::new();
    for (i, (name, h, txt)) in st.layers().into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" → ", dim()));
        }
        let c = color(h);
        spans.push(Span::styled(
            format!(" {name} "),
            Style::default()
                .fg(Color::Black)
                .bg(c)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {txt}"), Style::default().fg(c)));
    }
    f.render_widget(
        Paragraph::new(Line::from(spans))
            .block(block("path: where does it break?"))
            .wrap(Wrap { trim: true }),
        chain,
    );

    // --- latency strips ---
    let inner_w = lat.width.saturating_sub(2) as usize;
    let label_w = 22;
    let stats_w = 22;
    let sw = inner_w.saturating_sub(label_w + stats_w).max(4);
    let mut rows: Vec<Line> = vec![Line::styled(
        format!(
            "{:label_w$}{:sw$}{:>7}{:>7}{:>7}",
            "", "", "last", "p50", "loss"
        ),
        dim(),
    )];
    let mut row = |label: String, s: &Series, good: f64, warn: f64| {
        let last = match s.last() {
            Some(Some(v)) => fmt_ms(Some(v)),
            Some(None) => "×".into(),
            None => "–".into(),
        };
        let mut l: Vec<Span> = vec![Span::raw(format!("{:label_w$.label_w$}", label))];
        l.extend(strip(s, sw, good, warn));
        l.push(Span::raw(format!("{last:>7}{:>7}", fmt_ms(s.median(20)))));
        let loss = s.loss(20).unwrap_or(0.0);
        let lc = if loss == 0.0 {
            Color::Green
        } else if loss < 30.0 {
            Color::Yellow
        } else {
            Color::Red
        };
        l.push(Span::styled(
            format!("{:>6.0}%", loss),
            Style::default().fg(lc),
        ));
        rows.push(Line::from(l));
    };
    let gw = st
        .gw
        .as_ref()
        .and_then(|g| g.addr)
        .map(|a| a.to_string())
        .unwrap_or_else(|| "-".into());
    row(format!("router {gw}"), &st.router, 50.0, 200.0);
    for a in &st.anchors {
        row(format!("internet {}", a.name), &a.s, HIGH_MS, SLOW_MS);
    }
    let sys = st
        .dns_sys_server
        .map(|s| s.to_string())
        .unwrap_or_else(|| "-".into());
    row(format!("dns {sys}"), &st.dns_sys, 100.0, 500.0);
    row("dns 1.1.1.1".into(), &st.dns_pub, 100.0, 500.0);
    f.render_widget(
        Paragraph::new(rows).block(block("latency (ms)  ▁ fast  █ slow  × lost")),
        lat,
    );

    // --- sites ---
    let hdr = Row::new(["site", "ip", "dns", "tcp", "tls", "ttfb", "total", "result"]).style(dim());
    let srows: Vec<Row> = st
        .sites
        .iter()
        .map(|s| {
            let t = s.last.as_ref();
            let d = |x: Option<std::time::Duration>| fmt_ms(x.map(ms));
            let total = t.map(|t| ms(t.total));
            let (res, rc) = match t {
                None => ("…".to_string(), Color::DarkGray),
                Some(t) if t.ok() => {
                    let pq = if t.kx.as_deref().is_some_and(|k| k.contains("MLKEM")) {
                        " pq"
                    } else {
                        ""
                    };
                    (
                        format!("{}{pq}", t.status.unwrap_or(0)),
                        if total.unwrap_or(0.0) > 3000.0 {
                            Color::Yellow
                        } else {
                            Color::Green
                        },
                    )
                }
                Some(t) => {
                    let (p, e) = t
                        .error
                        .as_ref()
                        .map(|(p, e)| (p.name(), e.as_str()))
                        .unwrap_or(("?", "?"));
                    (format!("✗ {p}: {e}"), Color::Red)
                }
            };
            Row::new(vec![
                Cell::from(s.target.url().trim_start_matches("https://").to_string()),
                Cell::from(
                    t.and_then(|t| t.ip)
                        .map(|i| i.ip().to_string())
                        .unwrap_or_default(),
                )
                .style(dim()),
                Cell::from(d(t.and_then(|t| t.dns))),
                Cell::from(d(t.and_then(|t| t.connect))),
                Cell::from(d(t.and_then(|t| t.tls))),
                Cell::from(d(t.and_then(|t| t.ttfb))),
                Cell::from(fmt_ms(total)).style(
                    Style::default().fg(total
                        .map(|v| lat_color(v, 1000.0, 3000.0))
                        .unwrap_or(Color::DarkGray)),
                ),
                Cell::from(res).style(Style::default().fg(rc)),
            ])
        })
        .collect();
    let widths = [
        Constraint::Fill(3),
        Constraint::Length(16),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(7),
        Constraint::Fill(4),
    ];
    let table = Table::new(srows, widths)
        .header(hdr)
        .block(block("websites (ms)  ·  timings from the last check"))
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    f.render_stateful_widget(table, sites, &mut ui.table);

    // --- throughput + events ---
    let [tp, ev] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(bottom);
    let w = tp.width.saturating_sub(2 + 16) as usize;
    let last = |v: &std::collections::VecDeque<f64>| v.back().copied().unwrap_or(0.0);
    let iface = st.primary.as_ref().map(|p| p.name.as_str()).unwrap_or("-");
    let mut l1 = vec![Span::styled(
        format!("↓ {:>12}  ", rate(last(&st.rx_rate))),
        Style::default().fg(Color::Cyan),
    )];
    l1.extend(rate_strip(&st.rx_rate, w, Color::Cyan));
    let mut l2 = vec![Span::styled(
        format!("↑ {:>12}  ", rate(last(&st.tx_rate))),
        Style::default().fg(Color::Magenta),
    )];
    l2.extend(rate_strip(&st.tx_rate, w, Color::Magenta));
    let peak = st.rx_rate.iter().copied().fold(0.0, f64::max);
    let hint = Line::styled(
        format!(
            "peak ↓ {}  ·  all traffic on {iface}, not just probes",
            rate(peak)
        ),
        dim(),
    );
    f.render_widget(
        Paragraph::new(vec![Line::from(l1), Line::from(l2), Line::raw(""), hint])
            .block(block(&format!("throughput {iface}"))),
        tp,
    );

    let evs: Vec<Line> = st
        .events
        .iter()
        .take(ev.height.saturating_sub(2) as usize)
        .map(|(t, h, msg)| {
            Line::from(vec![
                Span::styled(format!("{t} "), dim()),
                Span::styled(msg.clone(), Style::default().fg(color(*h))),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(evs)
            .block(block("events"))
            .wrap(Wrap { trim: true }),
        ev,
    );

    // --- footer ---
    let footer = match &ui.input {
        Some(s) => Line::from(vec![
            Span::styled(
                " add site: ",
                Style::default().fg(Color::Black).bg(Color::Yellow),
            ),
            Span::raw(format!(" {s}█")),
            Span::styled("   enter = add · esc = cancel", dim()),
        ]),
        None => Line::styled(
            " q quit · r probe now · a add site · d delete site · ↑↓ select · p pause",
            dim(),
        ),
    };
    f.render_widget(Paragraph::new(footer), foot);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Probe, Site};
    use netprobe::{http, link};
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::Duration;

    /// Renders a plane-wifi-style "internet down" screen; `cargo test -p netwatch -- --nocapture render` to eyeball it.
    #[test]
    fn render() {
        let mut st = State {
            link_checked: true,
            ..Default::default()
        };
        st.primary = Some(link::Iface {
            name: "en0".into(),
            up: true,
            running: true,
            ipv4: vec!["172.19.4.27".parse().unwrap()],
            ..Default::default()
        });
        st.gw = Some(link::Gateway {
            addr: Some("172.19.0.1".parse().unwrap()),
            iface: "en0".into(),
        });
        st.captive = Some(http::Captive::Unreachable("TCP connect: timeout".into()));
        st.dns_sys_server = Some("172.19.0.1".parse().unwrap());
        st.anchors.push(Probe {
            name: "1.1.1.1".into(),
            addr: "1.1.1.1:443".parse().unwrap(),
            s: Series::default(),
        });
        for i in 0..40u64 {
            st.router.push(Ok(Duration::from_millis(4 + i % 5)));
            st.anchors[0].s.push(if i < 30 {
                Ok(Duration::from_millis(600 + i * 20))
            } else {
                Err("timeout".into())
            });
            st.dns_sys.push(if i < 32 {
                Ok(Duration::from_millis(700))
            } else {
                Err("timeout".into())
            });
            st.dns_pub.push(if i < 31 {
                Ok(Duration::from_millis(650))
            } else {
                Err("timeout".into())
            });
            st.rx_rate.push_back(if i < 30 {
                40_000.0 + (i * 5000) as f64
            } else {
                0.0
            });
            st.tx_rate.push_back(if i < 30 { 9_000.0 } else { 0.0 });
        }
        st.sites.push(Site {
            id: 1,
            target: http::Target::parse("github.com").unwrap(),
            s: Series::default(),
            last: Some(http::Timing {
                error: Some((http::Phase::Connect, "timeout".into())),
                dns: Some(Duration::from_millis(3)),
                ..Default::default()
            }),
        });
        let vd = st.verdict();
        st.events.push_front((
            "12:01:03".into(),
            vd.h,
            format!("{}: {}", vd.head, vd.detail),
        ));
        let mut term = Terminal::new(TestBackend::new(110, 34)).unwrap();
        let mut ui = Ui {
            table: TableState::default(),
            input: None,
            paused: false,
            clock: "12:01:09".into(),
        };
        term.draw(|f| draw(f, &st, &vd, &mut ui)).unwrap();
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
        assert!(text.contains("INTERNET DOWN"));
    }
}
