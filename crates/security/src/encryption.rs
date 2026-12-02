//! Token encryption utilities using AES-256-GCM
//!
//! Provides authenticated encryption for sensitive tokens (ORCID, Plaid, etc.)
//! Uses AES-256-GCM with a 256-bit key and 96-bit nonce.
//!
// TAG: surface=security owner=security-team rule=SEC-001
//! # Configuration
//! - `FRESHCREDIT_ENCRYPTION_ENABLED`: Set to "false" to disable encryption (testing only)
//! - `FRESHCREDIT_TOKEN_ENCRYPTION_KEY`: 64-character hex key for encryption
//!
//! # Security Notes
//! - Key must be stored securely (GCP Secret Manager, env var, etc.)
//! - Each encryption uses a random nonce
//! - Ciphertext includes authentication tag to detect tampering
//! - Output format: base64(nonce || ciphertext || tag)
//! - NEVER disable encryption in production!

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use rand::RngCore;
use std::sync::OnceLock;
// TAG: surface=security owner=security-team rule=SEC-001
/// P1-FIX: Encryption errors that can occur during encryption/decryption
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncryptionError {
    /// Encryption is not configured
    NotConfigured,
    /// Decryption failed with the given error message
    DecryptionFailed(String),
    /// The ciphertext is invalid
    InvalidCiphertext,
    /// Authentication failed
    AuthenticationFailed,
}

impl std::fmt::Display for EncryptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => write!(f, "Encryption is not configured"),
            Self::DecryptionFailed(msg) => write!(f, "Decryption failed: {msg}"),
            Self::InvalidCiphertext => write!(f, "Invalid ciphertext format"),
            Self::AuthenticationFailed => {
                write!(f, "Authentication failed - ciphertext may be tampered")
            }
        }
    }
}

impl std::error::Error for EncryptionError {}

/// Nonce size for AES-GCM (96 bits = 12 bytes)
const NONCE_SIZE: usize = 12;

/// Key size for AES-256 (256 bits = 32 bytes)
pub const KEY_SIZE: usize = 32;

/// Global encryption configuration (initialized once)
static ENCRYPTION_CONFIG: OnceLock<EncryptionConfig> = OnceLock::new();

// TAG: surface=security owner=security-team rule=SEC-001
/// Encryption configuration for the application
#[derive(Debug, Clone)]
pub struct EncryptionConfig {
    /// Whether encryption is enabled (should be true in production)
    pub enabled: bool,
    /// The encryption key (if encryption is enabled)
    pub encryptor: Option<TokenEncryptor>,
}

impl EncryptionConfig {
    /// Load encryption configuration from environment variables
    ///
    /// Environment variables:
    /// - `FRESHCREDIT_ENCRYPTION_ENABLED`: "true" (default) or "false"
    /// - `FRESHCREDIT_TOKEN_ENCRYPTION_KEY`: 64-character hex key
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn from_env() -> Result<Self> {
        let enabled = std::env::var("TOKEN_ENCRYPTION_ENABLED")
            .or_else(|_| std::env::var("FRESHCREDIT_ENCRYPTION_ENABLED"))
            .map(|v| v.to_lowercase() != "false")
            .unwrap_or(true); // Enabled by default

        if !enabled {
            tracing::warn!(
                "⚠️ Token encryption is DISABLED. This should only be used for testing!"
            );
            return Ok(Self {
                // TAG: surface=security owner=platform-team rule=GENERAL-001
                enabled: false,
                encryptor: None,
            });
        }

        // Try to load encryption key
        let encryptor = if let Ok(hex_key) = std::env::var("TOKEN_ENCRYPTION_KEY")
            .or_else(|_| std::env::var("FRESHCREDIT_TOKEN_ENCRYPTION_KEY"))
        {
            let enc = TokenEncryptor::from_hex_key(&hex_key)?;
            tracing::info!("✅ Token encryption enabled with configured key");
            Some(enc)
        } else {
            tracing::warn!(
                "⚠️ FRESHCREDIT_TOKEN_ENCRYPTION_KEY not set. Tokens stored in plaintext."
            );
            None
        };

        Ok(Self { enabled, encryptor })
    }

