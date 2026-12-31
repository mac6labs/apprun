//! Request limits, counted for each visitor so one can't use up another's.
use axum::{
    extract::{ConnectInfo, Extension, Request},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use serde_json::json;
use std::{
    net::{IpAddr, Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
};

/// Past this many visitors, those who have been quiet are forgotten.
const MANY_VISITORS: usize = 10_000;

pub struct VisitorLimiter(DefaultKeyedRateLimiter<IpAddr>);
pub type SharedRateLimiter = Arc<VisitorLimiter>;

impl VisitorLimiter {
    pub fn per_minute(requests: u32) -> SharedRateLimiter {
        let quota = Quota::per_minute(NonZeroU32::new(requests).expect("rate limit must be > 0"));
        Arc::new(Self(RateLimiter::keyed(quota)))
    }

    /// Counts one request. False means the visitor has to wait.
    pub fn allow(&self, visitor: IpAddr) -> bool {
        if self.0.len() > MANY_VISITORS {
            self.0.retain_recent();
        }
        self.0.check_key(&visitor).is_ok()
    }
}

/// The visitor behind a request. A connection from a private address is a proxy
/// or Docker, so the last `X-Forwarded-For` address is used: the proxy adds it,
/// while earlier ones can be made up by the visitor. A public address connected
/// directly, so what it says about itself is ignored.
pub fn visitor(peer: Option<SocketAddr>, headers: &HeaderMap) -> IpAddr {
    let peer = peer.map_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED), |p| p.ip().to_canonical());
    let forwarded = || {
        let last = headers.get_all("x-forwarded-for").iter().next_back()?.to_str().ok()?.rsplit(',').next()?.trim();
        let address: IpAddr = last.parse().ok().or_else(|| Some(last.parse::<SocketAddr>().ok()?.ip()))?;
        Some(address.to_canonical())
    };
    let address = if is_private(peer) { forwarded().unwrap_or(peer) } else { peer };
    match address {
        // One IPv6 customer usually has a whole /64.
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) >> 64 << 64)),
        v4 => v4,
    }
}

fn is_private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

pub fn peer(request: &Request) -> Option<SocketAddr> {
    request.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| info.0)
}

pub async fn rate_limit_middleware(
    Extension(limiter): Extension<SharedRateLimiter>,
    req: Request,
    next: Next,
) -> Response {
    if limiter.allow(visitor(peer(&req), req.headers())) {
        return next.run(req).await;
    }
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({ "error": "Too many requests. Please slow down." })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(peer: &str, forwarded: &[&str]) -> String {
        let mut headers = HeaderMap::new();
        for value in forwarded {
            headers.append("x-forwarded-for", value.parse().unwrap());
        }
        visitor(Some(SocketAddr::new(peer.parse().unwrap(), 4000)), &headers).to_string()
    }

    #[test]
    fn finds_the_visitor_behind_a_proxy() {
        assert_eq!(seen("172.18.0.1", &["203.0.113.9"]), "203.0.113.9");
        // Only the last address comes from the proxy.
        assert_eq!(seen("127.0.0.1", &["198.51.100.1, 203.0.113.9"]), "203.0.113.9");
        assert_eq!(seen("127.0.0.1", &["198.51.100.1", "203.0.113.9"]), "203.0.113.9");
        assert_eq!(seen("::ffff:10.0.0.2", &["203.0.113.9:5123"]), "203.0.113.9");
        assert_eq!(seen("127.0.0.1", &[]), "127.0.0.1");
        assert_eq!(seen("127.0.0.1", &["nonsense"]), "127.0.0.1");
    }

    #[test]
    fn a_direct_visitor_cannot_pretend() {
        assert_eq!(seen("203.0.113.9", &["198.51.100.1"]), "203.0.113.9");
        assert_eq!(seen("2001:db8:1:2:aaaa::1", &[]), seen("2001:db8:1:2:bbbb::2", &[]));
        assert_ne!(seen("2001:db8:1:2::1", &[]), seen("2001:db8:1:3::1", &[]));
    }

    #[test]
    fn one_visitor_does_not_use_up_anothers_attempts() {
        let limiter = VisitorLimiter::per_minute(5);
        let (stranger, admin) = (IpAddr::from([203, 0, 113, 9]), IpAddr::from([198, 51, 100, 7]));
        for _ in 0..5 {
            assert!(limiter.allow(stranger));
        }
        assert!(!limiter.allow(stranger));
        assert!(limiter.allow(admin));
    }
}
