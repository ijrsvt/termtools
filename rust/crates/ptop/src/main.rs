//! ptop: a process viewer like htop, plus history charts, tree view, live filter,
//! and a security detail pane (code signature, listening ports, connections).
mod inspect;
mod model;
mod ui;

use std::collections::VecDeque;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::crossterm::{event::DisableMouseCapture, event::EnableMouseCapture, execute};
use ratatui::widgets::TableState;
use sysinfo::{
    Networks, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind, Users,
};

use inspect::Inspector;
use model::{Row, SortKey, View};
use ui::{Prompt, Sys, Ui};

#[derive(Parser, Debug)]
#[command(
    name = "ptop",
    version,
    about = "Process viewer: htop, but with history, tree, filter and a security detail pane"
)]
struct Args {
    /// Start with this filter (name, command, user or exact pid)
    filter: Option<String>,
    /// Refresh interval in ms
    #[arg(short = 'd', long, default_value_t = 1000)]
    delay: u64,
    /// Start in tree view
    #[arg(short = 't', long)]
    tree: bool,
    /// Only my processes
    #[arg(short = 'u', long)]
    mine: bool,
}

const HIST: usize = 240;

fn push<T>(q: &mut VecDeque<T>, v: T) {
    q.push_back(v);
    while q.len() > HIST {
        q.pop_front();
    }
}

fn state_char(s: ProcessStatus) -> char {
    match s {
        ProcessStatus::Run => 'R',
        ProcessStatus::Sleep => 'S',
        ProcessStatus::Idle => 'I',
        ProcessStatus::Zombie => 'Z',
        ProcessStatus::Stop => 'T',
        _ => '?',
    }
}

struct Sampler {
    sys: System,
    nets: Networks,
    users: Users,
    me: String,
    last: Instant,
}

impl Sampler {
    fn kind() -> ProcessRefreshKind {
        ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_disk_usage()
            .with_user(UpdateKind::OnlyIfNotSet)
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet)
    }

    fn new() -> Result<Self, String> {
        let mut sys = System::new_all().map_err(|e| format!("{e:?}"))?;
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, Self::kind());
        Ok(Sampler {
            sys,
            nets: Networks::new_with_refreshed_list().map_err(|e| format!("{e:?}"))?,
            users: Users::new_with_refreshed_list().map_err(|e| format!("{e:?}"))?,
            me: std::env::var("USER").unwrap_or_default(),
            last: Instant::now(),
        })
    }

    fn sample(&mut self, s: &mut Sys) -> Vec<Row> {
        let dt = self.last.elapsed().as_secs_f64().max(0.05);
        self.last = Instant::now();
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.sys
            .refresh_processes_specifics(ProcessesToUpdate::All, true, Self::kind());
        self.nets.refresh(true);

        s.cores = self.sys.cpus().iter().map(|c| c.usage()).collect();
        s.cpu = self.sys.global_cpu_usage();
        s.mem_used = self.sys.used_memory();
        s.mem_total = self.sys.total_memory();
        s.swap_used = self.sys.used_swap();
        s.swap_total = self.sys.total_swap();
        if let Ok(l) = System::load_average() {
            s.load = [l.one, l.five, l.fifteen];
        }
        s.uptime = System::uptime().unwrap_or(0);
        s.now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let (mut rx, mut tx) = (0u64, 0u64);
        for (name, n) in self.nets.iter() {
            if name.to_str().is_some_and(|n| n.starts_with("lo")) {
                continue;
            }
            rx += n.received();
            tx += n.transmitted();
        }
        s.rx = rx as f64 / dt;
        s.tx = tx as f64 / dt;
        push(&mut s.cpu_hist, s.cpu as f64);
        push(
            &mut s.mem_hist,
            100.0 * s.mem_used as f64 / s.mem_total.max(1) as f64,
        );
        push(&mut s.rx_hist, s.rx as u64);
        push(&mut s.tx_hist, s.tx as u64);

        self.sys
            .processes()
            .values()
            .map(|p| {
                let user = p
                    .user_id()
                    .and_then(|u| self.users.get_user_by_id(u))
                    .map(|u| u.name().to_string())
                    .unwrap_or_else(|| "?".into());
                let cmd: Vec<String> = p
                    .cmd()
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                let name = p.name().to_string_lossy().into_owned();
                let d = p.disk_usage();
                Row {
                    pid: p.pid().as_u32(),
                    ppid: p.parent().map(|p| p.as_u32()),
                    cmd: if cmd.is_empty() {
                        name.clone()
                    } else {
                        cmd.join(" ")
                    },
                    name,
                    exe: p.exe().map(|e| e.to_path_buf()),
                    mine: user == self.me,
                    root: user == "root",
                    user,
                    cpu: p.cpu_usage(),
                    mem: p.memory(),
                    state: state_char(p.status()),
                    cpu_time: p.accumulated_cpu_time(),
                    start: p.start_time(),
                    io: ((d.read_bytes + d.written_bytes) as f64 / dt) as u64,
                    prefix: String::new(),
                }
            })
            .collect()
    }
}

