//! The post-scan health report (plan F7, U-20): what the 2026-12-01 manual
//! audit checked by hand, computed from the local database. Covers everything
//! since the scan before the latest one finished, so the latest scan and the
//! AI answers that followed it are both in. Counts and masked digits only.
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;

#[derive(Debug, Serialize, PartialEq)]
pub struct Count {
    pub label: String,
    pub count: i64,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct NewInstrument {
    pub issuer_name: String,
    pub instrument_type: String,
    pub masked_identifier: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct ScanHealth {
    /// Start of the window: when the previous scan finished, or None (all time).
    pub since: Option<String>,
    /// The latest scan's own summary line.
    pub last_scan: Option<String>,
    /// Skipped emails by gate and reason.
    pub skipped: Vec<Count>,
    /// New review entries by reason (AI answers not found in the email included).
    pub review_reasons: Vec<Count>,
    /// Booked transactions sharing a reference with another one.
    pub duplicate_references: i64,
    /// Self-transfers with no other leg linked.
    pub unpaired_transfers: i64,
    /// Cards and accounts created ("HDFC 6969" would have shown here).
    pub new_instruments: Vec<NewInstrument>,
    /// Templates stopped by a disagreement, by bank.
    pub flagged_templates: Vec<Count>,
}

fn counts(conn: &Connection, sql: &str, since: &str) -> Result<Vec<Count>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![since], |r| {
        Ok(Count {
            label: r.get(0)?,
            count: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn report(conn: &Connection) -> Result<ScanHealth> {
    let scans: Vec<(String, String)> = conn
        .prepare("SELECT created_at, summary FROM activity_log WHERE kind = 'scan' ORDER BY created_at DESC, rowid DESC LIMIT 2")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let since = scans.get(1).map(|s| s.0.clone());
    let from = since.clone().unwrap_or_default();

    let skipped = counts(
        conn,
        "SELECT COALESCE(gate, 'unknown') || ': ' || reason, COUNT(*) FROM ignored_messages
         WHERE created_at >= ?1 GROUP BY 1 ORDER BY 2 DESC",
        &from,
    )?;
    let review_reasons = counts(
        conn,
        "SELECT reason, COUNT(*) FROM unassigned_transactions
         WHERE created_at >= ?1 GROUP BY reason ORDER BY 2 DESC",
        &from,
    )?;
    let duplicate_references: i64 = conn.query_row(
        "SELECT COALESCE(SUM(n), 0) FROM (
            SELECT COUNT(*) AS n FROM transactions
            WHERE is_deleted = 0 AND reference_id IS NOT NULL AND reference_id != ''
              AND reference_id IN (SELECT reference_id FROM transactions WHERE created_at >= ?1)
            GROUP BY reference_id HAVING COUNT(*) > 1)",
        params![from],
        |r| r.get(0),
    )?;
    let unpaired_transfers: i64 = conn.query_row(
        "SELECT COUNT(*) FROM transactions
         WHERE is_deleted = 0 AND counterparty_kind = 'own_account'
           AND transfer_group_id IS NULL AND created_at >= ?1",
        params![from],
        |r| r.get(0),
    )?;
    let new_instruments = conn
        .prepare(
            "SELECT issuer_name, type, masked_identifier FROM instruments
             WHERE created_at >= ?1 ORDER BY created_at",
        )?
        .query_map(params![from], |r| {
            Ok(NewInstrument {
                issuer_name: r.get(0)?,
                instrument_type: r.get(1)?,
                masked_identifier: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let flagged_templates = counts(
        conn,
        "SELECT bank_name || CASE origin WHEN 'seed' THEN ' (built-in)' ELSE '' END, COUNT(*)
         FROM learned_templates WHERE status = 'flagged' AND updated_at >= ?1
         GROUP BY 1 ORDER BY 2 DESC",
        &from,
    )?;

    Ok(ScanHealth {
        since,
        last_scan: scans.first().map(|s| s.1.clone()),
        skipped,
        review_reasons,
        duplicate_references,
        unpaired_transfers,
        new_instruments,
        flagged_templates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_covers_what_happened_since_the_previous_scan() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute_batch(
            "INSERT INTO activity_log (id, kind, outcome, summary, created_at)
               VALUES ('a1', 'scan', 'completed', 'old scan', '2026-12-01 10:00:00'),
                      ('a2', 'scan', 'completed', 'Scan completed: 233 emails', '2026-12-02 10:00:00');
             INSERT INTO ignored_messages (id, message_id, reason, expires_at, gate, created_at)
               VALUES ('i1', 'm1', 'gate2_reject_Otp', '2027-01-01', 'content', '2026-12-02 09:00:00'),
                      ('i2', 'm2', 'gate2_reject_Otp', '2027-01-01', 'content', '2026-12-02 09:01:00'),
                      ('i0', 'm0', 'old', '2027-01-01', 'content', '2026-11-30 09:00:00');
             INSERT INTO instruments (id, type, issuer_name, masked_identifier, created_at)
               VALUES ('n1', 'bank_account', 'HDFC', '6969', '2026-12-02 09:30:00'),
                      ('n0', 'credit_card', 'HDFC', '1234', '2026-11-01 00:00:00');
             INSERT INTO transactions (id, direction, amount_minor, currency, reference_id, counterparty_kind, is_deleted, created_at)
               VALUES ('t1', 'debit', 100, 'INR', 'R1', NULL, 0, '2026-12-02 09:00:00'),
                      ('t2', 'debit', 100, 'INR', 'R1', NULL, 0, '2026-11-01 09:00:00'),
                      ('t3', 'debit', 500, 'INR', 'R3', 'own_account', 0, '2026-12-02 09:00:00');",
        )
        .unwrap();
        let r = report(&conn).unwrap();
        assert_eq!(r.since.as_deref(), Some("2026-12-01 10:00:00"));
        assert_eq!(r.last_scan.as_deref(), Some("Scan completed: 233 emails"));
        assert_eq!(
            r.skipped,
            vec![Count {
                label: "content: gate2_reject_Otp".into(),
                count: 2
            }]
        );
        assert_eq!(r.duplicate_references, 2);
        assert_eq!(r.unpaired_transfers, 1);
        assert_eq!(r.new_instruments.len(), 1);
        assert_eq!(r.new_instruments[0].masked_identifier, "6969");
    }
}
