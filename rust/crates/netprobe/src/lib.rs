//! netprobe: dependency-light network probes for termtools (netwatch, httptime).
//! Everything here works without root on macOS.
pub mod dns;
pub mod http;
pub mod link;
pub mod ping;

use std::time::Duration;

/// Milliseconds as f64, for display.
pub fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Short, human error text for io errors.
pub fn short_err(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        TimedOut | WouldBlock => "timeout".into(),
        ConnectionRefused => "refused".into(),
        ConnectionReset => "reset".into(),
        HostUnreachable => "host unreachable".into(),
        NetworkUnreachable => "network unreachable".into(),
        NetworkDown => "network down".into(),
        AddrNotAvailable => "no route".into(),
        UnexpectedEof => "connection closed".into(),
        _ => {
            let s = e.to_string();
            s.split(" (os error").next().unwrap_or(&s).to_lowercase()
        }
    }
}
