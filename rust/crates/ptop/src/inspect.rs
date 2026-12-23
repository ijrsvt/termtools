//! Slow per-process lookups (code signature, sockets), run off the UI thread and cached.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sig {
    /// Apple platform binary (Software Signing).
    Apple,
    AppStore,
    DeveloperId(String),
    Development(String),
    AdHoc,
    Unsigned,
    Other(String),
    /// The executable is gone from disk while the process still runs.
    Missing,
    Error(String),
}

impl Sig {
    pub fn text(&self) -> String {
        match self {
            Sig::Apple => "Apple (platform binary)".into(),
            Sig::AppStore => "Mac App Store".into(),
            Sig::DeveloperId(n) => format!("Developer ID: {n}"),
            Sig::Development(n) => format!("development cert: {n}"),
            Sig::AdHoc => "ad-hoc (no identity)".into(),
            Sig::Unsigned => "UNSIGNED".into(),
            Sig::Other(a) => a.clone(),
            Sig::Missing => "binary deleted from disk".into(),
            Sig::Error(e) => format!("? {e}"),
        }
    }
    /// 0 trusted, 1 ok, 2 worth a look
    pub fn level(&self) -> u8 {
        match self {
            Sig::Apple | Sig::AppStore | Sig::DeveloperId(_) => 0,
            Sig::Development(_) | Sig::Other(_) | Sig::AdHoc | Sig::Error(_) => 1,
            Sig::Unsigned | Sig::Missing => 2,
        }
    }
}

pub fn parse_codesign(out: &str) -> Sig {
    if out.contains("not signed at all") {
        return Sig::Unsigned;
    }
    if out.lines().any(|l| l.trim() == "Signature=adhoc") {
        return Sig::AdHoc;
    }
    let Some(auth) = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("Authority="))
    else {
        return Sig::Error(out.lines().last().unwrap_or("no output").trim().to_string());
    };
    if let Some(n) = auth.strip_prefix("Developer ID Application: ") {
        Sig::DeveloperId(n.to_string())
    } else if let Some(n) = auth.strip_prefix("Apple Development: ") {
        Sig::Development(n.to_string())
    } else if auth.ends_with("Software Signing") || out.contains("Platform identifier=") {
        // "Software Signing" (older macOS) / "macOS Software Signing" (newer); platform binaries carry a Platform identifier
        Sig::Apple
    } else if auth.starts_with("Apple Mac OS Application Signing") {
        Sig::AppStore
    } else {
        Sig::Other(auth.to_string())
    }
}

