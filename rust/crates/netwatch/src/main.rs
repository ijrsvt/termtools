//! netwatch: is it the website, the Wi-Fi, or is the internet just dead?
//!
//! Probes every layer continuously (link, router, captive portal, DNS, internet, sites)
//! and says in one line which one is broken. `--once` prints a one-shot diagnosis.
mod state;
mod ui;

use std::io::IsTerminal;
use std::net::IpAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use netprobe::{dns, http, link, ping};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;

use state::{Health, Probe, Series, Site, State};

const DEFAULT_SITES: [&str; 3] = [
    "https://www.google.com/",
    "https://github.com/",
    "https://www.wikipedia.org/",
];
const ANCHORS: [(&str, &str); 3] = [
    ("1.1.1.1", "1.1.1.1:443"),
    ("8.8.8.8", "8.8.8.8:443"),
    ("9.9.9.9", "9.9.9.9:443"),
];
const PUBLIC_DNS: &str = "1.1.1.1";

#[derive(Parser, Debug)]
#[command(
    name = "netwatch",
    version,
    about = "Live network diagnosis: is it the site, the Wi-Fi, or the internet?"
)]
struct Args {
    /// Websites to watch (default: google, github, wikipedia; or $NETWATCH_SITES, comma-separated)
    sites: Vec<String>,
    /// Print a one-shot diagnosis and exit (exit code 0 ok, 1 degraded, 2 down)
    #[arg(long)]
    once: bool,
    /// Seconds between website checks (they only fetch headers, to spare metered links)
    #[arg(long, default_value_t = 10)]
    site_every: u64,
}

struct Shared {
    st: Mutex<State>,
    generation: Mutex<u64>,
    cv: Condvar,
    paused: AtomicBool,
    next_id: AtomicU64,
}

impl Shared {
    /// Sleep for `d`, or until someone presses `r`.
    fn sleep(&self, d: Duration) {
        let g = self.generation.lock().unwrap();
        let g0 = *g;
        let _ = self.cv.wait_timeout_while(g, d, |g| *g == g0);
    }
    fn kick(&self) {
        *self.generation.lock().unwrap() += 1;
        self.cv.notify_all();
    }
    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// ----------------------------------------------------------------------------- probes
// Each step does its network I/O with the lock released, then records the result.

struct LinkPrev(Option<(String, u64, u64, Instant)>);

fn step_link(sh: &Shared, prev: &mut LinkPrev) {
    let ifaces = link::interfaces();
    let gw = link::default_gateway();
    let p = link::primary(&ifaces, gw.as_ref()).cloned();
    let mut st = sh.st();
    if let Some(p) = &p {
        let now = Instant::now();
        if let Some((name, rx, tx, t)) = &prev.0
            && *name == p.name
        {
            let dt = now.duration_since(*t).as_secs_f64().max(0.05);
            // macOS counters are 32-bit: wrap-safe delta
            let drx = (p.rx_bytes as u32).wrapping_sub(*rx as u32) as f64 / dt;
            let dtx = (p.tx_bytes as u32).wrapping_sub(*tx as u32) as f64 / dt;
            st.rx_rate.push_back(drx);
            st.tx_rate.push_back(dtx);
            while st.rx_rate.len() > 600 {
                st.rx_rate.pop_front();
                st.tx_rate.pop_front();
            }
        }
        prev.0 = Some((p.name.clone(), p.rx_bytes, p.tx_bytes, now));
    }
    st.ifaces = ifaces;
    st.gw = gw;
    st.primary = p;
    st.link_checked = true;
}

fn step_router(sh: &Shared) {
    let gw = sh.st().gw.as_ref().and_then(|g| g.addr);
    if let Some(a) = gw {
        let r = ping::host_alive(a, Duration::from_millis(1500));
        sh.st().router.push(r);
    }
}

fn step_anchor(sh: &Shared, i: usize) {
    let addr = sh.st().anchors[i].addr;
    let r = ping::tcp(addr, Duration::from_secs(2));
    sh.st().anchors[i].s.push(r);
}

fn step_dns(sh: &Shared) {
    let name = dns::cache_busting_name();
    let sys = dns::system_nameservers().into_iter().next();
    let pub_ip: IpAddr = PUBLIC_DNS.parse().unwrap();
    let t = Duration::from_secs(2);
    let rs = sys.map(|s| dns::query(s, &name, t).map(|(d, _)| d));
    let rp = dns::query(pub_ip, &name, t).map(|(d, _)| d);
    let mut st = sh.st();
    st.dns_sys_server = sys;
    match rs {
        Some(r) => st.dns_sys.push(r),
        None => st.dns_sys.push(Err("no nameserver configured".into())),
    }
    st.dns_pub.push(rp);
}

fn step_captive(sh: &Shared) {
    let c = http::captive_check(Duration::from_secs(6));
    sh.st().captive = Some(c);
}

/// Returns false if the site was deleted.
fn step_site(sh: &Shared, id: u64) -> bool {
    let Some(target) = sh
        .st()
        .sites
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.target.clone())
    else {
        return false;
    };
    let t = http::probe(
        &target,
        &http::Opts {
            timeout: Duration::from_secs(15),
            max_body: 0,
            keep_body: 0,
            method: "GET",
        },
    );
    let mut st = sh.st();
    let Some(site) = st.sites.iter_mut().find(|s| s.id == id) else {
        return false;
    };
    site.s.push(if t.ok() {
        Ok(t.total)
    } else {
        Err(t.error.as_ref().map(|e| e.1.clone()).unwrap_or_default())
    });
    site.last = Some(t);
    true
}

