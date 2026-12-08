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

#[derive(Clone, Copy, Debug)]
enum TrustedProxySpec {
    Exact(IpAddr),
    V4Cidr { net: u32, mask: u32 },
}

impl TrustedProxySpec {
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if let Some((ip_s, prefix_s)) = s.split_once('/') {
            let IpAddr::V4(v4) = ip_s.trim().parse::<IpAddr>().ok()? else {
                return None;
            };
            let prefix: u32 = prefix_s.trim().parse().ok()?;
            if prefix > 32 {
                return None;
            }
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX.checked_shl(32 - prefix).unwrap_or(0)
            };
            Some(Self::V4Cidr {
                net: u32::from(v4) & mask,
                mask,
            })
        } else {
            s.parse::<IpAddr>().ok().map(Self::Exact)
        }
    }

    fn matches(self, ip: IpAddr) -> bool {
        let normalized = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 => v4,
        };
        match (self, normalized) {
            (Self::Exact(target), other) => target == other,
            (Self::V4Cidr { net, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == net,
            (Self::V4Cidr { .. }, IpAddr::V6(_)) => false,
        }
    }
}

fn trusted_proxy_hops() -> Vec<TrustedProxySpec> {
    let mut out = Vec::new();
    for var in ["TRUSTED_PROXY_IPS", "TRUSTED_PROXY_CIDRS"] {
        if let Ok(raw) = std::env::var(var) {
            out.extend(raw.split(',').filter_map(TrustedProxySpec::parse));
        }
    }
    out
}

fn xff_client_ip(req: &Request, trusted_hops: &[TrustedProxySpec]) -> Option<IpAddr> {
    let raw = req.headers().get("X-Forwarded-For")?.to_str().ok()?;
    let parsed: Vec<IpAddr> = raw
        .rsplit(',')
        .filter_map(|entry| entry.trim().parse::<IpAddr>().ok())
        .collect();
    parsed
        .iter()
        .find(|ip| !trusted_hops.iter().any(|spec| spec.matches(**ip)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_trusted_proxy_cidr_in_xff() {
        let specs = vec![
            TrustedProxySpec::parse("10.42.0.0/16").expect("cidr"),
            TrustedProxySpec::parse("127.0.0.1").expect("exact"),
        ];
        let req = Request::builder()
            .header("X-Forwarded-For", "198.51.100.77, 10.42.0.190")
            .body(axum::body::Body::empty())
            .expect("req");
        assert_eq!(
            xff_client_ip(&req, &specs),
            Some("198.51.100.77".parse().expect("ip"))
        );
    }
}
