//! Messages deliberately skipped during ingestion.
//!
//! Prevents rescanning mail already judged non-financial. Entries expire rather
//! than persisting forever, so a message wrongly classified once is eventually
//! reconsidered rather than being excluded permanently.
use anyhow::Result;
use chrono::{Duration, NaiveDateTime, Utc};
use rusqlite::{params, Connection};

pub const IGNORED_MESSAGE_TTL_DAYS: i64 = 30;

/// Review reason the local AI's "not a transaction" verdict leaves on the
/// dismissed entry.
pub const AI_NOT_A_TRANSACTION: &str = "not_a_transaction";

/// Review reason for an AI-dismissed email the user says was a transaction.
pub const USER_MARKED_TRANSACTION: &str = "user_marked_transaction";

#[derive(Debug, Clone)]
pub struct IgnoredMessageRow {
    pub id: String,
    pub message_id: String,
    pub bank_name: Option<String>,
    pub reason: String,
    pub subject: Option<String>,
    pub snippet: Option<String>,
    pub created_at: Option<NaiveDateTime>,
    pub expires_at: NaiveDateTime,
    /// The From: domain, so a wrongly rejected sender can be trusted (Q-8).
    pub sender_domain: Option<String>,
    /// Which gate skipped it: `sender` (Gate 1) or `content` (Gate 2).
    pub gate: Option<String>,
}

impl IgnoredMessageRow {
    /// Builds an ignore record, stamping its expiry from the retention window.
    ///
    /// Expiry is set at construction rather than at query time so each record
    /// carries its own lifetime, and a later change to the window does not
    /// retroactively resurrect or purge messages already recorded.
    pub fn new(
        message_id: &str,
        bank_name: Option<&str>,
        reason: &str,
        subject: &str,
        snippet: &str,
    ) -> Self {
        let now = Utc::now().naive_utc();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            message_id: message_id.to_string(),
            bank_name: bank_name.map(str::to_string),
            reason: reason.to_string(),
            subject: Some(subject.to_string()),
            snippet: Some(snippet.to_string()),
            created_at: Some(now),
            expires_at: now + Duration::days(IGNORED_MESSAGE_TTL_DAYS),
            sender_domain: None,
            gate: None,
        }
    }

    /// Adds the sender domain and gate shown in the Skipped emails list.
    pub fn with_source(mut self, sender_domain: Option<&str>, gate: &str) -> Self {
        self.sender_domain = sender_domain.map(str::to_string);
        self.gate = Some(gate.to_string());
        self
    }
}

/// Marks a message as deliberately skipped.
pub fn insert(conn: &Connection, row: &IgnoredMessageRow) -> Result<()> {
    conn.execute(
        "INSERT INTO ignored_messages (
            id, message_id, bank_name, reason, subject, snippet, expires_at, sender_domain, gate
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            row.id,
            row.message_id,
            row.bank_name,
            row.reason,
            row.subject,
            row.snippet,
            row.expires_at,
            row.sender_domain,
            row.gate,
        ],
    )?;
    Ok(())
}