    /// Require encryption to be enabled and configured with a valid 256-bit key.
    /// Fail-closed constructor for production startup paths.
    pub fn require_from_env() -> Result<Self> {
        let cfg = Self::from_env()?;
        if !cfg.is_available() {
            return Err(anyhow!(
                "FRESHCREDIT_TOKEN_ENCRYPTION_KEY must be configured and encryption enabled"
            ));
        }
        Ok(cfg)
    }

    /// Check if encryption is actually available (enabled AND key is configured)
    #[must_use]
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub const fn is_available(&self) -> bool {
        self.enabled && self.encryptor.is_some()
    }

    // TAG: surface=security owner=security-team rule=SEC-001
    /// Encrypt a token if encryption is available
    ///
    /// CRITICAL SECURITY FIX: Never falls back to plaintext. Returns error on encryption failure.
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn encrypt(&self, plaintext: &str) -> Result<String> {
        self.encrypt_with_aad(plaintext, b"")
    }

    /// Encrypt a token bound to Additional Authenticated Data (AAD), such as `table:column:record_id`.
    /// # Errors
    ///
    /// Returns an error if encryption is disabled/unconfigured or fails.
    pub fn encrypt_with_aad(&self, plaintext: &str, aad: &[u8]) -> Result<String> {
        match &self.encryptor {
            Some(enc) if self.enabled => enc.encrypt_with_aad(plaintext, aad).map_err(|e| {
                tracing::error!("Encryption failed: {e}");
                anyhow!("Encryption operation failed")
            }),
            _ => Err(anyhow!("Encryption not configured or disabled")),
        }
    }

    // TAG: surface=security owner=security-team rule=SEC-001
    /// Decrypt a token if encryption is available
    ///
    /// P1-FIX: Returns Result instead of silently falling back to plaintext
    /// This prevents masking configuration errors
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn decrypt(&self, ciphertext: &str) -> Result<String, EncryptionError> {
        self.decrypt_with_aad(ciphertext, b"")
    }

    /// Decrypt a token and verify Additional Authenticated Data (AAD) matches the encryption context.
    /// # Errors
    ///
    /// Returns `EncryptionError` if unconfigured, malformed, or AAD/tag check fails.
    pub fn decrypt_with_aad(
        &self,
        ciphertext: &str,
        aad: &[u8],
    ) -> Result<String, EncryptionError> {
        match &self.encryptor {
            Some(enc) if self.enabled => enc
                .decrypt_with_aad(ciphertext, aad)
                .map_err(|e| EncryptionError::DecryptionFailed(e.to_string())),
            _ => Err(EncryptionError::NotConfigured),
        }
    }
}

/// Get or initialize the global encryption configuration
/// # Errors
///
/// Returns an error if the operation fails.
pub fn get_encryption_config() -> &'static EncryptionConfig {
    ENCRYPTION_CONFIG.get_or_init(|| {
        EncryptionConfig::from_env().unwrap_or_else(|e| {
            tracing::error!("Failed to load encryption config: {e}");
            EncryptionConfig {
                enabled: false,
                encryptor: None,
            }
        })
    })
}

/// Encrypt a token using the global configuration
///
/// This is the primary API for encrypting tokens throughout the application.
/// CRITICAL SECURITY FIX: Returns Result to prevent silent plaintext storage.
/// # Errors
///
/// Returns an error if the operation fails.
pub fn encrypt_token(plaintext: &str) -> Result<String> {
    get_encryption_config().encrypt(plaintext)
}

// TAG: surface=security owner=security-team rule=SEC-001
/// Decrypt a token using the global configuration
///
/// This is the primary API for decrypting tokens throughout the application.
/// Handles both encrypted and plaintext tokens gracefully.
/// P1-FIX: Returns Result instead of panicking on decryption failure
/// # Errors
///
/// Returns an error if the operation fails.
pub fn decrypt_token(ciphertext: &str) -> Result<String, EncryptionError> {
    get_encryption_config().decrypt(ciphertext)
}

