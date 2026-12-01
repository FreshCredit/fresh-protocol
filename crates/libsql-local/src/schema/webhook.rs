//! Webhook schema definitions: `webhook_events`, notifications
//!
//! COMPLIANCE: §10 Unified Database Schema Architecture

use anyhow::Result;
use libsql::Connection;

use super::try_create_index;
use tracing::info;

// TAG: surface=database owner=platform-team rule=DB-001
/// Initialize webhook-related tables
/// # Errors
///
/// Returns an error if the operation fails.
pub async fn initialize_webhook_tables(conn: &Connection) -> Result<()> {
    info!("[ARCH-007] Initializing webhook tables");
    // Single-source DDL shared with notifications.rs so schema initialization order cannot drift
    freshcredit_libsql_common::schema::ensure_table_ddl(
        conn,
        super::notifications::WEBHOOK_EVENTS_TABLE_DDL,
    )
    .await?;

    // TAG: surface=database owner=platform-team rule=DB-001
    freshcredit_libsql_common::schema::ensure_table_ddl(
        conn,
        super::notifications::NOTIFICATIONS_TABLE_DDL,
    )
    .await?;

    // Create indexes for webhook tables (using defensive helper for cloud schema compatibility)
    try_create_index(
        conn,
        "CREATE INDEX IF NOT EXISTS idx_webhook_events_user_id ON webhook_events(user_id)",
    )
    .await?;
    try_create_index(
        conn,
        "CREATE INDEX IF NOT EXISTS idx_webhook_events_status ON webhook_events(status)",
    )
    .await?;
    try_create_index(
        // TAG: surface=database owner=platform-team rule=DB-001
        conn,
        "CREATE INDEX IF NOT EXISTS idx_webhook_events_provider ON webhook_events(provider)",
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_webhook_tables_initialize_in_memory() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .expect("in-memory db");
        let conn = db.connect().expect("connect");
        initialize_webhook_tables(&conn)
            .await
            .expect("initialize_webhook_tables");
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
