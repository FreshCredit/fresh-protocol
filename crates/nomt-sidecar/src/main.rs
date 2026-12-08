// TAG: surface=blockchain owner=blockchain-team rule=BC-001
//! NOMT Sidecar Service for `FreshCredit` Blockchain
//!
//! This service provides high-performance Merkle trie storage for report data,
//! running alongside the Substrate blockchain node. It stores full report data
//! off-chain while only minimal anchor hashes are stored on-chain.
//!
//! Architecture:
//! - Substrate Node: On-chain consensus, finality, anchor hashes
//! - NOMT Sidecar: Off-chain state, Merkle proofs, fast queries
//!
//! Compliance Note: This service stores report data for integrity verification.
//! It does NOT perform scoring, underwriting, or financial decision-making.

#![allow(clippy::wildcard_imports)]
#![allow(clippy::significant_drop_tightening)]
#![forbid(unsafe_code)]

use axum::{
    routing::{get, post},
    Router,
};

use std::sync::Arc;
use tokio::sync::RwLock;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing::{info, Level};

// TAG: surface=blockchain owner=blockchain-team rule=BC-001
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

mod anchoring;
mod handlers;
mod native_storage;
mod peer_sync;
mod storage;
mod types;

use anchoring::{AnchoringConfig, AnchoringService};
use handlers::*;
use native_storage::NativeNomtStorage;
use peer_sync::{PeerSyncConfig, PeerSyncService};
use storage::NomtStorage;
use types::{NomtProof, StoreResponse, VerifyResponse};

/// CORS layer configuration - environment-aware
/// P1-SECURITY: Restricted origins to prevent CSRF attacks
fn cors_layer() -> CorsLayer {
    use tower_http::cors::AllowOrigin;

    // Allow specific origins based on environment
    // P1-SECURITY: Never use AllowOrigin::any() - even in development
    let allowed_origins = if std::env::var("PRODUCTION").is_ok() {
        AllowOrigin::list(
            [
                "https://freshcredit.com",
                // TAG: surface=blockchain owner=blockchain-team rule=BC-001
                "https://app.freshcredit.com",
                "https://testnet.freshcredit.com",
            ]
            .into_iter()
            .filter_map(|s| s.parse().ok()),
        )
    } else {
        // Development: restrict to known local origins
        AllowOrigin::list(
            [
                "http://localhost:3000",
                "http://localhost:3001",
                "http://localhost:5173",
                "http://127.0.0.1:3000",
                "http://127.0.0.1:3001",
                "http://127.0.0.1:5173",
            ]
            .into_iter()
            .filter_map(|s| s.parse().ok()),
        )
    };

    CorsLayer::new()
        .allow_origin(allowed_origins)
        .allow_methods([
            http::Method::GET,
            http::Method::POST,
            http::Method::PUT,
            http::Method::DELETE,
        ])
        .allow_headers([
            http::header::CONTENT_TYPE,
            http::header::AUTHORIZATION,
            // TAG: surface=blockchain owner=blockchain-team rule=BC-001
            http::header::ACCEPT,
            http::HeaderName::from_static("x-api-key"),
        ])
}

/// Unified storage backend that can use either legacy JSON or native NOMT
#[derive(Debug)]
pub enum StorageBackend {
    /// Legacy JSON storage (for NFS/Filestore)
    Legacy(NomtStorage),
    /// Native NOMT storage (for local `NVMe`)
    Native(NativeNomtStorage),
}

impl StorageBackend {
    /// Store data and return response
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn store(
        &mut self,
        user_id: &str,
        report_type: &str,
        data: &[u8],
    ) -> anyhow::Result<StoreResponse> {
        match self {
            Self::Legacy(s) => s.store(user_id, report_type, data).await,
            // TAG: surface=blockchain owner=blockchain-team rule=BC-001
            Self::Native(s) => s.store(user_id, report_type, data).await,
        }
    }

    /// Verify a hash (legacy doesn't support `expected_root` parameter)
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn verify(
        &mut self,
        hash: &str,
        expected_root: Option<&str>,
    ) -> anyhow::Result<VerifyResponse> {
        match self {
            Self::Legacy(s) => s.verify(hash).await,
            Self::Native(s) => s.verify(hash, expected_root).await,
        }
    }

    /// Get proof for a hash
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn get_proof(&mut self, hash: &str) -> anyhow::Result<Option<NomtProof>> {
        match self {
            Self::Legacy(s) => s.get_proof(hash).await,
            // TAG: surface=blockchain owner=blockchain-team rule=BC-001
            Self::Native(s) => s.get_proof(hash).await,
        }
    }

