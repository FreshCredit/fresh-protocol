//! NOMT (Nearly-Optimal Merkle Trie) sidecar client
//!
//! Client for interacting with the NOMT sidecar for off-chain state storage.
//! NOMT provides high-performance merklized key-value storage with Merkle proofs.
//!
//! ## Architecture
//! - NOMT sidecar runs alongside Substrate node
//! - Stores off-chain state with Merkle proofs
//! - Anchors root hash on-chain for verification

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Response from NOMT verify endpoint
#[derive(Deserialize)]
struct VerifyResponse {
    verified: bool,
}

pub use freshcredit_nomt_core::NomtProof;

// TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
/// Result from storing data with NOMT proof
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NomtAnchorResult {
    /// SHA-256 hash of the stored data
    pub hash: String,
    /// NOMT root hash after insertion
    pub nomt_root: String,
    /// Block number where anchor was stored on-chain
    pub block_number: u64,
    /// Merkle proof for the stored data
    pub proof: NomtProof,
}

/// NOMT sidecar client for off-chain state storage (`api_key` redacted in `Debug`).
#[derive(Clone)]
pub struct NomtClient {
    /// HTTP client for NOMT sidecar API
    http_client: reqwest::Client,
    /// NOMT sidecar URL
    sidecar_url: String,
    /// Optional API key sent as `x-api-key` when `NOMT_SIDECAR_API_KEY` is configured
    api_key: Option<String>,
}

impl std::fmt::Debug for NomtClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NomtClient")
            .field("sidecar_url", &self.sidecar_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish_non_exhaustive()
    }
}

#[allow(clippy::disallowed_methods)]
// Fallback only runs if bounded TLS client builder initialization fails; primary path enforces connect_timeout + timeout.
fn build_bounded_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn validate_path_segment(seg: &str) -> Result<()> {
    if seg.is_empty()
        || seg.len() > 128
        || !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        anyhow::bail!("Invalid NOMT hash path segment");
    }
    Ok(())
}

impl NomtClient {
    /// Create a new NOMT client (reading optional `NOMT_SIDECAR_API_KEY` from env)
    #[must_use]
    pub fn new(sidecar_url: &str) -> Self {
        let api_key = std::env::var("NOMT_SIDECAR_API_KEY")
            .ok()
            .filter(|s| !s.is_empty());
        Self {
            http_client: build_bounded_http_client(),
            sidecar_url: sidecar_url.trim_end_matches('/').to_string(),
            api_key,
        }
    }

    /// Create a new NOMT client with an explicit API key
    #[must_use]
    pub fn with_api_key(sidecar_url: &str, api_key: impl Into<String>) -> Self {
        Self {
            http_client: build_bounded_http_client(),
            sidecar_url: sidecar_url.trim_end_matches('/').to_string(),
            api_key: Some(api_key.into()),
        }
    }

    // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
    /// Store report data in NOMT and cryptographically verify the returned RFC 6962
    /// namespace-bound Merkle inclusion proof against `result.nomt_root`.
    /// # Errors
    ///
    /// Returns an error if the request fails or the returned Merkle proof is invalid.
    pub async fn store(
        &self,
        user_id: &str,
        report_type: &str,
        data: &[u8],
    ) -> Result<NomtAnchorResult> {
        let url = format!("{}/store", self.sidecar_url);

        let mut req_builder = self.http_client.post(&url).json(&serde_json::json!({
            "user_id": user_id,
            "report_type": report_type,
            "data": data
        }));
        if let Some(ref key) = self.api_key {
            if !key.is_empty() {
                req_builder = req_builder.header("x-api-key", key);
            }
        }
        let response = req_builder.send().await?;

        if !response.status().is_success() {
            anyhow::bail!("NOMT store failed: {}", response.status());
        }

        let result: NomtAnchorResult = read_bounded_nomt_json(response).await?;
        let namespace = format!("{user_id}:{report_type}");
        let verified = result
            .proof
            .verify_bound_leaf(&namespace, data, &result.nomt_root, None)
            .map_err(|e| anyhow::anyhow!("Invalid NOMT Merkle proof from sidecar: {e}"))?;
        if !verified {
            anyhow::bail!("NOMT sidecar returned Merkle proof failing bound leaf verification");
        }
        Ok(result)
    }

    // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
    /// Get Merkle proof for a hash
    /// # Errors
    ///
    /// Returns an error if the hash path segment is invalid or the request fails.
    pub async fn get_proof(&self, hash: &str) -> Result<Option<NomtProof>> {
        validate_path_segment(hash)?;
        let url = format!("{}/proof/{}", self.sidecar_url, hash);

        let response = self.http_client.get(&url).send().await?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }

        if !response.status().is_success() {
            anyhow::bail!("NOMT get_proof failed: {}", response.status());
        }

        let proof: NomtProof = read_bounded_nomt_json(response).await?;
        Ok(Some(proof))
    }

    /// Verify a hash exists in NOMT storage
    /// # Errors
    ///
    /// Returns an error if the hash path segment is invalid or the request fails.
    pub async fn verify(&self, hash: &str) -> Result<bool> {
        validate_path_segment(hash)?;
        let url = format!("{}/verify/{}", self.sidecar_url, hash);

        let response = self.http_client.get(&url).send().await?;

        if !response.status().is_success() {
            return Ok(false);
        }

        let result: VerifyResponse = read_bounded_nomt_json(response).await?;
        Ok(result.verified)
    }

    // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
    /// Check if NOMT sidecar is healthy
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn health_check(&self) -> Result<bool> {
        let url = format!("{}/health", self.sidecar_url);

        (self.http_client.get(&url).send().await)
            .map_or_else(|_| Ok(false), |response| Ok(response.status().is_success()))
    }
}