/// Recently skipped emails, newest first: the gates' ignore records plus the
/// emails the local AI judged "not a transaction" in the last
/// `IGNORED_MESSAGE_TTL_DAYS` days (gate `ai`). Those are dismissed Review
/// Inbox entries rather than ignore records, so without them Skipped emails
/// disagreed with Recent activity (audit F9). An AI row's `id` is its review
/// entry's id.
pub fn select_recent(conn: &Connection, limit: i64) -> Result<Vec<IgnoredMessageRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, message_id, bank_name, reason, subject, snippet, created_at, expires_at, \
                sender_domain, gate \
         FROM ignored_messages \
         UNION ALL \
         SELECT u.id, o.source_message_id, json_extract(o.raw_payload_json, '$.bank'), u.reason, \
                json_extract(o.raw_payload_json, '$.subject'), \
                substr(json_extract(o.raw_payload_json, '$.body'), 1, 240), \
                u.created_at, datetime(u.created_at, '+{ttl} days'), \
                json_extract(o.raw_payload_json, '$.sender_domain'), 'ai' \
         FROM unassigned_transactions u \
         JOIN transaction_observations o ON o.id = u.observation_id \
         WHERE u.status = 'ignored' AND u.reason = '{AI_NOT_A_TRANSACTION}' \
           AND o.source_message_id IS NOT NULL \
           AND u.created_at >= datetime('now', '-{ttl} days') \
           AND o.source_message_id NOT IN (SELECT message_id FROM ignored_messages) \
         ORDER BY created_at DESC LIMIT ?1",
        ttl = IGNORED_MESSAGE_TTL_DAYS,
    ))?;
    let rows = stmt
        .query_map(params![limit], |r| {
            Ok(IgnoredMessageRow {
                id: r.get(0)?,
                message_id: r.get(1)?,
                bank_name: r.get(2)?,
                reason: r.get(3)?,
                subject: r.get(4)?,
                snippet: r.get(5)?,
                created_at: r.get(6)?,
                expires_at: r.get(7)?,
                sender_domain: r.get(8)?,
                gate: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Re-admits a sender's skipped emails: removes their ignore records and the
/// rejection marks that made rescans skip them, so the next scan reads them
/// again. Returns how many emails were re-admitted.
pub fn readmit_sender(conn: &Connection, sender_domain: &str) -> Result<usize> {
    conn.execute(
        "DELETE FROM processed_messages WHERE decision LIKE 'rejected:%' AND message_id IN \
         (SELECT message_id FROM ignored_messages WHERE sender_domain = ?1)",
        params![sender_domain],
    )?;
    Ok(conn.execute(
        "DELETE FROM ignored_messages WHERE sender_domain = ?1",
        params![sender_domain],
    )?)
}

/// "I missed this": the user says a skipped email was a transaction. Keeps it
/// as a private fixture and re-admits that one email for the next scan, which
/// then reads it as a transaction; an email the local AI dismissed is reopened
/// in the Review Inbox instead. Returns the skip it replaces, or None when the
/// email is no longer listed.
pub fn mark_missed(conn: &Connection, message_id: &str) -> Result<Option<IgnoredMessageRow>> {
    let Some(row) = select_recent(conn, i64::MAX)?
        .into_iter()
        .find(|r| r.message_id == message_id)
    else {
        return Ok(None);
    };
    conn.execute(
        "INSERT OR REPLACE INTO missed_transactions (message_id, sender_domain, gate, reason, subject, snippet)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![row.message_id, row.sender_domain, row.gate, row.reason, row.subject, row.snippet],
    )?;
    if row.gate.as_deref() == Some("ai") {
        // The email was read and is still held as a dismissed review entry:
        // reopen it for the user to book, unless the observation already has
        // an open entry (one open entry per observation, audit C-3).
        conn.execute(
            "UPDATE unassigned_transactions SET status = 'open', reason = ?2 \
             WHERE id = ?1 AND status = 'ignored' AND NOT EXISTS ( \
                 SELECT 1 FROM unassigned_transactions o \
                 WHERE o.observation_id = unassigned_transactions.observation_id \
                   AND o.status = 'open')",
            params![row.id, USER_MARKED_TRANSACTION],
        )?;
        return Ok(Some(row));
    }
    conn.execute(
        "DELETE FROM processed_messages WHERE message_id = ?1 AND decision LIKE 'rejected:%'",
        params![message_id],
    )?;
    conn.execute(
        "DELETE FROM ignored_messages WHERE message_id = ?1",
        params![message_id],
    )?;
    Ok(Some(row))
}

/// Whether the user marked this email as a transaction.
pub fn is_marked_missed(conn: &Connection, message_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM missed_transactions WHERE message_id = ?1)",
        params![message_id],
        |r| r.get(0),
    )?)
}

/// The marked emails, redacted on this device for a bug report: amounts,
/// dates, accounts, cards, VPAs, references and names become placeholders.
pub fn missed_report(conn: &Connection) -> Result<String> {
    let mut stmt = conn.prepare(
        "SELECT sender_domain, gate, reason, subject, snippet FROM missed_transactions ORDER BY created_at",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })?;
    let redact = crate::extraction::template_mining::redact;
    let mut out = String::new();
    for row in rows {
        let (domain, gate, reason, subject, snippet) = row?;
        out.push_str(&format!(
            "- sender: {} | skipped at: {} ({})\n  subject: {}\n  text: {}\n",
            domain.unwrap_or_default(),
            gate.unwrap_or_default(),
            reason,
            redact(&subject.unwrap_or_default()),
            redact(&snippet.unwrap_or_default()),
        ));
    }
    Ok(out)
}

