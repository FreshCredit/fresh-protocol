//! Plaid product schema definitions
//!
//! Contains all Plaid product tables:
//! - auth: Account authentication data (routing/account numbers)
//! - identities: Identity data per account
// TAG: surface=database owner=platform-team rule=DB-001
//! - assets: Asset Reports
//! - balances: Balance history
//! - `consumer_reports`: Consumer Reports (credit data)
//! - employment: Employment verification
//! - enrich: Transaction enrichment
//! - income: Bank income
//! - `income_verification`: Payroll/employment verification
//! - `investments_holdings`, `investments_securities`, `investments_transactions`
//! - layer: Plaid Layer data
//! - liabilities: Credit cards, mortgages, student loans
//! - monitor: Plaid Monitor alerts
//! - `recurring_transactions`: Recurring payment detection
//! - `signal_evaluations`: Signal score evaluations
//! - statements: Bank statements
//! - `transactions_sync`: Transaction sync cursors
//!
//! COMPLIANCE: §10 Unified Database Schema Architecture

pub mod indexes;
pub mod tables;

use anyhow::Result;
use libsql::Connection;
use tracing::info;

// TAG: surface=database owner=platform-team rule=DB-001
/// Initialize all Plaid tables (convenience function)
/// # Errors
///
/// Returns an error if the operation fails.
pub async fn initialize_all_plaid_tables(conn: &Connection) -> Result<()> {
    info!("[ARCH-007] Initializing plaid tables");
    tables::auth::initialize_plaid_auth_tables(conn).await?;
    tables::assets::initialize_plaid_assets_tables(conn).await?;
    tables::reports::initialize_plaid_reports_tables(conn).await?;
    tables::income::initialize_plaid_income_tables(conn).await?;
    tables::investments::initialize_plaid_investments_tables(conn).await?;
    tables::liabilities::initialize_plaid_liabilities_tables(conn).await?;
    tables::monitoring::initialize_plaid_monitoring_tables(conn).await?;
    indexes::initialize_plaid_indexes(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_plaid_tables_initialize_in_memory() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .expect("in-memory db");
        let conn = db.connect().expect("connect");
        initialize_all_plaid_tables(&conn)
            .await
            .expect("initialize_all_plaid_tables");
        let mut rows = conn
            .query("SELECT count(*) FROM sqlite_master WHERE type='table'", ())
            .await
            .expect("query");
        let row = rows.next().await.expect("next").expect("row");
        assert!(row.get::<i64>(0).expect("count") >= 1);
    }
}
