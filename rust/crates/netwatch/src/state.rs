//! Shared probe state, and the verdict engine: which layer is broken?
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use netprobe::{http, link, ms};

const CAP: usize = 600;

/// A rolling window of latency samples in ms; None = the probe failed.
#[derive(Default, Clone, Debug)]
pub struct Series {
    pub v: VecDeque<Option<f64>>,
    pub last_err: Option<String>,
}

impl Series {
    pub fn push(&mut self, r: Result<Duration, String>) {
        match r {
            Ok(d) => {
                self.v.push_back(Some(ms(d)));
                self.last_err = None;
            }
            Err(e) => {
                self.v.push_back(None);
                self.last_err = Some(e);
            }
        }
        if self.v.len() > CAP {
            self.v.pop_front();
        }
    }
    fn recent(&self, n: usize) -> impl Iterator<Item = &Option<f64>> {
        self.v.iter().rev().take(n)
    }
    pub fn is_empty(&self) -> bool {
        self.v.is_empty()
    }
    /// % of the last n probes that failed.
    pub fn loss(&self, n: usize) -> Option<f64> {
        let c = self.recent(n).count();
        (c > 0).then(|| 100.0 * self.recent(n).filter(|x| x.is_none()).count() as f64 / c as f64)
    }
    pub fn median(&self, n: usize) -> Option<f64> {
        let mut v: Vec<f64> = self.recent(n).flatten().copied().collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.total_cmp(b));
        Some(v[v.len() / 2])
    }
    /// Consecutive failures at the end.
    pub fn fails(&self) -> usize {
        self.v.iter().rev().take_while(|x| x.is_none()).count()
    }
    pub fn last(&self) -> Option<Option<f64>> {
        self.v.back().copied()
    }
}

pub struct Probe {
    pub name: String,
    pub addr: SocketAddr,
    pub s: Series,
}

pub struct Site {
    pub id: u64,
    pub target: http::Target,
    pub s: Series,
    pub last: Option<http::Timing>,
}

