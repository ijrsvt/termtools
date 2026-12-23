//! Reachability: ICMP via /sbin/ping (no root needed), and TCP connect timing.
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::process::Command;
use std::time::{Duration, Instant};

/// One ICMP echo. Returns the RTT ping reports.
pub fn icmp(host: IpAddr, timeout: Duration) -> Result<Duration, String> {
    let bin = if host.is_ipv6() {
        "/sbin/ping6"
    } else {
        "/sbin/ping"
    };
    let wait_ms = timeout.as_millis().max(100).to_string();
    let mut cmd = Command::new(bin);
    cmd.args(["-c", "1", "-n"]);
    if host.is_ipv4() {
        cmd.args(["-W", &wait_ms, "-t", &timeout.as_secs().max(1).to_string()]);
    }
    let out = cmd
        .arg(host.to_string())
        .output()
        .map_err(|e| e.to_string())?;
    parse_ping(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| "no reply".to_string())
}

pub fn parse_ping(s: &str) -> Option<Duration> {
    let t = s.split("time=").nth(1)?;
    let num: String = t
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse::<f64>()
        .ok()
        .map(|ms| Duration::from_secs_f64(ms / 1000.0))
}

/// TCP handshake time. A RST ("refused") still proves the host is up, so it counts as reachable.
pub fn tcp(addr: SocketAddr, timeout: Duration) -> Result<Duration, String> {
    let t = Instant::now();
    match TcpStream::connect_timeout(&addr, timeout) {
        Ok(_) => Ok(t.elapsed()),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Ok(t.elapsed()),
        Err(e) => Err(crate::short_err(&e)),
    }
}

/// Gateway liveness: ICMP first; many routers drop ICMP, so fall back to a TCP poke.
pub fn host_alive(host: IpAddr, timeout: Duration) -> Result<Duration, String> {
    icmp(host, timeout).or_else(|e| {
        for port in [53, 80, 443] {
            if let Ok(d) = tcp(SocketAddr::new(host, port), timeout / 2) {
                return Ok(d);
            }
        }
        Err(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse() {
        let s = "PING 1.1.1.1 (1.1.1.1): 56 data bytes\n64 bytes from 1.1.1.1: icmp_seq=0 ttl=57 time=12.345 ms\n";
        assert_eq!(parse_ping(s), Some(Duration::from_secs_f64(0.012345)));
        assert_eq!(parse_ping("Request timeout for icmp_seq 0"), None);
    }
    #[test]
    fn loopback() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(tcp(l.local_addr().unwrap(), Duration::from_secs(1)).is_ok());
        assert!(icmp("127.0.0.1".parse().unwrap(), Duration::from_secs(1)).is_ok());
    }
}
