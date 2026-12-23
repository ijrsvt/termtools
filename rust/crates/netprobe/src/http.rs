//! One HTTP(S) request with every phase timed: DNS, TCP, TLS, time-to-first-byte, download.
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Target {
    /// Accepts `example.com`, `http://host:8080/x`, `https://[::1]/`.
    pub fn parse(s: &str) -> Result<Target, String> {
        let s = s.trim();
        let (https, rest) = if let Some(r) = s.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = s.strip_prefix("http://") {
            (false, r)
        } else if s.contains("://") {
            return Err(format!("unsupported scheme in {s:?}"));
        } else {
            (true, s)
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, "/".to_string()),
        };
        let default = if https { 443 } else { 80 };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or("bad IPv6 literal")?;
            let port = after
                .strip_prefix(':')
                .map(|p| p.parse().map_err(|_| "bad port"))
                .transpose()?;
            (h.to_string(), port.unwrap_or(default))
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            (
                h.to_string(),
                p.parse().map_err(|_| format!("bad port {p:?}"))?,
            )
        } else {
            (authority.to_string(), default)
        };
        if host.is_empty() {
            return Err("missing host".into());
        }
        Ok(Target {
            https,
            host,
            port,
            path,
        })
    }

    pub fn url(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        let default = if self.https { 443 } else { 80 };
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default {
            format!("{scheme}://{host}{}", self.path)
        } else {
            format!("{scheme}://{host}:{}{}", self.port, self.path)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Dns,
    Connect,
    Tls,
    Request,
    Response,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Dns => "DNS",
            Phase::Connect => "TCP connect",
            Phase::Tls => "TLS handshake",
            Phase::Request => "sending request",
            Phase::Response => "waiting for response",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Timing {
    pub ip: Option<SocketAddr>,
    pub dns: Option<Duration>,
    pub connect: Option<Duration>,
    pub tls: Option<Duration>,
    pub ttfb: Option<Duration>,
    pub download: Option<Duration>,
    pub total: Duration,
    pub status: Option<u16>,
    pub version: Option<String>,
    pub location: Option<String>,
    pub tls_version: Option<String>,
    /// Negotiated key exchange, e.g. X25519MLKEM768 (post-quantum hybrid) or X25519.
    pub kx: Option<String>,
    pub header_bytes: usize,
    pub body_bytes: usize,
    pub body: Vec<u8>,
    pub error: Option<(Phase, String)>,
}

impl Timing {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.status.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct Opts {
    pub timeout: Duration,
    /// Stop reading the body after this many bytes (0 = headers only: cheap on metered links).
    pub max_body: usize,
    /// Keep up to this many body bytes in `Timing::body`.
    pub keep_body: usize,
    pub method: &'static str,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            timeout: Duration::from_secs(10),
            max_body: usize::MAX,
            keep_body: 0,
            method: "GET",
        }
    }
}

fn tls_config() -> Arc<ClientConfig> {
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut c = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports TLS 1.2/1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        c.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(c)
    })
    .clone()
}

pub fn probe(t: &Target, o: &Opts) -> Timing {
    let start = Instant::now();
    let mut tm = Timing::default();
    let fail = |mut tm: Timing, p: Phase, e: String| {
        tm.error = Some((p, e));
        tm.total = start.elapsed();
        tm
    };

    let ips = match crate::dns::system_resolve(&t.host, o.timeout) {
        Ok((d, ips)) => {
            tm.dns = Some(d);
            ips
        }
        Err(e) => return fail(tm, Phase::Dns, e),
    };
    let ip = *ips.iter().find(|i| i.is_ipv4()).unwrap_or(&ips[0]);
    let addr = SocketAddr::new(ip, t.port);
    tm.ip = Some(addr);

    let left = |s: Instant| {
        o.timeout
            .saturating_sub(s.elapsed())
            .max(Duration::from_millis(50))
    };
    let c0 = Instant::now();
    let tcp = match TcpStream::connect_timeout(&addr, left(start)) {
        Ok(s) => s,
        Err(e) => return fail(tm, Phase::Connect, crate::short_err(&e)),
    };
    tm.connect = Some(c0.elapsed());
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(left(start)));
    let _ = tcp.set_write_timeout(Some(left(start)));

    let host_hdr = if t.port == if t.https { 443 } else { 80 } {
        t.host.clone()
    } else {
        format!("{}:{}", t.host, t.port)
    };
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: termtools-netprobe/0.1\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        o.method, t.path
    );

    if t.https {
        let name = match ServerName::try_from(t.host.clone()) {
            Ok(n) => n,
            Err(e) => return fail(tm, Phase::Tls, e.to_string()),
        };
        let mut conn = match ClientConnection::new(tls_config(), name) {
            Ok(c) => c,
            Err(e) => return fail(tm, Phase::Tls, e.to_string()),
        };
        let mut tcp = tcp;
        let h0 = Instant::now();
        while conn.is_handshaking() {
            if let Err(e) = conn.complete_io(&mut tcp) {
                let msg = e
                    .get_ref()
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| crate::short_err(&e));
                return fail(tm, Phase::Tls, msg);
            }
        }
        tm.tls = Some(h0.elapsed());
        tm.tls_version = conn
            .protocol_version()
            .map(|v| format!("{v:?}").replace("TLSv1_", "TLS 1."));
        tm.kx = conn
            .negotiated_key_exchange_group()
            .map(|g| format!("{:?}", g.name()));
        exchange(StreamOwned::new(conn, tcp), &req, tm, o, start)
    } else {
        exchange(tcp, &req, tm, o, start)
    }
}

