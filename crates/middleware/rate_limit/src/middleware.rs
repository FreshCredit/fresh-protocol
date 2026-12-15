// TAG: surface=security owner=security-team rule=SEC-001
//! Axum middleware for rate limiting

use axum::{
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;
use tracing::{instrument, warn};

#[cfg(test)]
use crate::ip_extract::RateLimitSubject;
use crate::{
    config::RateLimitConfig,
    ip_extract::extract_identifier,
    limiter::{RateLimitError, RateLimiter},
};
#[cfg(test)]
use axum::extract::ConnectInfo;
use freshcredit_core_timing::SystemClock;
#[cfg(test)]
use std::net::SocketAddr;

/// Rate limit layer for Axum
#[derive(Clone, Debug)]
pub struct RateLimitLayer {
    limiter: Arc<RateLimiter>,
    /// SECURITY: Separate stricter limiter for auth endpoints
    auth_limiter: Arc<RateLimiter>,
    include_headers: bool,
}

impl RateLimitLayer {
    /// Create a new rate limit layer
    #[must_use]
    pub fn new(config: RateLimitConfig) -> Self {
        let include_headers = config.include_headers;
        let limiter = Arc::new(RateLimiter::new(config, Arc::new(SystemClock)));
        // SECURITY: Auth endpoints use stricter rate limiting
        let auth_limiter = Arc::new(RateLimiter::new(
            RateLimitConfig::auth(),
            Arc::new(SystemClock),
        ));

        Self {
            limiter,
            auth_limiter,
            include_headers,
        }
    }

    /// Create rate limit layer for anonymous users
    #[must_use]
    pub fn anonymous() -> Self {
        Self::new(RateLimitConfig::anonymous())
    }
    // TAG: surface=security owner=platform-team rule=GENERAL-001

    /// Create rate limit layer for authenticated consumers
    #[must_use]
    pub fn consumer() -> Self {
        Self::new(RateLimitConfig::consumer())
    }

    /// Create rate limit layer for authenticated providers
    #[must_use]
    pub fn provider() -> Self {
        Self::new(RateLimitConfig::provider())
    }

    /// Middleware handler
    #[instrument(name = "rate_limit_middleware", skip(self, req, next), fields(path = %req.uri().path()))]
    pub async fn handle(&self, req: Request, next: Next) -> Response {
        // Skip rate limiting for exempt routes (method-aware so POST /login etc. still hit auth_limiter)
        let path = req.uri().path();
        if should_exempt_from_rate_limit(req.method(), path) {
            return next.run(req).await;
        }

        // Extract identifier (IP address or user ID)
        let identifier = extract_identifier(&req);

        // Log rate limit check for debugging
        let is_auth = is_auth_endpoint(req.method(), path);
        tracing::debug!(
            path = %path,
            method = %req.method(),
            identifier = %identifier,
            is_auth_endpoint = is_auth,
            "Rate limit check"
        );

        // SECURITY: Use stricter rate limiting for state-changing auth endpoints only.
        // GET/HEAD to login/register/etc. are render pages; limiting them by IP breaks
        // invite flows where many users share a corporate NAT or mobile carrier CGNAT.
        let limiter = if is_auth {
            &self.auth_limiter
        } else {
            &self.limiter
        };

        // Check rate limit
        match limiter.check_and_record(&identifier) {
            Ok(result) => {
                // Request allowed - add rate limit headers and proceed
                let mut response = next.run(req).await;

                if self.include_headers {
                    add_rate_limit_headers(response.headers_mut(), &result);
                }
                // TAG: surface=security owner=security-team rule=SEC-001

                response
            }
            Err(RateLimitError::LimitExceeded { retry_after, .. }) => {
                // Rate limit exceeded - return 429
                warn!("Rate limit exceeded for identifier: {}", identifier);

                let mut headers = HeaderMap::new();
                headers.insert(
                    "Retry-After",
                    HeaderValue::from_str(&retry_after.as_secs().to_string())
                        .unwrap_or_else(|_| HeaderValue::from_static("60")),
                );
                headers.insert("X-RateLimit-Limit", HeaderValue::from_static("0"));
                headers.insert("X-RateLimit-Remaining", HeaderValue::from_static("0"));

                (
                    StatusCode::TOO_MANY_REQUESTS,
                    headers,
                    "Rate limit exceeded",
                )
                    .into_response()
            }
        }
    }
}

/// Check if a route should be exempt from rate limiting.
/// SECURITY: Only GET/HEAD render pages for auth/UI paths are exempt; state-changing
/// methods (POST/PUT/DELETE/PATCH) MUST remain rate-limited.
fn should_exempt_from_rate_limit(method: &Method, path: &str) -> bool {
    let is_read_only = matches!(*method, Method::GET | Method::HEAD);
    if path.starts_with("/static/")
        || path.starts_with("/api/webhooks/")
        || path.starts_with("/api/turso-sync")
        || matches!(
            path,
            "/" | "/health" | "/favicon.ico" | "/.well-known/did-configuration.json"
        )
    {
        return true;
    }

    if is_read_only {
        if path.starts_with("/api/logo-proxy") || path.starts_with("/business") {
            return true;
        }
        if matches!(
            path,
            "/api/database/token"
                | "/api/notifications/unread-count"
                | "/api/user/me"
                | "/api/session/status"
                | "/api/session/activity"
                | "/dashboard"
                | "/reports"
                | "/settings"
                | "/accounts"
                | "/transactions"
                | "/profile"
                | "/notifications"
                | "/connect"
                | "/connect/bank"
                | "/connect/crypto"
                | "/connect/identity"
                | "/help"
                | "/support"
                | "/privacy"
                | "/terms"
                | "/about"
                | "/contact"
                | "/login"
                | "/register"
                | "/forgot-password"
                | "/reset-password"
                | "/test-signin"
                | "/auth/callback"
                | "/auth/verify"
                | "/auth/login/start"
                | "/logout"
                | "/solutions"
                | "/download"
                | "/book"
        ) {
            return true;
        }
    }

    // Exempt debug routes ONLY when explicitly outside production
    if path.starts_with("/debug")
        && std::env::var("ENVIRONMENT").map_or(true, |v| v != "production")
        && std::env::var("PRODUCTION").is_err()
        && std::env::var("K_SERVICE").is_err()
    {
        return true;
    }

    false
}

/// Check if a path is an authentication endpoint that needs stricter rate limiting.
/// SECURITY: Auth endpoints have lower limits to prevent brute force attacks.
/// GET/HEAD to render pages and OAuth callbacks use the normal limiter so invite links
/// and shared-network users are not blocked; state-changing auth requests stay strict.
fn is_auth_endpoint(method: &Method, path: &str) -> bool {
    let is_state_changing = !matches!(*method, Method::GET | Method::HEAD);

    if path.starts_with("/api/auth/") {
        return true;
    }

    matches!(
        path,
        "/login"
            | "/register"
            | "/forgot-password"
            | "/reset-password"
            | "/test-signin"
            | "/auth/callback"
            | "/auth/verify"
            | "/auth/refresh"
            | "/logout"
    ) && is_state_changing
}

/// Add rate limit headers to response
fn add_rate_limit_headers(headers: &mut HeaderMap, result: &crate::limiter::RateLimitResult) {
    headers.insert(
        "X-RateLimit-Limit",
        HeaderValue::from_str(&result.max_requests.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );

    headers.insert(
        "X-RateLimit-Remaining",
        HeaderValue::from_str(&result.remaining.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
        // TAG: surface=security owner=security-team rule=SEC-001
    );

    headers.insert(
        "X-RateLimit-Reset",
        HeaderValue::from_str(&result.reset_at.timestamp().to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get, Router};
    use chrono::Utc;
    use tower::ServiceExt;

    #[test]
    fn test_should_exempt_from_rate_limit() {
        assert!(should_exempt_from_rate_limit(
            &Method::GET,
            "/static/main.css"
        ));
        assert!(should_exempt_from_rate_limit(&Method::GET, "/health"));
        assert!(should_exempt_from_rate_limit(&Method::GET, "/favicon.ico"));
        assert!(should_exempt_from_rate_limit(
            &Method::POST,
            "/api/webhooks/stripe"
        ));
        assert!(should_exempt_from_rate_limit(&Method::GET, "/dashboard"));
        assert!(should_exempt_from_rate_limit(&Method::GET, "/help"));
        assert!(should_exempt_from_rate_limit(
            &Method::GET,
            "/auth/login/start"
        ));
        assert!(should_exempt_from_rate_limit(&Method::GET, "/login"));
        // CRITICAL SECURITY: State-changing auth endpoints MUST NOT bypass auth rate limiter
        assert!(!should_exempt_from_rate_limit(&Method::POST, "/login"));
        assert!(!should_exempt_from_rate_limit(&Method::POST, "/register"));
        assert!(!should_exempt_from_rate_limit(
            &Method::POST,
            "/forgot-password"
        ));
        assert!(!should_exempt_from_rate_limit(
            &Method::POST,
            "/reset-password"
        ));
        assert!(!should_exempt_from_rate_limit(
            &Method::POST,
            "/auth/callback"
        ));
        assert!(!should_exempt_from_rate_limit(&Method::GET, "/api/users"));
        assert!(!should_exempt_from_rate_limit(
            &Method::GET,
            "/api/auth/login"
        ));
    }

    #[tokio::test]
    async fn test_post_login_enforces_auth_rate_limit_429() {
        use axum::routing::post;
        let layer = RateLimitLayer::anonymous();
        let app = Router::new()
            .route("/login", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn(move |req, next| {
                let layer = layer.clone();
                async move { layer.handle(req, next).await }
            }));

        let mut hit_429 = false;
        let mut saw_auth_limit_100 = false;
        for _ in 0..105 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/login")
                        .header("X-Forwarded-For", "198.51.100.77")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if resp
                .headers()
                .get("X-RateLimit-Limit")
                .is_some_and(|v| v == "100")
            {
                saw_auth_limit_100 = true;
            }
            if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                hit_429 = true;
                break;
            }
        }
        assert!(
            saw_auth_limit_100,
            "POST /login must route through auth_limiter (limit=100)"
        );
        assert!(
            hit_429,
            "POST /login flood MUST trigger 429 via auth_limiter"
        );
    }

    #[test]
    fn test_is_auth_endpoint() {
        // State-changing auth requests use the strict limiter.
        assert!(is_auth_endpoint(&Method::POST, "/login"));
        assert!(is_auth_endpoint(&Method::POST, "/api/auth/login"));
        assert!(is_auth_endpoint(&Method::POST, "/api/auth/register"));
        assert!(is_auth_endpoint(&Method::POST, "/logout"));
        assert!(is_auth_endpoint(&Method::POST, "/auth/refresh"));
        // GET to auth render pages/callbacks is not strict (avoids blocking shared NAT).
        assert!(!is_auth_endpoint(&Method::GET, "/login"));
        assert!(!is_auth_endpoint(&Method::GET, "/register"));
        assert!(!is_auth_endpoint(&Method::GET, "/auth/callback"));
        assert!(!is_auth_endpoint(&Method::GET, "/logout"));
        assert!(!is_auth_endpoint(&Method::GET, "/auth/refresh"));
        assert!(!is_auth_endpoint(&Method::GET, "/api/users"));
        assert!(!is_auth_endpoint(&Method::GET, "/dashboard"));
    }

    #[test]
    fn test_extract_identifier_from_headers() {
        let mut req = Request::new(Body::empty());
        req.headers_mut()
            .insert("X-Forwarded-For", HeaderValue::from_static("192.168.1.1"));
        assert_eq!(extract_identifier(&req), "ip:192.168.1.1");
    }

    #[test]
    fn test_extract_identifier_ignores_x_real_ip_spoofing() {
        let mut req = Request::new(Body::empty());
        req.headers_mut()
            // TAG: surface=security owner=platform-team rule=GENERAL-001
            .insert("X-Real-IP", HeaderValue::from_static("10.0.0.1"));
        assert_eq!(extract_identifier(&req), "ip:unknown");
    }

    #[test]
    fn test_extract_identifier_fallback() {
        let req = Request::new(Body::empty());
        assert_eq!(extract_identifier(&req), "ip:unknown");
    }

    #[test]
    fn test_extract_identifier_with_authenticated_user() {
        let mut req = Request::new(Body::empty());
        req.extensions_mut().insert(auth::types::AuthenticatedUser {
            user_id: "usr-auth-99".to_string(),
            email: "auth@example.com".to_string(),
            name: "Auth User".to_string(),
            given_name: None,
            family_name: None,
            mobile_phone: None,
            job_title: None,
            street_address: None,
            city: None,
            state: None,
            postal_code: None,
            country: None,
            entra_id: "oid-99".to_string(),
            verified_id_credential_id: None,
            roles: vec!["user".to_string()],
        });
        assert_eq!(extract_identifier(&req), "user:usr-auth-99");
    }

    #[test]
    fn test_extract_identifier_with_extension() {
        let mut req = Request::new(Body::empty());
        req.extensions_mut()
            .insert(RateLimitSubject("user-123".to_string()));
        assert_eq!(extract_identifier(&req), "user:user-123");

        // Bare String extensions (e.g. request/correlation IDs) must NOT key rate limits
        let mut bare_req = Request::new(Body::empty());
        bare_req
            .extensions_mut()
            .insert("correlation-uuid-999".to_string());
        assert_eq!(extract_identifier(&bare_req), "ip:unknown");
    }

    #[test]
    fn test_extract_identifier_ipv6_slash_64_canonicalization() {
        let mut r1 = Request::new(Body::empty());
        r1.headers_mut().insert(
            "X-Forwarded-For",
            HeaderValue::from_static("2001:db8:abcd:1234::1"),
        );
        let mut r2 = Request::new(Body::empty());
        r2.headers_mut().insert(
            "X-Forwarded-For",
            HeaderValue::from_static("2001:0db8:abcd:1234:ffff:ffff:ffff:fffe"),
        );
        assert_eq!(extract_identifier(&r1), "ip:2001:db8:abcd:1234::/64");
        assert_eq!(extract_identifier(&r1), extract_identifier(&r2));
    }

    #[test]
    fn test_add_rate_limit_headers() {
        let mut headers = HeaderMap::new();
        let result = crate::limiter::RateLimitResult {
            allowed: true,
            requests_made: 5,
            max_requests: 10,
            remaining: 5,
            reset_at: Utc::now(),
            retry_after: None,
        };
        add_rate_limit_headers(&mut headers, &result);
        assert_eq!(headers.get("X-RateLimit-Limit").unwrap(), "10");
        assert_eq!(headers.get("X-RateLimit-Remaining").unwrap(), "5");
        assert!(headers.contains_key("X-RateLimit-Reset"));
    }

    #[tokio::test]
    async fn test_middleware_exempt_route() {
        let layer = RateLimitLayer::anonymous();
        let app = Router::new()
            .route("/health", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(move |req, next| {
                let layer = layer.clone();
                async move { layer.handle(req, next).await }
            }));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
                // TAG: surface=security owner=security-team rule=SEC-001
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn test_extract_identifier_x_forwarded_for_multiple() {
        let mut req = Request::new(Body::empty());
        req.headers_mut().insert(
            "X-Forwarded-For",
            HeaderValue::from_static("192.168.1.1, 10.0.0.1, 172.16.0.1"),
        );
        // SECURITY: Only the platform-appended LAST entry is trusted.
        assert_eq!(extract_identifier(&req), "ip:172.16.0.1");
    }

    #[test]
    fn test_extract_identifier_spoofed_leading_xff_shares_bucket() {
        // An attacker can plant arbitrary leading XFF entries, but the
        // limiter keys on the trusted last entry, so both requests land in
        // the same bucket instead of minting a fresh one per request.
        let mut req_spoofed = Request::new(Body::empty());
        req_spoofed.headers_mut().insert(
            "X-Forwarded-For",
            HeaderValue::from_static("6.6.6.6, 203.0.113.5"),
        );
        let mut req_other_spoof = Request::new(Body::empty());
        req_other_spoof.headers_mut().insert(
            "X-Forwarded-For",
            HeaderValue::from_static("7.7.7.7, 198.51.100.9, 203.0.113.5"),
        );

        let id_spoofed = extract_identifier(&req_spoofed);
        let id_other = extract_identifier(&req_other_spoof);
        assert_eq!(id_spoofed, "ip:203.0.113.5");
        assert_eq!(id_spoofed, id_other);
    }

    #[test]
    fn test_extract_identifier_falls_back_to_connect_info_peer() {
        let mut req = Request::new(Body::empty());
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 7], 51_300))));
        assert_eq!(extract_identifier(&req), "ip:10.0.0.7");
    }

    #[test]
    fn test_extract_identifier_ignores_x_client_ip_spoofing() {
        let mut req = Request::new(Body::empty());
        req.headers_mut()
            .insert("X-Client-IP", HeaderValue::from_static("10.0.0.2"));
        assert_eq!(extract_identifier(&req), "ip:unknown");
    }

    #[test]
    fn test_extract_identifier_ignores_cf_connecting_ip_spoofing() {
        let mut req = Request::new(Body::empty());
        req.headers_mut()
            .insert("CF-Connecting-IP", HeaderValue::from_static("203.0.113.1"));
        assert_eq!(extract_identifier(&req), "ip:unknown");
    }

    #[test]
    fn test_extract_identifier_non_loopback_peer_ignores_xff() {
        let mut req = Request::new(Body::empty());
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([198, 51, 100, 42], 44321))));
        req.headers_mut()
            .insert("X-Forwarded-For", HeaderValue::from_static("1.2.3.4"));
        assert_eq!(extract_identifier(&req), "ip:198.51.100.42");
    }

    #[test]
    fn test_extract_identifier_unknown_ip() {
        let mut req = Request::new(Body::empty());
        req.headers_mut()
            .insert("X-Forwarded-For", HeaderValue::from_static("unknown"));
        assert_eq!(extract_identifier(&req), "ip:unknown");
    }

    #[test]
    fn test_extract_identifier_empty_x_forwarded_for() {
        let mut req = Request::new(Body::empty());
        req.headers_mut()
            .insert("X-Forwarded-For", HeaderValue::from_static(""));
        assert_eq!(extract_identifier(&req), "ip:unknown");
    }

    #[test]
    // TAG: surface=security owner=platform-team rule=GENERAL-001
    fn test_exempt_routes_comprehensive() {
        let g = Method::GET;
        let p = Method::POST;
        assert!(should_exempt_from_rate_limit(&g, "/static/js/app.js"));
        assert!(should_exempt_from_rate_limit(&g, "/static/css/style.css"));
        assert!(should_exempt_from_rate_limit(&g, "/"));
        assert!(should_exempt_from_rate_limit(
            &g,
            "/.well-known/did-configuration.json"
        ));
        assert!(should_exempt_from_rate_limit(&g, "/api/database/token"));
        assert!(should_exempt_from_rate_limit(
            &g,
            "/api/notifications/unread-count"
        ));
        assert!(should_exempt_from_rate_limit(&g, "/api/user/me"));
        assert!(should_exempt_from_rate_limit(&g, "/api/session/status"));
        assert!(should_exempt_from_rate_limit(&g, "/api/logo-proxy/google"));
        assert!(should_exempt_from_rate_limit(&p, "/api/turso-sync/sync"));
        assert!(should_exempt_from_rate_limit(&g, "/business/dashboard"));
        assert!(should_exempt_from_rate_limit(&g, "/business/reports"));
        assert!(should_exempt_from_rate_limit(&g, "/privacy"));
        assert!(should_exempt_from_rate_limit(&g, "/terms"));
        assert!(should_exempt_from_rate_limit(&g, "/about"));
        assert!(should_exempt_from_rate_limit(&g, "/contact"));
        assert!(should_exempt_from_rate_limit(&g, "/debug/info"));
        // Public auth render pages (GET only) are exempt from IP-based rate limiting.
        assert!(should_exempt_from_rate_limit(&g, "/login"));
        assert!(should_exempt_from_rate_limit(&g, "/register"));
        assert!(should_exempt_from_rate_limit(&g, "/forgot-password"));
        assert!(should_exempt_from_rate_limit(&g, "/reset-password"));
        assert!(should_exempt_from_rate_limit(&g, "/solutions"));
        assert!(should_exempt_from_rate_limit(&g, "/download"));
        assert!(should_exempt_from_rate_limit(&g, "/book"));
        // State-changing auth requests MUST NOT bypass rate limiting
        assert!(!should_exempt_from_rate_limit(&p, "/login"));
        assert!(!should_exempt_from_rate_limit(&p, "/register"));
        assert!(!should_exempt_from_rate_limit(&p, "/forgot-password"));
        assert!(!should_exempt_from_rate_limit(&p, "/reset-password"));
        assert!(!should_exempt_from_rate_limit(&g, "/api/transactions"));
        assert!(!should_exempt_from_rate_limit(&g, "/api/payments"));
        assert!(!should_exempt_from_rate_limit(&p, "/business/transfer"));
        assert!(!should_exempt_from_rate_limit(&p, "/api/database/token"));
        assert!(!should_exempt_from_rate_limit(&p, "/api/auth/login"));
        assert!(!should_exempt_from_rate_limit(&p, "/api/auth/2fa/verify"));
    }

    #[test]
    fn test_auth_endpoints_comprehensive() {
        let post = Method::POST;
        let get = Method::GET;

        // State-changing auth requests are strict.
        assert!(is_auth_endpoint(&post, "/login"));
        assert!(is_auth_endpoint(&post, "/register"));
        assert!(is_auth_endpoint(&post, "/forgot-password"));
        assert!(is_auth_endpoint(&post, "/reset-password"));
        assert!(is_auth_endpoint(&post, "/test-signin"));
        assert!(is_auth_endpoint(&post, "/logout"));
        assert!(is_auth_endpoint(&post, "/auth/refresh"));

        // All /api/auth/* requests are strict.
        assert!(is_auth_endpoint(&post, "/api/auth/login"));
        assert!(is_auth_endpoint(&post, "/api/auth/register"));
        assert!(is_auth_endpoint(&post, "/api/auth/refresh"));
        assert!(is_auth_endpoint(&post, "/api/auth/forgot-password"));
        assert!(is_auth_endpoint(&post, "/api/auth/reset-password"));
        assert!(is_auth_endpoint(&post, "/api/auth/verify-email"));
        assert!(is_auth_endpoint(&post, "/api/auth/2fa/verify"));
        assert!(is_auth_endpoint(&post, "/api/auth/mfa/setup"));

        // GET to render pages / OAuth callbacks is not strict (shared NAT fix).
        assert!(!is_auth_endpoint(&get, "/login"));
        assert!(!is_auth_endpoint(&get, "/register"));
        assert!(!is_auth_endpoint(&get, "/forgot-password"));
        assert!(!is_auth_endpoint(&get, "/reset-password"));
        assert!(!is_auth_endpoint(&get, "/test-signin"));
        assert!(!is_auth_endpoint(&get, "/auth/callback"));
        assert!(!is_auth_endpoint(&get, "/auth/verify"));
        assert!(!is_auth_endpoint(&get, "/logout"));

        assert!(!is_auth_endpoint(&get, "/api/users"));
        assert!(!is_auth_endpoint(&get, "/api/transactions"));
    }

    #[tokio::test]
    async fn test_live_tcp_listener_connect_info_enforces_rate_limit() {
        use axum::{routing::get, Router};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let layer = RateLimitLayer::new(RateLimitConfig {
            max_requests: 2,
            window_duration: std::time::Duration::from_secs(60),
            include_headers: true,
        });
        let app = Router::new()
            .route("/api/ping", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(move |req, next| {
                let layer = layer.clone();
                async move { layer.handle(req, next).await }
            }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let mut statuses = Vec::new();
        for _ in 0..3 {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    b"GET /api/ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
            let line = String::from_utf8_lossy(&buf)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            statuses.push(line);
        }
        server.abort();

        assert!(statuses[0].starts_with("HTTP/1.1 200"), "{:?}", statuses);
        assert!(statuses[1].starts_with("HTTP/1.1 429"), "{:?}", statuses);
        assert!(statuses[2].starts_with("HTTP/1.1 429"), "{:?}", statuses);
    }
    // TAG: surface=security owner=security-team rule=SEC-001
}
