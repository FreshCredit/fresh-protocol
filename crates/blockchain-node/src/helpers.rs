//! Shared helper functions.

use crate::config::{get_api_key, get_jwt_secret, CORS_MAX_AGE_SECS, RATE_LIMIT_REQUESTS};
use crate::node::AppState;
use axum::{
    extract::{Request, State},
    http::{header, Method, StatusCode},
    middleware::Next,
    response::{Json, Response},
};
use governor::middleware::StateInformationMiddleware;
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use tower_governor::{
    errors::GovernorError, governor::GovernorConfigBuilder, key_extractor::KeyExtractor,
    GovernorLayer,
};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{info, warn};

// TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
/// Extract and validate JWT from Authorization header (RFC 9110 §11.1 case-insensitive scheme)
pub fn extract_jwt(auth_header: &str) -> Option<&str> {
    let trimmed = auth_header.trim_start();
    let prefix = trimmed.get(..7)?;
    if !prefix.eq_ignore_ascii_case("bearer ") {
        return None;
    }
    let token = trimmed[7..].trim();
    (!token.is_empty()).then_some(token)
}

// TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
/// Validate JWT token and return claims
pub fn validate_jwt(token: &str) -> Result<crate::config::Claims, jsonwebtoken::errors::Error> {
    let secret = get_jwt_secret().ok_or_else(|| {
        jsonwebtoken::errors::Error::from(jsonwebtoken::errors::ErrorKind::InvalidKeyFormat)
    })?;
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_nbf = true;
    validation.validate_aud = true;
    let issuer = std::env::var("JWT_ISSUER").unwrap_or_else(|_| "freshcredit".to_string());
    let audience = std::env::var("JWT_AUDIENCE").unwrap_or_else(|_| "freshcredit-api".to_string());
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    validation.set_required_spec_claims(&["exp", "sub", "iss", "aud"]);
    validation.leeway = 60;
    let claims = decode::<crate::config::Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )?
    .claims;
    let now = chrono::Utc::now().timestamp();
    if claims.iat > now + 60 {
        return Err(jsonwebtoken::errors::Error::from(
            jsonwebtoken::errors::ErrorKind::ImmatureSignature,
        ));
    }
    Ok(claims)
}

/// Validate API key (constant-time comparison to prevent timing attacks; returns false if unconfigured)
pub fn validate_api_key(api_key: &str) -> bool {
    get_api_key().is_some_and(|expected| constant_time_compare(api_key, &expected))
}

/// Constant-time string comparison over fixed-length SHA-256 digests (no length oracle)
pub fn constant_time_compare(a: &str, b: &str) -> bool {
    use sha2::{Digest, Sha256};

    let da: [u8; 32] = Sha256::digest(a.as_bytes()).into();
    let db: [u8; 32] = Sha256::digest(b.as_bytes()).into();
    let mut diff = 0u8;
    for (x, y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    diff == 0 && a.len() == b.len()
}

/// JWT Authentication middleware
// TAG: surface=blockchain owner=platform-team rule=GENERAL-001
pub async fn jwt_auth_middleware(
    State(_state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, (StatusCode, Json<crate::config::AuthError>)> {
    // Extract Authorization header
    let auth_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(crate::config::AuthError {
                    error: "unauthorized".to_string(),
                    message: "Missing Authorization header".to_string(),
                }),
            )
        })?;

    // Extract Bearer token
    let token = extract_jwt(auth_header).ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(crate::config::AuthError {
                error: "unauthorized".to_string(),
                message: "Invalid Authorization header format. Use: Bearer <token>".to_string(),
            }),
        )
    })?;

    // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
    // Validate JWT (do not leak underlying key/signature error details to unauthenticated callers)
    let claims = validate_jwt(token).map_err(|e| {
        warn!("JWT validation failed: {e}");
        (
            StatusCode::UNAUTHORIZED,
            Json(crate::config::AuthError {
                error: "unauthorized".to_string(),
                message: "Invalid or expired token".to_string(),
            }),
        )
    })?;

    // Check expiration
    let now = chrono::Utc::now().timestamp();
    if claims.exp < now {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(crate::config::AuthError {
                error: "unauthorized".to_string(),
                message: "Token expired".to_string(),
            }),
        ));
    }

    // Store claims in request extensions for handlers to access
    let mut request = request;
    request.extensions_mut().insert(claims);

    Ok(next.run(request).await)
}

// TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
/// API Key Authentication middleware
pub async fn api_key_auth_middleware(
    State(_state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, (StatusCode, Json<crate::config::AuthError>)> {
    // Extract X-API-Key header
    let api_key = request
        .headers()
        .get("X-API-Key")
        .and_then(|h| h.to_str().ok())
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(crate::config::AuthError {
                    error: "unauthorized".to_string(),
                    message: "Missing X-API-Key header".to_string(),
                }),
            )
        })?;

    // Validate API key (constant-time comparison)
    if !validate_api_key(api_key) {
        warn!("Invalid API key attempt");
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(crate::config::AuthError {
                error: "unauthorized".to_string(),
                message: "Invalid API key".to_string(),
            }),
        ));
    }

    // Inject canonical service Claims so downstream BOLA handlers work uniformly for X-API-Key and JWT
    request
        .extensions_mut()
        .insert(crate::config::Claims::new_service("api-key-service", 1));

    Ok(next.run(request).await)
}

// TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
/// Combined auth middleware - tries API key first, then JWT
pub async fn combined_auth_middleware(
    state: State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, (StatusCode, Json<crate::config::AuthError>)> {
    // Try API Key first
    if request.headers().contains_key("X-API-Key") {
        return api_key_auth_middleware(state, request, next).await;
    }

    // Fall back to JWT
    jwt_auth_middleware(state, request, next).await
}

/// Optional auth middleware - doesn't fail if no auth provided
/// Used for endpoints that work with or without authentication
#[allow(dead_code)]
pub async fn optional_auth_middleware(
    _state: State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    // Try to extract and validate JWT if present
    if let Some(auth_header) = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
    {
        if let Some(token) = extract_jwt(auth_header) {
            if let Ok(claims) = validate_jwt(token) {
                let now = chrono::Utc::now().timestamp();
                if claims.exp >= now {
                    request.extensions_mut().insert(claims);
                }
            }
        }
    }

    next.run(request).await
}

// TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
/// Wait for shutdown signal (Ctrl+C or SIGTERM)
/// P0-BEST-PRACTICES: Handles graceful shutdown for Cloud Run and Kubernetes
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!("failed to install Ctrl+C handler: {e}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                warn!("failed to install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    info!("Shutdown signal received, starting graceful shutdown...");
}

// TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
/// Returns allowed CORS origins based on environment
/// `HARDCODED_URL`: CORS allowed origins - production and testnet domains
pub fn allowed_origins() -> Vec<&'static str> {
    // Check if running in production (Cloud Run sets K_SERVICE env var)
    if std::env::var("K_SERVICE").is_ok() {
        vec![
            "https://freshcredit.com",
            "https://app.freshcredit.com",
            "https://api.freshcredit.com",
            "https://blockchain.freshcredit.com",
            "https://testnet.freshcredit.com",
        ]
    } else {
        vec![
            "http://localhost:3000",
            "http://localhost:3001",
            "http://localhost:9933",
            "http://127.0.0.1:3000",
            "http://127.0.0.1:3001",
            "http://127.0.0.1:9933",
        ]
    }
}

// TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
pub fn build_cors_layer() -> CorsLayer {
    let origins: Vec<_> = allowed_origins()
        .iter()
        .filter_map(|o| o.parse().ok())
        .collect();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::ACCEPT,
            header::HeaderName::from_static("x-api-key"),
        ])
        .allow_credentials(true)
        .max_age(std::time::Duration::from_secs(CORS_MAX_AGE_SECS.into()))
}

/// Reverse-proxy-safe client IP extractor for `tower_governor`.
///
/// Unlike `SmartIpKeyExtractor` (which trusts the leftmost spoofable `X-Forwarded-For` entry),
/// behind Cloud Run / nginx (`$proxy_add_x_forwarded_for`), proxies APPEND the verified peer to
/// the RIGHT end of `X-Forwarded-For`. Only when the direct peer is absent (unit tests) or
/// loopback, or `TRUST_PROXY_HEADERS=1`, do we read the RIGHTMOST valid IP from `X-Forwarded-For`;
/// otherwise we key strictly on the TCP peer from `ConnectInfo<SocketAddr>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrustedClientIpExtractor;

impl KeyExtractor for TrustedClientIpExtractor {
    type Key = std::net::IpAddr;