/// Drops expired ignore records.
///
/// Expiry is deliberate: a message misclassified once is eventually reconsidered
/// rather than excluded permanently by a decision that may have been wrong.
pub fn purge_expired(conn: &Connection) -> Result<usize> {
    let deleted = conn.execute(
        "DELETE FROM ignored_messages WHERE expires_at < datetime('now')",
        [],
    )?;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    /// Trusting a sender from Skipped emails clears its ignore records and
    /// rejection marks so the next scan reads those emails again (Q-8); other
    /// senders' records stay.
    #[test]
    fn readmit_sender_clears_only_that_senders_skips() {
        let conn = crate::db::test_helpers::setup_test_db();
        for (id, domain) in [("m1", "mail.hsbc.bank.in"), ("m2", "promo.example.com")] {
            let row = IgnoredMessageRow::new(id, None, "Suspicious domain", "Subject", "snippet")
                .with_source(Some(domain), "sender");
            insert(&conn, &row).unwrap();
            crate::db::processed_messages::record(&conn, id, "rejected:Suspicious domain").unwrap();
        }
        assert_eq!(readmit_sender(&conn, "mail.hsbc.bank.in").unwrap(), 1);
        let left: Vec<String> = select_recent(&conn, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.message_id)
            .collect();
        assert_eq!(left, vec!["m2".to_string()]);
        let processed: i64 = conn
            .query_row("SELECT COUNT(*) FROM processed_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            processed, 1,
            "only the trusted sender's rejection mark is cleared"
        );
    }

    use super::*;

    /// An email the local AI dismissed is listed with the gates' skips, so
    /// Skipped emails agrees with Recent activity (audit F9); marking it as a
    /// transaction reopens its review entry rather than waiting for a rescan.
    #[test]
    fn ai_dismissed_emails_are_listed_and_reopen_when_marked() {
        let conn = crate::db::test_helpers::setup_test_db();
        let gate_row = IgnoredMessageRow::new("m_gate", None, "gate2_reject_Otp", "OTP", "otp")
            .with_source(Some("hdfcbank.net"), "content");
        insert(&conn, &gate_row).unwrap();
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, \
                 source_message_id, raw_payload_json) \
             VALUES ('obs_ai', 'gmail_transaction', 'm_ai', 'm_ai', ?1)",
            [serde_json::json!({
                "body": "Your statement is ready",
                "subject": "Statement ready",
                "sender_domain": "jupiter.money",
                "bank": "Jupiter",
            })
            .to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unassigned_transactions (id, observation_id, reason, status) \
             VALUES ('u_ai', 'obs_ai', 'not_a_transaction', 'ignored')",
            [],
        )
        .unwrap();

        let rows = select_recent(&conn, 10).unwrap();
        assert_eq!(rows.len(), 2, "one skip of each kind");
        let ai = rows.iter().find(|r| r.message_id == "m_ai").unwrap();
        assert_eq!(ai.gate.as_deref(), Some("ai"));
        assert_eq!(ai.subject.as_deref(), Some("Statement ready"));
        assert_eq!(ai.sender_domain.as_deref(), Some("jupiter.money"));
        assert_eq!(ai.bank_name.as_deref(), Some("Jupiter"));

        assert!(mark_missed(&conn, "m_ai").unwrap().is_some());
        let (status, reason): (String, String) = conn
            .query_row(
                "SELECT status, reason FROM unassigned_transactions WHERE id = 'u_ai'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (status.as_str(), reason.as_str()),
            ("open", USER_MARKED_TRANSACTION)
        );
        assert!(is_marked_missed(&conn, "m_ai").unwrap());
        let left: Vec<String> = select_recent(&conn, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.message_id)
            .collect();
        assert_eq!(
            left,
            vec!["m_gate".to_string()],
            "a reopened email is no longer skipped"
        );
    }

    #[test]
    fn insert_and_select_recent_round_trips() {
        let conn = crate::db::test_helpers::setup_test_db();
        let row = IgnoredMessageRow::new(
            "msg_1",
            Some("HDFC Bank"),
            "gate2_reject_Noise",
            "Some subject",
            "Some snippet",
        );
        insert(&conn, &row).unwrap();
        let recent = select_recent(&conn, 10).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].message_id, "msg_1");
        assert_eq!(recent[0].bank_name.as_deref(), Some("HDFC Bank"));
    }

    #[test]
    fn purge_expired_only_deletes_past_expiry() {
        let conn = crate::db::test_helpers::setup_test_db();
        let mut expired = IgnoredMessageRow::new("msg_old", None, "gate2_reject_Noise", "s", "s");
        expired.expires_at = Utc::now().naive_utc() - Duration::days(1);
        insert(&conn, &expired).unwrap();

        let fresh = IgnoredMessageRow::new("msg_new", None, "gate2_reject_Noise", "s", "s");
        insert(&conn, &fresh).unwrap();

        let deleted = purge_expired(&conn).unwrap();
        assert_eq!(deleted, 1);
        let remaining = select_recent(&conn, 10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].message_id, "msg_new");
    }

    #[test]
    fn marking_a_skipped_email_readmits_it_and_keeps_a_redacted_fixture() {
        let conn = crate::db::test_helpers::setup_test_db();
        let row = IgnoredMessageRow::new(
            "m1",
            Some("HDFC Bank"),
            "gate2_reject_Unknown",
            "Alert",
            "Rs.589.00 debited from A/c XX1234 to RAMESH KUMAR on 03-12-26",
        )
        .with_source(Some("hdfcbank.net"), "content");
        insert(&conn, &row).unwrap();
        crate::db::processed_messages::record(&conn, "m1", "rejected:gate2_reject_Unknown")
            .unwrap();

        assert!(mark_missed(&conn, "m1").unwrap().is_some());
        assert!(is_marked_missed(&conn, "m1").unwrap());
        assert!(select_recent(&conn, 10).unwrap().is_empty());
        let still_processed: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM processed_messages WHERE message_id = 'm1')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!still_processed, "the next scan reads it again");
        assert!(mark_missed(&conn, "gone").unwrap().is_none());

        let report = missed_report(&conn).unwrap();
        assert!(report.contains("hdfcbank.net"));
        for leaked in ["589", "1234", "RAMESH", "KUMAR", "03-12-26"] {
            assert!(!report.contains(leaked), "{leaked} in {report}");
        }
    }
}