fn exchange<S: Read + Write>(
    mut s: S,
    req: &str,
    mut tm: Timing,
    o: &Opts,
    start: Instant,
) -> Timing {
    let r0 = Instant::now();
    if let Err(e) = s.write_all(req.as_bytes()).and_then(|_| s.flush()) {
        tm.error = Some((Phase::Request, crate::short_err(&e)));
        tm.total = start.elapsed();
        return tm;
    }
    let mut buf = vec![0u8; 16 * 1024];
    let mut head: Vec<u8> = Vec::new();
    let mut first: Option<Instant> = None;
    let mut content_len: Option<usize> = None;
    let mut in_body = false;
    loop {
        if in_body
            && (tm.body_bytes >= o.max_body || content_len.is_some_and(|n| tm.body_bytes >= n))
        {
            break;
        }
        let n = match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            // TLS servers often close without close_notify: treat as EOF once we have a response.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && tm.status.is_some() => break,
            Err(e) => {
                tm.error = Some((Phase::Response, crate::short_err(&e)));
                break;
            }
        };
        if first.is_none() {
            first = Some(Instant::now());
            tm.ttfb = Some(r0.elapsed());
        }
        let chunk = &buf[..n];
        if in_body {
            take_body(&mut tm, chunk, o);
            continue;
        }
        head.extend_from_slice(chunk);
        if let Some(i) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&head[..i]).into_owned();
            parse_head(&text, &mut tm, &mut content_len);
            tm.header_bytes = i + 4;
            let rest = head[i + 4..].to_vec();
            in_body = true;
            take_body(&mut tm, &rest, o);
            if o.method == "HEAD" || matches!(tm.status, Some(204 | 304)) {
                break;
            }
        } else if head.len() > 64 * 1024 {
            tm.error = Some((Phase::Response, "headers too large".into()));
            break;
        }
    }
    if tm.status.is_none() && tm.error.is_none() {
        tm.error = Some((Phase::Response, "no HTTP response".into()));
    }
    if let Some(f) = first {
        tm.download = Some(f.elapsed());
    }
    tm.total = start.elapsed();
    tm
}

fn take_body(tm: &mut Timing, chunk: &[u8], o: &Opts) {
    let keep = o.keep_body.saturating_sub(tm.body.len()).min(chunk.len());
    tm.body.extend_from_slice(&chunk[..keep]);
    tm.body_bytes += chunk.len();
}

fn parse_head(text: &str, tm: &mut Timing, content_len: &mut Option<usize>) {
    let mut lines = text.split("\r\n");
    if let Some(status) = lines.next() {
        let mut it = status.split_whitespace();
        tm.version = it.next().map(str::to_string);
        tm.status = it.next().and_then(|c| c.parse().ok());
    }
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "location" => tm.location = Some(v.trim().to_string()),
                "content-length" => *content_len = v.trim().parse().ok(),
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Captive {
    /// The OS's own probe page came back untouched.
    Online,
    /// Something intercepted it: a login / payment page.
    Portal {
        status: Option<u16>,
        location: Option<String>,
    },
    /// Couldn't even reach it.
    Unreachable(String),
}

/// Apple's captive-portal check (same URL macOS uses).
pub fn captive_check(timeout: Duration) -> Captive {
    let t = Target {
        https: false,
        host: "captive.apple.com".into(),
        port: 80,
        path: "/hotspot-detect.html".into(),
    };
    let r = probe(
        &t,
        &Opts {
            timeout,
            max_body: 4096,
            keep_body: 4096,
            method: "GET",
        },
    );
    if let Some((p, e)) = &r.error
        && r.status.is_none()
    {
        return Captive::Unreachable(format!("{}: {e}", p.name()));
    }
    let body = String::from_utf8_lossy(&r.body);
    if r.status == Some(200) && body.contains("<TITLE>Success</TITLE>") {
        Captive::Online
    } else {
        Captive::Portal {
            status: r.status,
            location: r.location,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parse_targets() {
        let t = Target::parse("example.com").unwrap();
        assert_eq!(
            (t.https, t.host.as_str(), t.port, t.path.as_str()),
            (true, "example.com", 443, "/")
        );
        let t = Target::parse("http://h:8080/a?b").unwrap();
        assert_eq!(
            (t.https, t.host.as_str(), t.port, t.path.as_str()),
            (false, "h", 8080, "/a?b")
        );
        let t = Target::parse("https://[::1]:8443/").unwrap();
        assert_eq!((t.host.as_str(), t.port), ("::1", 8443));
        assert_eq!(t.url(), "https://[::1]:8443/");
        assert!(Target::parse("ftp://x").is_err());
    }

    #[test]
    fn local_http() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut b = [0u8; 1024];
            let _ = s.read(&mut b);
            s.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://portal.example/login\r\nContent-Length: 5\r\n\r\nhello").unwrap();
        });
        let t = Target::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let r = probe(
            &t,
            &Opts {
                keep_body: 100,
                ..Default::default()
            },
        );
        assert!(r.ok(), "{r:?}");
        assert_eq!(r.status, Some(302));
        assert_eq!(r.location.as_deref(), Some("http://portal.example/login"));
        assert_eq!(r.body, b"hello");
        assert!(r.connect.is_some() && r.ttfb.is_some());
    }

    #[test]
    fn refused_is_connect_error() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port(); // closed on drop
        let r = probe(
            &Target::parse(&format!("http://127.0.0.1:{port}/")).unwrap(),
            &Opts::default(),
        );
        assert_eq!(r.error.map(|e| e.0), Some(Phase::Connect));
    }
}