    fn extract<T>(&self, req: &axum::http::Request<T>) -> Result<Self::Key, GovernorError> {
        let peer_ip = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|ci| ci.0.ip());

        let behind_proxy = peer_ip.is_none_or(|ip| ip.is_loopback())
            || std::env::var("TRUST_PROXY_HEADERS")
                .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        if behind_proxy {
            if let Some(xff_ip) = req
                .headers()
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| {
                    s.split(',')
                        .rev()
                        .map(str::trim)
                        .find_map(|entry| entry.parse::<std::net::IpAddr>().ok())
                })
            {
                return Ok(xff_ip);
            }
        }

        peer_ip.ok_or(GovernorError::UnableToExtractKey)
    }
}

/// Build rate limiting layer
///
/// Limits requests to `RATE_LIMIT_REQUESTS` per `RATE_LIMIT_WINDOW_SECS` per IP
pub fn build_rate_limit_layer(
) -> Option<GovernorLayer<TrustedClientIpExtractor, StateInformationMiddleware>> {
    let config = GovernorConfigBuilder::default()
        .per_second(1)
        .burst_size(u32::try_from(RATE_LIMIT_REQUESTS).unwrap_or(u32::MAX))
        .use_headers() // Enable X-RateLimit headers
        .key_extractor(TrustedClientIpExtractor) // Use rightmost proxy-attested client IP
        .finish()?;

    // TAG: surface=blockchain owner=platform-team rule=GENERAL-001
    Some(GovernorLayer {
        config: std::sync::Arc::new(config),
    })
}

/// Store report data in the NOMT sidecar at anchor time (fire-and-forget) so
/// `/proof/:hash` can serve edge-first proofs. The stored bytes must be
/// exactly what `create_hash` anchors — the sidecar keys entries on
/// `SHA256(data)`, and `create_hash` anchors `SHA256(serde_json::to_string(...))`
/// of the same value — so the on-chain hash equals the sidecar key.
/// Best-effort: logs on failure, never fails the anchor.
pub fn spawn_nomt_store(
    client: &reqwest::Client,
    nomt_url: &str,
    user_id: String,
    report_type: String,
    data: Vec<u8>,
) {
    let url = format!("{}/store", nomt_url.trim_end_matches('/'));
    let client = client.clone();
    let api_key = std::env::var("NOMT_SIDECAR_API_KEY")
        .ok()
        .filter(|s| !s.is_empty());
    tokio::spawn(async move {
        let body = serde_json::json!({
            "user_id": user_id,
            "report_type": report_type,
            "data": data,
        });
        let mut req = client.post(&url).json(&body);
        if let Some(ref key) = api_key {
            req = req.header("x-api-key", key);
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                tracing::info!("[NOMT] stored report hash via sidecar /store");
            }
            Ok(resp) => {
                tracing::warn!("[NOMT] sidecar /store returned {}", resp.status());
            }
            Err(e) => {
                tracing::warn!("[NOMT] sidecar /store failed (anchor unaffected): {e}");
            }
        }
    });
}