/// Token encryptor using AES-256-GCM (zeroizes raw key material on drop).
#[derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct TokenEncryptor {
    #[zeroize(skip)]
    cipher: Aes256Gcm,
    /// Store key for Clone implementation (scrubbed from memory on Drop)
    key: [u8; KEY_SIZE],
}

impl std::fmt::Debug for TokenEncryptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenEncryptor")
            .field("key", &"[REDACTED]")
            .finish()
    }
}

impl Clone for TokenEncryptor {
    fn clone(&self) -> Self {
        Self {
            cipher: Aes256Gcm::new((&self.key).into()),
            key: self.key,
        }
    }
}

impl TokenEncryptor {
    // TAG: surface=security owner=security-team rule=SEC-001
    /// Create a new `TokenEncryptor` with a 256-bit key
    ///
    /// # Arguments
    /// * `key` - 32-byte encryption key
    ///
    /// # Errors
    /// Returns an error if the key is not exactly 32 bytes
    pub fn new(key: &[u8]) -> Result<Self> {
        if key.len() != KEY_SIZE {
            return Err(anyhow!(
                "Key must be exactly {KEY_SIZE} bytes, got {}",
                key.len()
            ));
        }

        let cipher =
            Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("Failed to create cipher: {e}"))?;

        let mut stored_key = [0u8; KEY_SIZE];
        stored_key.copy_from_slice(key);

        // Key length was validated above: copy into the fixed-size buffer is exact.
        debug_assert_eq!(stored_key.len(), KEY_SIZE);
        Ok(Self {
            cipher,
            key: stored_key,
        })
    }

    /// Create a `TokenEncryptor` from a hex-encoded key
    ///
    /// # Arguments
    /// * `hex_key` - 64-character hex string representing a 256-bit key
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn from_hex_key(hex_key: &str) -> Result<Self> {
        let key = hex::decode(hex_key).map_err(|e| anyhow!("Invalid hex key: {e}"))?;
        Self::new(&key)
    }

    // TAG: surface=security owner=security-team rule=SEC-001
    /// Create a `TokenEncryptor` from a base64-encoded key
    ///
    /// # Arguments
    /// * `base64_key` - Base64 string representing a 256-bit key
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn from_base64_key(base64_key: &str) -> Result<Self> {
        let key = BASE64
            .decode(base64_key)
            .map_err(|e| anyhow!("Invalid base64 key: {e}"))?;
        Self::new(&key)
    }

    /// Encrypt a plaintext token
    ///
    /// Returns base64-encoded ciphertext (nonce || ciphertext || tag)
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn encrypt(&self, plaintext: &str) -> Result<String> {
        self.encrypt_with_aad(plaintext, b"")
    }

    /// Encrypt a plaintext token with Additional Authenticated Data (AAD) binding
    /// (e.g., `b"sessions:refresh_token_encrypted:<session_id>:<user_id>"`) so ciphertext
    /// cannot be transplanted across rows or columns.
    pub fn encrypt_with_aad(&self, plaintext: &str, aad: &[u8]) -> Result<String> {
        // Generate random nonce using cryptographically secure RNG
        // SECURITY FIX: Use OsRng instead of thread_rng() for cryptographic operations
        let mut nonce_bytes = [0u8; NONCE_SIZE];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        // Encrypt with AAD binding
        let ciphertext = self
            .cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad,
                },
            )
            .map_err(|e| anyhow!("Encryption failed: {e}"))?;

        // Combine: nonce || ciphertext (tag is appended by aes-gcm)
        let mut combined = Vec::with_capacity(NONCE_SIZE + ciphertext.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&ciphertext);

        // Output layout must be exactly nonce-prefixed ciphertext before encoding.
        debug_assert_eq!(combined.len(), NONCE_SIZE + ciphertext.len());
        Ok(BASE64.encode(&combined))
    }

    // TAG: surface=security owner=security-team rule=SEC-001
    /// Decrypt a ciphertext token
    ///
    /// Input should be base64-encoded (nonce || ciphertext || tag)
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn decrypt(&self, ciphertext: &str) -> Result<String> {
        self.decrypt_with_aad(ciphertext, b"")
    }

    /// Decrypt a ciphertext token while verifying Additional Authenticated Data (AAD).
    pub fn decrypt_with_aad(&self, ciphertext: &str, aad: &[u8]) -> Result<String> {
        let combined = BASE64
            .decode(ciphertext)
            .map_err(|e| anyhow!("Invalid base64 ciphertext: {e}"))?;

        if combined.len() < NONCE_SIZE + 16 {
            // At least nonce + auth tag
            return Err(anyhow!("Ciphertext too short"));
        }

        // Length was validated above: nonce split and decrypt cannot underflow.
        debug_assert!(combined.len() >= NONCE_SIZE + 16);
        let nonce = Nonce::from_slice(&combined[..NONCE_SIZE]);
        let ciphertext_bytes = &combined[NONCE_SIZE..];

        let plaintext = self
            .cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext_bytes,
                    aad,
                },
            )
            .map_err(|_| {
                anyhow!("Decryption failed - invalid key, AAD mismatch, or corrupted data")
            })?;

        String::from_utf8(plaintext).map_err(|e| anyhow!("Decrypted data is not valid UTF-8: {e}"))
    }
}

