//! Extracted statement rows awaiting user review before they are committed.
//!
//! The staging area between parsing a statement and writing transactions. Nothing
//! reaches the ledger until a draft is explicitly confirmed, so a misparsed
//! statement is corrected rather than silently absorbed.
use chrono::NaiveDateTime;
use rusqlite::{params, Connection, Result, Row};

#[derive(Debug, Clone, PartialEq)]
pub struct StatementDraftRow {
    pub id: String,
    pub origin: String,
    pub file_hash: String,
    pub instrument_id: Option<String>,
    pub issuer_name: Option<String>,
    pub masked_identifier: Option<String>,
    pub instrument_type: Option<String>,
    pub billing_period_start: Option<String>,
    pub billing_period_end: Option<String>,
    pub due_date: Option<String>,
    pub statement_date: Option<String>,
    pub current_balance: Option<i64>,
    pub minimum_due: Option<i64>,
    pub rows_json: String,
    pub status: String,
    pub created_at: Option<NaiveDateTime>,
    pub updated_at: Option<NaiveDateTime>,
    /// JSON array of pages that could not be read; None when complete.
    pub missing_pages: Option<String>,
    /// JSON array of `row_extractor::MissedLine`; None when there are none.
    pub missed_lines: Option<String>,
    /// The card network the statement names, for the account created at commit.
    pub network: Option<String>,
    /// The PDF password (encrypted) when the draft's account doesn't exist yet;
    /// it is stored for the account when the draft is committed.
    pub password_ciphertext: Option<Vec<u8>>,
    /// The opening balance (a card's previous balance) the statement prints,
    /// in minor units: with `current_balance` it shows whether the rows add up
    /// (P-21).
    pub opening_balance: Option<i64>,
}

const SELECT_COLUMNS: &str =
    "id, origin, file_hash, instrument_id, issuer_name, masked_identifier, \
     instrument_type, billing_period_start, billing_period_end, due_date, statement_date, \
     current_balance, minimum_due, rows_json, status, created_at, updated_at, missing_pages, missed_lines, \
     network, password_ciphertext, opening_balance";

/// Maps a result row onto a draft record.
fn row_from_sql(row: &Row) -> rusqlite::Result<StatementDraftRow> {
    Ok(StatementDraftRow {
        id: row.get(0)?,
        origin: row.get(1)?,
        file_hash: row.get(2)?,
        instrument_id: row.get(3)?,
        issuer_name: row.get(4)?,
        masked_identifier: row.get(5)?,
        instrument_type: row.get(6)?,
        billing_period_start: row.get(7)?,
        billing_period_end: row.get(8)?,
        due_date: row.get(9)?,
        statement_date: row.get(10)?,
        current_balance: row.get(11)?,
        minimum_due: row.get(12)?,
        rows_json: row.get(13)?,
        status: row.get(14)?,
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
        missing_pages: row.get(17)?,
        missed_lines: row.get(18)?,
        network: row.get(19)?,
        password_ciphertext: row.get(20)?,
        opening_balance: row.get(21)?,
    })
}

/// Stage an extracted draft for review.
pub fn insert(conn: &Connection, draft: &StatementDraftRow) -> Result<()> {
    conn.execute(
        "INSERT INTO statement_drafts \
         (id, origin, file_hash, instrument_id, issuer_name, masked_identifier, instrument_type, \
          billing_period_start, billing_period_end, due_date, statement_date, current_balance, \
          minimum_due, rows_json, status, missing_pages, missed_lines, network, password_ciphertext, \
          opening_balance) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            draft.id,
            draft.origin,
            draft.file_hash,
            draft.instrument_id,
            draft.issuer_name,
            draft.masked_identifier,
            draft.instrument_type,
            draft.billing_period_start,
            draft.billing_period_end,
            draft.due_date,
            draft.statement_date,
            draft.current_balance,
            draft.minimum_due,
            draft.rows_json,
            draft.status,
            draft.missing_pages,
            draft.missed_lines,
            draft.network,
            draft.password_ciphertext,
            draft.opening_balance,
        ],
    )?;
    Ok(())
}

