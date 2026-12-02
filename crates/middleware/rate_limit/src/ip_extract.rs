use axum::extract::{ConnectInfo, Request};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

/// Typed request-extension subject for explicit upstream rate-limit keying
/// (prevents arbitrary `String` extensions such as correlation IDs from bypassing IP limits).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateLimitSubject(pub String);

pub(crate) fn canonical_ip_bucket(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.to_string();
            }
            let seg = v6.segments();
            let prefix = Ipv6Addr::new(seg[0], seg[1], seg[2], seg[3], 0, 0, 0, 0);
            format!("{prefix}/64")
        }
    }
}

fn trusted_proxy_hops() -> Vec<IpAddr> {
    std::env::var("TRUSTED_PROXY_IPS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .filter_map(|s| s.trim().parse::<IpAddr>().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn xff_client_ip(req: &Request, trusted_hops: &[IpAddr]) -> Option<IpAddr> {
    let raw = req.headers().get("X-Forwarded-For")?.to_str().ok()?;
    let parsed: Vec<IpAddr> = raw
        .rsplit(',')
        .filter_map(|entry| entry.trim().parse::<IpAddr>().ok())
        .collect();
    parsed
        .iter()
        .find(|ip| !trusted_hops.contains(ip))
        .or_else(|| parsed.first())
        .copied()
}

/// Extract identifier from request (IP address or user ID).
///
/// Only the rightmost platform-attested `X-Forwarded-For` entry (skipping configured
/// `TRUSTED_PROXY_IPS`) is trusted, parsed strictly as `IpAddr`, and IPv6 addresses
/// are canonicalized to `/64` per RFC 6177.
pub(crate) fn extract_identifier(req: &Request) -> String {
    if let Some(user) = req.extensions().get::<auth::types::AuthenticatedUser>() {
        return format!("user:{}", user.user_id);
    }
    if let Some(subj) = req.extensions().get::<RateLimitSubject>() {
        if !subj.0.trim().is_empty() {
            return format!("user:{}", subj.0.trim());
        }
    }

    let peer_addr = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let behind_proxy = peer_addr.is_none_or(|ip| ip.is_loopback())
        || std::env::var("TRUST_PROXY_HEADERS")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let client_ip = if behind_proxy {
        xff_client_ip(req, &trusted_proxy_hops()).or(peer_addr)
    } else {
        peer_addr
    };

    if let Some(ip) = client_ip {
        return format!("ip:{}", canonical_ip_bucket(ip));
    }

    tracing::debug!("Could not extract client IP for rate limiting, using 'unknown'");
    "ip:unknown".to_string()
}