fn every(sh: &Arc<Shared>, period: Duration, mut f: impl FnMut(&Shared) -> bool + Send + 'static) {
    let sh = sh.clone();
    thread::spawn(move || {
        loop {
            if !sh.paused.load(Ordering::Relaxed) && !f(&sh) {
                break;
            }
            sh.sleep(period);
        }
    });
}

fn add_site(sh: &Arc<Shared>, target: http::Target, period: Duration) {
    let id = sh.next_id.fetch_add(1, Ordering::Relaxed);
    sh.st().sites.push(Site {
        id,
        target,
        s: Series::default(),
        last: None,
    });
    every(sh, period, move |sh| step_site(sh, id));
}

fn start_all(sh: &Arc<Shared>, targets: Vec<http::Target>, site_every: Duration) {
    let mut prev = LinkPrev(None);
    every(sh, Duration::from_secs(1), move |sh| {
        step_link(sh, &mut prev);
        true
    });
    every(sh, Duration::from_secs(1), |sh| {
        step_router(sh);
        true
    });
    for i in 0..ANCHORS.len() {
        every(sh, Duration::from_secs(2), move |sh| {
            step_anchor(sh, i);
            true
        });
    }
    every(sh, Duration::from_secs(3), |sh| {
        step_dns(sh);
        true
    });
    every(sh, Duration::from_secs(15), |sh| {
        step_captive(sh);
        true
    });
    for t in targets {
        add_site(sh, t, site_every);
    }
}

// ----------------------------------------------------------------------------- helpers