/// Fetch one draft.
pub fn select_by_id(conn: &Connection, id: &str) -> Result<Option<StatementDraftRow>> {
    conn.query_row(
        &format!("SELECT {SELECT_COLUMNS} FROM statement_drafts WHERE id = ?1"),
        params![id],
        row_from_sql,
    )
    .map(Some)
    .or_else(|e| {
        if e == rusqlite::Error::QueryReturnedNoRows {
            Ok(None)
        } else {
            Err(e)
        }
    })
}

/// Drafts awaiting user confirmation.
pub fn select_pending_review(conn: &Connection) -> Result<Vec<StatementDraftRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_COLUMNS} FROM statement_drafts WHERE status = 'pending_review' ORDER BY created_at DESC"
    ))?;
    let rows = stmt.query_map([], row_from_sql)?;
    rows.collect()
}

/// Move a draft through its lifecycle as it is committed or discarded.
pub fn update_status(conn: &Connection, id: &str, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE statement_drafts SET status = ?1 WHERE id = ?2",
        params![status, id],
    )?;
    Ok(())
}

/// Atomically claims a pending draft for commit (pending_review -> committing).
///
/// Returns false if the draft was not pending, so two concurrent commits (a
/// double click) cannot both proceed.
pub fn claim_for_commit(conn: &Connection, id: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE statement_drafts SET status = 'committing' WHERE id = ?1 AND status = 'pending_review'",
        params![id],
    )?;
    Ok(n == 1)
}

/// Returns drafts left mid-commit by a crash to review; run at startup.
pub fn reset_stuck_committing(conn: &Connection) -> Result<usize> {
    conn.execute(
        "UPDATE statement_drafts SET status = 'pending_review' WHERE status = 'committing'",
        [],
    )
}