async fn read_bounded_nomt_json<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
) -> Result<T> {
    const MAX_NOMT_RESP_BYTES: usize = 16 * 1024 * 1024;
    if let Some(len) = response.content_length() {
        if len > MAX_NOMT_RESP_BYTES as u64 {
            anyhow::bail!(
                "NOMT response Content-Length {len} exceeds {MAX_NOMT_RESP_BYTES} byte limit"
            );
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > MAX_NOMT_RESP_BYTES {
            anyhow::bail!("NOMT response exceeded {MAX_NOMT_RESP_BYTES} byte limit");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&buf)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[test]
    fn test_nomt_client_new() {
        let client = NomtClient::new("http://localhost:8080");
        assert!(std::mem::size_of_val(&client) > 0);
    }

    #[tokio::test]
    async fn test_store_success() {
        let mock_server = MockServer::start().await;
        let leaf = freshcredit_nomt_core::compute_bound_leaf_hash("user-1:report", b"data");
        let sib = freshcredit_nomt_core::compute_bound_leaf_hash("user-2:report", b"other");
        let leaves = vec![leaf.clone(), sib];
        let root = freshcredit_nomt_core::compute_merkle_root(&leaves);
        let proof = freshcredit_nomt_core::build_merkle_proof(&leaves, &leaf).unwrap();
        let result = NomtAnchorResult {
            hash: leaf.clone(),
            // TAG: surface=blockchain owner=platform-team rule=GENERAL-001
            nomt_root: root,
            block_number: 42,
            proof,
        };

        Mock::given(method("POST"))
            .and(path("/store"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&result))
            .mount(&mock_server)
            .await;

        let client = NomtClient::new(&mock_server.uri());
        let resp = client.store("user-1", "report", b"data").await.unwrap();
        assert_eq!(resp.hash, leaf);
        assert_eq!(resp.block_number, 42);
    }

    #[tokio::test]
    async fn test_store_rejects_tampered_merkle_proof_and_path_traversal() {
        let mock_server = MockServer::start().await;
        let result = NomtAnchorResult {
            hash: "00".repeat(32),
            nomt_root: "ff".repeat(32),
            block_number: 42,
            proof: NomtProof {
                leaf_hash: "00".repeat(32),
                siblings: vec!["11".repeat(32)],
                path: vec![false],
                root: "ff".repeat(32),
            },
        };
        Mock::given(method("POST"))
            .and(path("/store"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&result))
            .mount(&mock_server)
            .await;

        let client = NomtClient::with_api_key(&mock_server.uri(), "super-secret-nomt-key");
        assert!(!format!("{client:?}").contains("super-secret-nomt-key"));
        assert!(client.store("user-1", "report", b"data").await.is_err());
        assert!(client.get_proof("../admin").await.is_err());
    }

    #[tokio::test]
    async fn test_store_failure() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/store"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;

        // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
        let client = NomtClient::new(&mock_server.uri());
        let result = client.store("user-1", "report", b"data").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_get_proof_success() {
        let mock_server = MockServer::start().await;
        let proof = NomtProof {
            leaf_hash: "abc".to_string(),
            siblings: vec!["s1".to_string()],
            path: vec![true],
            root: "root".to_string(),
        };

        Mock::given(method("GET"))
            .and(path("/proof/abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&proof))
            .mount(&mock_server)
            .await;

        let client = NomtClient::new(&mock_server.uri());
        let result = client.get_proof("abc").await.unwrap();
        assert!(result.is_some());
        let p = result.unwrap();
        assert_eq!(p.leaf_hash, "abc");
    }

    #[tokio::test]
    async fn test_get_proof_not_found() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/proof/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&mock_server)
            .await;

        // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
        let client = NomtClient::new(&mock_server.uri());
        let result = client.get_proof("missing").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_verify_success() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/verify/abc"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"verified": true})),
            )
            .mount(&mock_server)
            .await;

        let client = NomtClient::new(&mock_server.uri());
        let result = client.verify("abc").await.unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn test_verify_failure() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/verify/bad"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;

        let client = NomtClient::new(&mock_server.uri());
        let result = client.verify("bad").await.unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn test_health_check_success() {
        let mock_server = MockServer::start().await;

        // TAG: surface=blockchain owner=blockchain-team rule=BLOCKCHAIN-001
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;

        let client = NomtClient::new(&mock_server.uri());
        assert!(client.health_check().await.unwrap());
    }

    #[tokio::test]
    async fn test_health_check_failure() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&mock_server)
            .await;

        let client = NomtClient::new(&mock_server.uri());
        assert!(!client.health_check().await.unwrap());
    }

    #[tokio::test]
    async fn test_health_check_connection_error() {
        // Use a port that's unlikely to be open
        let client = NomtClient::new("http://localhost:1");
        assert!(!client.health_check().await.unwrap());
    }
}
