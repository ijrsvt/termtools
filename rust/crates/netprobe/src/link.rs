//! Interfaces, addresses, byte counters, default gateway.
use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::Command;

#[derive(Clone, Debug, Default)]
pub struct Iface {
    pub name: String,
    pub up: bool,
    pub running: bool,
    pub loopback: bool,
    pub ipv4: Vec<Ipv4Addr>,
    pub ipv6: Vec<Ipv6Addr>,
    /// Kernel byte counters (32-bit on macOS: use wrapping_sub for deltas).
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

impl Iface {
    /// Has a usable (non link-local) IPv4 address.
    pub fn has_ipv4(&self) -> bool {
        self.ipv4.iter().any(|a| !a.is_link_local())
    }
    pub fn self_assigned(&self) -> bool {
        !self.ipv4.is_empty() && self.ipv4.iter().all(|a| a.is_link_local())
    }
}

pub fn interfaces() -> Vec<Iface> {
    let mut out: Vec<Iface> = Vec::new();
    // SAFETY: getifaddrs/freeifaddrs contract; we only read through valid pointers
    // and copy everything out before freeing.
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            let i = match out.iter().position(|x| x.name == name) {
                Some(i) => i,
                None => {
                    out.push(Iface {
                        name,
                        ..Default::default()
                    });
                    out.len() - 1
                }
            };
            let it = &mut out[i];
            let flags = ifa.ifa_flags as libc::c_int;
            it.up = flags & libc::IFF_UP != 0;
            it.running = flags & libc::IFF_RUNNING != 0;
            it.loopback = flags & libc::IFF_LOOPBACK != 0;
            if !ifa.ifa_addr.is_null() {
                match (*ifa.ifa_addr).sa_family as libc::c_int {
                    libc::AF_INET => {
                        let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        it.ipv4
                            .push(Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr)));
                    }
                    libc::AF_INET6 => {
                        let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                        it.ipv6.push(Ipv6Addr::from(sa.sin6_addr.s6_addr));
                    }
                    libc::AF_LINK if !ifa.ifa_data.is_null() => {
                        let d = &*(ifa.ifa_data as *const libc::if_data);
                        it.rx_bytes = d.ifi_ibytes as u64;
                        it.tx_bytes = d.ifi_obytes as u64;
                    }
                    _ => {}
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gateway {
    /// None for point-to-point routes (e.g. a VPN's utun: "link#12").
    pub addr: Option<IpAddr>,
    pub iface: String,
}

/// Default IPv4 route, from `route -n get default`.
pub fn default_gateway() -> Option<Gateway> {
    let out = Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .output()
        .ok()?;
    parse_route(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_route(s: &str) -> Option<Gateway> {
    let field = |k: &str| {
        s.lines()
            .filter_map(|l| l.trim().strip_prefix(k))
            .map(|v| v.trim().to_string())
            .next()
    };
    let iface = field("interface:")?;
    let addr = field("gateway:").and_then(|g| g.parse().ok());
    Some(Gateway { addr, iface })
}

/// Pick the interface that matters: the gateway's, else the first live non-loopback with IPv4.
pub fn primary<'a>(ifaces: &'a [Iface], gw: Option<&Gateway>) -> Option<&'a Iface> {
    gw.and_then(|g| ifaces.iter().find(|i| i.name == g.iface))
        .or_else(|| {
            ifaces.iter().find(|i| {
                i.up && i.running && !i.loopback && i.has_ipv4() && !i.name.starts_with("utun")
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn route_parse() {
        let s = "   route to: default\ndestination: default\n       mask: default\n    gateway: 10.0.0.1\n  interface: en0\n      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>\n";
        assert_eq!(
            parse_route(s),
            Some(Gateway {
                addr: Some("10.0.0.1".parse().unwrap()),
                iface: "en0".into()
            })
        );
        let vpn = "    gateway: link#23\n  interface: utun4\n";
        assert_eq!(
            parse_route(vpn),
            Some(Gateway {
                addr: None,
                iface: "utun4".into()
            })
        );
        assert_eq!(
            parse_route("route: writing to routing socket: not in table"),
            None
        );
    }
    #[test]
    fn lists_loopback() {
        assert!(
            interfaces()
                .iter()
                .any(|i| i.loopback && i.ipv4.contains(&Ipv4Addr::LOCALHOST))
        );
    }
}