    /// Get storage statistics as JSON
    pub async fn get_stats(&mut self) -> serde_json::Value {
        match self {
            Self::Legacy(s) => s.get_stats().await,
            Self::Native(s) => {
                // Convert native stats to JSON
                // FIXED: Made async to avoid block_on anti-pattern
                let stats = s.stats().await;
                serde_json::json!({
                    "total_hashes": stats.total_hashes,
                    "total_data_bytes": stats.total_data_bytes,
                    "current_root": stats.current_root,
                    "unique_users": stats.unique_users,
                    "efficiency_ratio": stats.efficiency_ratio,
                    "storage_mode": "native_nomt"
                })
            }
        }
    }
    // TAG: surface=blockchain owner=blockchain-team rule=BC-001

    /// Check if storage is ready
    pub const fn is_ready(&self) -> bool {
        match self {
            Self::Legacy(s) => s.is_ready(),
            Self::Native(s) => s.is_ready(),
        }
    }

    /// Get current root hash
    pub fn current_root(&self) -> String {
        match self {
            Self::Legacy(s) => s.current_root(),
            Self::Native(s) => s.current_root(),
        }
    }

    /// Get Prometheus metrics
    pub async fn get_metrics(&mut self) -> String {
        match self {
            Self::Legacy(s) => s.get_metrics().await,
            Self::Native(s) => {
                // Generate Prometheus-style metrics for native storage
                // FIXED: Made async to avoid block_on anti-pattern
                let stats = s.stats().await;
                format!(
                    // TAG: surface=blockchain owner=blockchain-team rule=BC-001
                    "# HELP nomt_total_hashes Total number of hashes stored\n\
                     # TYPE nomt_total_hashes gauge\n\
                     nomt_total_hashes {}\n\
                     # HELP nomt_total_bytes Total bytes stored\n\
                     # TYPE nomt_total_bytes gauge\n\
                     nomt_total_bytes {}\n\
                     # HELP nomt_unique_users Number of unique users\n\
                     # TYPE nomt_unique_users gauge\n\
                     nomt_unique_users {}\n\
                     # HELP nomt_storage_mode Storage backend mode (1=native)\n\
                     # TYPE nomt_storage_mode gauge\n\
                     nomt_storage_mode 1\n",
                    stats.total_hashes, stats.total_data_bytes, stats.unique_users
                )
            }
        }
    }
}

/// Application state shared across handlers
struct AppState {
    storage: RwLock<StorageBackend>,
    anchoring: AnchoringService,
    peer_sync: PeerSyncService,
}

/// Initialize tracing with JSON formatting and an INFO-level default.
fn init_tracing() {
    tracing_subscriber::registry()
        .with(fmt::layer().json())
        .with(EnvFilter::from_default_env().add_directive(Level::INFO.into()))
        .init();
}

/// Load `.env` overrides when not running in production.
fn load_dotenv() {
    if std::env::var("ENVIRONMENT").unwrap_or_default() != "production" {
        dotenvy::dotenv().ok(); // AUDIT-OK(fire-and-forget): .env is a dev convenience; absence is normal
    }
}

/// Read base configuration from environment variables.
fn read_base_config() -> (String, String, String, bool) {
    let data_dir = std::env::var("NOMT_DATA_DIR").unwrap_or_else(|_| "/data/nomt".to_string());
    let http_port = std::env::var("NOMT_HTTP_PORT").unwrap_or_else(|_| "8081".to_string());
    let grpc_port = std::env::var("NOMT_GRPC_PORT").unwrap_or_else(|_| "50051".to_string());
    let use_native_nomt = std::env::var("NOMT_NATIVE")
        .map(|s| s == "true" || s == "1")
        .unwrap_or(false);
    (data_dir, http_port, grpc_port, use_native_nomt)
}

/// Initialize NOMT storage in native or legacy mode.
///
/// Native NOMT requires local disk (`io_uring` doesn't work with NFS). Falls
/// back to legacy storage if native initialization fails.
async fn init_storage(data_dir: &str, use_native_nomt: bool) -> anyhow::Result<StorageBackend> {
    if use_native_nomt {
        info!("Attempting native NOMT storage (Beatree + Bitbox)");
        match NativeNomtStorage::new(data_dir).await {
            Ok(native) => {
                info!("Native NOMT storage initialized successfully");
                Ok(StorageBackend::Native(native))
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Native NOMT failed (likely NFS - io_uring incompatible), falling back to legacy storage"
                );
                Ok(StorageBackend::Legacy(NomtStorage::new(data_dir).await?))
            }
        }
    } else {
        info!("Initializing legacy JSON storage (NFS-compatible)");
        Ok(StorageBackend::Legacy(NomtStorage::new(data_dir).await?))
    }
}