#[derive(Default)]
pub struct State {
    pub ifaces: Vec<link::Iface>,
    pub gw: Option<link::Gateway>,
    pub primary: Option<link::Iface>,
    pub link_checked: bool,
    pub router: Series,
    pub anchors: Vec<Probe>,
    pub dns_sys_server: Option<IpAddr>,
    pub dns_sys: Series,
    pub dns_pub: Series,
    pub captive: Option<http::Captive>,
    pub sites: Vec<Site>,
    pub rx_rate: VecDeque<f64>,
    pub tx_rate: VecDeque<f64>,
    pub events: VecDeque<(String, Health, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Health {
    Unknown,
    Good,
    Warn,
    Bad,
}

pub struct Verdict {
    pub h: Health,
    pub head: String,
    pub detail: String,
}

fn v(h: Health, head: &str, detail: impl Into<String>) -> Verdict {
    Verdict {
        h,
        head: head.into(),
        detail: detail.into(),
    }
}

pub struct Internet {
    pub median: Option<f64>,
    pub loss: Option<f64>,
    pub down: bool,
    pub has_data: bool,
}

pub const SLOW_MS: f64 = 800.0;
pub const HIGH_MS: f64 = 300.0;

impl State {
    /// Best path to the internet across all anchors (a site only needs one working route).
    pub fn internet(&self) -> Internet {
        let with: Vec<&Probe> = self.anchors.iter().filter(|a| !a.s.is_empty()).collect();
        let median = with
            .iter()
            .filter_map(|a| a.s.median(10))
            .min_by(|a, b| a.total_cmp(b));
        let loss = with
            .iter()
            .filter_map(|a| a.s.loss(20))
            .min_by(|a, b| a.total_cmp(b));
        Internet {
            median,
            loss,
            down: !with.is_empty() && with.iter().all(|a| a.s.fails() >= 2),
            has_data: !with.is_empty(),
        }
    }

    pub fn verdict(&self) -> Verdict {
        use Health::*;
        if !self.link_checked {
            return v(
                Unknown,
                "CHECKING…",
                "Probing link, router, DNS and the internet.",
            );
        }
        let Some(p) = &self.primary else {
            return v(
                Bad,
                "NO NETWORK",
                "No active network interface. Wi-Fi is off or not joined to a network.",
            );
        };
        if p.self_assigned() {
            return v(
                Bad,
                "NO IP ADDRESS",
                format!(
                    "{} joined a network but got no address from DHCP (169.254.x). Rejoin the Wi-Fi.",
                    p.name
                ),
            );
        }
        let Some(gw) = &self.gw else {
            return v(
                Bad,
                "NO ROUTE",
                format!(
                    "{} is up but there's no default gateway. Rejoin the network.",
                    p.name
                ),
            );
        };
        if let Some(a) = gw.addr
            && self.router.fails() >= 3
        {
            return v(
                Bad,
                "ROUTER UNREACHABLE",
                format!(
                    "Your router {a} isn't answering. Weak signal, or the hotspot itself is down."
                ),
            );
        }
        if let Some(http::Captive::Portal { location, .. }) = &self.captive {
            let to = location
                .as_deref()
                .map(|l| format!(" (redirects to {l})"))
                .unwrap_or_default();
            return v(
                Warn,
                "CAPTIVE PORTAL",
                format!(
                    "This network wants you to sign in or pay first{to}. Open any http:// page in a browser."
                ),
            );
        }
        let inet = self.internet();
        if inet.down {
            let r = self
                .router
                .median(5)
                .map(|m| format!(" ({m:.0} ms)"))
                .unwrap_or_default();
            return v(
                Bad,
                "INTERNET DOWN",
                format!(
                    "Your router answers{r}, but nothing past it does. The upstream link (ISP or satellite) is out. Not your laptop, not the website."
                ),
            );
        }
        let sys_bad = self.dns_sys.fails() >= 2;
        let pub_bad = self.dns_pub.fails() >= 2;
        if sys_bad && pub_bad {
            return v(
                Bad,
                "DNS DOWN",
                "Internet IPs answer, but no DNS server does, so names won't resolve. Often a captive portal that hasn't been accepted yet.",
            );
        }
        if sys_bad {
            let s = self
                .dns_sys_server
                .map(|s| s.to_string())
                .unwrap_or_else(|| "The network's DNS".into());
            return v(
                Warn,
                "NETWORK DNS BROKEN",
                format!(
                    "{s} isn't answering but 1.1.1.1 is. Set your DNS to 1.1.1.1 in Wi-Fi settings."
                ),
            );
        }
        if let (Some(m), Some(l)) = (inet.median, inet.loss)
            && (m > SLOW_MS || l >= 30.0)
        {
            return v(
                Warn,
                "SLOW / FLAKY",
                format!(
                    "The internet works but it's bad: {m:.0} ms latency, {l:.0}% loss. Pages will load, slowly."
                ),
            );
        }
        for site in &self.sites {
            if let Some(t) = &site.last
                && let Some((phase, err)) = &t.error
            {
                return v(
                    Warn,
                    "SITE PROBLEM",
                    format!(
                        "Your internet is fine. {} is failing at {}: {err}.",
                        site.target.host,
                        phase.name()
                    ),
                );
            }
        }
        for site in &self.sites {
            if let Some(t) = &site.last
                && t.ok()
                && t.total > Duration::from_secs(5)
            {
                let m = inet
                    .median
                    .map(|m| format!("{m:.0} ms"))
                    .unwrap_or_default();
                return v(
                    Warn,
                    "SITE SLOW",
                    format!(
                        "{} took {:.1}s. Internet latency is only {m}, so the site itself is slow.",
                        site.target.host,
                        t.total.as_secs_f64()
                    ),
                );
            }
        }
        if !inet.has_data {
            return v(
                Unknown,
                "CHECKING…",
                "Waiting for the first internet probes.",
            );
        }
        let m = inet.median.unwrap_or(0.0);
        let note = if m > HIGH_MS {
            " High latency (satellite or congested link)."
        } else {
            ""
        };
        v(
            Good,
            "ONLINE",
            format!(
                "{m:.0} ms to the internet, {:.0}% loss.{note}",
                inet.loss.unwrap_or(0.0)
            ),
        )
    }

    /// The chain shown left to right: where does it break?
    pub fn layers(&self) -> Vec<(&'static str, Health, String)> {
        use Health::*;
        let mut out = Vec::new();
        let link = match &self.primary {
            _ if !self.link_checked => (Unknown, "…".into()),
            None => (Bad, "no interface".into()),
            Some(p) if p.self_assigned() => (Bad, format!("{} no DHCP", p.name)),
            Some(p) => (
                Good,
                format!(
                    "{} {}",
                    p.name,
                    p.ipv4.first().map(|a| a.to_string()).unwrap_or_default()
                ),
            ),
        };
        out.push(("LINK", link.0, link.1));

        let router = match (&self.gw, self.router.last()) {
            _ if !self.link_checked => (Unknown, "…".into()),
            (None, _) => (Bad, "no gateway".into()),
            (Some(g), _) if g.addr.is_none() => (Good, format!("via {}", g.iface)),
            (Some(_), None) => (Unknown, "…".into()),
            (Some(g), Some(_)) => {
                let a = g.addr.map(|a| a.to_string()).unwrap_or_default();
                match (self.router.fails(), self.router.median(5)) {
                    (n, _) if n >= 3 => (Bad, format!("{a} no reply")),
                    (n, m) if n > 0 => (
                        Warn,
                        format!(
                            "{a} {}",
                            m.map(|m| format!("{m:.0}ms")).unwrap_or("lossy".into())
                        ),
                    ),
                    (_, Some(m)) if m > 100.0 => (Warn, format!("{a} {m:.0}ms")),
                    (_, m) => (Good, format!("{a} {:.0}ms", m.unwrap_or(0.0))),
                }
            }
        };
        out.push(("ROUTER", router.0, router.1));

        let portal = match &self.captive {
            None => (Unknown, "…".into()),
            Some(http::Captive::Online) => (Good, "none".into()),
            Some(http::Captive::Portal { status, .. }) => (
                Warn,
                format!(
                    "login needed ({})",
                    status.map(|s| s.to_string()).unwrap_or("?".into())
                ),
            ),
            Some(http::Captive::Unreachable(_)) => (Bad, "unreachable".into()),
        };
        out.push(("PORTAL", portal.0, portal.1));

        let dns = match (
            self.dns_sys.is_empty(),
            self.dns_sys.fails() >= 2,
            self.dns_pub.fails() >= 2,
        ) {
            (true, _, _) if self.dns_pub.is_empty() => (Unknown, "…".into()),
            (_, true, true) => (Bad, "no answers".into()),
            (_, true, false) => (Warn, "network DNS dead".into()),
            _ => (
                Good,
                self.dns_sys
                    .median(5)
                    .or(self.dns_pub.median(5))
                    .map(|m| format!("{m:.0}ms"))
                    .unwrap_or_default(),
            ),
        };
        out.push(("DNS", dns.0, dns.1));

        let i = self.internet();
        let inet = match (i.has_data, i.down, i.median, i.loss) {
            (false, ..) => (Unknown, "…".into()),
            (_, true, ..) => (Bad, "unreachable".into()),
            (_, _, Some(m), Some(l)) if m > SLOW_MS || l >= 30.0 => {
                (Warn, format!("{m:.0}ms {l:.0}% loss"))
            }
            (_, _, Some(m), Some(l)) if m > HIGH_MS || l > 0.0 => {
                (Warn, format!("{m:.0}ms {l:.0}% loss"))
            }
            (_, _, m, _) => (Good, format!("{:.0}ms", m.unwrap_or(0.0))),
        };
        out.push(("INTERNET", inet.0, inet.1));

        let done: Vec<&Site> = self.sites.iter().filter(|s| s.last.is_some()).collect();
        let ok = done
            .iter()
            .filter(|s| s.last.as_ref().is_some_and(|t| t.ok()))
            .count();
        let web = if done.is_empty() {
            (Unknown, "…".into())
        } else if ok == done.len() {
            (Good, format!("{ok}/{} ok", self.sites.len()))
        } else if ok == 0 {
            (Bad, format!("{ok}/{} ok", self.sites.len()))
        } else {
            (Warn, format!("{ok}/{} ok", self.sites.len()))
        };
        out.push(("WEB", web.0, web.1));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn online() -> State {
        let mut st = State {
            link_checked: true,
            ..Default::default()
        };
        st.primary = Some(link::Iface {
            name: "en0".into(),
            up: true,
            running: true,
            ipv4: vec!["10.0.0.5".parse().unwrap()],
            ..Default::default()
        });
        st.gw = Some(link::Gateway {
            addr: Some("10.0.0.1".parse().unwrap()),
            iface: "en0".into(),
        });
        st.captive = Some(http::Captive::Online);
        st.anchors.push(Probe {
            name: "1.1.1.1".into(),
            addr: "1.1.1.1:443".parse().unwrap(),
            s: Series::default(),
        });
        for _ in 0..5 {
            st.router.push(Ok(Duration::from_millis(3)));
            st.anchors[0].s.push(Ok(Duration::from_millis(30)));
            st.dns_sys.push(Ok(Duration::from_millis(20)));
            st.dns_pub.push(Ok(Duration::from_millis(20)));
        }
        st
    }
    fn fail(s: &mut Series, n: usize) {
        for _ in 0..n {
            s.push(Err("timeout".into()));
        }
    }

    #[test]
    fn verdicts() {
        assert_eq!(online().verdict().head, "ONLINE");

        let mut st = online();
        st.primary = None;
        assert_eq!(st.verdict().head, "NO NETWORK");

        let mut st = online();
        fail(&mut st.router, 3);
        assert_eq!(st.verdict().head, "ROUTER UNREACHABLE");

        let mut st = online();
        fail(&mut st.anchors[0].s, 2);
        assert_eq!(st.verdict().head, "INTERNET DOWN");

        let mut st = online();
        st.captive = Some(http::Captive::Portal {
            status: Some(302),
            location: Some("http://wifi.plane/".into()),
        });
        fail(&mut st.anchors[0].s, 2);
        assert_eq!(
            st.verdict().head,
            "CAPTIVE PORTAL",
            "portal explains the outage, so it wins"
        );

        let mut st = online();
        fail(&mut st.dns_sys, 2);
        assert_eq!(st.verdict().head, "NETWORK DNS BROKEN");
        fail(&mut st.dns_pub, 2);
        assert_eq!(st.verdict().head, "DNS DOWN");

        let mut st = online();
        for _ in 0..10 {
            st.anchors[0].s.push(Ok(Duration::from_millis(1500)));
        }
        assert_eq!(st.verdict().head, "SLOW / FLAKY");

        let mut st = online();
        st.sites.push(Site {
            id: 1,
            target: http::Target::parse("example.com").unwrap(),
            s: Series::default(),
            last: Some(http::Timing {
                error: Some((http::Phase::Tls, "handshake failure".into())),
                ..Default::default()
            }),
        });
        let v = st.verdict();
        assert_eq!(v.head, "SITE PROBLEM");
        assert!(
            v.detail.contains("example.com") && v.detail.contains("TLS"),
            "{}",
            v.detail
        );
    }

    #[test]
    fn series_stats() {
        let mut s = Series::default();
        for ms in [10, 30, 20] {
            s.push(Ok(Duration::from_millis(ms)));
        }
        s.push(Err("x".into()));
        assert_eq!(s.fails(), 1);
        assert_eq!(s.loss(4), Some(25.0));
        assert_eq!(s.median(4).map(|m| m.round()), Some(20.0));
    }
}
