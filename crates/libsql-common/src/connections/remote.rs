//! Direct remote connection implementation

use async_trait::async_trait;
use libsql::Database;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

// TAG: surface=database owner=platform-team rule=DB-001
use crate::connection::{ConnectionHealth, ConnectionMode, DatabaseConnection};
use crate::connections::ReconnectingConnection;

const REMOTE_STREAM_POOL_SIZE: usize = 16;

// TAG: surface=database owner=platform-team rule=DB-001
/// Direct remote connection to Turso
///
/// This connection type provides:
/// - Direct HTTP/HTTPS connection to Turso edge
/// - Strong consistency for all reads
/// - No local state or caching
///
/// # Example
///
/// ```rust,no_run
/// use freshcredit_libsql_common::connections::RemoteConnection;
/// use freshcredit_libsql_common::DatabaseConnection;
///
/// async fn example() -> anyhow::Result<()> {
///     let db = libsql::Builder::new_remote(
///         "libsql://my-db.turso.io".to_string(),
///         "my-token".to_string(),
///     ).build().await?;
///
///     let conn = RemoteConnection::new(db);
///     let rows = conn.query("SELECT 1", vec![]).await?;
///     Ok(())
/// }
/// ```
#[derive(Debug)]
pub struct RemoteConnection {
    // TAG: surface=database owner=platform-team rule=GENERAL-001
    db: Arc<Database>,
    pool: Vec<OnceLock<ReconnectingConnection>>,
    next_slot: AtomicUsize,
}

impl RemoteConnection {
    /// Create a new remote connection
    #[must_use]
    pub fn new(db: Database) -> Self {
        let pool = (0..REMOTE_STREAM_POOL_SIZE)
            .map(|_| OnceLock::new())
            .collect();
        Self {
            db: Arc::new(db),
            pool,
            next_slot: AtomicUsize::new(0),
        }
    }

    /// Acquire a pooled persistent `ReconnectingConnection` handle in round-robin.
    fn acquire_pooled(&self) -> anyhow::Result<&ReconnectingConnection> {
        let idx = self.next_slot.fetch_add(1, Ordering::AcqRel) % self.pool.len();
        let slot = &self.pool[idx];
        if let Some(conn) = slot.get() {
            return Ok(conn);
        }
        let fresh = ReconnectingConnection::connect(Arc::clone(&self.db))?;
        let _ = slot.set(fresh);
        slot.get()
            .ok_or_else(|| anyhow::anyhow!("remote connection pool slot uninitialized"))
    }

    /// Create a new remote connection with URL and token
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn connect(url: &str, token: &str) -> anyhow::Result<Self> {
        let db = libsql::Builder::new_remote(url.to_string(), token.to_string())
            .build()
            .await?;
        Ok(Self::new(db))
    }

    /// Get the underlying database (for advanced operations)
    #[must_use]
    pub fn database(&self) -> Arc<Database> {
        self.db.clone()
    }
}

// TAG: surface=database owner=platform-team rule=DB-001
#[async_trait]
impl DatabaseConnection for RemoteConnection {
    async fn query(&self, sql: &str, params: Vec<libsql::Value>) -> anyhow::Result<libsql::Rows> {
        let pooled = self.acquire_pooled()?;
        Ok(pooled.query(sql, params).await?)
    }

    async fn execute(&self, sql: &str, params: Vec<libsql::Value>) -> anyhow::Result<u64> {
        let pooled = self.acquire_pooled()?;
        Ok(pooled.execute(sql, params).await?)
    }

    async fn execute_batch(&self, sql: &str) -> anyhow::Result<()> {
        let pooled = self.acquire_pooled()?;
        pooled
            .run_with_reconnect(|conn| async move {
                let _ = conn.execute_batch(sql).await?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    #[allow(clippy::cast_possible_truncation)]
    async fn health_check(&self) -> anyhow::Result<ConnectionHealth> {
        let start = Instant::now();
        let pooled = self.acquire_pooled()?;

        match pooled.query("SELECT 1", ()).await {
            Ok(_) => {
                // TAG: surface=database owner=platform-team rule=GENERAL-001
                let latency = start.elapsed().as_millis() as u64;
                Ok(ConnectionHealth {
                    mode: ConnectionMode::DirectRemote,
                    latency_ms: latency,
                    is_healthy: true,
                    last_sync_at: None,
                    cache_hit_rate: None,
                })
            }
            Err(e) => {
                let latency = start.elapsed().as_millis() as u64;
                tracing::warn!("Remote health check failed: {}", e);
                Ok(ConnectionHealth {
                    mode: ConnectionMode::DirectRemote,
                    latency_ms: latency,
                    is_healthy: false,
                    last_sync_at: None,
                    cache_hit_rate: None,
                })
            }
        }
    }

    fn connection_mode(&self) -> ConnectionMode {
        ConnectionMode::DirectRemote
    }
}
