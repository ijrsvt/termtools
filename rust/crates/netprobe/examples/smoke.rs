use netprobe::*;
use std::time::Duration;
fn main() {
    let gw = link::default_gateway();
    println!("gateway {gw:?}");
    let ifs = link::interfaces();
    let p = link::primary(&ifs, gw.as_ref()).unwrap();
    println!(
        "primary {} {:?} rx={} tx={}",
        p.name, p.ipv4, p.rx_bytes, p.tx_bytes
    );
    if let Some(a) = gw.and_then(|g| g.addr) {
        println!("gw alive {:?}", ping::host_alive(a, Duration::from_secs(1)));
    }
    println!(
        "tcp 1.1.1.1:443 {:?}",
        ping::tcp("1.1.1.1:443".parse().unwrap(), Duration::from_secs(2))
    );
    println!("nameservers {:?}", dns::system_nameservers());
    let n = dns::cache_busting_name();
    for s in dns::system_nameservers()
        .into_iter()
        .chain(["1.1.1.1".parse().unwrap()])
    {
        println!(
            "dns {s} {n} {:?}",
            dns::query(s, &n, Duration::from_secs(2))
        );
    }
    println!("captive {:?}", http::captive_check(Duration::from_secs(5)));
    let r = http::probe(
        &http::Target::parse(&std::env::args().nth(1).unwrap_or("github.com".into())).unwrap(),
        &http::Opts {
            max_body: 0,
            ..Default::default()
        },
    );
    println!(
        "github status={:?} ip={:?} dns={:?} tcp={:?} tls={:?} {:?} kx={:?} ttfb={:?} err={:?}",
        r.status, r.ip, r.dns, r.connect, r.tls, r.tls_version, r.kx, r.ttfb, r.error
    );
}
