//! Notifications and webhook schema definitions
//!
//! Contains notification tables:
//! - `webhook_events`: Outbox pattern for webhook events
//! - notifications: In-app notifications
//!
//! COMPLIANCE: §10 Unified Database Schema Architecture

use anyhow::Result;
use libsql::Connection;
use tracing::info;

pub(crate) const WEBHOOK_EVENTS_TABLE_DDL: &str = "CREATE TABLE IF NOT EXISTS webhook_events (
            id TEXT PRIMARY KEY,
            user_id TEXT,
            provider TEXT NOT NULL,
            event_type TEXT NOT NULL,
            event_id TEXT UNIQUE,
            payload TEXT NOT NULL,
            status TEXT DEFAULT 'pending',
            retry_count INTEGER DEFAULT 0,
            error_message TEXT,
            processed_at DATETIME,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (user_id) REFERENCES user_profile (id) ON DELETE SET NULL
        )";

pub(crate) const NOTIFICATIONS_TABLE_DDL: &str = "CREATE TABLE IF NOT EXISTS notifications (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            notification_type TEXT NOT NULL,
            title TEXT NOT NULL,
            message TEXT,
            read_status INTEGER DEFAULT 0,
            action_url TEXT,
            metadata TEXT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            expires_at DATETIME,
            FOREIGN KEY (user_id) REFERENCES user_profile (id) ON DELETE CASCADE
        )";

// TAG: surface=database owner=platform-team rule=DB-001
/// Initialize webhook and notification tables
/// # Errors
///
/// Returns an error if the operation fails.
pub async fn initialize_notification_tables(conn: &Connection) -> Result<()> {
    info!("[ARCH-007] Initializing notifications tables");
    freshcredit_libsql_common::schema::ensure_table_ddl(conn, WEBHOOK_EVENTS_TABLE_DDL).await?;

    // TAG: surface=database owner=platform-team rule=DB-001
    freshcredit_libsql_common::schema::ensure_table_ddl(conn, NOTIFICATIONS_TABLE_DDL).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_notification_tables_initialize_in_memory() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .expect("in-memory db");
        let conn = db.connect().expect("connect");
        initialize_notification_tables(&conn)
            .await
            .expect("initialize_notification_tables");
        let mut rows = conn
            .query(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('webhook_events','notifications')",
                (),
            )
            .await
            .expect("query");
        let row = rows.next().await.expect("next").expect("row");
        assert_eq!(row.get::<i64>(0).expect("count"), 2);
    }
}
