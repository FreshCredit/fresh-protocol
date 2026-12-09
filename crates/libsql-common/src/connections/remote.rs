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
        let stmts = split_remote_sql_statements(sql);
        pooled
            .run_with_reconnect(|conn| {
                let stmts = stmts.clone();
                async move {
                    for stmt in stmts {
                        let upper = stmt.trim_start().to_ascii_uppercase();
                        if upper.starts_with("PRAGMA ") {
                            let _ = conn.execute(&stmt, ()).await;
                        } else {
                            let _ = conn.execute(&stmt, ()).await?;
                        }
                    }
                    Ok(())
                }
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

fn split_remote_sql_statements(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut stmts = Vec::new();
    let mut buf = String::new();
    let mut i = 0_usize;
    let mut saw_create = false;
    let mut saw_trigger_header = false;
    let mut depth = 0_usize;
    let mut word = String::new();

    let flush_word = |w: &mut String, sc: &mut bool, sth: &mut bool, d: &mut usize| {
        if w.is_empty() {
            return;
        }
        if w.eq_ignore_ascii_case("CREATE") {
            *sc = true;
            *sth = false;
        } else if *sc && (w.eq_ignore_ascii_case("TEMP") || w.eq_ignore_ascii_case("TEMPORARY")) {
        } else if *sc && w.eq_ignore_ascii_case("TRIGGER") {
            *sc = false;
            *sth = true;
        } else {
            *sc = false;
            if *sth && w.eq_ignore_ascii_case("BEGIN") {
                *d += 1;
                *sth = false;
            } else if *d > 0 && w.eq_ignore_ascii_case("CASE") {
                *d += 1;
            } else if *d > 0 && w.eq_ignore_ascii_case("END") {
                *d -= 1;
            }
        }
        w.clear();
    };

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            flush_word(
                &mut word,
                &mut saw_create,
                &mut saw_trigger_header,
                &mut depth,
            );
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            flush_word(
                &mut word,
                &mut saw_create,
                &mut saw_trigger_header,
                &mut depth,
            );
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' || b == b'[' {
            flush_word(
                &mut word,
                &mut saw_create,
                &mut saw_trigger_header,
                &mut depth,
            );
            let close = if b == b'[' { b']' } else { b };
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == close {
                    if close != b']' && i + 1 < bytes.len() && bytes[i + 1] == close {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            buf.push_str(&sql[start..i]);
            continue;
        }
        let Some(ch) = sql[i..].chars().next() else {
            break;
        };
        if ch.is_ascii_alphanumeric() || ch == '_' {
            word.push(ch);
            buf.push(ch);
        } else {
            flush_word(
                &mut word,
                &mut saw_create,
                &mut saw_trigger_header,
                &mut depth,
            );
            if ch == ';' && depth == 0 {
                let s = buf.trim().to_string();
                if !s.is_empty() {
                    stmts.push(s);
                }
                buf.clear();
                saw_create = false;
                saw_trigger_header = false;
            } else {
                buf.push(ch);
            }
        }
        i += ch.len_utf8();
    }
    let tail = buf.trim().to_string();
    if !tail.is_empty() {
        stmts.push(tail);
    }
    stmts
}
