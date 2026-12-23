//! Process rows, sorting, filtering and tree layout. Pure data: no sysinfo, no UI.
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Clone, Debug, Default)]
pub struct Row {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub name: String,
    pub cmd: String,
    pub exe: Option<PathBuf>,
    pub user: String,
    pub mine: bool,
    pub root: bool,
    pub cpu: f32,
    pub mem: u64,
    pub state: char,
    /// Accumulated CPU time, ms.
    pub cpu_time: u64,
    /// Seconds since epoch.
    pub start: u64,
    /// Bytes read + written since the last refresh.
    pub io: u64,
    /// Tree glyphs, filled in by `layout` in tree mode.
    pub prefix: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Cpu,
    Mem,
    Pid,
    Name,
    Time,
    Io,
}

impl SortKey {
    /// Natural direction: numbers biggest-first, names/pids ascending.
    fn desc(self) -> bool {
        !matches!(self, SortKey::Pid | SortKey::Name)
    }
}

pub struct View {
    pub sort: SortKey,
    pub reverse: bool,
    pub tree: bool,
    pub filter: String,
    pub only_mine: bool,
}

impl Default for View {
    fn default() -> Self {
        View {
            sort: SortKey::Cpu,
            reverse: false,
            tree: false,
            filter: String::new(),
            only_mine: false,
        }
    }
}

fn cmp(a: &Row, b: &Row, v: &View) -> std::cmp::Ordering {
    let o = match v.sort {
        SortKey::Cpu => a.cpu.total_cmp(&b.cpu),
        SortKey::Mem => a.mem.cmp(&b.mem),
        SortKey::Pid => a.pid.cmp(&b.pid),
        SortKey::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        SortKey::Time => a.cpu_time.cmp(&b.cpu_time),
        SortKey::Io => a.io.cmp(&b.io),
    }
    .then(a.pid.cmp(&b.pid));
    let o = if v.sort.desc() { o.reverse() } else { o };
    if v.reverse { o.reverse() } else { o }
}

fn matches(r: &Row, f: &str) -> bool {
    f.is_empty()
        || r.name.to_lowercase().contains(f)
        || r.cmd.to_lowercase().contains(f)
        || r.user.to_lowercase().contains(f)
        || r.pid.to_string() == f
}

/// Filter + sort (flat), or filter + tree (matches keep their ancestors so context stays visible).
pub fn layout(mut rows: Vec<Row>, v: &View) -> Vec<Row> {
    let f = v.filter.to_lowercase();
    let keep = |r: &Row| matches(r, &f) && (!v.only_mine || r.mine);
    if !v.tree {
        rows.retain(keep);
        rows.sort_by(|a, b| cmp(a, b, v));
        return rows;
    }

    let by_pid: HashMap<u32, usize> = rows.iter().enumerate().map(|(i, r)| (r.pid, i)).collect();
    let mut visible = vec![false; rows.len()];
    for (i, r) in rows.iter().enumerate() {
        if keep(r) {
            // walk up, marking ancestors (bounded, in case of a pid cycle)
            let mut cur = Some(i);
            let mut hops = 0;
            while let Some(c) = cur {
                if visible[c] || hops > 64 {
                    break;
                }
                visible[c] = true;
                cur = rows[c]
                    .ppid
                    .and_then(|p| by_pid.get(&p).copied())
                    .filter(|&p| p != c);
                hops += 1;
            }
        }
    }
    let mut kids: HashMap<Option<u32>, Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        if !visible[i] {
            continue;
        }
        let parent = r
            .ppid
            .filter(|p| *p != r.pid && by_pid.get(p).is_some_and(|&j| visible[j]));
        kids.entry(parent).or_default().push(i);
    }
    for list in kids.values_mut() {
        list.sort_by(|&a, &b| cmp(&rows[a], &rows[b], v));
    }

    let mut order = Vec::with_capacity(rows.len());
    // iterative DFS: (index, prefix for its children, glyph for itself)
    let mut stack: Vec<(usize, String, String)> = Vec::new();
    let roots = kids.get(&None).cloned().unwrap_or_default();
    for &r in roots.iter().rev() {
        stack.push((r, String::new(), String::new()));
    }
    while let Some((i, child_prefix, glyph)) = stack.pop() {
        order.push((i, glyph));
        if let Some(ch) = kids.get(&Some(rows[i].pid)) {
            for (k, &c) in ch.iter().enumerate().rev() {
                let last = k + 1 == ch.len();
                let g = format!("{child_prefix}{}", if last { "└─ " } else { "├─ " });
                let p = format!("{child_prefix}{}", if last { "   " } else { "│  " });
                stack.push((c, p, g));
            }
        }
    }
    let mut slots: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|(i, g)| {
            let mut r = slots[i].take()?;
            r.prefix = g;
            Some(r)
        })
        .collect()
}

