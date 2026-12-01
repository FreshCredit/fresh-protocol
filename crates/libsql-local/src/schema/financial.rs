//! Financial schema definitions: accounts, transactions
//!
//! Tables in this module:
//! - accounts: Linked financial accounts (Plaid integration) + `FreshCredit` tradelines
//! - transactions: Financial transaction records
// TAG: surface=database owner=platform-team rule=DB-001
//!
//! NOTE: balances table is in plaid.rs as it's part of Plaid Balance product
//!
//! TRADELINE SUPPORT:
//! Accounts with `account_type` = '`loan_tradeline`' or '`credit_tradeline`' are
//! FreshCredit-originated tradelines from UCP credit product purchases.
//! These use the origination_* and apr/term columns for tradeline tracking.
//! Only products with `product_category` = 'credit' create tradelines.
//!
//! COMPLIANCE: §10 Unified Database Schema Architecture

use anyhow::Result;
use libsql::Connection;

use super::try_create_index;
use tracing::info;

// TAG: surface=database owner=platform-team rule=DB-001
/// Initialize financial tables
///
/// Creates 2 tables: accounts, transactions
/// NOTE: balances is in plaid.rs as part of Plaid Balance product
/// # Errors
///
/// Returns an error if the operation fails.
#[allow(clippy::too_many_lines)]
pub async fn initialize_financial_tables(conn: &Connection) -> Result<()> {
    info!("[ARCH-007] Initializing financial tables");
    // Create accounts table that matches production schema
    // Foreign key disabled to allow account creation before user_profile exists
    freshcredit_libsql_common::schema::ensure_table_ddl(
        conn,
        "CREATE TABLE IF NOT EXISTS accounts (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            plaid_account_id TEXT,
            plaid_access_token TEXT,
            account_id TEXT UNIQUE,
            institution_id TEXT,
            institution_name TEXT,
            institution_logo TEXT,
            account_name TEXT,
            account_type TEXT NOT NULL,
            account_subtype TEXT,
            mask TEXT,
            balance_available REAL,
            balance_current REAL,
            balance_limit REAL,
            current_balance REAL,
            available_balance REAL,
            balance_as_of DATETIME,
            currency TEXT DEFAULT 'USD',
            currency_code TEXT DEFAULT 'USD',
            balance REAL DEFAULT 0.0,
            is_funding_source BOOLEAN DEFAULT FALSE,
            is_active BOOLEAN DEFAULT TRUE,
            date_opened DATE,
            credit_limit DECIMAL(12,2),
            -- Tradeline columns (for FreshCredit-originated accounts)
            -- Only populated when account_type = 'loan_tradeline' or 'credit_tradeline'
            origination_date DATE,
            origination_amount REAL,
            apr REAL,
            term_months INTEGER,
            monthly_payment REAL,
            offer_id TEXT,
            product_category TEXT,
            ucp_order_id TEXT,
            payment_id TEXT,
            blockchain_hash TEXT,
            block_number INTEGER,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )",
    )
    .await?;

    // Create transactions table that matches production schema
    // TAG: surface=database owner=platform-team rule=DB-001
    // Uses plaid_transaction_id UNIQUE constraint for deduplication
    // The account_id FK references accounts(id), matching every other
    // account_id FK in the canonical schema (plaid/payments tables) and the
    // browser vault lane, which stores the accounts.id primary key in
    // transactions.account_id. It previously referenced accounts(account_id),
    // so every browser transaction push failed FK enforcement on per-user
    // cloud databases.
    freshcredit_libsql_common::schema::ensure_table_ddl(
        conn,
        "CREATE TABLE IF NOT EXISTS transactions (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            account_id TEXT NOT NULL,
            plaid_transaction_id TEXT UNIQUE,
            amount REAL NOT NULL,
            iso_currency_code TEXT DEFAULT 'USD',
            unofficial_currency_code TEXT,
            category TEXT,
            subcategory TEXT,
            personal_finance_category_primary TEXT,
            personal_finance_category_detailed TEXT,
            personal_finance_category_icon TEXT,
            transaction_type TEXT,
            name TEXT NOT NULL,
            merchant_name TEXT,
            merchant_logo_url TEXT,
            pending BOOLEAN DEFAULT FALSE,
            account_owner TEXT,
            date DATE NOT NULL,
            authorized_date DATE,
            location_address TEXT,
            location_city TEXT,
            location_region TEXT,
            location_postal_code TEXT,
            location_country TEXT,
            location_lat REAL,
            location_lon REAL,
            payment_channel TEXT,
            raw_transaction_data TEXT,
            blockchain_hash TEXT,
            block_number INTEGER,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (user_id) REFERENCES user_profile (id) ON DELETE CASCADE,
            FOREIGN KEY (account_id) REFERENCES accounts (id) ON DELETE CASCADE
        )",
    )
    .await?;

    // TAG: surface=database owner=platform-team rule=DB-001
    // Create indexes for accounts and transactions tables (using defensive helper for cloud schema compatibility)
    try_create_index(
        conn,
        "CREATE INDEX IF NOT EXISTS idx_accounts_user_id ON accounts(user_id)",
    )
    .await?;
    try_create_index(
        conn,
        "CREATE INDEX IF NOT EXISTS idx_transactions_account_id ON transactions(account_id)",
    )
    .await?;
    try_create_index(
        conn,
        "CREATE INDEX IF NOT EXISTS idx_transactions_date ON transactions(date)",
    )
    .await?;
    // ISSUE 7 FIX: Use plaid_transaction_id UNIQUE constraint on table instead of composite index
    try_create_index(conn, "CREATE INDEX IF NOT EXISTS idx_transactions_plaid_txn_id ON transactions(plaid_transaction_id)").await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_financial_tables_initialize_in_memory() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .expect("in-memory db");
        let conn = db.connect().expect("connect");
        initialize_financial_tables(&conn)
            .await
            .expect("initialize_financial_tables");
        let mut rows = conn
            .query(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='accounts'",
                (),
            )
            .await
            .expect("query");
        let row = rows.next().await.expect("next").expect("row");
        assert_eq!(row.get::<i64>(0).expect("count"), 1);
    }
}
