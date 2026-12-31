//! Finds a visitor's real address, also when a proxy stands in between.
use anyhow::{anyhow, Result};
use axum::http::HeaderMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

/// Proxies on public addresses whose `X-Forwarded-For` is believed. Those on
/// private addresses always are: they are Docker, this machine or its network.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxies(Vec<(IpAddr, u32)>);

impl TrustedProxies {
    /// Reads a comma-separated list such as `203.0.113.10, 198.51.100.0/24`.
    pub fn parse(list: &str) -> Result<Self> {
        list.split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let (address, bits) = entry.split_once('/').map_or((entry, None), |(a, b)| (a, Some(b)));
                let network = address.parse::<IpAddr>().ok().and_then(|address| {
                    let most = if address.is_ipv4() { 32 } else { 128 };
                    let bits = bits.map_or(Some(most), |b| b.parse().ok())?;
                    (bits <= most).then_some((address, bits))
                });
                network.ok_or_else(|| anyhow!("\"{entry}\" is not an IP address or range such as 203.0.113.0/24"))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    fn lists(&self, address: IpAddr) -> bool {
        self.0.iter().any(|(network, bits)| match (network, address) {
            (IpAddr::V4(n), IpAddr::V4(a)) => (u32::from(*n) ^ u32::from(a)).checked_shr(32 - bits).unwrap_or(0) == 0,
            (IpAddr::V6(n), IpAddr::V6(a)) => (u128::from(*n) ^ u128::from(a)).checked_shr(128 - bits).unwrap_or(0) == 0,
            _ => false,
        })
    }

    /// The visitor behind a request. Each proxy adds the address it was called
    /// from to the end of `X-Forwarded-For`, so the last one that isn't itself a
    /// listed proxy is the visitor. Anything before it can be made up. What an
    /// unknown public address says about itself is ignored.
    pub fn client(&self, peer: Option<SocketAddr>, headers: &HeaderMap) -> IpAddr {
        let mut client = peer.map_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED), |p| p.ip().to_canonical());
        if !is_private(client) && !self.lists(client) {
            return client;
        }
        let lines: Vec<&str> = headers.get_all("x-forwarded-for").iter().map(|v| v.to_str().unwrap_or("")).collect();
        for entry in lines.iter().rev().flat_map(|line| line.rsplit(',')) {
            let entry = entry.trim();
            let Some(address) = entry.parse().ok().or_else(|| Some(entry.parse::<SocketAddr>().ok()?.ip())) else {
                break;
            };
            client = IpAddr::to_canonical(&address);
            if !self.lists(client) {
                break;
            }
        }
        client
    }
}

fn is_private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(trusted: &str, peer: &str, forwarded: &[&str]) -> String {
        let mut headers = HeaderMap::new();
        for value in forwarded {
            headers.append("x-forwarded-for", value.parse().unwrap());
        }
        let peer = SocketAddr::new(peer.parse().unwrap(), 4000);
        TrustedProxies::parse(trusted).unwrap().client(Some(peer), &headers).to_string()
    }

    #[test]
    fn finds_the_visitor_behind_a_private_proxy() {
        assert_eq!(seen("", "172.18.0.1", &["203.0.113.9"]), "203.0.113.9");
        // Only the last address comes from the proxy.
        assert_eq!(seen("", "127.0.0.1", &["198.51.100.1, 203.0.113.9"]), "203.0.113.9");
        assert_eq!(seen("", "127.0.0.1", &["198.51.100.1", "203.0.113.9"]), "203.0.113.9");
        assert_eq!(seen("", "::ffff:10.0.0.2", &["203.0.113.9:5123"]), "203.0.113.9");
        assert_eq!(seen("", "127.0.0.1", &["2001:db8::7"]), "2001:db8::7");
        assert_eq!(seen("", "127.0.0.1", &[]), "127.0.0.1");
        assert_eq!(seen("", "127.0.0.1", &["203.0.113.9, nonsense"]), "127.0.0.1");
    }

    #[test]
    fn a_direct_visitor_cannot_pretend() {
        assert_eq!(seen("", "203.0.113.9", &["198.51.100.1"]), "203.0.113.9");
        assert_eq!(seen("192.0.2.0/24", "203.0.113.9", &["198.51.100.1"]), "203.0.113.9");
    }

    #[test]
    fn believes_listed_public_proxies() {
        assert_eq!(seen("192.0.2.10", "192.0.2.10", &["203.0.113.9"]), "203.0.113.9");
        assert_eq!(seen("192.0.2.0/24", "192.0.2.77", &["203.0.113.9"]), "203.0.113.9");
        assert_eq!(seen("2001:db8::/32", "2001:db8:5::1", &["203.0.113.9"]), "203.0.113.9");
        // Through a listed CDN, then a proxy next to AppRun.
        assert_eq!(seen("192.0.2.0/24", "172.18.0.1", &["9.9.9.9, 203.0.113.9, 192.0.2.4"]), "203.0.113.9");
    }

    #[test]
    fn refuses_a_bad_list() {
        for list in ["caddy.example.com", "10.0.0.0/33", "10.0.0.0/x", "10.0.0/8"] {
            assert!(TrustedProxies::parse(list).is_err(), "{list}");
        }
        assert!(TrustedProxies::parse(" ").unwrap().0.is_empty());
        assert!(TrustedProxies::parse("0.0.0.0/0").unwrap().lists("203.0.113.9".parse().unwrap()));
    }
}