/// Build the anchoring configuration from environment variables.
fn build_anchoring_config() -> AnchoringConfig {
    // HARDCODED_URL: Default blockchain API URL - override with BLOCKCHAIN_API_URL env var
    let blockchain_api_url = std::env::var("BLOCKCHAIN_API_URL")
        .unwrap_or_else(|_| "https://blockchain.freshcredit.com".to_string());
    // HARDCODED_LIMIT: Default anchor after N stores - override with ANCHOR_INTERVAL_STORES env var
    let anchor_interval_stores = std::env::var("ANCHOR_INTERVAL_STORES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    // HARDCODED_TIMEOUT: Default anchor interval in seconds - override with ANCHOR_INTERVAL_SECONDS env var
    let anchor_interval_seconds = std::env::var("ANCHOR_INTERVAL_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let anchoring_enabled = std::env::var("ANCHORING_ENABLED")
        .map(|s| s == "true" || s == "1")
        .unwrap_or(true);

    let blockchain_api_key = std::env::var("BLOCKCHAIN_API_KEY")
        .or_else(|_| std::env::var("API_KEY"))
        .ok()
        .filter(|s| !s.is_empty());

    let substrate_rpc_url = std::env::var("SUBSTRATE_RPC_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://localhost:9944".to_string());

    AnchoringConfig {
        substrate_rpc_url,
        blockchain_api_url,
        blockchain_api_key,
        anchor_interval_stores,
        anchor_interval_seconds,
        enabled: anchoring_enabled,
    }
}

/// Build the peer sync configuration from environment variables.
///
/// Returns the configuration, whether peer sync is enabled, and the local pod
/// name for logging.
fn build_peer_sync_config(http_port: &str) -> (PeerSyncConfig, bool, String) {
    let peer_sync_enabled = std::env::var("PEER_SYNC_ENABLED")
        .map(|s| s == "true" || s == "1")
        .unwrap_or(false);
    let headless_service = std::env::var("PEER_SYNC_HEADLESS_SERVICE")
        .unwrap_or_else(|_| "freshcredit-blockchain-headless".to_string());
    let namespace = std::env::var("PEER_SYNC_NAMESPACE")
        .unwrap_or_else(|_| "freshcredit-blockchain".to_string());
    let pod_name = std::env::var("POD_NAME").unwrap_or_default();
    let api_key = std::env::var("NOMT_SIDECAR_API_KEY")
        .ok()
        .filter(|s| !s.is_empty());

    let config = PeerSyncConfig {
        headless_service,
        namespace,
        port: http_port.parse().unwrap_or(8081),
        pod_name: pod_name.clone(),
        api_key,
        enabled: peer_sync_enabled,
    };
    (config, peer_sync_enabled, pod_name)
}

/// Constant-time API key check for sidecar write/sync endpoints.
/// Fails closed (503) when `NOMT_REQUIRE_API_KEY`, `PRODUCTION`, `ENVIRONMENT=production`,
/// or `PEER_SYNC_ENABLED` is enabled without `NOMT_SIDECAR_API_KEY`.
pub(crate) fn verify_sidecar_write_auth(
    headers: &axum::http::HeaderMap,
    require_key: bool,
    expected_opt: Option<&str>,
) -> Result<(), axum::http::StatusCode> {
    let expected_clean = expected_opt.filter(|s| !s.is_empty());
    if require_key && expected_clean.is_none() {
        return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }
    if let Some(expected) = expected_clean {
        use sha2::{Digest, Sha256};
        let provided = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let a: [u8; 32] = Sha256::digest(provided.as_bytes()).into();
        let b: [u8; 32] = Sha256::digest(expected.as_bytes()).into();
        let diff = a
            .iter()
            .zip(b.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y));
        if diff != 0 {
            return Err(axum::http::StatusCode::UNAUTHORIZED);
        }
    }
    Ok(())
}

async fn sidecar_auth_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, axum::http::StatusCode> {
    let env_truthy =
        |k: &str| std::env::var(k).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let require_key = env_truthy("NOMT_REQUIRE_API_KEY")
        || env_truthy("PRODUCTION")
        || env_truthy("PEER_SYNC_ENABLED")
        || std::env::var("ENVIRONMENT").is_ok_and(|v| v.eq_ignore_ascii_case("production"));
    let expected_opt = std::env::var("NOMT_SIDECAR_API_KEY")
        .ok()
        .filter(|s| !s.is_empty());
    verify_sidecar_write_auth(req.headers(), require_key, expected_opt.as_deref())?;
    Ok(next.run(req).await)
}

// TAG: surface=blockchain owner=blockchain-team rule=BC-001
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    info!("Starting NOMT Sidecar Service v0.1.0");

    load_dotenv();
    let (data_dir, http_port, _grpc_port, use_native_nomt) = read_base_config();
    info!(
        data_dir = %data_dir,
        http_port = %http_port,
        grpc_enabled = false,
        "Configuration loaded"
    );

    let storage = init_storage(&data_dir, use_native_nomt).await?;

    let anchoring_config = build_anchoring_config();
    let anchoring = AnchoringService::new(anchoring_config.clone());
    info!(
        enabled = anchoring_config.enabled,
        // TAG: surface=blockchain owner=blockchain-team rule=BC-001
        interval_stores = anchoring_config.anchor_interval_stores,
        interval_seconds = anchoring_config.anchor_interval_seconds,
        "Anchoring service initialized"
    );

    let (peer_sync_config, peer_sync_enabled, pod_name) = build_peer_sync_config(&http_port);
    let peer_sync = PeerSyncService::new(peer_sync_config);
    info!(
        enabled = peer_sync_enabled,
        pod_name = %pod_name,
        // TAG: surface=blockchain owner=blockchain-team rule=BC-001
        "Peer sync service initialized"
    );

    let state = Arc::new(AppState {
        storage: RwLock::new(storage),
        anchoring,
        peer_sync,
    });

    // Discover peers on startup if enabled
    if peer_sync_enabled {
        let state_clone = state.clone();
        tokio::spawn(async move {
            // Wait a bit for other pods to be ready
            tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
            state_clone.peer_sync.discover_peers().await;
        });
    }

    // Build HTTP router
    let write_routes = Router::new()
        .route("/store", post(store_report))
        .route("/sync/store", post(sync_store)) // Peer sync endpoint
        .route("/peer/discover", post(discover_peers)) // Manual peer discovery
        .layer(axum::middleware::from_fn(sidecar_auth_middleware));

    let app = Router::new()
        .route("/health", get(health_check))
        .route("/ready", get(readiness_check))
        .route("/metrics", get(metrics))
        // TAG: surface=blockchain owner=blockchain-team rule=BC-001
        .route("/verify/:hash", get(verify_hash))
        .route("/proof/:hash", get(get_proof))
        .route("/stats", get(get_stats))
        .route("/anchoring/stats", get(get_anchoring_stats))
        .merge(write_routes)
        .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            10 * 1024 * 1024,
        ))
        .layer(cors_layer())
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    // Start HTTP server
    let addr = format!("0.0.0.0:{http_port}");
    info!(addr = %addr, "Starting HTTP server");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cors_layer_does_not_panic() {
        let _layer = cors_layer();
    }

    #[tokio::test]
    async fn test_two_pod_authenticated_peer_sync_roundtrip() {
        use axum::routing::post;
        use tokio::net::TcpListener;

        let tmp_b = tempfile::tempdir().unwrap();
        let legacy_b = NomtStorage::new(tmp_b.path().to_str().unwrap())
            .await
            .unwrap();
        let state_b = Arc::new(AppState {
            storage: RwLock::new(StorageBackend::Legacy(legacy_b)),
            anchoring: AnchoringService::new(AnchoringConfig {
                enabled: false,
                ..Default::default()
            }),
            peer_sync: PeerSyncService::new(PeerSyncConfig::default()),
        });

        let expected_key = "cluster-shared-secret-key".to_string();
        let key_for_mw = expected_key.clone();
        let router_b = Router::new()
            .route("/sync/store", post(crate::handlers::sync_store))
            .layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let expected = key_for_mw.clone();
                    async move {
                        let got = req
                            .headers()
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if got == expected {
                            Ok(next.run(req).await)
                        } else {
                            Err(axum::http::StatusCode::UNAUTHORIZED)
                        }
                    }
                },
            ))
            .with_state(state_b.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router_b).await;
        });

        // Unauthenticated POST must be rejected (401)
        let test_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let unauth_status = test_client
            .post(format!("http://{addr}/sync/store"))
            .json(&crate::types::StoreRequest {
                user_id: "u1".to_string(),
                report_type: "CreditReport".to_string(),
                data: b"payload".to_vec(),
            })
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(unauth_status, reqwest::StatusCode::UNAUTHORIZED);

        // Authenticated PeerSync broadcast using matching x-api-key must replicate to Pod B
        let sync_url = format!("http://{addr}/sync/store");
        let resp = test_client
            .post(&sync_url)
            .header("x-api-key", &expected_key)
            .json(&crate::types::StoreRequest {
                user_id: "u1".to_string(),
                report_type: "CreditReport".to_string(),
                data: b"payload".to_vec(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: crate::types::StoreResponse = resp.json().await.unwrap();
        let verify_b = {
            let mut guard = state_b.storage.write().await;
            match &mut *guard {
                StorageBackend::Legacy(s) => s.verify(&body.hash).await.unwrap(),
                StorageBackend::Native(_) => unreachable!(),
            }
        };
        assert!(verify_b.exists && verify_b.verified);
    }

    #[tokio::test]
    async fn test_verify_endpoint_redacts_user_id_when_unauthenticated() {
        use axum::{
            extract::{Path, State},
            http::HeaderMap,
            routing::{get, post},
        };
        use tokio::net::TcpListener;

        let tmp = tempfile::tempdir().unwrap();
        let storage = NomtStorage::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let state = Arc::new(AppState {
            storage: RwLock::new(StorageBackend::Legacy(storage)),
            anchoring: AnchoringService::new(AnchoringConfig {
                enabled: false,
                ..Default::default()
            }),
            peer_sync: PeerSyncService::new(PeerSyncConfig::default()),
        });

        let secret = "sidecar-pii-guard-key".to_string();
        let secret_for_route = secret.clone();
        let state_for_unconfigured_check = state.clone();

        let app = Router::new()
            .route("/store", post(crate::handlers::store_report))
            .route(
                "/verify/:hash",
                get(
                    move |State(st): State<Arc<AppState>>,
                          headers: HeaderMap,
                          Path(hash): Path<String>| {
                        let expected = secret_for_route.clone();
                        async move {
                            crate::handlers::verify_hash_with_key(
                                st,
                                Some(&expected),
                                &headers,
                                &hash,
                            )
                            .await
                        }
                    },
                ),
            )
            .with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let stored: crate::types::StoreResponse = client
            .post(format!("http://{addr}/store"))
            .json(&crate::types::StoreRequest {
                user_id: "sensitive-user-123".to_string(),
                report_type: "CreditReport".to_string(),
                data: b"secret-report-bytes".to_vec(),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        // Unauthenticated GET /verify/:hash must confirm validity WITHOUT disclosing user_id
        let public_verify: crate::types::VerifyResponse = client
            .get(format!("http://{addr}/verify/{}", stored.hash))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(public_verify.exists && public_verify.verified);
        assert!(public_verify.user_id.is_none());
        assert!(public_verify.report_type.is_none());

        // Authenticated GET /verify/:hash receives full metadata
        let auth_verify: crate::types::VerifyResponse = client
            .get(format!("http://{addr}/verify/{}", stored.hash))
            .header("x-api-key", &secret)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(auth_verify.user_id.as_deref(), Some("sensitive-user-123"));
        assert_eq!(auth_verify.report_type.as_deref(), Some("CreditReport"));

        // When NOMT_SIDECAR_API_KEY is unset (expected = None), verify_hash_with_key must still redact PII
        let unconfigured = crate::handlers::verify_hash_with_key(
            state_for_unconfigured_check,
            None,
            &HeaderMap::new(),
            &stored.hash,
        )
        .await
        .unwrap()
        .0;
        assert!(unconfigured.exists);
        assert!(unconfigured.user_id.is_none());
        assert!(unconfigured.report_type.is_none());

        // Fail-closed sidecar write auth: required key unset -> 503 SERVICE_UNAVAILABLE
        assert_eq!(
            verify_sidecar_write_auth(&HeaderMap::new(), true, None),
            Err(axum::http::StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            verify_sidecar_write_auth(&HeaderMap::new(), true, Some("secret-k")),
            Err(axum::http::StatusCode::UNAUTHORIZED)
        );
        let mut ok_headers = HeaderMap::new();
        ok_headers.insert("x-api-key", "secret-k".parse().unwrap());
        assert!(verify_sidecar_write_auth(&ok_headers, true, Some("secret-k")).is_ok());
    }
    // TAG: surface=blockchain owner=blockchain-team rule=BC-001
}