fn codesign(exe: &Path) -> Sig {
    if !exe.exists() {
        return Sig::Missing;
    }
    match Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=2"])
        .arg(exe)
        .output()
    {
        Ok(o) => parse_codesign(&String::from_utf8_lossy(&o.stderr)),
        Err(e) => Sig::Error(e.to_string()),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Socks {
    pub listen: Vec<String>,
    /// (proto, endpoints, state)
    pub conns: Vec<(String, String, String)>,
    /// lsof gave nothing back (no sockets, or another user's process without sudo).
    pub empty: bool,
}

/// Parse `lsof -F PnT` output.
pub fn parse_lsof(out: &str) -> Socks {
    let mut s = Socks::default();
    let (mut proto, mut name, mut state) = (String::new(), String::new(), String::new());
    let flush = |proto: &mut String, name: &mut String, state: &mut String, s: &mut Socks| {
        if !name.is_empty() {
            if state == "LISTEN" {
                s.listen.push(format!("{proto} {name}"));
            } else if proto == "UDP" && !name.contains("->") {
                s.listen.push(format!("UDP {name}"));
            } else {
                s.conns.push((proto.clone(), name.clone(), state.clone()));
            }
        }
        proto.clear();
        name.clear();
        state.clear();
    };
    for l in out.lines() {
        let (tag, val) = l.split_at(l.len().min(1));
        match tag {
            "f" => flush(&mut proto, &mut name, &mut state, &mut s),
            "P" => proto = val.to_string(),
            "n" => name = val.to_string(),
            "T" => {
                if let Some(st) = val.strip_prefix("ST=") {
                    state = st.to_string();
                }
            }
            _ => {}
        }
    }
    flush(&mut proto, &mut name, &mut state, &mut s);
    s.listen.sort();
    s.listen.dedup();
    s.empty = s.listen.is_empty() && s.conns.is_empty();
    s
}

fn sockets(pid: u32) -> Socks {
    match Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-p", &pid.to_string(), "-i", "-FPnT"])
        .output()
    {
        Ok(o) => parse_lsof(&String::from_utf8_lossy(&o.stdout)),
        Err(_) => Socks {
            empty: true,
            ..Default::default()
        },
    }
}

enum Msg {
    Sig(PathBuf, Sig),
    Socks(u32, Socks),
}

pub struct Inspector {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pub sigs: HashMap<PathBuf, Sig>,
    pub socks: HashMap<u32, (Instant, Socks)>,
    pending_sig: HashSet<PathBuf>,
    pending_sock: HashSet<u32>,
}

const SOCK_TTL: Duration = Duration::from_secs(3);

impl Inspector {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        Inspector {
            tx,
            rx,
            sigs: HashMap::new(),
            socks: HashMap::new(),
            pending_sig: HashSet::new(),
            pending_sock: HashSet::new(),
        }
    }

    /// Ask for fresh info about a process; results show up after `drain`.
    pub fn want(&mut self, pid: u32, exe: Option<&Path>) {
        if let Some(exe) = exe
            && !self.sigs.contains_key(exe)
            && self.pending_sig.insert(exe.to_path_buf())
        {
            let (tx, exe) = (self.tx.clone(), exe.to_path_buf());
            thread::spawn(move || {
                let s = codesign(&exe);
                let _ = tx.send(Msg::Sig(exe, s));
            });
        }
        let stale = self
            .socks
            .get(&pid)
            .is_none_or(|(t, _)| t.elapsed() > SOCK_TTL);
        if stale && self.pending_sock.insert(pid) {
            let tx = self.tx.clone();
            thread::spawn(move || {
                let _ = tx.send(Msg::Socks(pid, sockets(pid)));
            });
        }
    }

    pub fn drain(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Sig(p, s) => {
                    self.pending_sig.remove(&p);
                    self.sigs.insert(p, s);
                }
                Msg::Socks(pid, s) => {
                    self.pending_sock.remove(&pid);
                    self.socks.insert(pid, (Instant::now(), s));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures() {
        assert_eq!(
            parse_codesign(
                "Executable=/bin/ls\nIdentifier=com.apple.ls\nAuthority=Software Signing\nAuthority=Apple Code Signing Certification Authority\n"
            ),
            Sig::Apple
        );
        assert_eq!(
            parse_codesign(
                "Authority=Developer ID Application: Mitchell Hashimoto (24VZTF6M5V)\nAuthority=Developer ID Certification Authority\n"
            ),
            Sig::DeveloperId("Mitchell Hashimoto (24VZTF6M5V)".into())
        );
        assert_eq!(
            parse_codesign("Executable=/x\nSignature=adhoc\nTeamIdentifier=not set\n"),
            Sig::AdHoc
        );
        assert_eq!(
            parse_codesign("/tmp/x: code object is not signed at all\n"),
            Sig::Unsigned
        );
    }

    #[test]
    fn real_binaries() {
        assert_eq!(codesign(Path::new("/bin/ls")), Sig::Apple);
        assert_eq!(codesign(Path::new("/nonexistent/bin")), Sig::Missing);
    }

    #[test]
    fn lsof() {
        let out = "p812\nf12\nPTCP\nn*:7000\nTST=LISTEN\nTQR=0\nf13\nPTCP\nn192.168.4.27:51234->140.82.114.3:443\nTST=ESTABLISHED\nf14\nPUDP\nn*:5353\nf15\nPTCP\nn127.0.0.1:7000\nTST=LISTEN\n";
        let s = parse_lsof(out);
        assert_eq!(s.listen, ["TCP *:7000", "TCP 127.0.0.1:7000", "UDP *:5353"]);
        assert_eq!(
            s.conns,
            [(
                "TCP".into(),
                "192.168.4.27:51234->140.82.114.3:443".into(),
                "ESTABLISHED".into()
            )]
        );
        assert!(!s.empty);
        assert!(parse_lsof("").empty);
    }

    #[test]
    fn inspector_roundtrip() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let mut i = Inspector::new();
        let pid = std::process::id();
        let t = Instant::now();
        while (i.sigs.is_empty() || !i.socks.contains_key(&pid))
            && t.elapsed() < Duration::from_secs(5)
        {
            i.want(pid, Some(Path::new("/bin/ls")));
            i.drain();
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(i.sigs.get(Path::new("/bin/ls")), Some(&Sig::Apple));
        assert!(
            i.socks[&pid]
                .1
                .listen
                .iter()
                .any(|x| x.ends_with(&format!(":{port}")))
        );
    }

    #[test]
    fn own_socket_visible() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let s = sockets(std::process::id());
        assert!(
            s.listen.iter().any(|x| x.ends_with(&format!(":{port}"))),
            "{s:?}"
        );
    }
}
