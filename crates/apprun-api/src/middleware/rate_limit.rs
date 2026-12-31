//! Request limits, counted for each visitor so one can't use up another's.
use super::client_ip::TrustedProxies;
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

pub struct VisitorLimiter {
    counts: DefaultKeyedRateLimiter<IpAddr>,
    trusted: TrustedProxies,
}
pub type SharedRateLimiter = Arc<VisitorLimiter>;

impl VisitorLimiter {
    pub fn per_minute(requests: u32, trusted: TrustedProxies) -> SharedRateLimiter {
        let quota = Quota::per_minute(NonZeroU32::new(requests).expect("rate limit must be > 0"));
        Arc::new(Self { counts: RateLimiter::keyed(quota), trusted })
    }

    /// Counts one request. False means the visitor has to wait.
    pub fn allow(&self, peer: Option<SocketAddr>, headers: &HeaderMap) -> bool {
        let visitor = match self.trusted.client(peer, headers) {
            // One IPv6 customer usually has a whole /64.
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) >> 64 << 64)),
            v4 => v4,
        };
        if self.counts.len() > MANY_VISITORS {
            self.counts.retain_recent();
        }
        self.counts.check_key(&visitor).is_ok()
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
    if limiter.allow(peer(&req), req.headers()) {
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

    #[test]
    fn one_visitor_does_not_use_up_anothers_attempts() {
        let limiter = VisitorLimiter::per_minute(5, TrustedProxies::default());
        let allow = |address: &str| limiter.allow(Some(SocketAddr::new(address.parse().unwrap(), 4000)), &HeaderMap::new());
        for _ in 0..5 {
            assert!(allow("203.0.113.9"));
        }
        assert!(!allow("203.0.113.9"));
        assert!(allow("198.51.100.7"));
        for host in 1..=5 {
            assert!(allow(&format!("2001:db8:1:2::{host}")));
        }
        assert!(!allow("2001:db8:1:2:aaaa::1"));
        assert!(allow("2001:db8:1:3::1"));
    }
}