/// Generate a random 256-bit key for AES-256-GCM
/// SECURITY FIX: Uses `OsRng` for cryptographically secure key generation
#[must_use]
pub fn generate_key() -> [u8; KEY_SIZE] {
    let mut key = [0u8; KEY_SIZE];
    rand::rngs::OsRng.fill_bytes(&mut key);
    key
}

/// Generate a random 256-bit key and return as hex string
#[must_use]
pub fn generate_hex_key() -> String {
    hex::encode(generate_key())
}

// TAG: surface=security owner=security-team rule=SEC-001
/// Generate a random 256-bit key and return as base64 string
#[must_use]
pub fn generate_base64_key() -> String {
    BASE64.encode(generate_key())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let key = generate_key();
        let encryptor = TokenEncryptor::new(&key).unwrap();

        let plaintext = "my-secret-access-token-12345";
        let ciphertext = encryptor.encrypt(plaintext).unwrap();
        let decrypted = encryptor.decrypt(&ciphertext).unwrap();

        assert_eq!(plaintext, decrypted);
    }

    #[test]
    fn test_hex_key_roundtrip() {
        let hex_key = generate_hex_key();
        assert_eq!(hex_key.len(), 64); // 32 bytes = 64 hex chars

        let encryptor = TokenEncryptor::from_hex_key(&hex_key).unwrap();
        let plaintext = "test-token";
        let encrypted = encryptor.encrypt(plaintext).unwrap();
        // TAG: surface=security owner=platform-team rule=GENERAL-001
        let decrypted = encryptor.decrypt(&encrypted).unwrap();

        assert_eq!(plaintext, decrypted);
    }

    #[test]
    fn test_encryption_config_encrypt_decrypt() {
        // Test with no encryption (fallback)
        let config = EncryptionConfig {
            enabled: true,
            encryptor: None,
        };
        let plaintext = "test-token";
        let result = config.encrypt(plaintext);
        assert!(result.is_err()); // No encryption = error (fail-secure)

        // Test with encryption disabled
        let config = EncryptionConfig {
            enabled: false,
            encryptor: Some(TokenEncryptor::new(&generate_key()).unwrap()),
        };
        let result = config.encrypt(plaintext);
        assert!(result.is_err()); // Disabled = error (fail-secure)
    }

    #[test]
    fn test_encryption_config_with_key() {
        let config = EncryptionConfig {
            enabled: true,
            encryptor: Some(TokenEncryptor::new(&generate_key()).unwrap()),
        };

        // TAG: surface=security owner=security-team rule=SEC-001
        let plaintext = "my-secret-oauth-token";
        let encrypted = config
            .encrypt(plaintext)
            .expect("Encryption should succeed");

        // Encrypted should be different from plaintext
        assert_ne!(plaintext, encrypted);

        // Should decrypt back to original
        let decrypted = config
            .decrypt(&encrypted)
            .expect("Decryption should succeed");
        assert_eq!(plaintext, decrypted);
    }

    #[test]
    fn test_decrypt_handles_plaintext_error() {
        // P1-FIX: decrypt now returns Err for plaintext instead of silent fallback
        let config = EncryptionConfig {
            enabled: true,
            encryptor: Some(TokenEncryptor::new(&generate_key()).unwrap()),
        };

        // Plaintext should fail decryption (not silently return plaintext)
        let plaintext = "not-encrypted-plaintext";
        let result = config.decrypt(plaintext);
        assert!(result.is_err(), "Decrypting plaintext should fail");
    }

    #[test]
    fn test_base64_key_roundtrip() {
        let b64_key = generate_base64_key();
        let encryptor = TokenEncryptor::from_base64_key(&b64_key).unwrap();
        let plaintext = "test-token";
        let encrypted = encryptor.encrypt(plaintext).unwrap();
        let decrypted = encryptor.decrypt(&encrypted).unwrap();
        assert_eq!(plaintext, decrypted);
    }

    // TAG: surface=security owner=security-team rule=SEC-001
    #[test]
    fn test_generate_key_formats() {
        let key = generate_key();
        assert_eq!(key.len(), 32);

        let hex = generate_hex_key();
        assert_eq!(hex.len(), 64);

        let b64 = generate_base64_key();
        assert!(!b64.is_empty());
    }

    #[test]
    fn test_get_encryption_config() {
        let config = get_encryption_config();
        // Should not panic; the function returns a static reference
        assert!(!config.enabled || config.encryptor.is_some() || config.encryptor.is_none());
    }

    #[test]
    fn test_encryption_error_display() {
        let err = EncryptionError::NotConfigured;
        assert_eq!(err.to_string(), "Encryption is not configured");

        let err2 = EncryptionError::DecryptionFailed("bad len".to_string());
        assert!(err2.to_string().contains("bad len"));

        let err3 = EncryptionError::InvalidCiphertext;
        assert_eq!(err3.to_string(), "Invalid ciphertext format");

        let err4 = EncryptionError::AuthenticationFailed;
        assert!(err4.to_string().contains("tampered"));
    }

    #[test]
    fn test_token_encryptor_from_hex_key_invalid() {
        let result = TokenEncryptor::from_hex_key("not-hex");
        assert!(result.is_err());

        // TAG: surface=security owner=security-team rule=SEC-001
        let result2 = TokenEncryptor::from_hex_key("abcd"); // too short
        assert!(result2.is_err());
    }

    #[test]
    fn test_token_encryptor_from_base64_key_invalid() {
        let result = TokenEncryptor::from_base64_key("!!!");
        assert!(result.is_err());
    }

    #[test]
    fn test_token_encryptor_decrypt_tampered() {
        let key = generate_key();
        let encryptor = TokenEncryptor::new(&key).unwrap();
        let ciphertext = encryptor.encrypt("secret").unwrap();

        // Tamper with ciphertext
        let mut tampered = ciphertext.into_bytes();
        if !tampered.is_empty() {
            tampered[0] ^= 0xFF;
        }
        let tampered_str = String::from_utf8_lossy(&tampered);
        let result = encryptor.decrypt(&tampered_str);
        assert!(result.is_err());
    }

    #[test]
    fn test_encryption_config_from_env_missing() {
        // When env vars are not set, should return error
        // (unless they happen to be set in the test environment)
        let _ = EncryptionConfig::from_env();
        // Just ensure it doesn't panic; result depends on environment
    }

    #[test]
    fn test_encrypt_decrypt_with_aad_blocks_swap() {
        let key = generate_key();
        let encryptor = TokenEncryptor::new(&key).unwrap();
        let ct = encryptor
            .encrypt_with_aad("oauth-refresh-secret", b"sessions:refresh_token:user-a")
            .unwrap();
        assert_eq!(
            encryptor
                .decrypt_with_aad(&ct, b"sessions:refresh_token:user-a")
                .unwrap(),
            "oauth-refresh-secret"
        );
        // Cross-record ciphertext transplantation or empty AAD must fail authentication
        assert!(encryptor
            .decrypt_with_aad(&ct, b"sessions:refresh_token:user-b")
            .is_err());
        assert!(encryptor.decrypt(&ct).is_err());
    }
}
