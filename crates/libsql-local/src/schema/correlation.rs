//! Correlation engine schema definitions
//!
//! Contains correlation tables:
//! - `correlation_preferences`: User correlation settings
//! - `correlation_insights`: Generated insights
//! - `correlation_metrics`: Aggregated metrics
//!
//! COMPLIANCE: §10 Unified Database Schema Architecture

use anyhow::Result;
use libsql::Connection;
use tracing::info;

// TAG: surface=database owner=platform-team rule=DB-001
/// Initialize correlation engine tables
/// # Errors
///
/// Returns an error if the operation fails.
pub async fn initialize_correlation_tables(conn: &Connection) -> Result<()> {
    info!("[ARCH-007] Initializing correlation tables");
    freshcredit_libsql_common::schema::ensure_table_ddl(
        conn,
        "CREATE TABLE IF NOT EXISTS correlation_preferences (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL REFERENCES user_profile(id),
            source_type TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            anonymization_level TEXT NOT NULL DEFAULT 'aggregate',
            retention_days INTEGER NOT NULL DEFAULT 90,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(user_id, source_type)
        )",
    )
    .await?;

    freshcredit_libsql_common::schema::ensure_table_ddl(
        conn,
        "CREATE TABLE IF NOT EXISTS correlation_insights (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL REFERENCES user_profile(id),
            insight_type TEXT NOT NULL,
            title TEXT NOT NULL,
            description TEXT NOT NULL,
            sources TEXT NOT NULL,
            confidence_score REAL NOT NULL,
            data_points INTEGER NOT NULL,
            insight_data TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            expires_at TEXT
        )",
    )
    .await?;

    // TAG: surface=database owner=platform-team rule=DB-001
    freshcredit_libsql_common::schema::ensure_table_ddl(
        conn,
        "CREATE TABLE IF NOT EXISTS correlation_metrics (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL REFERENCES user_profile(id),
            metric_type TEXT NOT NULL,
            metric_name TEXT NOT NULL,
            metric_value REAL NOT NULL,
            period_start TEXT NOT NULL,
            period_end TEXT NOT NULL,
            sources TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        )",
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_correlation_tables_initialize_in_memory() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .expect("in-memory db");
        let conn = db.connect().expect("connect");
        initialize_correlation_tables(&conn)
            .await
            .expect("initialize_correlation_tables");
        let mut rows = conn
            .query("SELECT count(*) FROM sqlite_master WHERE type='table'", ())
            .await
            .expect("query");
        let row = rows.next().await.expect("next").expect("row");
        assert!(row.get::<i64>(0).expect("count") >= 1);
    }
}