fn hms() -> String {
    // SAFETY: localtime_r writes into our zeroed tm.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

fn parse_sites(args: &[String]) -> Result<Vec<http::Target>, String> {
    let env = std::env::var("NETWATCH_SITES").unwrap_or_default();
    let list: Vec<String> = if !args.is_empty() {
        args.to_vec()
    } else if !env.trim().is_empty() {
        env.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        DEFAULT_SITES.iter().map(|s| s.to_string()).collect()
    };
    list.iter().map(|s| http::Target::parse(s)).collect()
}

// ----------------------------------------------------------------------------- --once

fn once(sh: &Arc<Shared>, targets: Vec<http::Target>) -> ExitCode {
    step_link(sh, &mut LinkPrev(None));
    for t in targets {
        let id = sh.next_id.fetch_add(1, Ordering::Relaxed);
        sh.st().sites.push(Site {
            id,
            target: t,
            s: Series::default(),
            last: None,
        });
    }
    let ids: Vec<u64> = sh.st().sites.iter().map(|s| s.id).collect();
    thread::scope(|s| {
        s.spawn(|| {
            for _ in 0..3 {
                step_router(sh);
                thread::sleep(Duration::from_millis(200));
            }
        });
        for i in 0..ANCHORS.len() {
            s.spawn(move || {
                for _ in 0..3 {
                    step_anchor(sh, i);
                    thread::sleep(Duration::from_millis(200));
                }
            });
        }
        s.spawn(|| {
            step_dns(sh);
            step_dns(sh);
        });
        s.spawn(|| step_captive(sh));
        for id in ids {
            s.spawn(move || step_site(sh, id));
        }
    });

    let st = sh.st();
    let vd = st.verdict();
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let paint = |h: Health, s: &str| -> String {
        if !color {
            return s.to_string();
        }
        let c = match h {
            Health::Good => "32",
            Health::Warn => "33",
            Health::Bad => "31",
            Health::Unknown => "90",
        };
        format!("\x1b[{c}m{s}\x1b[0m")
    };
    let mark = |h: Health| match h {
        Health::Good => "✓",
        Health::Warn => "!",
        Health::Bad => "✗",
        Health::Unknown => "?",
    };
    println!("netwatch  {}", hms());
    for (name, h, txt) in st.layers() {
        println!("  {} {:<9} {}", paint(h, mark(h)), name, txt);
    }
    for s in &st.sites {
        let line = match &s.last {
            Some(t) if t.ok() => {
                let pq = if t.kx.as_deref().is_some_and(|k| k.contains("MLKEM")) {
                    ", post-quantum TLS"
                } else {
                    ""
                };
                paint(
                    Health::Good,
                    &format!(
                        "{} {:.0} ms (ttfb {:.0} ms{pq})",
                        t.status.unwrap_or(0),
                        netprobe::ms(t.total),
                        t.ttfb.map(netprobe::ms).unwrap_or(0.0)
                    ),
                )
            }
            Some(t) => {
                let (p, e) = t
                    .error
                    .as_ref()
                    .map(|(p, e)| (p.name(), e.as_str()))
                    .unwrap_or(("?", "?"));
                paint(Health::Bad, &format!("failed at {p}: {e}"))
            }
            None => "not checked".into(),
        };
        println!("      {:<28} {line}", s.target.host);
    }
    println!(
        "\n{}  {}",
        paint(vd.h, &format!("▶ {}", vd.head)),
        vd.detail
    );
    ExitCode::from(match vd.h {
        Health::Good => 0,
        Health::Warn => 1,
        Health::Bad => 2,
        Health::Unknown => 3,
    })
}

// ----------------------------------------------------------------------------- TUI

fn main() -> ExitCode {
    let args = Args::parse();
    let targets = match parse_sites(&args.sites) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("netwatch: {e}");
            return ExitCode::from(64);
        }
    };
    let st = State {
        anchors: ANCHORS
            .iter()
            .map(|(n, a)| Probe {
                name: n.to_string(),
                addr: a.parse().unwrap(),
                s: Series::default(),
            })
            .collect(),
        ..Default::default()
    };
    let sh = Arc::new(Shared {
        st: Mutex::new(st),
        generation: Mutex::new(0),
        cv: Condvar::new(),
        paused: AtomicBool::new(false),
        next_id: AtomicU64::new(1),
    });

    if args.once {
        return once(&sh, targets);
    }
    let site_every = Duration::from_secs(args.site_every.max(1));
    start_all(&sh, targets, site_every);

    let mut term = ratatui::init();
    let mut ui = ui::Ui {
        table: TableState::default(),
        input: None,
        paused: false,
        clock: hms(),
    };
    let mut last_head = String::new();
    let res: std::io::Result<()> = (|| {
        loop {
            {
                let mut st = sh.st();
                let vd = st.verdict();
                if vd.head != last_head {
                    st.events
                        .push_front((hms(), vd.h, format!("{}: {}", vd.head, vd.detail)));
                    st.events.truncate(100);
                    last_head = vd.head.clone();
                }
                ui.clock = hms();
                term.draw(|f| ui::draw(f, &st, &vd, &mut ui))?;
            }
            if !event::poll(Duration::from_millis(250))? {
                continue;
            }
            let Event::Key(k) = event::read()? else {
                continue;
            };
            if k.kind != KeyEventKind::Press {
                continue;
            }
            if let Some(buf) = ui.input.as_mut() {
                match k.code {
                    KeyCode::Esc => ui.input = None,
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Enter => {
                        let s = ui.input.take().unwrap_or_default();
                        match http::Target::parse(&s) {
                            Ok(t) => add_site(&sh, t, site_every),
                            Err(e) => sh.st().events.push_front((
                                hms(),
                                Health::Warn,
                                format!("can't add {s:?}: {e}"),
                            )),
                        }
                    }
                    KeyCode::Char(c) => buf.push(c),
                    _ => {}
                }
                continue;
            }
            let n = sh.st().sites.len();
            match k.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => break,
                KeyCode::Char('r') => sh.kick(),
                KeyCode::Char('a') => ui.input = Some(String::new()),
                KeyCode::Char('p') => {
                    ui.paused = !ui.paused;
                    sh.paused.store(ui.paused, Ordering::Relaxed);
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    if let Some(i) = ui.table.selected().filter(|&i| i < n) {
                        sh.st().sites.remove(i);
                        if i + 1 >= n {
                            ui.table.select(i.checked_sub(1));
                        }
                    }
                }
                KeyCode::Down | KeyCode::Char('j') if n > 0 => ui
                    .table
                    .select(Some(ui.table.selected().map_or(0, |i| (i + 1).min(n - 1)))),
                KeyCode::Up | KeyCode::Char('k') if n > 0 => ui
                    .table
                    .select(Some(ui.table.selected().map_or(0, |i| i.saturating_sub(1)))),
                _ => {}
            }
        }
        Ok(())
    })();
    ratatui::restore();
    if let Err(e) = res {
        eprintln!("netwatch: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
