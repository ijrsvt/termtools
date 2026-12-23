//! httptime: where does an HTTP request spend its time?
//!
//!   httptime github.com
//!   httptime -n 5 https://example.com/big.iso --max 1M
use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use netprobe::http::{self, Opts, Target, Timing};
use netprobe::ms;

#[derive(Parser, Debug)]
#[command(
    name = "httptime",
    version,
    about = "Time each phase of an HTTP(S) request: DNS, TCP, TLS, server, download"
)]
struct Args {
    /// URL (scheme optional, defaults to https)
    url: String,
    /// Number of requests (shows min/median/max when > 1)
    #[arg(short = 'n', default_value_t = 1)]
    count: usize,
    /// Stop downloading after this much body (e.g. 0, 64K, 10M). Default: whole body
    #[arg(long, value_name = "SIZE")]
    max: Option<String>,
    /// Send HEAD instead of GET
    #[arg(short = 'I', long)]
    head: bool,
    /// Timeout in seconds
    #[arg(short = 't', long, default_value_t = 15)]
    timeout: u64,
}

fn parse_size(s: &str) -> Result<usize, String> {
    let s = s.trim();
    let (num, mul) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1024),
        Some('M') => (&s[..s.len() - 1], 1024 * 1024),
        Some('G') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    num.parse::<f64>()
        .map(|n| (n * mul as f64) as usize)
        .map_err(|_| format!("bad size {s:?}"))
}

fn bytes(n: usize) -> String {
    let n = n as f64;
    if n < 1024.0 {
        format!("{n:.0} B")
    } else if n < 1024.0 * 1024.0 {
        format!("{:.1} KB", n / 1024.0)
    } else {
        format!("{:.1} MB", n / 1024.0 / 1024.0)
    }
}

/// Picks one phase duration out of a run.
type Pick<'a> = &'a dyn Fn(&Timing) -> Option<Duration>;

struct Paint(bool);
impl Paint {
    fn c(&self, code: &str, s: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
}

fn phases(t: &Timing) -> Vec<(&'static str, Option<Duration>, &'static str)> {
    let dl = match (t.download, t.body_bytes) {
        (Some(d), n) if n > 0 => Some(d),
        _ => None,
    };
    vec![
        ("DNS lookup", t.dns, "36"),
        ("TCP connect", t.connect, "32"),
        ("TLS handshake", t.tls, "35"),
        ("Server (TTFB)", t.ttfb, "33"),
        ("Download", dl, "34"),
    ]
}

fn waterfall(t: &Timing, p: &Paint, width: usize) {
    let total = ms(t.total).max(0.001);
    let mut offset = 0.0;
    for (name, d, col) in phases(t) {
        let Some(d) = d else { continue };
        let v = ms(d);
        let start = ((offset / total) * width as f64).round() as usize;
        let len = (((v / total) * width as f64).round() as usize)
            .max(1)
            .min(width.saturating_sub(start).max(1));
        let bar = format!(
            "{}{}",
            " ".repeat(start.min(width)),
            p.c(col, &"█".repeat(len))
        );
        let pad = width.saturating_sub(start + len);
        println!("  {name:<14} {bar}{} {:>8.1} ms", " ".repeat(pad), v);
        offset += v;
    }
    println!(
        "  {:<14} {} {:>8.1} ms",
        p.c("1", "Total"),
        " ".repeat(width),
        total
    );
}

fn main() -> ExitCode {
    let a = Args::parse();
    let target = match Target::parse(&a.url) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("httptime: {e}");
            return ExitCode::from(64);
        }
    };
    let max_body = match a.max.as_deref().map(parse_size).transpose() {
        Ok(m) => m.unwrap_or(usize::MAX),
        Err(e) => {
            eprintln!("httptime: {e}");
            return ExitCode::from(64);
        }
    };
    let p = Paint(std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none());
    let opts = Opts {
        timeout: Duration::from_secs(a.timeout),
        max_body,
        keep_body: 0,
        method: if a.head { "HEAD" } else { "GET" },
    };
    let mut runs = Vec::new();
    let mut failed = false;
    for i in 0..a.count.max(1) {
        let t = http::probe(&target, &opts);
        if i == 0 || a.count == 1 {
            let ip = t.ip.map(|i| i.to_string()).unwrap_or_else(|| "?".into());
            let tls = match (&t.tls_version, &t.kx) {
                (Some(v), Some(k)) => {
                    let pq = if k.contains("MLKEM") {
                        p.c("32", " post-quantum")
                    } else {
                        String::new()
                    };
                    format!("  {v} {k}{pq}")
                }
                _ => String::new(),
            };
            println!("{} → {ip}{tls}", p.c("1", &target.url()));
        }
        match &t.error {
            None => {
                if a.count == 1 || i == 0 {
                    let st = t.status.unwrap_or(0);
                    let sc = if st < 300 {
                        "32"
                    } else if st < 400 {
                        "33"
                    } else {
                        "31"
                    };
                    let loc = t
                        .location
                        .as_deref()
                        .map(|l| format!(" → {l}"))
                        .unwrap_or_default();
                    let rate = t
                        .download
                        .filter(|d| !d.is_zero() && t.body_bytes > 0)
                        .map(|d| {
                            format!(
                                " at {}/s",
                                bytes((t.body_bytes as f64 / d.as_secs_f64()) as usize)
                            )
                        })
                        .unwrap_or_default();
                    println!(
                        "  {}{loc}   body {}{rate}\n",
                        p.c(
                            sc,
                            &format!("{} {st}", t.version.as_deref().unwrap_or("HTTP"))
                        ),
                        bytes(t.body_bytes)
                    );
                    waterfall(&t, &p, 40);
                }
            }
            Some((phase, e)) => {
                failed = true;
                println!(
                    "  {} after {:.0} ms",
                    p.c("31", &format!("✗ failed at {}: {e}", phase.name())),
                    ms(t.total)
                );
                if i == 0 && a.count == 1 {
                    waterfall(&t, &p, 40);
                }
            }
        }
        runs.push(t);
    }
    if runs.len() > 1 {
        println!(
            "
  {:<24}{:>10}{:>10}{:>10}",
            format!("{} requests", runs.len()),
            "min",
            "median",
            "max"
        );
        let stat = |f: Pick| {
            let mut v: Vec<f64> = runs.iter().filter_map(f).map(ms).collect();
            v.sort_by(|a, b| a.total_cmp(b));
            (!v.is_empty()).then(|| (v[0], v[v.len() / 2], v[v.len() - 1]))
        };
        let rows: [(&str, Pick); 5] = [
            ("DNS lookup", &|t| t.dns),
            ("TCP connect", &|t| t.connect),
            ("TLS handshake", &|t| t.tls),
            ("Server (TTFB)", &|t| t.ttfb),
            ("Total", &|t| t.error.is_none().then_some(t.total)),
        ];
        for (name, f) in rows {
            if let Some((lo, med, hi)) = stat(f) {
                println!("  {name:<24}{lo:>8.1}ms{med:>8.1}ms{hi:>8.1}ms");
            }
        }
        let fails = runs.iter().filter(|t| t.error.is_some()).count();
        if fails > 0 {
            println!("  {}", p.c("31", &format!("{fails}/{} failed", runs.len())));
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("64K"), Ok(65536));
        assert_eq!(parse_size("1.5m"), Ok(1572864));
        assert!(parse_size("lots").is_err());
    }
}