/// "launchd(1) › Ghostty(812) › zsh(901)" for the selected process.
pub fn ancestry(rows: &[Row], pid: u32) -> String {
    let by: HashMap<u32, &Row> = rows.iter().map(|r| (r.pid, r)).collect();
    let mut chain = Vec::new();
    let mut cur = by.get(&pid).and_then(|r| r.ppid);
    while let Some(p) = cur {
        let Some(r) = by.get(&p) else { break };
        chain.push(format!("{}({})", r.name, r.pid));
        if chain.len() > 32 || r.ppid == Some(p) {
            break;
        }
        cur = r.ppid;
    }
    chain.reverse();
    chain.join(" › ")
}

pub fn bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let (mut v, mut i) = (n as f64, 0);
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n}B")
    } else if v < 10.0 {
        format!("{v:.1}{}", U[i])
    } else {
        format!("{v:.0}{}", U[i])
    }
}

/// CPU time as h:mm:ss or m:ss.cc
pub fn cpu_time(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}.{:02}", s / 60, s % 60, (ms % 1000) / 10)
    }
}

pub fn ago(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h{:02}m", s / 3600, (s / 60) % 60),
        s => format!("{}d{}h", s / 86400, (s / 3600) % 24),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(pid: u32, ppid: Option<u32>, name: &str, cpu: f32) -> Row {
        Row {
            pid,
            ppid,
            name: name.into(),
            cmd: name.into(),
            user: "me".into(),
            mine: pid != 1,
            cpu,
            ..Default::default()
        }
    }
    fn sample() -> Vec<Row> {
        vec![
            r(1, None, "launchd", 0.1),
            r(10, Some(1), "ghostty", 5.0),
            r(11, Some(10), "zsh", 0.0),
            r(12, Some(11), "cargo", 90.0),
            r(20, Some(1), "Finder", 1.0),
            r(13, Some(10), "zsh", 0.2),
        ]
    }

    #[test]
    fn flat_sort() {
        let v = View::default();
        let names: Vec<_> = layout(sample(), &v).into_iter().map(|r| r.name).collect();
        assert_eq!(
            names,
            ["cargo", "ghostty", "Finder", "zsh", "launchd", "zsh"]
        );
        let v = View {
            sort: SortKey::Pid,
            ..Default::default()
        };
        let pids: Vec<_> = layout(sample(), &v).into_iter().map(|r| r.pid).collect();
        assert_eq!(pids, [1, 10, 11, 12, 13, 20]);
    }

    #[test]
    fn tree_and_filter() {
        let v = View {
            tree: true,
            sort: SortKey::Pid,
            ..Default::default()
        };
        let t: Vec<_> = layout(sample(), &v)
            .into_iter()
            .map(|r| format!("{}{}", r.prefix, r.name))
            .collect();
        assert_eq!(
            t,
            [
                "launchd",
                "├─ ghostty",
                "│  ├─ zsh",
                "│  │  └─ cargo",
                "│  └─ zsh",
                "└─ Finder"
            ]
        );

        let v = View {
            tree: true,
            sort: SortKey::Pid,
            filter: "CARGO".into(),
            ..Default::default()
        };
        let t: Vec<_> = layout(sample(), &v).into_iter().map(|r| r.name).collect();
        assert_eq!(
            t,
            ["launchd", "ghostty", "zsh", "cargo"],
            "match keeps its ancestors"
        );

        let v = View {
            only_mine: true,
            ..Default::default()
        };
        assert!(layout(sample(), &v).iter().all(|r| r.pid != 1));
    }

    #[test]
    fn helpers() {
        assert_eq!(
            ancestry(&sample(), 12),
            "launchd(1) › ghostty(10) › zsh(11)"
        );
        assert_eq!(bytes(1536), "1.5K");
        assert_eq!(bytes(3 * 1024 * 1024 * 1024), "3.0G");
        assert_eq!(cpu_time(61_230), "1:01.23");
        assert_eq!(cpu_time(3_725_000), "1:02:05");
        assert_eq!(ago(90_000), "1d1h");
    }
}