fn kill(pid: u32, sig: i32) -> Result<(), String> {
    // SAFETY: plain syscall.
    if unsafe { libc::kill(pid as i32, sig) } == 0 {
        Ok(())
    } else {
        let e = std::io::Error::last_os_error();
        Err(match e.raw_os_error() {
            Some(libc::EPERM) => "permission denied (not your process; try `sudo ptop`)".into(),
            Some(libc::ESRCH) => "no such process (already gone)".into(),
            _ => e.to_string(),
        })
    }
}

fn main() -> ExitCode {
    let a = Args::parse();
    let mut sampler = match Sampler::new() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ptop: {e}");
            return ExitCode::from(1);
        }
    };
    let mut sys = Sys {
        host: System::host_name().unwrap_or_default(),
        cores: vec![],
        cpu: 0.0,
        mem_used: 0,
        mem_total: 1,
        swap_used: 0,
        swap_total: 0,
        load: [0.0; 3],
        uptime: 0,
        now: 0,
        rx: 0.0,
        tx: 0.0,
        cpu_hist: VecDeque::new(),
        mem_hist: VecDeque::new(),
        rx_hist: VecDeque::new(),
        tx_hist: VecDeque::new(),
    };
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(250)));
    let mut all = sampler.sample(&mut sys);

    let mut view = View {
        tree: a.tree,
        only_mine: a.mine,
        filter: a.filter.unwrap_or_default(),
        ..Default::default()
    };
    let mut ui = Ui {
        table: TableState::default().with_selected(Some(0)),
        prompt: None,
        detail: false,
        paused: false,
        interval_ms: a.delay.clamp(200, 10_000),
        status: None,
    };
    let mut insp = Inspector::new();
    let mut selected: Option<u32> = None;
    let mut last_sample = Instant::now();
    let mut status_at = Instant::now();

    let mut term = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    let res: std::io::Result<()> = (|| {
        loop {
            if !ui.paused && last_sample.elapsed() >= Duration::from_millis(ui.interval_ms) {
                all = sampler.sample(&mut sys);
                last_sample = Instant::now();
            }
            insp.drain();
            let rows = model::layout(all.clone(), &view);
            // keep the cursor on the same process across refreshes and re-sorts
            let idx = selected
                .and_then(|p| rows.iter().position(|r| r.pid == p))
                .or(ui.table.selected())
                .map(|i| i.min(rows.len().saturating_sub(1)));
            ui.table.select(if rows.is_empty() {
                None
            } else {
                idx.or(Some(0))
            });
            selected = ui.table.selected().and_then(|i| rows.get(i)).map(|r| r.pid);
            if ui.detail
                && let Some(r) = ui.table.selected().and_then(|i| rows.get(i))
            {
                insp.want(r.pid, r.exe.as_deref());
            }
            if ui.status.is_some() && status_at.elapsed() > Duration::from_secs(4) {
                ui.status = None;
            }
            term.draw(|f| ui::draw(f, &sys, &rows, &all, &view, &mut ui, &insp))?;

            let wait = Duration::from_millis(ui.interval_ms)
                .saturating_sub(last_sample.elapsed())
                .min(Duration::from_millis(200));
            if !event::poll(wait)? {
                continue;
            }
            let n = rows.len();
            let page = term
                .size()
                .map(|s| s.height.saturating_sub(16) as usize)
                .unwrap_or(10)
                .max(1);
            let mv = |ui: &mut Ui, sel: &mut Option<u32>, to: usize| {
                if n > 0 {
                    let to = to.min(n - 1);
                    ui.table.select(Some(to));
                    *sel = Some(rows[to].pid);
                }
            };
            let cur = ui.table.selected().unwrap_or(0);
            match event::read()? {
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::ScrollDown => mv(&mut ui, &mut selected, cur + 3),
                    MouseEventKind::ScrollUp => mv(&mut ui, &mut selected, cur.saturating_sub(3)),
                    _ => {}
                },
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
                        break;
                    }
                    match &ui.prompt {
                        Some(Prompt::Filter) => {
                            match k.code {
                                KeyCode::Esc => {
                                    view.filter.clear();
                                    ui.prompt = None;
                                }
                                KeyCode::Enter => ui.prompt = None,
                                KeyCode::Backspace => {
                                    view.filter.pop();
                                }
                                KeyCode::Char(c) => view.filter.push(c),
                                _ => {}
                            }
                            continue;
                        }
                        Some(Prompt::Kill { pid, name, sig }) => {
                            if k.code == KeyCode::Char('y') {
                                let msg = match kill(*pid, *sig) {
                                    Ok(()) => (
                                        format!(
                                            "sent {} to {name} ({pid})",
                                            if *sig == libc::SIGKILL {
                                                "SIGKILL"
                                            } else {
                                                "SIGTERM"
                                            }
                                        ),
                                        false,
                                    ),
                                    Err(e) => (format!("kill {pid}: {e}"), true),
                                };
                                ui.status = Some(msg);
                                status_at = Instant::now();
                            }
                            ui.prompt = None;
                            continue;
                        }
                        None => {}
                    }
                    let mut sort = |key: SortKey| {
                        if view.sort == key {
                            view.reverse = !view.reverse;
                        } else {
                            view.sort = key;
                            view.reverse = false;
                        }
                    };
                    match k.code {
                        KeyCode::Char('q') => break,
                        KeyCode::Esc if ui.detail => ui.detail = false,
                        KeyCode::Esc if !view.filter.is_empty() => view.filter.clear(),
                        KeyCode::Esc => break,
                        KeyCode::Char('/') => ui.prompt = Some(Prompt::Filter),
                        KeyCode::Char('t') => view.tree = !view.tree,
                        KeyCode::Char('u') => view.only_mine = !view.only_mine,
                        KeyCode::Char('c') => sort(SortKey::Cpu),
                        KeyCode::Char('m') => sort(SortKey::Mem),
                        KeyCode::Char('p') => sort(SortKey::Pid),
                        KeyCode::Char('n') => sort(SortKey::Name),
                        KeyCode::Char('T') => sort(SortKey::Time),
                        KeyCode::Char('i') => sort(SortKey::Io),
                        KeyCode::Char(' ') => ui.paused = !ui.paused,
                        KeyCode::Char('+') | KeyCode::Char('=') => {
                            ui.interval_ms = (ui.interval_ms + 250).min(10_000)
                        }
                        KeyCode::Char('-') => {
                            ui.interval_ms = ui.interval_ms.saturating_sub(250).max(250)
                        }
                        KeyCode::Enter | KeyCode::Char('l') => ui.detail = !ui.detail,
                        KeyCode::Char(ch @ ('k' | 'K')) => {
                            if let Some(r) = ui.table.selected().and_then(|i| rows.get(i)) {
                                let sig = if ch == 'K' {
                                    libc::SIGKILL
                                } else {
                                    libc::SIGTERM
                                };
                                ui.prompt = Some(Prompt::Kill {
                                    pid: r.pid,
                                    name: r.name.clone(),
                                    sig,
                                });
                            }
                        }
                        KeyCode::Down => mv(&mut ui, &mut selected, cur + 1),
                        KeyCode::Up => mv(&mut ui, &mut selected, cur.saturating_sub(1)),
                        KeyCode::PageDown => mv(&mut ui, &mut selected, cur + page),
                        KeyCode::PageUp => mv(&mut ui, &mut selected, cur.saturating_sub(page)),
                        KeyCode::Home | KeyCode::Char('g') => mv(&mut ui, &mut selected, 0),
                        KeyCode::End | KeyCode::Char('G') => mv(&mut ui, &mut selected, usize::MAX),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })();
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    if let Err(e) = res {
        eprintln!("ptop: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