/// Remove a draft once it has been settled.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    let count = conn.execute("DELETE FROM statement_drafts WHERE id = ?1", params![id])?;
    Ok(count > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Migration 092 (statement parser audit P-3): an account staging created
    /// for a draft that was never committed, with nothing else referencing it,
    /// is removed; its pending draft keeps the password and network. Accounts
    /// that predate the draft, hold data, or have a committed draft stay.
    #[test]
    fn unconfirmed_statement_accounts_are_removed_and_nothing_else() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute_batch(
            "INSERT INTO instruments (id, type, issuer_name, masked_identifier, network, created_at) VALUES
               ('phantom', 'credit_card', 'HDFC', '6969', 'RuPay', '2026-12-09 01:20:00'),
               ('manual',  'bank_account', 'HDFC', '4691', NULL,  '2026-12-01 10:00:00'),
               ('used',    'credit_card', 'Axis', '1111', NULL,  '2026-12-09 01:20:00'),
               ('booked',  'credit_card', 'SBI',  '2222', NULL,  '2026-12-09 01:20:00');
             INSERT INTO statement_drafts (id, origin, file_hash, instrument_id, rows_json, status, created_at) VALUES
               ('d_phantom', 'email_scan', 'h1', 'phantom', '[]', 'pending_review', '2026-12-09 01:21:00'),
               ('d_manual',  'manual_upload', 'h2', 'manual', '[]', 'pending_review', '2026-12-09 01:21:00'),
               ('d_used',    'manual_upload', 'h3', 'used',   '[]', 'pending_review', '2026-12-09 01:21:00'),
               ('d_booked',  'manual_upload', 'h4', 'booked', '[]', 'committed',      '2026-12-09 01:21:00');
             INSERT INTO pdf_passwords (id, instrument_id, password_ciphertext) VALUES
               ('pw', 'phantom', X'C0FFEE');
             INSERT INTO transactions (id, instrument_id, direction, amount_minor, currency, is_deleted)
               VALUES ('t', 'used', 'debit', 100, 'INR', 0);",
        )
        .unwrap();

        conn.execute_batch(include_str!(
            "../../migrations/20260101000092_remove_unconfirmed_statement_accounts.sql"
        ))
        .unwrap();

        let ids: Vec<String> = conn
            .prepare("SELECT id FROM instruments ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(ids, vec!["booked", "manual", "used"]);
        let pending = select_by_id(&conn, "d_phantom").unwrap().unwrap();
        assert_eq!(pending.instrument_id, None);
        assert_eq!(pending.password_ciphertext, Some(vec![0xC0, 0xFF, 0xEE]));
        assert_eq!(pending.network.as_deref(), Some("RuPay"));
        let passwords: i64 = conn
            .query_row("SELECT COUNT(*) FROM pdf_passwords", [], |r| r.get(0))
            .unwrap();
        assert_eq!(passwords, 0);
        let fk_violations: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fk_violations, 0);
    }

    fn sample_row() -> StatementDraftRow {
        StatementDraftRow {
            id: "draft_1".to_string(),
            origin: "manual_upload".to_string(),
            file_hash: "abc123".to_string(),
            instrument_id: Some("inst_1".to_string()),
            issuer_name: Some("HDFC".to_string()),
            masked_identifier: Some("1111".to_string()),
            instrument_type: Some("credit_card".to_string()),
            billing_period_start: Some("2026-06-01".to_string()),
            billing_period_end: Some("2026-06-30".to_string()),
            due_date: Some("2026-07-15".to_string()),
            statement_date: None,
            current_balance: Some(500_000),
            minimum_due: Some(25_000),
            rows_json: "[]".to_string(),
            status: "pending_review".to_string(),
            created_at: None,
            updated_at: None,
            missing_pages: None,
            missed_lines: None,
            network: None,
            password_ciphertext: None,
            opening_balance: Some(450_000),
        }
    }

    #[tokio::test]
    async fn test_insert_and_select_by_id_round_trips() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES ('inst_1', 'credit_card', 'HDFC', '1111')",
                [],
            )
        })
        .await
        .unwrap()
        .unwrap();

        let row = sample_row();
        conn.interact({
            let row = row.clone();
            move |c| insert(c, &row)
        })
        .await
        .unwrap()
        .unwrap();

        let fetched = conn
            .interact(|c| select_by_id(c, "draft_1"))
            .await
            .unwrap()
            .unwrap()
            .expect("draft must exist");
        assert_eq!(fetched.issuer_name.as_deref(), Some("HDFC"));
        assert_eq!(fetched.status, "pending_review");
        assert_eq!(fetched.opening_balance, Some(450_000));
    }

    #[tokio::test]
    async fn test_select_pending_review_excludes_committed_and_discarded() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES ('inst_1', 'credit_card', 'HDFC', '1111')",
                [],
            )
        })
        .await
        .unwrap()
        .unwrap();

        let pending = sample_row();
        let mut committed = sample_row();
        committed.id = "draft_2".to_string();
        committed.status = "committed".to_string();
        conn.interact(move |c| {
            insert(c, &pending).unwrap();
            insert(c, &committed).unwrap();
        })
        .await
        .unwrap();

        let rows = conn
            .interact(|c| select_pending_review(c))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "draft_1");
    }

    #[tokio::test]
    async fn test_update_status_and_delete() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES ('inst_1', 'credit_card', 'HDFC', '1111')",
                [],
            )
        })
        .await
        .unwrap()
        .unwrap();
        let row = sample_row();
        conn.interact({
            let row = row.clone();
            move |c| insert(c, &row)
        })
        .await
        .unwrap()
        .unwrap();

        conn.interact(|c| update_status(c, "draft_1", "discarded"))
            .await
            .unwrap()
            .unwrap();
        let fetched = conn
            .interact(|c| select_by_id(c, "draft_1"))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(fetched.status, "discarded");

        let deleted = conn
            .interact(|c| delete(c, "draft_1"))
            .await
            .unwrap()
            .unwrap();
        assert!(deleted);
        let gone = conn
            .interact(|c| select_by_id(c, "draft_1"))
            .await
            .unwrap()
            .unwrap();
        assert!(gone.is_none());
    }
}