/// Verify hash via NOMT sidecar HTTP API
pub async fn verify_hash_via_nomt(
    client: &reqwest::Client,
    nomt_url: &str,
    hash: &str,
) -> Result<Option<crate::config::NomtVerifyResult>, anyhow::Error> {
    let url = format!("{}/verify/{}", nomt_url.trim_end_matches('/'), hash);
    let mut req = client.get(&url);
    if let Ok(key) = std::env::var("NOMT_SIDECAR_API_KEY") {
        if !key.is_empty() {
            req = req.header("x-api-key", key);
        }
    }
    let response = req.send().await?;

    if response.status().is_success() {
        let mut resp = response;
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if buf.len().saturating_add(chunk.len()) > 4 * 1024 * 1024 {
                anyhow::bail!("NOMT sidecar verify response exceeded 4 MiB limit");
            }
            buf.extend_from_slice(&chunk);
        }
        let body: serde_json::Value = serde_json::from_slice(&buf)?;
        if body
            .get("verified")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            let root = body
                .get("root")
                .or_else(|| body.get("nomt_root"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // Fail closed if the sidecar omits a valid 32-byte hex root or supplies an invalid Merkle proof
            let root_valid = root.len() == 64 && root.bytes().all(|b| b.is_ascii_hexdigit());
            if !root_valid {
                tracing::warn!("[NOMT] Sidecar returned verified=true without a valid 64-hex root");
                return Ok(None);
            }
            if let Some(proof_val) = body.get("proof") {
                if !proof_val.is_null() {
                    let proof: freshcredit_nomt_core::NomtProof =
                        serde_json::from_value(proof_val.clone())?;
                    if proof.root != root || !proof.verify().unwrap_or(false) {
                        tracing::warn!("[NOMT] Sidecar Merkle proof failed local verification!");
                        return Ok(None);
                    }
                }
            }
            Ok(Some(crate::config::NomtVerifyResult {
                root,
                proof_available: body
                    .get("proof_available")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
                timestamp: body
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .map(String::from),
            }))
        } else {
            Ok(None)
        }
    } else if response.status().as_u16() == 404 {
        Ok(None)
    } else {
        Err(anyhow::anyhow!(
            "NOMT sidecar returned error: {}",
            response.status()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_jwt_valid() {
        assert_eq!(extract_jwt("Bearer token123"), Some("token123"));
    }

    #[test]
    fn test_extract_jwt_invalid() {
        assert_eq!(extract_jwt("Basic token123"), None);
        assert_eq!(extract_jwt("token123"), None);
    }

    #[test]
    fn test_constant_time_compare_wrong_length() {
        assert!(!constant_time_compare("short", "longer_key"));
        assert!(!constant_time_compare("same_len1", "same_len2"));
    }

    // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
    #[test]
    fn test_constant_time_compare_correct() {
        assert!(constant_time_compare("secret123", "secret123"));
    }

    #[test]
    fn test_constant_time_compare_incorrect_same_length() {
        assert!(!constant_time_compare("secret123", "secret124"));
    }

    #[test]
    #[serial_test::serial]
    fn test_allowed_origins_production() {
        std::env::set_var("K_SERVICE", "some-service");
        let origins = allowed_origins();
        assert!(origins.contains(&"https://freshcredit.com"));
        assert!(origins.contains(&"https://app.freshcredit.com"));
        std::env::remove_var("K_SERVICE");
    }

    #[test]
    fn test_allowed_origins_local() {
        std::env::remove_var("K_SERVICE");
        let origins = allowed_origins();
        assert!(origins.contains(&"http://localhost:3000"));
        assert!(origins.contains(&"http://127.0.0.1:3000"));
    }

    #[test]
    fn test_build_cors_layer() {
        std::env::remove_var("K_SERVICE");
        let layer = build_cors_layer();
        // Just verify it builds without panicking
        let _ = layer;
    }

    #[test]
    #[serial_test::serial]
    fn test_validate_jwt_accepts_both_node_and_auth_claims_and_no_panic_unset() {
        std::env::remove_var("API_KEY");
        assert!(!validate_api_key("anything"));

        let secret = "test-blockchain-node-secret-32-bytes!";
        std::env::set_var("JWT_SECRET", secret);
        let node_claims = crate::config::Claims::new_service("nomt-sidecar", 1);
        let tok_node = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(Algorithm::HS256),
            &node_claims,
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap();
        let decoded = validate_jwt(&tok_node).expect("Claims::new_service must pass validate_jwt");
        assert_eq!(decoded.sub, "nomt-sidecar");
        assert_eq!(decoded.iss, "freshcredit");

        // Auth-crate shaped JwtClaims payload (no token_type field, carries iss/aud)
        let now = chrono::Utc::now().timestamp();
        let auth_shape = serde_json::json!({
            "sub": "user-42",
            "email": "u@example.com",
            "name": "User",
            "iat": now,
            "exp": now + 3600,
            "iss": "freshcredit",
            "aud": "freshcredit-api",
            "entra_id": "e-42"
        });
        let tok_auth = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(Algorithm::HS256),
            &auth_shape,
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap();
        let decoded_auth =
            validate_jwt(&tok_auth).expect("auth::JwtClaims shape must pass validate_jwt");
        assert_eq!(decoded_auth.sub, "user-42");
        std::env::remove_var("JWT_SECRET");

        // Verify nomt_root report type passes AnchorRequest validation
        let req = crate::config::AnchorRequest {
            user_id: "system".to_string(),
            report_type: "nomt_root".to_string(),
            report_data: "a".repeat(64),
        };
        assert!(req.validate().is_ok());
    }
}
