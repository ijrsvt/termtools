//! DNS: the system resolver (getaddrinfo, with a timeout) and raw UDP queries
//! straight to a server, so we can tell "DNS is broken" apart from "internet is down".
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// System resolver with a timeout (getaddrinfo itself has none).
/// Note: macOS caches answers, so this can succeed briefly after the network dies.
pub fn system_resolve(host: &str, timeout: Duration) -> Result<(Duration, Vec<IpAddr>), String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok((Duration::ZERO, vec![ip]));
    }
    let (tx, rx) = mpsc::channel();
    let h = host.to_string();
    let t = Instant::now();
    std::thread::spawn(move || {
        let _ = tx.send(
            (h.as_str(), 0)
                .to_socket_addrs()
                .map(|i| i.map(|a| a.ip()).collect::<Vec<_>>()),
        );
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(v)) if !v.is_empty() => Ok((t.elapsed(), v)),
        Ok(Ok(_)) => Err("no addresses".into()),
        Ok(Err(_)) => Err("name not resolved".into()),
        Err(_) => Err("timeout".into()),
    }
}

/// A name no resolver has cached, so the query must really travel upstream.
/// (NXDOMAIN is a fine answer: it proves the resolver is working.)
pub fn cache_busting_name() -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("nw{:x}.example.com", n & 0xffff_ffff_ffff)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub rcode: u8,
    pub answers: u16,
}

pub fn build_query(id: u16, name: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(32 + name.len());
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]); // RD; 1 question
    for label in name.trim_end_matches('.').split('.') {
        p.push(label.len() as u8);
        p.extend_from_slice(label.as_bytes());
    }
    p.extend_from_slice(&[0, 0, 1, 0, 1]); // root, QTYPE=A, QCLASS=IN
    p
}

pub fn parse_reply(id: u16, buf: &[u8]) -> Option<Answer> {
    if buf.len() < 12 || u16::from_be_bytes([buf[0], buf[1]]) != id || buf[2] & 0x80 == 0 {
        return None;
    }
    Some(Answer {
        rcode: buf[3] & 0x0f,
        answers: u16::from_be_bytes([buf[6], buf[7]]),
    })
}

/// One A query over UDP to `server`. Ok = the server answered (any rcode).
pub fn query(server: IpAddr, name: &str, timeout: Duration) -> Result<(Duration, Answer), String> {
    let bind = if server.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind).map_err(|e| crate::short_err(&e))?;
    sock.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let id = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(7)
        & 0xffff) as u16;
    let t = Instant::now();
    sock.send_to(&build_query(id, name), SocketAddr::new(server, 53))
        .map_err(|e| crate::short_err(&e))?;
    let mut buf = [0u8; 1500];
    loop {
        let left = timeout.checked_sub(t.elapsed()).ok_or("timeout")?;
        sock.set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .ok();
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(a) = parse_reply(id, &buf[..n]) {
                    return Ok((t.elapsed(), a));
                }
            }
            Err(e) => return Err(crate::short_err(&e)),
        }
    }
}

/// Nameservers the OS is using (macOS keeps /etc/resolv.conf in sync for the primary service).
pub fn system_nameservers() -> Vec<IpAddr> {
    std::fs::read_to_string("/etc/resolv.conf")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|s| s.trim().split('%').next()?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packet_roundtrip() {
        let q = build_query(0xbeef, "example.com");
        assert_eq!(&q[..2], &[0xbe, 0xef]);
        assert_eq!(&q[12..25], b"\x07example\x03com\x00");
        let mut reply = q.clone();
        reply[2] |= 0x80; // QR
        reply[3] = 0x03; // NXDOMAIN
        assert_eq!(
            parse_reply(0xbeef, &reply),
            Some(Answer {
                rcode: 3,
                answers: 0
            })
        );
        assert_eq!(parse_reply(0x1234, &reply), None);
        assert_eq!(parse_reply(0xbeef, &q), None); // a query, not a reply
    }
    #[test]
    fn literal_ip() {
        assert_eq!(
            system_resolve("1.2.3.4", Duration::from_millis(10))
                .unwrap()
                .1,
            vec!["1.2.3.4".parse::<IpAddr>().unwrap()]
        );
    }
}
