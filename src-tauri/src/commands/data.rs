//! Read commands backing the dashboard, ledger and analytics screens.
//!
//! Aggregation happens in SQL rather than by loading rows and summing them in
//! Rust, so the dashboard stays responsive as the ledger grows.
//!
//! Money crosses this boundary as integer minor units; conversion to a decimal
//! is left to the frontend's formatter so no rounding is introduced in transit.
//!
//! File handling note: no command here accepts an uploaded document. The only
//! filesystem reads below are of the app's own log files. Statement upload is
//! handled by `statements_upload` in the parent module, and every uploaded file
//! is validated by `statements::validator::validate_and_hash` before any of its
//! bytes are parsed -- that check enforces the application/pdf type by testing
//! the `%PDF` magic bytes rather than trusting a filename or a client-supplied
//! MIME string, and rejects anything over the maximum size. Those two checks are
//! the trust boundary for untrusted documents; nothing in this module weakens or
//! bypasses them.
use crate::extraction::normalization::clean_masked_identifier;
use chrono::Datelike;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use tauri::{Manager, State};

#[derive(Serialize, Debug, PartialEq)]
pub struct DashboardSummary {
    pub month_to_date_spend: f64,
    pub limit: f64,
    pub utilization_pct: f64,
    pub recent_transactions_count: i64,
    pub upcoming_bills_count: u32,
    pub income: f64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct PendingReviewMetric {
    pub count: i64,
    /// Money going out and coming in, kept apart: adding them into one figure
    /// (the old `amount_minor`) described neither (audit F9-14).
    pub debit_minor: i64,
    pub credit_minor: i64,
}

/// Count and value of Review Inbox entries waiting for the user.
///
/// Clusters are not included: they have their own "needs duplicate check"
/// count, and adding them here counted them twice on the dashboard (audit
/// F14-2). Drives the dashboard's "needs review" card. A query failure is an
/// error, not a silent zero (audit F9-14).
pub fn compute_unassigned_amount_pending_review(
    conn: &Connection,
) -> Result<PendingReviewMetric, String> {
    let (count, debit_minor, credit_minor) = conn
        .query_row(
            &format!(
                "SELECT COUNT(*),
                        COALESCE(SUM(CASE WHEN o.direction = 'credit' THEN 0 ELSE o.amount_minor END), 0),
                        COALESCE(SUM(CASE WHEN o.direction = 'credit' THEN o.amount_minor ELSE 0 END), 0)
                 FROM unassigned_transactions u
                 JOIN transaction_observations o ON o.id = u.observation_id
                 WHERE {}",
                crate::db::unassigned_transactions::VISIBLE_OPEN
            ),
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    Ok(PendingReviewMetric {
        count,
        debit_minor,
        credit_minor,
    })
}

/// Everything waiting for the user: unresolved clusters plus Review Inbox
/// entries. Drives the dock badge and the tray's "pending" figure, which stand
/// for the whole Review Inbox (both tabs), like the sidebar badge (F14-2).
pub fn count_needs_attention(conn: &Connection) -> Result<i64, String> {
    let clusters: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM reconciliation_clusters WHERE cluster_status IN ('open', 'deferred')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(clusters + compute_unassigned_amount_pending_review(conn)?.count)
}

#[derive(Serialize, Debug, PartialEq)]
pub struct TransactionRecord {
    pub id: String,
    pub date: String,
    pub merchant: String,
    pub amount: f64,
    pub direction: Option<String>,
    pub category: String,
    pub status: String,
    pub source_mix: Option<String>,
    pub instrument_id: Option<String>,
    /// The payment rail (upi, imps, card ...).
    pub channel: Option<String>,
    /// merchant / person / own_account / bank / government / employer /
    /// unknown (plan F3); own_account rows are listed but kept out of totals.
    pub counterparty_kind: Option<String>,
    /// ISO code, so amounts show in the row's own currency (owner decision).
    pub currency: Option<String>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct TransactionsPage {
    pub records: Vec<TransactionRecord>,
    pub total: i64,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct StatementRecord {
    pub id: String,
    pub date: String,
    pub file_name: String,
    pub status: String,
    pub instrument_id: Option<String>,
    pub issuer_name: Option<String>,
    pub masked_identifier: Option<String>,
    pub instrument_type: Option<String>,
    pub pdf_available: bool,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct StatementsPage {
    pub records: Vec<StatementRecord>,
    pub total: i64,
}

/// Total number of statements.
pub fn count_statements(conn: &Connection) -> Result<i64, String> {
    conn.query_row("SELECT COUNT(*) FROM statements", [], |row| row.get(0))
        .map_err(|e| e.to_string())
}

#[derive(Serialize, Debug, PartialEq)]
pub struct ClusterMember {
    pub id: String,
    pub member_role: String,
    pub observation_id: Option<String>,
    pub canonical_transaction_id: Option<String>,
    pub source_pipeline: Option<String>,
    pub merchant: String,
    /// Integer minor units plus the ISO currency, like the rest of the IPC
    /// surface (audit F10-6).
    pub amount_minor: i64,
    pub currency: Option<String>,
    pub direction: Option<String>,
    pub date: String,
    pub instrument_issuer_name: Option<String>,
    pub instrument_masked_identifier: Option<String>,
    pub reference_id: Option<String>,
    pub match_score: Option<f64>,
    pub source_raw_payload_json: Option<String>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct ClusterRecord {
    pub id: String,
    pub reason: String,
    pub members_count: i64,
    pub members: Vec<ClusterMember>,
    pub created_at: Option<String>,
    pub explanation: String,
}

/// Explains in plain language why a cluster could not be resolved automatically.
///
/// Turns the matcher's numbers into a reason the user can act on. The two-
/// candidate case is the interesting one: it reports the margin between the top
/// scores against the threshold, because closeness -- not low confidence -- is
/// what actually blocked the automatic decision.
fn compute_cluster_explanation(members: &[ClusterMember]) -> String {
    let mut scores: Vec<f64> = members.iter().filter_map(|m| m.match_score).collect();
    scores.sort_by(|a, b| b.partial_cmp(a).unwrap());

    match scores.as_slice() {
        [] => "No existing transaction candidates were found for this evidence.".to_string(),
        [only] => format!(
            "One possible match at {}% confidence — below the threshold for an automatic match.",
            (only * 100.0).round() as i64
        ),
        [top, second, ..] => format!(
            "Two possible matches, {}% and {}% — only {} points apart, closer than the {}-point margin needed to pick one automatically.",
            (top * 100.0).round() as i64,
            (second * 100.0).round() as i64,
            ((top - second) * 100.0).round() as i64,
            (crate::reconciliation::engine::AMBIGUITY_MARGIN_THRESHOLD * 100.0).round() as i64
        ),
    }
}

/// An instrument as the UI sees it: every stored field, plus what its imported
/// transactions add up to.
///
/// `current_balance` is only ever a balance the bank reported (statement or
/// alert); it is `None` when none was. `activity_net` is the net of the
/// transactions imported so far -- for a card, spending minus payments and
/// refunds; for anything else, money in minus money out. The two are kept apart
/// because a 90-day net flow is not a balance, and showing it as one misled.
#[derive(Serialize, Debug, PartialEq)]
pub struct InstrumentRecord {
    pub id: String,
    pub instrument_type: String,
    pub issuer_name: String,
    pub masked_identifier: String,
    pub status: String,
    /// Rupees.
    pub current_balance: Option<f64>,
    /// Rupees.
    pub activity_net: f64,
    /// Rupees.
    pub credit_limit: Option<f64>,
    pub full_identifier: Option<String>,
    pub billing_cycle_day: Option<u8>,
    pub bank_ifsc: Option<String>,
    pub nickname: Option<String>,
    pub network: Option<String>,
    pub account_type: Option<String>,
    pub upi_vpa: Option<String>,
    pub rewards_summary: Option<String>,
    pub statement_due_date: Option<String>,
    /// Minor units (paise), as stored.
    pub minimum_due: Option<i64>,
}

impl InstrumentRecord {
    /// Builds the record from a stored row; money columns are stored in paise.
    pub fn from_row(row: crate::db::instruments::InstrumentsRow, activity_net_minor: i64) -> Self {
        let rupees = |paise: i64| paise as f64 / 100.0;
        Self {
            id: row.id,
            instrument_type: row.r#type,
            issuer_name: row.issuer_name,
            masked_identifier: row.masked_identifier,
            status: row.status,
            current_balance: row.current_balance.map(rupees),
            activity_net: rupees(activity_net_minor),
            credit_limit: row.credit_limit.map(rupees),
            full_identifier: row.full_identifier,
            billing_cycle_day: row.billing_cycle_day,
            bank_ifsc: row.bank_ifsc,
            nickname: row.nickname,
            network: row.network,
            account_type: row.account_type,
            upi_vpa: row.upi_vpa,
            rewards_summary: row.rewards_summary,
            statement_due_date: row.statement_due_date.map(|d| d.to_string()),
            minimum_due: row.minimum_due,
        }
    }
}

#[derive(Serialize, Debug, PartialEq)]
pub struct DebugMetrics {
    pub total_transactions: i64,
    pub total_statements: i64,
    pub unresolved_clusters: i64,
    pub db_size_bytes: i64,
    pub app_version: String,
    pub llm_fallback_rate: f64,
    pub queue_depth: i64,
    pub extraction_layer_distribution: std::collections::HashMap<String, i64>,
    pub reconciliation_decision_distribution: std::collections::HashMap<String, i64>,
}

/// Computes the dashboard's headline figures.
pub fn do_fetch_dashboard_summary(conn: &Connection) -> Result<DashboardSummary, String> {
    let now = chrono::Utc::now().naive_utc();

    let month_to_date_spend: f64 =
        crate::db::transactions::get_global_spend_current_month(conn, &now)
            .map_err(|e| e.to_string())?;
    let income: f64 = crate::db::transactions::get_global_income_current_month(conn, &now)
        .map_err(|e| e.to_string())?;
    let recent_transactions_count: i64 =
        crate::db::transactions::count_transactions_current_month(conn, &now)
            .map_err(|e| e.to_string())?;

    let limit: f64 = conn
        .query_row(
            "SELECT COALESCE(spending_limit_monthly, 0) FROM local_profile WHERE id = 1",
            [],
            |row| row.get::<_, f64>(0),
        )
        .unwrap_or(0.0);

    let utilization_pct: f64 = if limit > 0.0 {
        (month_to_date_spend / limit) * 100.0
    } else {
        0.0
    };

    let today = now.date();
    let upcoming_bills_count: u32 = conn
        .query_row(
            "SELECT COUNT(*) FROM instruments WHERE is_deleted = 0 AND statement_due_date IS NOT NULL AND statement_due_date >= ?1",
            params![today],
            |row| row.get::<_, u32>(0),
        )
        .unwrap_or(0);

    Ok(DashboardSummary {
        month_to_date_spend,
        limit,
        utilization_pct,
        recent_transactions_count,
        upcoming_bills_count,
        income,
    })
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct TransactionListFilters {
    pub from_date: Option<String>,
    pub to_date: Option<String>,
    pub instrument_id: Option<String>,
    pub direction: Option<String>,
    pub category_id: Option<String>,
    pub status: Option<String>,
    /// "Paid to" chip (D12): merchant, person, own_account, employer,
    /// bank_tax (bank or government) or unknown (not established).
    #[serde(default)]
    pub counterparty_kind: Option<String>,
}

/// SQL for the "Paid to" filter on `column`, or None for an unknown group.
pub(crate) fn counterparty_kind_clause(group: &str, column: &str) -> Option<(String, Vec<String>)> {
    let kinds: &[&str] = match group {
        "merchant" => &["merchant"],
        "person" => &["person"],
        "own_account" => &["own_account"],
        "employer" => &["employer"],
        "bank_tax" => &["bank", "government"],
        "unknown" => return Some((format!("COALESCE({column}, 'unknown') = 'unknown'"), vec![])),
        _ => return None,
    };
    let marks = vec!["?"; kinds.len()].join(", ");
    Some((
        format!("{column} IN ({marks})"),
        kinds.iter().map(|k| k.to_string()).collect(),
    ))
}

/// Builds a parameterised WHERE fragment from the supplied filters.
///
/// Only filters that were set contribute a clause. Every value is bound as a
/// parameter rather than interpolated -- these arrive from the frontend, so
/// building the SQL by string concatenation would be an injection route.
///
/// Dates are widened to whole-day bounds so an inclusive range behaves as the
/// user expects rather than excluding the final day's transactions.
fn build_filter_clause(
    filters: &TransactionListFilters,
) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
    let mut clauses = Vec::new();
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    if let Some(from) = &filters.from_date {
        clauses.push("authorization_time >= ?".to_string());
        args.push(Box::new(format!("{from} 00:00:00")));
    }
    if let Some(to) = &filters.to_date {
        clauses.push("authorization_time <= ?".to_string());
        args.push(Box::new(format!("{to} 23:59:59")));
    }
    if let Some(instrument_id) = &filters.instrument_id {
        clauses.push("instrument_id = ?".to_string());
        args.push(Box::new(instrument_id.clone()));
    }
    if let Some(direction) = &filters.direction {
        clauses.push("direction = ?".to_string());
        args.push(Box::new(direction.clone()));
    }
    if let Some(category_id) = &filters.category_id {
        if category_id == UNCATEGORIZED {
            clauses.push("category_id IS NULL".to_string());
        } else {
            clauses.push("category_id = ?".to_string());
            args.push(Box::new(category_id.clone()));
        }
    }
    if let Some(status) = &filters.status {
        clauses.push("status = ?".to_string());
        args.push(Box::new(status.clone()));
    }
    if let Some((clause, values)) = filters
        .counterparty_kind
        .as_deref()
        .and_then(|g| counterparty_kind_clause(g, "counterparty_kind"))
    {
        clauses.push(clause);
        args.extend(
            values
                .into_iter()
                .map(|v| Box::new(v) as Box<dyn rusqlite::ToSql>),
        );
    }

    let clause = if clauses.is_empty() {
        String::new()
    } else {
        format!(" AND {}", clauses.join(" AND "))
    };
    (clause, args)
}

/// Fetches a filtered page of transactions.
pub fn do_fetch_transactions(
    conn: &Connection,
    filters: &TransactionListFilters,
    limit: i64,
    offset: i64,
) -> Result<Vec<TransactionRecord>, String> {
    let (filter_clause, filter_args) = build_filter_clause(filters);
    let sql = format!(
        "SELECT id, authorization_time, merchant_display_name, amount, category_id, status, source_mix, instrument_id, direction, channel, currency, counterparty_kind
         FROM transactions
         WHERE is_deleted = 0{filter_clause}
         ORDER BY authorization_time DESC LIMIT ? OFFSET ?"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;

    let mut all_args: Vec<&dyn rusqlite::ToSql> = filter_args.iter().map(|b| b.as_ref()).collect();
    all_args.push(&limit);
    all_args.push(&offset);

    let tx_iter = stmt
        .query_map(all_args.as_slice(), |row| {
            let auth_time: Option<String> = row.get(1)?;
            let merchant: Option<String> = row.get(2)?;
            let amount_val: Option<f64> = match row.get(3) {
                Ok(v) => v,
                Err(_) => {
                    let i: Option<i64> = row.get(3)?;
                    i.map(|x| x as f64)
                }
            };
            let cat: Option<String> = row.get(4)?;
            let stat: Option<String> = row.get(5)?;
            let source_mix: Option<String> = row.get(6)?;
            let instrument_id: Option<String> = row.get(7)?;
            let direction: Option<String> = row.get(8)?;
            let channel: Option<String> = row.get(9)?;
            let currency: Option<String> = row.get(10)?;
            let counterparty_kind: Option<String> = row.get(11)?;

            Ok(TransactionRecord {
                id: row.get(0)?,
                date: auth_time.unwrap_or_else(|| "Unknown".to_string()),
                merchant: merchant.unwrap_or_else(|| "Unknown".to_string()),
                amount: amount_val.unwrap_or(0.0),
                direction,
                category: cat.unwrap_or_else(|| "UNCATEGORIZED".to_string()),
                status: stat.unwrap_or_else(|| "PENDING".to_string()),
                source_mix,
                instrument_id,
                channel,
                currency,
                counterparty_kind,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut transactions = Vec::new();
    for tx in tx_iter {
        transactions.push(tx.map_err(|e| e.to_string())?);
    }

    Ok(transactions)
}

/// Counts transactions matching the filters, for pagination.
pub fn count_transactions_filtered(
    conn: &Connection,
    filters: &TransactionListFilters,
) -> Result<i64, String> {
    let (filter_clause, filter_args) = build_filter_clause(filters);
    let sql = format!("SELECT COUNT(*) FROM transactions WHERE is_deleted = 0{filter_clause}");
    let args: Vec<&dyn rusqlite::ToSql> = filter_args.iter().map(|b| b.as_ref()).collect();
    conn.query_row(&sql, args.as_slice(), |row| row.get(0))
        .map_err(|e| e.to_string())
}

/// Counts all transactions.
pub fn count_transactions(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM transactions WHERE is_deleted = 0",
        [],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

/// Runs a text search across transactions.
pub fn do_transactions_search(
    conn: &Connection,
    query: &str,
    filters: Option<&TransactionListFilters>,
    limit: i64,
) -> Result<Vec<TransactionRecord>, String> {
    let rows =
        crate::db::transactions::search_transactions_with_filters(conn, query, filters, limit, 0)
            .map_err(|e| e.to_string())?;

    Ok(rows
        .into_iter()
        .map(|tx| TransactionRecord {
            id: tx.id,
            date: tx
                .authorization_time
                .map(|dt| dt.to_string())
                .unwrap_or_else(|| "Unknown".to_string()),
            merchant: tx
                .merchant_display_name
                .unwrap_or_else(|| "Unknown".to_string()),
            amount: tx.amount.unwrap_or(0.0),
            direction: tx.direction,
            category: tx
                .category_id
                .unwrap_or_else(|| "UNCATEGORIZED".to_string()),
            status: tx.status.unwrap_or_else(|| "PENDING".to_string()),
            source_mix: tx.source_mix,
            instrument_id: tx.instrument_id,
            channel: tx.channel,
            currency: tx.currency,
            counterparty_kind: tx.counterparty_kind,
        })
        .collect())
}

#[tauri::command]
/// Command wrapper around transaction search.
pub async fn transactions_search(
    pool: State<'_, deadpool_sqlite::Pool>,
    query: String,
    filters: Option<TransactionListFilters>,
) -> Result<Vec<TransactionRecord>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| do_transactions_search(c, &query, filters.as_ref(), 50))
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map_err(crate::error::AppError::Db)
}

/// Fetches statement processing history.
pub fn do_fetch_statement_history(
    conn: &Connection,
    limit: i64,
    offset: i64,
) -> Result<Vec<StatementRecord>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.created_at, s.source_message_id, s.parse_status, s.instrument_id,
                    i.issuer_name, i.masked_identifier, i.type,
                    CASE WHEN u.pdf_retained_until IS NOT NULL AND u.pdf_retained_until > datetime('now')
                         THEN 1 ELSE 0 END AS pdf_available
             FROM statements s
             LEFT JOIN instruments i ON i.id = s.instrument_id
             LEFT JOIN unprocessed_statements u ON u.resolved_statement_id = s.id
             ORDER BY s.created_at DESC LIMIT ?1 OFFSET ?2",
        )
        .map_err(|e| e.to_string())?;

    let iter = stmt
        .query_map(params![limit, offset], |row| {
            let created_at: Option<String> = row.get(1)?;
            let file_name: Option<String> = row.get(2)?;
            let status: Option<String> = row.get(3)?;
            Ok(StatementRecord {
                id: row.get(0)?,
                date: created_at.unwrap_or_else(|| "Unknown".to_string()),
                file_name: file_name.unwrap_or_else(|| "Unknown".to_string()),
                status: status.unwrap_or_else(|| "UNKNOWN".to_string()),
                instrument_id: row.get(4)?,
                issuer_name: row.get(5)?,
                masked_identifier: row.get(6)?,
                instrument_type: row.get(7)?,
                pdf_available: row.get(8)?,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut res = Vec::new();
    for r in iter {
        res.push(r.map_err(|e| e.to_string())?);
    }
    Ok(res)
}

/// Loads a cluster's members with the context needed to compare them.
fn fetch_cluster_members(
    conn: &Connection,
    cluster_id: &str,
) -> Result<Vec<ClusterMember>, String> {
    let mut member_stmt = conn.prepare(
        "SELECT m.id,
                m.member_role,
                m.observation_id,
                m.canonical_transaction_id,
                COALESCE(o.source_pipeline, CASE WHEN m.canonical_transaction_id IS NOT NULL THEN 'statement_pdf' ELSE NULL END),
                COALESCE(t.merchant_display_name, o.merchant_raw, 'Unknown'),
                COALESCE(t.amount_minor, o.amount_minor, CAST(ROUND(COALESCE(t.amount, o.amount, 0) * 100) AS INTEGER)),
                COALESCE(t.currency, o.currency),
                COALESCE(t.direction, o.direction),
                COALESCE(t.authorization_time, o.event_time, 'Unknown'),
                i.issuer_name,
                i.masked_identifier,
                COALESCE(t.reference_id, o.reference_id),
                m.match_score,
                CASE WHEN m.member_role = 'incoming' THEN o.raw_payload_json ELSE NULL END
         FROM reconciliation_cluster_members m
         LEFT JOIN transactions t ON m.canonical_transaction_id = t.id
         LEFT JOIN transaction_observations o ON m.observation_id = o.id
         LEFT JOIN instruments i ON i.id = COALESCE(t.instrument_id, o.instrument_id)
         WHERE m.cluster_id = ?1"
    ).map_err(|e| e.to_string())?;

    let m_iter = member_stmt
        .query_map([cluster_id], |row| {
            Ok(ClusterMember {
                id: row.get(0)?,
                member_role: row.get(1)?,
                observation_id: row.get(2)?,
                canonical_transaction_id: row.get(3)?,
                source_pipeline: row.get(4)?,
                merchant: row.get(5)?,
                amount_minor: row.get(6)?,
                currency: row.get(7)?,
                direction: row.get(8)?,
                date: row.get(9)?,
                instrument_issuer_name: row.get(10)?,
                instrument_masked_identifier: row.get(11)?,
                reference_id: row.get(12)?,
                match_score: row.get(13)?,
                source_raw_payload_json: row.get(14)?,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut members = Vec::new();
    for m in m_iter {
        members.push(m.map_err(|e| e.to_string())?);
    }
    Ok(members)
}

/// Lists unresolved clusters for the reconciliation queue.
pub fn do_fetch_unresolved_clusters(conn: &Connection) -> Result<Vec<ClusterRecord>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, reason, created_at FROM reconciliation_clusters WHERE cluster_status IN ('open', 'deferred')",
        )
        .map_err(|e| e.to_string())?;

    let iter = stmt
        .query_map([], |row| {
            let id: String = row.get(0)?;
            let reason: Option<String> = row.get(1)?;
            let created_at: Option<String> = row.get(2)?;
            Ok((
                id,
                reason.unwrap_or_else(|| "Unknown".to_string()),
                created_at,
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut res = Vec::new();
    for r in iter {
        let (id, reason, created_at) = r.map_err(|e| e.to_string())?;
        let members = fetch_cluster_members(conn, &id)?;
        let explanation = compute_cluster_explanation(&members);

        res.push(ClusterRecord {
            id,
            reason,
            members_count: members.len() as i64,
            members,
            created_at,
            explanation,
        });
    }
    Ok(res)
}

/// Loads one cluster in full, including its explanation.
pub fn do_fetch_cluster_detail(
    conn: &Connection,
    cluster_id: &str,
) -> Result<Option<ClusterRecord>, String> {
    let found: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT id, reason, created_at FROM reconciliation_clusters WHERE id = ?1",
            params![cluster_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;

    let Some((id, reason, created_at)) = found else {
        return Ok(None);
    };
    let members = fetch_cluster_members(conn, &id)?;
    let explanation = compute_cluster_explanation(&members);
    Ok(Some(ClusterRecord {
        id,
        reason: reason.unwrap_or_else(|| "Unknown".to_string()),
        members_count: members.len() as i64,
        members,
        created_at,
        explanation,
    }))
}

/// Lists instruments with the net of their imported transactions.
pub fn do_fetch_instruments(conn: &Connection) -> Result<Vec<InstrumentRecord>, String> {
    let mut net_stmt = conn
        .prepare(
            "SELECT t.instrument_id, \
                    SUM(CASE WHEN i.type = 'credit_card' \
                             THEN CASE WHEN t.direction = 'debit' THEN t.amount_minor ELSE -t.amount_minor END \
                             ELSE CASE WHEN t.direction = 'credit' THEN t.amount_minor ELSE -t.amount_minor END END) \
             FROM transactions t JOIN instruments i ON i.id = t.instrument_id \
             WHERE t.is_deleted = 0 AND t.amount_minor IS NOT NULL \
             GROUP BY t.instrument_id",
        )
        .map_err(|e| e.to_string())?;
    let nets: std::collections::HashMap<String, i64> = net_stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;

    let mut rows = crate::db::instruments::get_all_instruments(conn).map_err(|e| e.to_string())?;
    rows.sort_by(|a, b| a.issuer_name.cmp(&b.issuer_name));
    Ok(rows
        .into_iter()
        .map(|row| {
            let net = nets.get(&row.id).copied().unwrap_or(0);
            InstrumentRecord::from_row(row, net)
        })
        .collect())
}

/// Assembles the debug screen's metrics.
///
/// The extraction-layer distribution is the useful one: it shows how much traffic
/// is reaching the expensive LLM layer versus being handled by cheap rules.
pub fn do_get_debug_metrics(conn: &Connection) -> Result<DebugMetrics, String> {
    let total_transactions: i64 = conn
        .query_row("SELECT count(*) FROM transactions", [], |row| row.get(0))
        .unwrap_or(0);
    let total_statements: i64 = conn
        .query_row("SELECT count(*) FROM statements", [], |row| row.get(0))
        .unwrap_or(0);
    let unresolved_clusters: i64 = conn.query_row(
        "SELECT count(*) FROM reconciliation_clusters WHERE cluster_status IN ('open', 'deferred')",
        [],
        |row| row.get(0)
    ).unwrap_or(0);

    let db_size_bytes: i64 = conn
        .query_row(
            "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let total_observations: i64 = conn
        .query_row("SELECT count(*) FROM transaction_observations", [], |row| {
            row.get(0)
        })
        .unwrap_or(0);

    let llm_observations: i64 = conn
        .query_row(
            "SELECT count(*) FROM transaction_observations WHERE extraction_method = 'llm'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let llm_fallback_rate = if total_observations > 0 {
        (llm_observations as f64) / (total_observations as f64)
    } else {
        0.0
    };

    let queue_depth: i64 = conn
        .query_row(
            "SELECT count(*) FROM processing_checkpoints WHERE status NOT IN ('completed', 'completed_with_errors')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let mut extraction_layer_distribution = std::collections::HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT COALESCE(extraction_method, 'unknown'), count(*) FROM transaction_observations GROUP BY extraction_method") {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        }) {
            for (k, v) in rows.flatten() {
                extraction_layer_distribution.insert(k, v);
            }
        }
    }

    let mut reconciliation_decision_distribution = std::collections::HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(decision, 'unknown'), count(*) FROM match_decisions GROUP BY decision",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        }) {
            for (k, v) in rows.flatten() {
                reconciliation_decision_distribution.insert(k, v);
            }
        }
    }

    Ok(DebugMetrics {
        total_transactions,
        total_statements,
        unresolved_clusters,
        db_size_bytes,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        llm_fallback_rate,
        queue_depth,
        extraction_layer_distribution,
        reconciliation_decision_distribution,
    })
}

#[derive(Serialize, Debug)]
pub struct BackendStatus {
    pub status: String,
}

#[tauri::command]
/// Reports whether the backend is serving and its database is intact.
pub async fn check_backend_status(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<BackendStatus, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| {
        c.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
    .map(|_| BackendStatus {
        status: "healthy".to_string(),
    })
    .map_err(crate::error::AppError::Db)
}

#[tauri::command]
/// Writes a portable backup: the database re-keyed to a password the user
/// chooses, so it can be restored on any Mac (the live database key is bound to
/// this machine's hardware).
pub async fn settings_export_backup(
    export_path: String,
    password: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let dest = std::path::PathBuf::from(&export_path);
    conn.interact(move |c| {
        crate::db::backup::export_portable_backup(c, &dest, &password)?;
        crate::auth::consent::insert_consent_event(
            c,
            "data_export",
            &format!(
                "User exported a password-protected backup to {}",
                dest.display()
            ),
        )
        .map_err(|e| anyhow::anyhow!(e.to_string()))
    })
    .await
    .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
    .map_err(|e| crate::error::AppError::Validation(e.to_string()))?;

    tracing::info!(
        "settings_export_backup: wrote portable backup to {}",
        export_path
    );
    Ok(export_path)
}

#[tauri::command]
/// Replaces the live database with a portable backup, then restarts.
///
/// The backup is opened with its password and verified before anything is
/// touched; it is re-keyed to this device's key inside the app data directory
/// and swapped in atomically. The current database is saved first as a regular
/// backup, so `db_restore_backup` can undo the restore.
pub async fn settings_restore_backup(
    import_path: String,
    password: String,
    app: tauri::AppHandle,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let app_dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    stage_restore_and_swap(&app_dir, &import_path, &password, pool.inner()).await?;
    tracing::info!("Restored finance.db from portable backup — restarting");
    app.restart();
}

/// Everything `settings_restore_backup` does short of restarting the app.
async fn stage_restore_and_swap(
    app_dir: &std::path::Path,
    import_path: &str,
    password: &str,
    pool: &deadpool_sqlite::Pool,
) -> Result<(), crate::error::AppError> {
    use crate::error::AppError;
    let db_path = app_dir.join("finance.db");
    let device_key = crate::db::crypto::derive_database_key()
        .map_err(|e| AppError::Unknown(format!("Failed to derive database key: {e}")))?;

    let (src, pw, dir) = (
        std::path::PathBuf::from(import_path),
        password.to_string(),
        app_dir.to_path_buf(),
    );
    let staged = tokio::task::spawn_blocking(move || {
        crate::db::backup::stage_portable_restore(&src, &pw, &dir, &device_key)
    })
    .await
    .map_err(|e| AppError::Unknown(e.to_string()))?
    .map_err(|e| AppError::Validation(e.to_string()))?;

    // Safety copy of the current database, where db_restore_backup looks.
    let backup_dir = app_dir.join("backups");
    let safety = backup_dir.join(format!(
        "finance.db.bak.{}",
        chrono::Utc::now().format("%Y%m%d%H%M%S%3f")
    ));
    let safety_result = async {
        std::fs::create_dir_all(&backup_dir).map_err(|e| AppError::Io(e.to_string()))?;
        let conn = pool.get().await.map_err(|e| AppError::Db(e.to_string()))?;
        let safety_str = safety.to_string_lossy().to_string();
        conn.interact(move |c| c.execute("VACUUM INTO ?1", [safety_str]))
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?
            .map_err(|e| AppError::Io(format!("Pre-restore backup failed: {e}")))?;
        crate::db::backup::verify_backup_integrity(&safety)
            .map_err(|e| AppError::Io(format!("Pre-restore backup failed verification: {e}")))
    }
    .await;
    if let Err(e) = safety_result {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }

    // No connection may write to the old file (or its WAL) after the swap.
    pool.close();
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{}", db_path.display(), suffix));
    }
    std::fs::rename(&staged, &db_path).map_err(|e| {
        let _ = std::fs::remove_file(&staged);
        AppError::Io(format!("Failed to replace database: {e}"))
    })?;
    Ok(())
}

#[tauri::command]
/// Command entry point for deleting all local data.
pub async fn settings_delete_account(
    app: tauri::AppHandle,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    let app_dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;

    perform_account_deletion(&app_dir, Some(pool.inner()), false).await?;

    app.restart();
}

/// Deletes every trace of the account from this machine.
///
/// Irreversible, and deliberately thorough: the encrypted database, its backups,
/// stored statements and keychain entries all go. Leaving any one behind would
/// make the deletion a false promise.
///
/// `keep_models` leaves downloaded LLM models (`models/`) in place; only the
/// `delete_my_data` CLI sets it, so a developer wipe does not force a re-download.
pub async fn perform_account_deletion(
    app_dir: &std::path::Path,
    pool: Option<&deadpool_sqlite::Pool>,
    keep_models: bool,
) -> Result<(), crate::error::AppError> {
    if let Some(pool) = pool {
        crate::licensing::gate::assert_write_allowed(pool).await?;

        if let Ok(conn) = pool.get().await {
            let _ = conn
                .interact(|c| {
                    crate::db::audit_log::insert(
                        c,
                        &crate::db::audit_log::AuditLogRow {
                            id: uuid::Uuid::new_v4().to_string(),
                            actor_type: Some("user".to_string()),
                            actor_id: Some("local".to_string()),
                            action: Some("account_deletion_requested".to_string()),
                            resource_type: Some("database".to_string()),
                            resource_id: Some("local_sqlite".to_string()),
                            before_json: None,
                            after_json: None,
                            created_at: chrono::Utc::now(),
                        },
                    )
                })
                .await;
        }

        if let Err(e) = crate::licensing::commands::deactivate_license_internal(pool).await {
            tracing::warn!(
                "License deactivation during reset failed (proceeding with local wipe anyway): {:?}",
                e
            );
        }

        // Revoke at Google and delete the stored tokens. Nothing about the
        // connected mailboxes is kept: a deletion leaves no account behind.
        crate::ingestion::oauth::revoke_gmail_access(pool).await;
    }

    crate::db::crypto::delete_base_key();
    crate::statements::password::delete_aes_key();

    if let Some(pool) = pool {
        pool.close();
    }
    crate::llama_sidecar::shutdown().await;

    wipe_app_data_dir(app_dir, keep_models);

    tracing::info!("account_deletion_completed: local wipe finished");

    Ok(())
}

/// Removes everything in the app data directory (database, backups, statements,
/// logs, scan logs, downloaded models, markers), so the next launch is a first
/// launch. The directory itself stays, and so does `models/` when `keep_models`.
pub fn wipe_app_data_dir(app_dir: &std::path::Path, keep_models: bool) {
    let Ok(entries) = std::fs::read_dir(app_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if keep_models && entry.file_name() == "models" {
            continue;
        }
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = removed {
            tracing::warn!(
                "Could not remove {} during data deletion: {}",
                path.display(),
                e
            );
        }
    }
}

/// Deletes the database and every backup copy of it.
///
/// Backups are removed alongside the live file, since a deletion that leaves a
/// restorable copy has not really deleted anything.
pub fn delete_finance_db_and_all_backups(app_dir: &std::path::Path) {
    let db_path = app_dir.join("finance.db");
    for suffix in ["", "-wal", "-shm"] {
        let sidecar = std::path::PathBuf::from(format!("{}{}", db_path.display(), suffix));
        let _ = std::fs::remove_file(&sidecar);
    }
    let backup_dir = app_dir.join("backups");
    if let Ok(entries) = std::fs::read_dir(&backup_dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    if let Ok(entries) = std::fs::read_dir(app_dir) {
        for entry in entries.flatten() {
            let is_pre_migration_backup = entry
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("finance.db.bak."))
                .unwrap_or(false);
            if is_pre_migration_backup {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod delete_account_tests {
    use super::delete_finance_db_and_all_backups;

    #[test]
    fn sweeps_finance_db_sidecars_daily_backups_and_pre_migration_backups() {
        let app_dir =
            std::env::temp_dir().join(format!("dinero_wipe_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(app_dir.join("backups")).unwrap();

        let db_path = app_dir.join("finance.db");
        std::fs::write(&db_path, b"db").unwrap();
        std::fs::write(app_dir.join("finance.db-wal"), b"wal").unwrap();
        std::fs::write(app_dir.join("finance.db-shm"), b"shm").unwrap();
        std::fs::write(
            app_dir.join("finance.db.bak.20260101000000000"),
            b"old backup",
        )
        .unwrap();
        std::fs::write(
            app_dir.join("finance.db.bak.20260102000000000"),
            b"newer backup",
        )
        .unwrap();
        std::fs::write(
            app_dir.join("backups").join("finance.db.daily.bak"),
            b"daily",
        )
        .unwrap();
        std::fs::write(app_dir.join("hw_uuid_marker.txt"), b"unrelated").unwrap();

        delete_finance_db_and_all_backups(&app_dir);

        assert!(!db_path.exists());
        assert!(!app_dir.join("finance.db-wal").exists());
        assert!(!app_dir.join("finance.db-shm").exists());
        assert!(!app_dir.join("finance.db.bak.20260101000000000").exists());
        assert!(!app_dir.join("finance.db.bak.20260102000000000").exists());
        assert!(!app_dir
            .join("backups")
            .join("finance.db.daily.bak")
            .exists());
        assert!(
            app_dir.join("hw_uuid_marker.txt").exists(),
            "unrelated files must survive the sweep"
        );

        let _ = std::fs::remove_dir_all(&app_dir);
    }

    #[tokio::test]
    async fn test_perform_account_deletion_clears_files_and_keychain() {
        use super::perform_account_deletion;
        let app_dir =
            std::env::temp_dir().join(format!("dinero_perform_wipe_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&app_dir).unwrap();

        let db_path = app_dir.join("finance.db");
        std::fs::write(&db_path, b"db_data").unwrap();
        std::fs::write(app_dir.join("gmail_accounts_backup.json"), b"[]").unwrap();
        std::fs::write(app_dir.join("email_scan_selected.log"), b"subject").unwrap();
        std::fs::create_dir_all(app_dir.join("models")).unwrap();
        std::fs::write(app_dir.join("models").join("m.gguf"), b"model").unwrap();
        std::fs::create_dir_all(app_dir.join("logs")).unwrap();
        std::fs::write(app_dir.join("logs").join("a.md"), b"log").unwrap();

        let result = perform_account_deletion(&app_dir, None, false).await;
        assert!(result.is_ok());

        assert!(!db_path.exists());
        assert_eq!(
            std::fs::read_dir(&app_dir).unwrap().count(),
            0,
            "a deletion leaves nothing in the app data directory"
        );
        let _ = std::fs::remove_dir_all(&app_dir);
    }

    #[tokio::test]
    async fn test_perform_account_deletion_can_keep_downloaded_models() {
        use super::perform_account_deletion;
        let app_dir =
            std::env::temp_dir().join(format!("dinero_keep_models_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(app_dir.join("models")).unwrap();
        std::fs::write(app_dir.join("models").join("m.gguf"), b"model").unwrap();
        std::fs::write(app_dir.join("finance.db"), b"db_data").unwrap();
        std::fs::create_dir_all(app_dir.join("logs")).unwrap();

        perform_account_deletion(&app_dir, None, true)
            .await
            .unwrap();

        let left: Vec<_> = std::fs::read_dir(&app_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, vec!["models"], "only the models folder survives");
        assert!(app_dir.join("models").join("m.gguf").exists());
        let _ = std::fs::remove_dir_all(&app_dir);
    }
}

#[tauri::command]
pub async fn dashboard_summary(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<DashboardSummary, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| do_fetch_dashboard_summary(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Db)
}

#[derive(Serialize, Debug, PartialEq)]
pub struct UpcomingBill {
    pub id: String,
    pub description: String,
    pub amount: f64,
    pub currency: String,
    pub due_date: String,
}

pub fn do_fetch_upcoming_bills(
    conn: &Connection,
    today: &chrono::NaiveDate,
) -> Result<Vec<UpcomingBill>, String> {
    let rows =
        crate::db::instruments::list_upcoming_bills(conn, today).map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|inst| UpcomingBill {
            id: inst.id,
            description: inst
                .nickname
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("{} {}", inst.issuer_name, inst.r#type)),
            amount: inst.current_balance.unwrap_or(0) as f64 / 100.0,
            currency: "INR".to_string(),
            due_date: inst
                .statement_due_date
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default(),
        })
        .collect())
}

#[tauri::command]
pub async fn dashboard_upcoming_bills(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let today = chrono::Utc::now().date_naive();
    let bills = conn
        .interact(move |c| do_fetch_upcoming_bills(c, &today))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Db)?;
    Ok(serde_json::json!({ "bills": bills }))
}

#[derive(Serialize, Debug, PartialEq)]
pub struct CategorySpend {
    pub category_id: String,
    pub name: String,
    pub total_spend: f64,
    pub monthly_budget: Option<f64>,
    pub utilization_pct: f64,
    pub currency: String,
}

fn month_bounds(month: &str) -> Result<(String, String), String> {
    let start = chrono::NaiveDate::parse_from_str(&format!("{}-01", month), "%Y-%m-%d")
        .map_err(|e| format!("invalid month '{}': {}", month, e))?;
    let (next_year, next_month) = if start.month() == 12 {
        (start.year() + 1, 1)
    } else {
        (start.year(), start.month() + 1)
    };
    let end = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .ok_or_else(|| format!("invalid month '{}'", month))?;
    Ok((format!("{} 00:00:00", start), format!("{} 00:00:00", end)))
}

/// The category id the transactions filter and the dashboard use for
/// transactions with no category.
pub const UNCATEGORIZED: &str = "uncategorized";

/// Which transactions count as spending in a month (`t`, bounds ?1..?2):
/// settled INR debits that are not a transfer between your own accounts.
const SPEND_FILTER: &str = "t.direction = 'debit' AND t.is_deleted = 0
                 AND t.best_event_time >= ?1 AND t.best_event_time < ?2
                 AND t.id NOT IN (
                     SELECT m.canonical_transaction_id FROM reconciliation_cluster_members m
                     JOIN reconciliation_clusters cl ON cl.id = m.cluster_id
                     WHERE cl.cluster_status IN ('open', 'deferred') AND m.canonical_transaction_id IS NOT NULL
                 )
                 AND COALESCE(t.counterparty_kind, '') != 'own_account'
                 AND COALESCE(t.channel, '') != 'internal_transfer'
                 AND COALESCE(t.currency, 'INR') = 'INR'";

/// Spend per category for a month, plus an "Uncategorized" entry when any
/// spend has no category: without it the chart's slices didn't add up to the
/// month's spend (most imported transactions start uncategorized).
pub fn do_fetch_category_spend(
    conn: &Connection,
    month: &str,
) -> Result<Vec<CategorySpend>, String> {
    let (start, end) = month_bounds(month)?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT c.id, c.name, COALESCE(SUM(t.amount_minor), 0), c.monthly_budget_minor
             FROM categories c
             LEFT JOIN transactions t ON t.category_id = c.id AND {SPEND_FILTER}
             WHERE c.is_deleted = 0
             GROUP BY c.id
             ORDER BY c.name ASC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![start, end], |row| {
            let spend_minor: i64 = row.get(2)?;
            let budget_minor: Option<i64> = row.get(3)?;
            let total_spend = spend_minor as f64 / 100.0;
            let monthly_budget = budget_minor.map(|b| b as f64 / 100.0);
            let utilization_pct = match monthly_budget {
                Some(b) if b > 0.0 => (total_spend / b) * 100.0,
                _ => 0.0,
            };
            Ok(CategorySpend {
                category_id: row.get(0)?,
                name: row.get(1)?,
                total_spend,
                monthly_budget,
                utilization_pct,
                currency: "INR".to_string(),
            })
        })
        .map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for row in rows {
        results.push(row.map_err(|e| e.to_string())?);
    }
    let uncategorized_minor: i64 = conn
        .query_row(
            &format!(
                "SELECT COALESCE(SUM(t.amount_minor), 0) FROM transactions t
                 WHERE t.category_id IS NULL AND {SPEND_FILTER}"
            ),
            params![start, end],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if uncategorized_minor > 0 {
        results.push(CategorySpend {
            category_id: UNCATEGORIZED.to_string(),
            name: "Uncategorized".to_string(),
            total_spend: uncategorized_minor as f64 / 100.0,
            monthly_budget: None,
            utilization_pct: 0.0,
            currency: "INR".to_string(),
        });
    }
    Ok(results)
}

#[tauri::command]
pub async fn dashboard_categories(
    month: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let categories = conn
        .interact(move |c| do_fetch_category_spend(c, &month))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Validation)?;
    Ok(serde_json::json!({ "categories": categories }))
}

#[derive(Serialize, Debug, PartialEq)]
pub struct SpendTrendPoint {
    pub period: String,
    pub total_spend: f64,
}

pub fn do_fetch_spend_trend(
    conn: &Connection,
    granularity: &str,
    now: &chrono::NaiveDateTime,
) -> Result<Vec<SpendTrendPoint>, String> {
    let (strftime_fmt, since) = match granularity {
        "daily" => ("%Y-%m-%d", *now - chrono::Duration::days(30)),
        "weekly" => ("%Y-%W", *now - chrono::Duration::weeks(12)),
        "monthly" => ("%Y-%m", *now - chrono::Duration::days(365)),
        other => {
            return Err(format!(
                "invalid granularity '{}': must be daily, weekly, or monthly",
                other
            ))
        }
    };
    let since_str = since.format("%Y-%m-%d %H:%M:%S").to_string();
    let exclude_clusters = crate::db::transactions::EXCLUDE_OPEN_CLUSTER_MEMBERS;
    let exclude_transfers = format!(
        "{} {}",
        crate::db::transactions::EXCLUDE_INTERNAL_TRANSFERS,
        crate::db::transactions::ONLY_INR
    );

    let mut stmt = conn
        .prepare(&format!(
            "SELECT strftime('{}', best_event_time) AS period, COALESCE(SUM(amount_minor), 0)
             FROM transactions
             WHERE direction = 'debit' AND is_deleted = 0
               AND best_event_time >= ?1
               {exclude_clusters}
               {exclude_transfers}
             GROUP BY period
             ORDER BY period ASC",
            strftime_fmt
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![since_str], |row| {
            let spend_minor: i64 = row.get(1)?;
            Ok(SpendTrendPoint {
                period: row.get(0)?,
                total_spend: spend_minor as f64 / 100.0,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for row in rows {
        results.push(row.map_err(|e| e.to_string())?);
    }
    Ok(results)
}

#[tauri::command]
pub async fn analytics_spend_trend(
    granularity: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<SpendTrendPoint>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let now = chrono::Utc::now().naive_utc();
    conn.interact(move |c| do_fetch_spend_trend(c, &granularity, &now))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Validation)
}

#[derive(Serialize, Debug, PartialEq)]
pub struct TopMerchant {
    pub merchant_display_name: String,
    pub total_spend: f64,
    pub transaction_count: i64,
}

pub fn do_fetch_top_merchants(
    conn: &Connection,
    now: &chrono::NaiveDateTime,
) -> Result<Vec<TopMerchant>, String> {
    let start_of_month = format!(
        "{}-{:02}-01 00:00:00",
        now.date().year(),
        now.date().month()
    );
    let exclude_clusters = crate::db::transactions::EXCLUDE_OPEN_CLUSTER_MEMBERS;
    let exclude_transfers = format!(
        "{} {}",
        crate::db::transactions::EXCLUDE_INTERNAL_TRANSFERS,
        crate::db::transactions::ONLY_INR
    );
    let mut stmt = conn
        .prepare(&format!(
            "SELECT merchant_display_name, SUM(amount_minor), COUNT(*)
             FROM transactions
             WHERE direction = 'debit' AND is_deleted = 0
               AND best_event_time >= ?1
               AND merchant_display_name IS NOT NULL
               {exclude_clusters}
               {exclude_transfers}
             GROUP BY merchant_display_name
             ORDER BY SUM(amount_minor) DESC
             LIMIT 10"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![start_of_month], |row| {
            let spend_minor: i64 = row.get(1)?;
            Ok(TopMerchant {
                merchant_display_name: row.get(0)?,
                total_spend: spend_minor as f64 / 100.0,
                transaction_count: row.get(2)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for row in rows {
        results.push(row.map_err(|e| e.to_string())?);
    }
    Ok(results)
}

#[derive(Serialize, Debug, PartialEq)]
pub struct RecurringPaymentSummary {
    pub id: String,
    pub merchant_name: String,
    pub amount: f64,
    pub currency: String,
    pub cadence: String,
    pub next_predicted_date: Option<String>,
    pub confidence: f64,
}

pub fn do_fetch_recurring_payments_summary(
    conn: &Connection,
) -> Result<Vec<RecurringPaymentSummary>, String> {
    let rows = crate::db::recurring_payments::select_active(conn).map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for row in rows {
        let merchant_name: String = row
            .merchant_entity_id
            .as_ref()
            .and_then(|id| {
                conn.query_row(
                    "SELECT name FROM merchants WHERE id = ?1",
                    params![id],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            })
            .unwrap_or_else(|| "Unknown merchant".to_string());
        results.push(RecurringPaymentSummary {
            id: row.id,
            merchant_name,
            amount: row.amount_minor.unwrap_or(0) as f64 / 100.0,
            currency: row.currency.unwrap_or_else(|| "INR".to_string()),
            cadence: row.cadence.unwrap_or_default(),
            next_predicted_date: row
                .next_predicted_date
                .map(|d| d.format("%Y-%m-%d").to_string()),
            confidence: row.confidence.unwrap_or(0.0),
        });
    }
    Ok(results)
}

#[tauri::command]
pub async fn analytics_pending_review_count(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<PendingReviewMetric, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| compute_unassigned_amount_pending_review(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Db)
}

#[tauri::command]
pub async fn categories_list(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::categories::CategoriesRow>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::categories::select_all(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[derive(Deserialize)]
pub struct CategoryCreatePayload {
    pub name: String,
    pub parent_id: Option<String>,
    pub mcc_code: Option<String>,
    pub monthly_budget_minor: Option<i64>,
    pub color: Option<String>,
    pub icon: Option<String>,
}

#[tauri::command]
pub async fn categories_create(
    payload: CategoryCreatePayload,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    crate::ipc::validation::validate_non_empty("name", &payload.name)?;
    if let Some(ref parent_id) = payload.parent_id {
        crate::ipc::validation::validate_uuid("parent_id", parent_id)?;
    }
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let id = uuid::Uuid::new_v4().to_string();
    let row = crate::db::categories::CategoriesRow {
        id: id.clone(),
        parent_id: payload.parent_id,
        name: payload.name,
        source_type: "user".to_string(),
        mcc_code: payload.mcc_code,
        monthly_budget_minor: payload.monthly_budget_minor,
        is_deleted: false,
        created_at: None,
        color: payload.color,
        icon: payload.icon,
    };
    conn.interact(move |c| crate::db::categories::insert(c, &row))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| {
            crate::error::map_insert_conflict(e, "A category with this name already exists")
        })?;
    Ok(serde_json::json!({ "id": id, "status": "created" }))
}

#[derive(Deserialize)]
pub struct CategoryUpdatePayload {
    pub id: String,
    pub name: Option<String>,
    pub parent_id: Option<String>,
    pub mcc_code: Option<String>,
    pub monthly_budget_minor: Option<i64>,
    pub color: Option<String>,
    pub icon: Option<String>,
}

#[tauri::command]
pub async fn categories_update(
    payload: CategoryUpdatePayload,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    crate::ipc::validation::validate_uuid("id", &payload.id)?;
    if let Some(ref parent_id) = payload.parent_id {
        crate::ipc::validation::validate_uuid("parent_id", parent_id)?;
    }
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| -> Result<(), crate::error::AppError> {
        let mut row = crate::db::categories::select_by_id(c, &payload.id)
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?
            .ok_or_else(|| crate::error::AppError::Validation("category not found".to_string()))?;
        if let Some(name) = payload.name {
            row.name = name;
        }
        if let Some(parent_id) = payload.parent_id {
            row.parent_id = Some(parent_id);
        }
        if let Some(mcc_code) = payload.mcc_code {
            row.mcc_code = Some(mcc_code);
        }
        if let Some(budget) = payload.monthly_budget_minor {
            row.monthly_budget_minor = Some(budget);
        }
        if let Some(color) = payload.color {
            row.color = Some(color);
        }
        if let Some(icon) = payload.icon {
            row.icon = Some(icon);
        }
        crate::db::categories::update(c, &row)
            .map_err(|e| crate::error::AppError::Validation(e.to_string()))
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))??;
    Ok(serde_json::json!({ "status": "updated" }))
}

#[derive(Deserialize)]
pub struct CategoryDeletePayload {
    pub id: String,
    #[serde(default)]
    pub confirm_reassign: bool,
}

#[tauri::command]
pub async fn categories_delete(
    payload: CategoryDeletePayload,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    crate::ipc::validation::validate_uuid("id", &payload.id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let confirm_reassign = payload.confirm_reassign;
    let id = payload.id;
    let reassigned = conn
        .interact(move |c| crate::db::categories::soft_delete(c, &id, confirm_reassign))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Validation(e.to_string()))?;
    Ok(serde_json::json!({ "status": "deleted", "reassigned_count": reassigned }))
}

const TRANSACTIONS_PAGE_SIZE: i64 = 50;

#[tauri::command]
pub async fn transactions_list(
    pool: State<'_, deadpool_sqlite::Pool>,
    page: Option<u32>,
    filters: Option<TransactionListFilters>,
) -> Result<TransactionsPage, crate::error::AppError> {
    let page = page.unwrap_or(1).max(1) as i64;
    let offset = (page - 1) * TRANSACTIONS_PAGE_SIZE;
    let filters = filters.unwrap_or_default();
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        let records = do_fetch_transactions(c, &filters, TRANSACTIONS_PAGE_SIZE, offset)?;
        let total = count_transactions_filtered(c, &filters)?;
        Ok(TransactionsPage { records, total })
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(crate::error::AppError::Db)
}

/// Writes every transaction matching the feed's filters (and search text,
/// when set) to a CSV file the user picked. The old export ran in the webview
/// over whatever pages were loaded, with no direction column (audit F11-1,
/// F11-2). Returns the number of rows written.
#[tauri::command]
pub async fn transactions_export_csv(
    path: String,
    filters: Option<TransactionListFilters>,
    query: Option<String>,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<usize, crate::error::AppError> {
    if !path.to_lowercase().ends_with(".csv") {
        return Err(crate::error::AppError::Validation(
            "Choose a file name ending in .csv.".to_string(),
        ));
    }
    let filters = filters.unwrap_or_default();
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let records = conn
        .interact(
            move |c| match query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
                // No cap: the export must include every match, not the first 50.
                Some(q) => do_transactions_search(c, q, Some(&filters), -1),
                // SQLite: LIMIT -1 means no limit.
                None => do_fetch_transactions(c, &filters, -1, 0),
            },
        )
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Db)?;
    let count = records.len();
    std::fs::write(&path, transactions_to_csv(&records))
        .map_err(|e| crate::error::AppError::Io(e.to_string()))?;
    Ok(count)
}

/// CSV text for an export. Text cells that a spreadsheet would run as a
/// formula (leading `= + - @`, tab or CR) get a `'` prefix; merchant text
/// comes from emails, so a sender controls it (audit F11-3).
fn transactions_to_csv(records: &[TransactionRecord]) -> String {
    fn cell(value: &str, text: bool) -> String {
        let guarded = if text && value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
            format!("'{value}")
        } else {
            value.to_string()
        };
        format!("\"{}\"", guarded.replace('"', "\"\""))
    }
    let mut out = String::from(
        "\"Date\",\"Merchant\",\"Direction\",\"Amount\",\"Category\",\"Status\",\"Source\"\n",
    );
    for r in records {
        let row = [
            cell(&r.date, true),
            cell(&r.merchant, true),
            cell(r.direction.as_deref().unwrap_or(""), true),
            cell(&format!("{:.2}", r.amount), false),
            cell(&r.category, true),
            cell(&r.status, true),
            cell(r.source_mix.as_deref().unwrap_or(""), true),
        ];
        out.push_str(&row.join(","));
        out.push('\n');
    }
    out
}

/// Confirms "always use this card for <issuer> <type> alerts" (owner
/// decision Q-6). Used only when an alert gives no card number.
#[tauri::command]
pub async fn instrument_rules_create(
    issuer_name: String,
    instrument_type: String,
    instrument_id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("instrument_id", &instrument_id)?;
    crate::ipc::validation::validate_non_empty("issuer_name", &issuer_name)?;
    crate::ipc::validation::validate_non_empty("instrument_type", &instrument_type)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        crate::db::instrument_rules::upsert(c, &issuer_name, &instrument_type, &instrument_id)
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    // Other entries from the same issuer and card type can now be booked.
    spawn_rules_recheck(app_handle, pool.inner().clone());
    Ok("created".to_string())
}

/// Active instrument rules, for Settings > Learned Rules.
#[tauri::command]
pub async fn instrument_rules_list(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::instrument_rules::InstrumentRule>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::instrument_rules::list_active(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

/// Turns an instrument rule off; booked transactions are unchanged.
#[tauri::command]
pub async fn instrument_rules_revert(
    id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let reverted = conn
        .interact(move |c| crate::db::instrument_rules::revert(c, &id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    if !reverted {
        return Err(crate::error::AppError::NotFound(
            "That rule is no longer active.".to_string(),
        ));
    }
    Ok("reverted".to_string())
}

#[derive(Serialize)]
pub struct SkippedEmail {
    pub message_id: String,
    pub sender_domain: Option<String>,
    pub bank_name: Option<String>,
    pub subject: Option<String>,
    pub reason: String,
    pub gate: Option<String>,
    pub skipped_at: Option<String>,
    /// For a rejected sender: what the email looks like it records (F6.2).
    pub preview: Option<MoneyPreview>,
}

/// An amount and direction read from a skipped email's subject and snippet.
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct MoneyPreview {
    pub amount_minor: i64,
    pub currency: String,
    pub direction: String,
}

/// A money signal: an amount and a transaction verb (plan F6.2). Without
/// both there is no preview, so a newsletter quoting a price shows none.
fn money_preview(text: &str) -> Option<MoneyPreview> {
    static DEBIT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static CREDIT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let debit = DEBIT.get_or_init(|| {
        regex::Regex::new(r"(?i)\b(?:debited|spent|paid|sent|withdrawn|deducted|transferred)\b")
            .unwrap()
    });
    let credit = CREDIT.get_or_init(|| {
        regex::Regex::new(r"(?i)\b(?:credited|received|deposited|refunded)\b").unwrap()
    });
    let amount = crate::extraction::money::primary_amount(text)?;
    let direction = match (debit.find(text), credit.find(text)) {
        (Some(d), Some(c)) => {
            if d.start() < c.start() {
                "debit"
            } else {
                "credit"
            }
        }
        (Some(_), None) => "debit",
        (None, Some(_)) => "credit",
        (None, None) => return None,
    };
    Some(MoneyPreview {
        amount_minor: amount.minor,
        currency: amount.currency.to_string(),
        direction: direction.to_string(),
    })
}

/// Emails the pipeline skipped in the last 30 days (owner decision Q-8).
#[tauri::command]
pub async fn skipped_emails_list(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<SkippedEmail>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let rows = conn
        .interact(|c| crate::db::ignored_messages::select_recent(c, 1000))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok(rows
        .into_iter()
        .map(|r| SkippedEmail {
            preview: (r.gate.as_deref() == Some("sender"))
                .then(|| {
                    money_preview(&format!(
                        "{} {}",
                        r.subject.as_deref().unwrap_or_default(),
                        r.snippet.as_deref().unwrap_or_default()
                    ))
                })
                .flatten(),
            message_id: r.message_id,
            sender_domain: r.sender_domain,
            bank_name: r.bank_name,
            subject: r.subject,
            reason: r.reason,
            gate: r.gate,
            skipped_at: r.created_at.map(|t| t.to_string()),
        })
        .collect())
}

/// Trusts a sender the sender check rejected and re-admits its skipped emails
/// for the next scan. Trusted senders are review-only (audit E-3): their mail
/// is pre-filled for review, never booked automatically. Returns the count.
#[tauri::command]
pub async fn skipped_emails_trust_sender(
    sender_domain: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<usize, crate::error::AppError> {
    crate::ipc::validation::validate_non_empty("sender_domain", &sender_domain)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let domain = sender_domain.trim().to_lowercase();
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| -> anyhow::Result<usize> {
        let tx = c.unchecked_transaction()?;
        crate::db::sender_reputation::approve_domain(&tx, &domain)?;
        let n = crate::db::ignored_messages::readmit_sender(&tx, &domain)?;
        tx.commit()?;
        Ok(n)
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

/// "I missed this": marks a skipped email as a transaction. The next scan
/// reads it again as one (a sender-check skip also trusts its sender, review
/// only). Returns whether the email was still listed.
#[tauri::command]
pub async fn skipped_emails_mark_transaction(
    message_id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<bool, crate::error::AppError> {
    crate::ipc::validation::validate_non_empty("message_id", &message_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| -> anyhow::Result<bool> {
        let tx = c.unchecked_transaction()?;
        let Some(row) = crate::db::ignored_messages::mark_missed(&tx, &message_id)? else {
            return Ok(false);
        };
        if let (Some("sender"), Some(domain)) = (row.gate.as_deref(), row.sender_domain.as_deref())
        {
            crate::db::sender_reputation::approve_domain(&tx, domain)?;
        }
        tx.commit()?;
        Ok(true)
    })
    .await
    .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
    .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

/// The emails marked "I missed this", redacted on this device, for the user
/// to copy into a bug report. Nothing is sent anywhere.
#[tauri::command]
pub async fn skipped_emails_missed_report(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::ignored_messages::missed_report(c))
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

/// Recent background-work outcomes (scan runs, statement imports), newest
/// first; persists across restarts (audit F5-4).
#[tauri::command]
pub async fn activity_list(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::activity_log::ActivityEntry>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::activity_log::list(c, 50))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn fetch_transaction_observations(
    transaction_id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<
    Vec<crate::db::transaction_observations::TransactionObservationsRow>,
    crate::error::AppError,
> {
    crate::ipc::validation::validate_uuid("transaction_id", &transaction_id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let transaction_id_clone = transaction_id.clone();
    conn.interact(move |c| {
        crate::db::transaction_observations::get_observations_for_transaction(
            c,
            &transaction_id_clone,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(crate::error::AppError::Db)
}

#[tauri::command]
pub async fn fetch_transaction_source_log(
    transaction_id: String,
    app: tauri::AppHandle,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("transaction_id", &transaction_id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let transaction_id_clone = transaction_id.clone();

    let observations = conn
        .interact(move |c| {
            crate::db::transaction_observations::get_observations_for_transaction(
                c,
                &transaction_id_clone,
            )
        })
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    if observations.is_empty() {
        return Err(crate::error::AppError::Validation(
            "No observations found for this transaction.".to_string(),
        ));
    }

    let source_message_id = match &observations[0].source_message_id {
        Some(id) => id.clone(),
        None => {
            return Err(crate::error::AppError::Validation(
                "No source_message_id found for this transaction observation.".to_string(),
            ))
        }
    };

    // Fetched from Gmail on demand through the audited client rather than read
    // from a local log: the scan logs no longer keep email bodies (review M8),
    // and nothing fetched here is stored.
    let accounts = conn
        .interact(|c| crate::db::connected_accounts::get_all_accounts(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    drop(conn);
    let pool = pool.inner().clone();
    let mut last_error = None;
    for account in accounts
        .into_iter()
        .filter(|a| matches!(a.account_status.as_deref(), Some("ACTIVE") | Some("active")))
    {
        let token =
            match crate::ingestion::oauth::get_valid_access_token(&app, &pool, &account.id).await {
                Ok(t) => t,
                Err(e) => {
                    last_error = Some(e.to_string());
                    continue;
                }
            };
        let refresher = crate::ingestion::oauth::create_token_refresher(&app, &pool, &account.id);
        let client =
            crate::ingestion::gmail_client::GmailClient::new(token, pool.clone(), refresher);
        match client
            .fetch_message(
                &source_message_id,
                crate::ingestion::gmail_client::FetchFormat::Full,
            )
            .await
        {
            Ok(msg) => return Ok(format_source_email(&msg)),
            Err(e) => last_error = Some(e.to_string()),
        }
    }
    Err(crate::error::AppError::Validation(match last_error {
        Some(e) => format!("Could not fetch the source email from Gmail: {}", e),
        None => "Connect the Gmail account this transaction came from to view its source email."
            .to_string(),
    }))
}

/// Renders a fetched email as plain text for the source evidence panel.
fn format_source_email(msg: &crate::ingestion::gmail_client::Message) -> String {
    use crate::ingestion::message_processor::MessageProcessor;
    let header = |name| MessageProcessor::header_value(msg, name);
    let body = msg
        .payload
        .as_ref()
        .map(crate::ingestion::mime_sanitization::extract_body_and_attachments)
        .and_then(|e| e.text_body.or(e.html_body))
        .unwrap_or_default();
    format!(
        "From    : {}\nSubject : {}\nDate    : {}\nMessage : {}\n\n{}",
        header("from"),
        header("subject"),
        header("date"),
        msg.id,
        body.trim()
    )
}

const STATEMENTS_PAGE_SIZE: i64 = 50;

#[tauri::command]
pub async fn statements_list(
    pool: State<'_, deadpool_sqlite::Pool>,
    page: Option<u32>,
) -> Result<StatementsPage, crate::error::AppError> {
    let page = page.unwrap_or(1).max(1) as i64;
    let offset = (page - 1) * STATEMENTS_PAGE_SIZE;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        let records = do_fetch_statement_history(c, STATEMENTS_PAGE_SIZE, offset)?;
        let total = count_statements(c)?;
        Ok(StatementsPage { records, total })
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(crate::error::AppError::Db)
}

#[tauri::command]
pub async fn statements_get_entries(
    statement_id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::statement_entries::StatementEntriesRow>, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("statement_id", &statement_id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::db::statement_entries::select_by_statement_id(c, &statement_id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

async fn get_pdf_bytes_for_statement(
    app_data_dir: &std::path::Path,
    statement_id: &str,
    pool: &deadpool_sqlite::Pool,
) -> Result<Vec<u8>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let stmt_id = statement_id.to_string();
    let unprocessed_id: String = conn
        .interact(move |c| {
            c.query_row(
                "SELECT id FROM unprocessed_statements \
                 WHERE resolved_statement_id = ?1 \
                 AND pdf_retained_until IS NOT NULL AND pdf_retained_until > datetime('now')",
                [&stmt_id],
                |row| row.get::<_, String>(0),
            )
        })
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|_| {
            crate::error::AppError::NotFound(
                "This statement's PDF is no longer available".to_string(),
            )
        })?;

    crate::statements::pdf_storage::read_pdf(app_data_dir, &unprocessed_id)
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .ok_or_else(|| {
            crate::error::AppError::NotFound(
                "This statement's PDF is no longer available".to_string(),
            )
        })
}

async fn delete_pdf_for_statement(
    app_data_dir: &std::path::Path,
    statement_id: &str,
    pool: &deadpool_sqlite::Pool,
) -> Result<(), crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let stmt_id = statement_id.to_string();
    let unprocessed_id: Option<String> = conn
        .interact(move |c| {
            c.query_row(
                "SELECT id FROM unprocessed_statements WHERE resolved_statement_id = ?1",
                [&stmt_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
        })
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e: rusqlite::Error| crate::error::AppError::Db(e.to_string()))?;

    let Some(unprocessed_id) = unprocessed_id else {
        return Ok(());
    };

    crate::statements::pdf_storage::delete_pdf(app_data_dir, &unprocessed_id)
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

    let id_clone = unprocessed_id.clone();
    conn.interact(move |c| {
        c.execute(
            "UPDATE unprocessed_statements SET pdf_retained_until = NULL WHERE id = ?",
            [&id_clone],
        )
    })
    .await
    .map_err(|e| crate::error::AppError::Db(e.to_string()))?
    .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    Ok(())
}

#[tauri::command]
pub async fn statements_get_pdf(
    statement_id: String,
    app: tauri::AppHandle,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("statement_id", &statement_id)?;
    let app_data_dir = app.path().app_data_dir().map_err(|_| {
        crate::error::AppError::Io("Failed to determine app data directory".to_string())
    })?;
    let bytes = get_pdf_bytes_for_statement(&app_data_dir, &statement_id, pool.inner()).await?;
    let viewable = crate::statements::password::ensure_viewable_pdf_bytes(bytes, pool.inner())
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;
    use base64::Engine;
    Ok(base64::engine::general_purpose::STANDARD.encode(&viewable))
}

#[tauri::command]
pub async fn statements_delete_pdf(
    statement_id: String,
    app: tauri::AppHandle,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<(), crate::error::AppError> {
    crate::ipc::validation::validate_uuid("statement_id", &statement_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let app_data_dir = app.path().app_data_dir().map_err(|_| {
        crate::error::AppError::Io("Failed to determine app data directory".to_string())
    })?;
    delete_pdf_for_statement(&app_data_dir, &statement_id, pool.inner()).await
}

#[tauri::command]
pub async fn reconciliation_clusters_list(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<ClusterRecord>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| do_fetch_unresolved_clusters(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Db)
}

#[tauri::command]
pub async fn reconciliation_clusters_get(
    cluster_id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<ClusterRecord, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("cluster_id", &cluster_id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| do_fetch_cluster_detail(c, &cluster_id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Db)?
        .ok_or_else(|| crate::error::AppError::Validation("cluster not found".to_string()))
}

#[tauri::command]
pub async fn reconciliation_get_unassigned_transactions(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<
    Vec<crate::db::unassigned_transactions::UnassignedTransactionDetail>,
    crate::error::AppError,
> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::unassigned_transactions::select_open_with_context(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn reconciliation_dismiss_unassigned_transaction(
    id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    set_review_entry_status(pool.inner(), &app_handle, id, ReviewStatusChange::Dismiss).await?;
    Ok("dismissed".to_string())
}

/// Undoes "Not a Transaction": puts a dismissed review entry back in the queue.
#[tauri::command]
pub async fn reconciliation_restore_unassigned_transaction(
    id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    set_review_entry_status(pool.inner(), &app_handle, id, ReviewStatusChange::Restore).await?;
    Ok("restored".to_string())
}

#[derive(Clone, Copy)]
enum ReviewStatusChange {
    Dismiss,
    Restore,
}

/// Dismisses or restores a review entry, records it in the audit log and tells
/// the UI the queue changed (audit F9-4: dismiss used to leave no trace and no
/// way back).
async fn set_review_entry_status(
    pool: &deadpool_sqlite::Pool,
    app_handle: &tauri::AppHandle,
    id: String,
    change: ReviewStatusChange,
) -> Result<(), crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let entry_id = id.clone();
    conn.interact(move |c| -> Result<(), crate::error::AppError> {
        let tx = c
            .transaction()
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        let action = match change {
            ReviewStatusChange::Dismiss => {
                crate::db::unassigned_transactions::update_status(&tx, &entry_id, "ignored")
                    .map_err(|e| {
                        // Booked or re-checked by someone else first: tell the
                        // user plainly instead of a generic internal error.
                        if e.to_string().contains("already") {
                            crate::error::AppError::Validation(
                                "This entry was already resolved. Refresh to see the latest queue."
                                    .to_string(),
                            )
                        } else {
                            crate::error::AppError::Db(e.to_string())
                        }
                    })?;
                "review_entry_dismissed"
            }
            ReviewStatusChange::Restore => {
                let restored =
                    crate::db::unassigned_transactions::restore_dismissed(&tx, &entry_id)
                        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
                if !restored {
                    return Err(crate::error::AppError::Validation(
                        "This entry can no longer be restored.".to_string(),
                    ));
                }
                "review_entry_restored"
            }
        };
        crate::db::audit_log::insert(
            &tx,
            &crate::db::audit_log::AuditLogRow {
                id: uuid::Uuid::new_v4().to_string(),
                actor_type: Some("user".to_string()),
                actor_id: None,
                action: Some(action.to_string()),
                resource_type: Some("unassigned_transaction".to_string()),
                resource_id: Some(entry_id),
                before_json: None,
                after_json: None,
                created_at: chrono::Utc::now(),
            },
        )
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        tx.commit()
            .map_err(|e| crate::error::AppError::Db(e.to_string()))
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))??;
    let _ = crate::ipc::events::emit_event(
        app_handle,
        crate::ipc::events::AppEvent::UnassignedChanged,
        serde_json::json!({ "unassigned_id": id }),
    );
    Ok(())
}

#[tauri::command]
pub async fn reconciliation_resolve_unassigned_transaction_manually(
    id: String,
    payload: crate::commands::ManualTransactionPayload,
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    resolve_unassigned_transaction_manually(id, payload, pool.inner(), &app_handle).await
}

pub(crate) async fn resolve_unassigned_transaction_manually<R: tauri::Runtime>(
    id: String,
    payload: crate::commands::ManualTransactionPayload,
    pool: &deadpool_sqlite::Pool,
    app_handle: &tauri::AppHandle<R>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool).await?;

    let confirmed = crate::extraction::ladder::ExtractionResult {
        amount_minor: Some(payload.amount_minor),
        currency: Some(payload.currency.clone()),
        direction: Some(payload.direction.clone()),
        merchant_raw: Some(payload.merchant_name.clone()),
        reference_id: payload.reference_id.clone(),
        ..Default::default()
    };
    let instrument_id = payload.instrument_id.to_string();
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    // The user's values complete the email's own held observation, through the
    // engine's review entry point, in one transaction (audit F9-1, FRS 8.2).
    // It used to book a separate "manual" observation, orphaning the email:
    // no provenance, no raw source, and weaker duplicate matching.
    let entry_id = id.clone();
    let outcome = conn
        .interact(move |c| complete_review_entry(c, &entry_id, &payload))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))??;
    let (decision, observation_id) = outcome.ok_or_else(|| {
        crate::error::AppError::Validation(
            "This entry was already resolved. Refresh and try again.".to_string(),
        )
    })?;

    match &decision {
        crate::reconciliation::audit::DecisionType::AmbiguousPending(cluster_id) => {
            let _ = crate::ipc::events::emit_event(
                app_handle,
                crate::ipc::events::AppEvent::ReconciliationCluster,
                serde_json::json!({ "cluster_id": cluster_id, "observation_id": observation_id }),
            );
        }
        _ => {
            let _ = crate::ipc::events::emit_event(
                app_handle,
                crate::ipc::events::AppEvent::TransactionCreated,
                serde_json::json!({ "observation_id": observation_id }),
            );
        }
    }
    let _ = crate::ipc::events::emit_event(
        app_handle,
        crate::ipc::events::AppEvent::UnassignedChanged,
        serde_json::json!({ "unassigned_id": id }),
    );

    // What the user entered is confirmed truth for this email: score pending
    // learned rules against it (M10 follow-up). Best effort -- entries
    // created before the bank was recorded are skipped.
    let _ = conn
        .interact(move |c| score_rules_from_resolution(c, &id, &instrument_id, confirmed))
        .await;

    Ok(decision.as_str().to_string())
}

/// Writes the user's values onto the review entry's observation and completes
/// it. None when the entry is no longer open.
///
/// `merchant_raw` stays an exact span of the email (FRS 413): the typed name
/// replaces it only when the email contains it verbatim; otherwise it becomes
/// the display label (`merchant_normalized`). A kept date with a blank time
/// keeps the email's time; an entered time is stored as `high` confidence, a
/// bare date as `low` (audit F9-6).
fn complete_review_entry(
    c: &rusqlite::Connection,
    unassigned_id: &str,
    payload: &crate::commands::ManualTransactionPayload,
) -> Result<Option<(crate::reconciliation::audit::DecisionType, String)>, crate::error::AppError> {
    use rusqlite::OptionalExtension;
    let db = |e: rusqlite::Error| crate::error::AppError::Db(e.to_string());
    let observation_id: Option<String> = c
        .query_row(
            // Any open entry, including one still held for the AI (owner
            // decision Q-2): completing it settles the entry in the same
            // transaction, so the AI's later answer finds it closed.
            "SELECT u.observation_id FROM unassigned_transactions u WHERE u.id = ?1 AND u.status = 'open'",
            [unassigned_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db)?;
    let Some(observation_id) = observation_id else {
        return Ok(None);
    };
    let mut row = crate::db::transaction_observations::get_observation(c, &observation_id)
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .ok_or_else(|| {
            crate::error::AppError::NotFound("This entry's email record is missing.".to_string())
        })?;

    row.instrument_id = Some(payload.instrument_id.to_string());
    row.amount_minor = Some(payload.amount_minor);
    row.amount = Some(payload.amount_minor as f64 / 100.0);
    row.currency = Some(payload.currency.clone());
    row.direction = Some(payload.direction.clone());
    if payload.reference_id.is_some() {
        row.reference_id = payload.reference_id.clone();
    }
    row.confidence_score = Some(1.0);

    let entered = chrono::NaiveDateTime::parse_from_str(&payload.event_time, "%Y-%m-%d %H:%M:%S")
        .map_err(|_| {
        crate::error::AppError::Validation(format!("Invalid date '{}'.", payload.event_time))
    })?;
    // Midnight means the user gave a date only (the time field was blank).
    let date_only = entered.time() == chrono::NaiveTime::MIN;
    let same_day = row.event_time.map(|t| t.date()) == Some(entered.date());
    let unchanged = row.event_time == Some(entered);
    // Keep the email's own time when the user kept its date and left the time
    // blank; otherwise store what they entered. A time they typed is their
    // confirmation (high); a bare date is low (audit F9-6).
    if !unchanged && !(same_day && date_only) {
        row.event_time = Some(entered);
        row.posting_date = Some(entered.date());
        row.event_time_confidence = Some(if date_only { "low" } else { "high" }.to_string());
    }

    let typed = payload.merchant_name.trim().to_string();
    if row.merchant_raw.as_deref() != Some(typed.as_str()) {
        let body = row
            .raw_payload_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
            .and_then(|v| v["body"].as_str().map(str::to_string))
            .unwrap_or_default();
        if !typed.is_empty() && body.contains(&typed) {
            row.merchant_raw = Some(typed);
        } else {
            row.merchant_normalized = Some(typed);
        }
    }

    let decision =
        crate::reconciliation::engine::complete_observation(c, &row, unassigned_id, None)
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok(decision.map(|d| (d, observation_id)))
}

/// Reruns learned patterns and the rule layers on a review entry, booking it
/// if they complete it, otherwise handing it to the local AI (current-issues
/// #3).
#[tauri::command]
pub async fn reconciliation_recheck_unassigned_transaction(
    id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<crate::ingestion::recheck::RecheckOutcome, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let (app_dir, tx, ready) = recheck_context(&app_handle);
    let ai = crate::ingestion::recheck::AiHandle {
        ready,
        app_dir: app_dir.as_deref(),
        tx: &tx,
    };
    let outcome = crate::ingestion::recheck::recheck_entry(pool.inner(), &ai, &id)
        .await
        .map_err(recheck_error)?;
    notify_recheck(
        &app_handle,
        outcome == crate::ingestion::recheck::RecheckOutcome::Booked,
    );
    Ok(outcome)
}

/// What "Book it" would do for a review entry: the values the rule layers
/// find and whether it would book, without writing anything (current-issues
/// #3). Read-only.
#[tauri::command]
pub async fn reconciliation_preview_recheck(
    id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<crate::ingestion::recheck::RecheckPreview, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    let (app_dir, _, _) = recheck_context(&app_handle);
    crate::ingestion::recheck::preview_entry(pool.inner(), app_dir.as_deref(), &id)
        .await
        .map_err(recheck_error)
}

/// Sends a review entry to the local AI ahead of the background queue
/// (current-issues #3, "Ask the AI now").
#[tauri::command]
pub async fn reconciliation_ask_ai_now(
    id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<crate::ingestion::recheck::RecheckOutcome, crate::error::AppError> {
    use tauri::Manager;
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let (app_dir, _, ready) = recheck_context(&app_handle);
    let tx = app_handle
        .state::<crate::ingestion::queues::QueueHandles>()
        .layer6_priority_tx
        .clone();
    let ai = crate::ingestion::recheck::AiHandle {
        ready,
        app_dir: app_dir.as_deref(),
        tx: &tx,
    };
    let outcome = crate::ingestion::recheck::ask_ai_now(pool.inner(), &ai, &id)
        .await
        .map_err(recheck_error)?;
    notify_recheck(&app_handle, false);
    Ok(outcome)
}

/// Re-checks open review entries with the rule layers only, in the
/// background, after the user teaches a rule (current-issues #3). Whatever
/// the new rule completes is booked; nothing is handed to the AI.
pub(crate) fn spawn_rules_recheck(app: tauri::AppHandle, pool: deadpool_sqlite::Pool) {
    tauri::async_runtime::spawn(async move {
        let (app_dir, _, _) = recheck_context(&app);
        match crate::ingestion::recheck::recheck_with_rules(&pool, app_dir.as_deref()).await {
            Ok(summary) => {
                if summary.booked > 0 {
                    tracing::info!(
                        "Re-check after a new rule booked {} entries",
                        summary.booked
                    );
                }
                notify_recheck(&app, summary.booked > 0);
            }
            Err(e) => tracing::warn!("Re-check after a new rule failed: {e}"),
        }
    });
}

/// Re-checks every review entry that keeps its email.
#[tauri::command]
pub async fn reconciliation_recheck_all_unassigned_transactions(
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<crate::ingestion::recheck::RecheckSummary, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let (app_dir, tx, ready) = recheck_context(&app_handle);
    let ai = crate::ingestion::recheck::AiHandle {
        ready,
        app_dir: app_dir.as_deref(),
        tx: &tx,
    };
    let summary = crate::ingestion::recheck::recheck_all(pool.inner(), &ai)
        .await
        .map_err(recheck_error)?;
    notify_recheck(&app_handle, summary.booked > 0);
    Ok(summary)
}

/// App directory, Layer 6 queue and model readiness, for a re-check.
fn recheck_context(
    app: &tauri::AppHandle,
) -> (
    Option<std::path::PathBuf>,
    tokio::sync::mpsc::Sender<crate::ingestion::queues::Layer6Job>,
    bool,
) {
    use tauri::Manager;
    (
        app.path().app_data_dir().ok(),
        app.state::<crate::ingestion::queues::QueueHandles>()
            .layer6_tx
            .clone(),
        crate::startup::llm_ready(app),
    )
}

fn recheck_error(e: crate::ingestion::recheck::RecheckError) -> crate::error::AppError {
    use crate::ingestion::recheck::RecheckError;
    match e {
        RecheckError::NotOpen | RecheckError::NoEmail => {
            crate::error::AppError::Validation(e.to_string())
        }
        RecheckError::Internal(msg) => crate::error::AppError::Db(msg),
    }
}

/// Tells the UI the review queue (and, after a booking, the ledger) changed.
fn notify_recheck(app: &tauri::AppHandle, booked: bool) {
    let payload = serde_json::json!({});
    if booked {
        let _ = crate::ipc::events::emit_event(
            app,
            crate::ipc::events::AppEvent::TransactionCreated,
            payload.clone(),
        );
    }
    let _ = crate::ipc::events::emit_event(
        app,
        crate::ipc::events::AppEvent::UnassignedChanged,
        payload,
    );
}

/// Shadow-evaluates pending rules against a user-resolved review entry.
fn score_rules_from_resolution(
    c: &rusqlite::Connection,
    unassigned_id: &str,
    instrument_id: &str,
    mut confirmed: crate::extraction::ladder::ExtractionResult,
) -> anyhow::Result<usize> {
    use rusqlite::OptionalExtension;
    let raw: Option<String> = c
        .query_row(
            "SELECT o.raw_payload_json FROM unassigned_transactions u
             JOIN transaction_observations o ON o.id = u.observation_id
             WHERE u.id = ?1",
            [unassigned_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(payload) = raw.and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok()) else {
        return Ok(0);
    };
    trust_bank_subdomain_on_confirm(c, &payload)?;
    let (Some(bank), Some(body)) = (payload["bank"].as_str(), payload["body"].as_str()) else {
        return Ok(0);
    };
    confirmed.masked_identifier = c
        .query_row(
            "SELECT masked_identifier FROM instruments WHERE id = ?1",
            [instrument_id],
            |r| r.get(0),
        )
        .optional()?;
    crate::db::field_rules::shadow_evaluate_pending(c, bank, "email", body, &confirmed)
}

/// Confirming the first review entry from a bank's unlisted subdomain trusts
/// that subdomain: its later mail books normally (owner decision D2, U-18).
/// A review-only sender that is not a bank subdomain stays review-only.
fn trust_bank_subdomain_on_confirm(
    c: &rusqlite::Connection,
    payload: &serde_json::Value,
) -> anyhow::Result<()> {
    if payload["review_only"] != serde_json::Value::Bool(true) {
        return Ok(());
    }
    let Some(domain) = payload["sender_email"]
        .as_str()
        .and_then(crate::ingestion::message_processor::MessageProcessor::address_domain)
    else {
        return Ok(());
    };
    if crate::ingestion::message_processor::get_sender_validator()
        .parent_of_subdomain(&domain)
        .is_some()
    {
        crate::db::sender_reputation::approve_domain(c, &domain)?;
    }
    Ok(())
}

#[tauri::command]
pub async fn reconciliation_clusters_unmerge(
    cluster_id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("cluster_id", &cluster_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let id = cluster_id.clone();
    let outcome = conn
        .interact(move |c| {
            let outcome = crate::reconciliation::cluster::unmerge_cluster(c, &id)?;
            if matches!(
                outcome,
                crate::reconciliation::cluster::UnmergeOutcome::Reopened { .. }
            ) {
                // Recorded in Settings > Recent activity (audit F19-3).
                let _ = crate::db::activity_log::append(
                    c,
                    "cluster",
                    "undone",
                    "Duplicate check undone: the transaction is back for a decision",
                    Some(&serde_json::json!({ "cluster_id": id })),
                );
            }
            Ok::<_, anyhow::Error>(outcome)
        })
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let crate::reconciliation::cluster::UnmergeOutcome::Reopened {
        deleted_transaction,
    } = outcome
    else {
        return Err(crate::error::AppError::Validation(
            "This cluster has nothing to undo.".to_string(),
        ));
    };
    // The queue, ledger and dashboard all change (audit F10-2: no event used
    // to fire, so the UI stayed stale after an Undo).
    let _ = crate::ipc::events::emit_event(
        &app_handle,
        crate::ipc::events::AppEvent::ReconciliationCluster,
        serde_json::json!({ "cluster_id": cluster_id }),
    );
    let _ = crate::ipc::events::emit_event(
        &app_handle,
        crate::ipc::events::AppEvent::TransactionDeleted,
        serde_json::json!({ "transaction_id": deleted_transaction }),
    );
    Ok("unmerged".to_string())
}

#[derive(serde::Deserialize)]
pub struct BulkResolution {
    pub cluster_id: String,
    pub action: String,
    pub observation_id: String,
    pub chosen_canonical_id: Option<String>,
}

#[tauri::command]
pub async fn auth_get_consent_history(
    pool: State<'_, deadpool_sqlite::Pool>,
    limit: u32,
    offset: u32,
) -> Result<Vec<crate::auth::consent::ConsentEventsRow>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::auth::consent::fetch_consent_history(c, limit, offset))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn record_consent_event(
    pool: State<'_, deadpool_sqlite::Pool>,
    consent_type: String,
    detail: String,
) -> Result<(), crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::auth::consent::insert_consent_event(c, &consent_type, &detail))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
        .map(|_id| ())
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SpendingLimitThresholds {
    pub warn_at_80: bool,
    pub warn_at_90: bool,
    pub warn_at_100: bool,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct CategoryBudget {
    pub name: String,
    pub budget: f64,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SpendingLimits {
    pub global_limit: f64,
    pub thresholds: SpendingLimitThresholds,
    pub categories: Vec<CategoryBudget>,
}

fn thresholds_to_array(t: &SpendingLimitThresholds) -> Vec<f64> {
    let mut arr = Vec::new();
    if t.warn_at_80 {
        arr.push(80.0);
    }
    if t.warn_at_90 {
        arr.push(90.0);
    }
    if t.warn_at_100 {
        arr.push(100.0);
    }
    arr
}

fn array_to_thresholds(arr: &[f64]) -> SpendingLimitThresholds {
    SpendingLimitThresholds {
        warn_at_80: arr.contains(&80.0),
        warn_at_90: arr.contains(&90.0),
        warn_at_100: arr.contains(&100.0),
    }
}

/// Whether a category is spending, and so can carry a budget. Money in
/// (Income and its children: Salary, Interest/Dividends) and moves between
/// your own accounts (Transfers) are not spending (gap F8: the budgets page
/// offered a monthly limit on Salary).
fn is_spending_category(id: &str, parent_id: Option<&str>) -> bool {
    const NOT_SPENDING: [&str; 2] = ["cat_income", "cat_transfers"];
    !NOT_SPENDING.contains(&id) && !parent_id.is_some_and(|p| NOT_SPENDING.contains(&p))
}

#[tauri::command]
pub async fn fetch_spending_limits(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<SpendingLimits, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| {
        let (global_limit, thresholds_json): (f64, Option<String>) = c
            .query_row(
                "SELECT COALESCE(spending_limit_monthly, 0), limit_thresholds FROM local_profile WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| e.to_string())?;

        let thresholds = thresholds_json
            .and_then(|j| serde_json::from_str::<Vec<f64>>(&j).ok())
            .map(|arr| array_to_thresholds(&arr))
            .unwrap_or(SpendingLimitThresholds {
                warn_at_80: true,
                warn_at_90: true,
                warn_at_100: true,
            });

        let category_rows = crate::db::categories::select_all(c).map_err(|e| e.to_string())?;
        let categories = category_rows
            .into_iter()
            .filter(|cat| is_spending_category(&cat.id, cat.parent_id.as_deref()))
            .map(|cat| CategoryBudget {
                name: cat.name,
                budget: cat.monthly_budget_minor.map(|m| m as f64 / 100.0).unwrap_or(0.0),
            })
            .collect();

        Ok(SpendingLimits {
            global_limit,
            thresholds,
            categories,
        })
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(crate::error::AppError::Db)
}

#[tauri::command]
pub async fn update_spending_limits(
    pool: State<'_, deadpool_sqlite::Pool>,
    limits: SpendingLimits,
) -> Result<String, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        let thresholds_json =
            serde_json::to_string(&thresholds_to_array(&limits.thresholds)).map_err(|e| e.to_string())?;
        c.execute(
            "UPDATE local_profile SET spending_limit_monthly = ?1, limit_thresholds = ?2 WHERE id = 1",
            rusqlite::params![limits.global_limit, thresholds_json],
        )
        .map_err(|e| e.to_string())?;

        for cat in &limits.categories {
            let minor = if cat.budget > 0.0 {
                Some((cat.budget * 100.0).round() as i64)
            } else {
                None
            };
            c.execute(
                "UPDATE categories SET monthly_budget_minor = ?1 WHERE name = ?2 AND is_deleted = 0",
                rusqlite::params![minor, cat.name],
            )
            .map_err(|e| e.to_string())?;
        }

        Ok::<_, String>(())
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(crate::error::AppError::Db)?;

    Ok("Spending limits updated".to_string())
}

#[derive(Serialize, Debug)]
pub struct ProfileResponse {
    pub primary_email: Option<String>,
    pub display_name: Option<String>,
    pub timezone: Option<String>,
    pub spending_limit_monthly: Option<f64>,
    pub limit_thresholds: Vec<f64>,
    pub recovery_phrase_enabled: bool,
}

#[derive(Deserialize)]
pub struct ProfileUpdatePayload {
    pub display_name: Option<String>,
    pub timezone: Option<String>,
    pub limit_thresholds: Option<Vec<f64>>,
}

#[tauri::command]
pub async fn settings_get_menu_bar_extra_enabled(
    app: tauri::AppHandle,
) -> Result<bool, crate::error::AppError> {
    let dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    Ok(crate::menu::status_item::read_menu_bar_extra_enabled(&dir))
}

#[tauri::command]
pub async fn settings_set_menu_bar_extra_enabled(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<(), crate::error::AppError> {
    let dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    crate::menu::status_item::write_menu_bar_extra_enabled(&dir, enabled)
        .map_err(|e| crate::error::AppError::Io(e.to_string()))?;
    crate::menu::status_item::apply_menu_bar_extra_runtime_state(&app, enabled);
    Ok(())
}

#[tauri::command]
pub async fn settings_get_launch_at_login(
    app: tauri::AppHandle,
) -> Result<bool, crate::error::AppError> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch()
        .is_enabled()
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))
}

#[tauri::command]
pub async fn settings_set_launch_at_login(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<(), crate::error::AppError> {
    let controller = crate::lifecycle::launch_agent::TauriAutoLaunchController::new(&app);
    crate::lifecycle::launch_agent::apply_launch_at_login(&controller, enabled)
        .map_err(crate::error::AppError::Unknown)
}

#[tauri::command]
pub async fn settings_get_background_sync_enabled(
    app: tauri::AppHandle,
) -> Result<bool, crate::error::AppError> {
    let dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    Ok(crate::lifecycle::launch_agent::read_background_sync_enabled(&dir))
}

#[tauri::command]
pub async fn settings_set_background_sync_enabled(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<(), crate::error::AppError> {
    let dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    crate::lifecycle::launch_agent::write_background_sync_enabled(&dir, enabled)
        .map_err(|e| crate::error::AppError::Io(e.to_string()))?;
    Ok(())
}

#[tauri::command]
pub async fn settings_get_low_battery_poll_threshold_percent(
    app: tauri::AppHandle,
) -> Result<f32, crate::error::AppError> {
    let dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    Ok(crate::lifecycle::launch_agent::read_low_battery_threshold_percent(&dir))
}

#[tauri::command]
pub async fn settings_set_low_battery_poll_threshold_percent(
    app: tauri::AppHandle,
    threshold_percent: f32,
) -> Result<(), crate::error::AppError> {
    let dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    crate::lifecycle::launch_agent::write_low_battery_threshold_percent(&dir, threshold_percent)
        .map_err(|e| crate::error::AppError::Io(e.to_string()))?;
    Ok(())
}

#[tauri::command]
/// The account-holder name(s) as banks print them (owner decision D1).
pub async fn settings_get_holder_names(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::local_profile::get_holder_names(c))
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
/// Saves the holder names: supporting evidence that a transfer is between
/// the user's own accounts (plan F4). Stored only in the local database.
pub async fn settings_set_holder_names(
    pool: State<'_, deadpool_sqlite::Pool>,
    names: String,
) -> Result<(), crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::db::local_profile::set_holder_names(c, &names))
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[derive(Serialize, Deserialize, Debug)]
pub struct OnboardingPreferences {
    pub timezone: String,
    pub spending_limit_monthly: f64,
    pub historical_scan_months: i64,
    pub llm_model: String,
    pub statement_preference: String,
    /// Optional account-holder name(s), comma-separated (D1).
    #[serde(default)]
    pub holder_names: Option<String>,
}

#[tauri::command]
pub async fn onboarding_save_preferences(
    pool: State<'_, deadpool_sqlite::Pool>,
    preferences: OnboardingPreferences,
) -> Result<String, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        // The onboarding-complete mark is set by the same write as the
        // preferences, so it can never claim a save that failed (review P4).
        let changed = c
            .execute(
                "UPDATE local_profile SET
                    timezone = ?1,
                    spending_limit_monthly = ?2,
                    historical_scan_months = ?3,
                    llm_model = ?4,
                    statement_preference = ?5,
                    onboarded_at = COALESCE(onboarded_at, datetime('now'))
                 WHERE id = 1",
                rusqlite::params![
                    preferences.timezone,
                    preferences.spending_limit_monthly,
                    preferences.historical_scan_months,
                    preferences.llm_model,
                    preferences.statement_preference,
                ],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("The local profile is missing".to_string());
        }
        if let Some(names) = preferences.holder_names.as_deref() {
            crate::db::local_profile::set_holder_names(c, names).map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(())
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(crate::error::AppError::Db)?;

    Ok("Onboarding preferences saved".to_string())
}

#[derive(Serialize, Debug)]
pub struct OnboardingStatus {
    /// Onboarding preferences were saved.
    pub onboarded: bool,
    /// The network-communication disclosure was acknowledged. Background
    /// network calls (licence revalidation, update checks) wait for it.
    pub network_consent: bool,
}

/// Where the user stands in onboarding, read from the database so that a
/// reset of the database also resets onboarding (review P4).
#[tauri::command]
pub async fn onboarding_status(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<OnboardingStatus, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| {
        let onboarded: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM local_profile WHERE id = 1 AND onboarded_at IS NOT NULL)",
            [],
            |r| r.get(0),
        )?;
        let network_consent = crate::auth::consent::has_active_consent(
            c,
            crate::notifications::NETWORK_DISCLOSURE_CONSENT_EVENT_TYPE,
        )?;
        Ok::<_, anyhow::Error>(OnboardingStatus {
            onboarded,
            network_consent,
        })
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn db_restore_backup(app: tauri::AppHandle) -> Result<String, crate::error::AppError> {
    let app_dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    let db_path = app_dir.join("finance.db");
    let backup_dir = app_dir.join("backups");

    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    let daily = backup_dir.join("finance.db.daily.bak");
    if daily.exists() {
        candidates.push(daily);
    }
    if let Ok(entries) = std::fs::read_dir(&backup_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("finance.db.bak."))
                .unwrap_or(false)
            {
                candidates.push(path);
            }
        }
    }

    let most_recent = candidates
        .into_iter()
        .max_by_key(|p| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        })
        .ok_or_else(|| {
            crate::error::AppError::Validation("No backup file found to restore from".to_string())
        })?;

    crate::db::backup::verify_backup_integrity(&most_recent).map_err(|e| {
        crate::error::AppError::Validation(format!(
            "Backup {:?} failed integrity verification, refusing to restore: {}",
            most_recent, e
        ))
    })?;

    for suffix in ["-wal", "-shm"] {
        let sidecar = std::path::PathBuf::from(format!("{}{}", db_path.display(), suffix));
        let _ = std::fs::remove_file(&sidecar);
    }

    crate::db::backup::atomic_replace(&most_recent, &db_path).map_err(|e| {
        crate::error::AppError::Io(format!("Failed to restore backup {:?}: {}", most_recent, e))
    })?;

    tracing::info!(
        "Restored finance.db from backup {:?} — restarting",
        most_recent
    );
    app.restart();
}

#[tauri::command]
pub async fn instruments_list(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<InstrumentRecord>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| do_fetch_instruments(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Db)
}

#[tauri::command]
pub async fn instruments_get(
    id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<InstrumentRecord, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        let list = do_fetch_instruments(c).map_err(crate::error::AppError::Db)?;
        list.into_iter()
            .find(|inst| inst.id == id)
            .ok_or_else(|| crate::error::AppError::Validation("instrument not found".to_string()))
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
}

#[tauri::command]
pub async fn get_debug_metrics(
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<DebugMetrics, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| do_get_debug_metrics(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(crate::error::AppError::Db)
}

const VALID_INSTRUMENT_TYPES: &[&str] = &[
    "credit_card",
    "debit_card",
    "bank_account",
    "UPI",
    "NEFT",
    "RTGS",
    "SWIFT",
    "upi_vpa",
    "wallet",
    "POS",
    "ATM",
    "cheque",
];

fn validate_instrument_type(instrument_type: &str) -> Result<(), crate::error::AppError> {
    if !VALID_INSTRUMENT_TYPES.contains(&instrument_type) {
        return Err(crate::error::AppError::Validation(format!(
            "instrument_type '{instrument_type}' is not a recognized instrument type"
        )));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
pub struct InstrumentCreatePayload {
    pub instrument_type: String,
    pub issuer_name: String,
    pub masked_identifier: String,
    pub full_identifier: Option<String>,
    pub billing_cycle_day: Option<u8>,
    pub bank_ifsc: Option<String>,
}

#[tauri::command]
pub async fn instruments_create(
    payload: InstrumentCreatePayload,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<InstrumentRecord, crate::error::AppError> {
    validate_instrument_type(&payload.instrument_type)?;
    crate::ipc::validation::validate_non_empty("issuer_name", &payload.issuer_name)?;
    crate::ipc::validation::validate_non_empty("masked_identifier", &payload.masked_identifier)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        let row = crate::db::instruments::InstrumentsRow {
            id: uuid::Uuid::new_v4().to_string(),
            r#type: payload.instrument_type.clone(),
            issuer_name: payload.issuer_name.clone(),
            masked_identifier: payload.masked_identifier.clone(),
            network: None,
            credit_limit: None,
            current_balance: None,
            statement_due_date: None,
            minimum_due: None,
            bank_ifsc: payload.bank_ifsc.clone(),
            account_type: None,
            upi_vpa: None,
            nickname: None,
            rewards_summary: None,
            status: "active".to_string(),
            created_at: None,
            updated_at: None,
            is_deleted: false,
            full_identifier: payload.full_identifier.clone(),
            billing_cycle_day: payload.billing_cycle_day,
        };

        crate::db::instruments::insert_instrument(c, &row).map_err(|e| {
            crate::error::map_insert_conflict(
                e,
                "An instrument with this type, issuer, and masked identifier already exists",
            )
        })?;

        Ok(InstrumentRecord::from_row(row, 0))
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
}

#[derive(serde::Deserialize)]
pub struct InstrumentUpdatePayload {
    pub id: String,
    pub full_identifier: Option<String>,
    pub billing_cycle_day: Option<u8>,
    pub bank_ifsc: Option<String>,
    pub nickname: Option<String>,
    pub credit_limit: Option<f64>,
    pub account_type: Option<String>,
    pub network: Option<String>,
    pub status: Option<String>,
    pub upi_vpa: Option<String>,
    pub rewards_summary: Option<String>,
    pub instrument_type: Option<String>,
    pub issuer_name: Option<String>,
    pub masked_identifier: Option<String>,
    pub current_balance: Option<f64>,
    pub statement_due_date: Option<String>,
    pub minimum_due: Option<f64>,
}

#[tauri::command]
pub async fn instruments_update(
    payload: InstrumentUpdatePayload,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &payload.id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        let mut row = crate::db::instruments::get_instrument(c, &payload.id)
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?
            .ok_or_else(|| {
                crate::error::AppError::Validation("instrument not found".to_string())
            })?;

        row.full_identifier = payload.full_identifier;
        row.billing_cycle_day = payload.billing_cycle_day;
        row.bank_ifsc = payload.bank_ifsc;
        if let Some(nick) = payload.nickname {
            row.nickname = if nick.trim().is_empty() {
                None
            } else {
                Some(nick)
            };
        }
        if let Some(limit) = payload.credit_limit {
            row.credit_limit = Some((limit * 100.0) as i64);
        }
        if let Some(acct) = payload.account_type {
            row.account_type = if acct.trim().is_empty() {
                None
            } else {
                Some(acct)
            };
        }
        if let Some(net) = payload.network {
            row.network = if net.trim().is_empty() {
                None
            } else {
                Some(net)
            };
        }
        if let Some(st) = payload.status {
            if !st.trim().is_empty() {
                row.status = st;
            }
        }
        if let Some(vpa) = payload.upi_vpa {
            row.upi_vpa = if vpa.trim().is_empty() {
                None
            } else {
                Some(vpa)
            };
        }
        if let Some(rew) = payload.rewards_summary {
            row.rewards_summary = if rew.trim().is_empty() {
                None
            } else {
                Some(rew)
            };
        }
        if let Some(itype) = payload.instrument_type {
            if !itype.trim().is_empty() {
                row.r#type = itype;
            }
        }
        if let Some(iname) = payload.issuer_name {
            if !iname.trim().is_empty() {
                row.issuer_name = iname;
            }
        }
        if let Some(mask) = payload.masked_identifier {
            if !mask.trim().is_empty() {
                row.masked_identifier = clean_masked_identifier(&mask);
            }
        }
        if let Some(bal) = payload.current_balance {
            row.current_balance = Some((bal * 100.0).round() as i64);
        }
        if let Some(min_due) = payload.minimum_due {
            row.minimum_due = Some((min_due * 100.0).round() as i64);
        }
        if let Some(date_str) = payload.statement_due_date {
            row.statement_due_date = if date_str.trim().is_empty() {
                None
            } else {
                chrono::NaiveDate::parse_from_str(date_str.trim(), "%Y-%m-%d").ok()
            };
        }

        crate::db::instruments::update_instrument(c, &row)
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        Ok("updated".to_string())
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
}

#[tauri::command]
pub async fn instruments_archive(
    id: String,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        c.execute(
            "UPDATE instruments SET is_deleted = 1, updated_at = CURRENT_TIMESTAMP WHERE id = ?",
            [&id],
        )
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        Ok("deleted".to_string())
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_resolve_unassigned_manually_creates_transaction_and_marks_resolved() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        app.manage(pool.clone());

        let instrument_id = uuid::Uuid::new_v4();
        let unassigned_id = uuid::Uuid::new_v4().to_string();
        let unassigned_id_clone = unassigned_id.clone();
        let conn = pool.get().await.unwrap();
        conn.interact(move |c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES (?1, 'credit_card', 'HDFC', '4021')",
                params![instrument_id.to_string()],
            )?;
            c.execute(
                "INSERT INTO transaction_observations (id, source_pipeline, source_record_id) \
                 VALUES ('obs_1', 'gmail_transaction', 'msg_1')",
                [],
            )?;
            c.execute(
                "INSERT INTO unassigned_transactions (id, observation_id, reason, status) \
                 VALUES (?1, 'obs_1', 'extraction_failed', 'open')",
                params![unassigned_id_clone],
            )
        })
        .await
        .unwrap()
        .unwrap();

        let payload = crate::commands::ManualTransactionPayload {
            amount_minor: 5000,
            currency: "INR".to_string(),
            direction: "debit".to_string(),
            event_time: "2026-06-10 12:00:00".to_string(),
            merchant_name: "Google Cloud".to_string(),
            instrument_id,
            reference_id: None,
        };

        resolve_unassigned_transaction_manually(
            unassigned_id.clone(),
            payload,
            &pool,
            app.handle(),
        )
        .await
        .unwrap();

        let conn = pool.get().await.unwrap();
        let status: String = conn
            .interact(move |c| {
                c.query_row(
                    "SELECT status FROM unassigned_transactions WHERE id = ?1",
                    params![unassigned_id],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, "resolved");

        let txn_count: i64 = conn
            .interact(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM transactions WHERE merchant_display_name = 'Google Cloud'",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(txn_count, 1);

        // Booked from the email's own observation, not a separate "manual"
        // one (audit F9-1): obs_1 is linked and no other observation exists.
        let (linked, obs_count, method): (Option<String>, i64, Option<String>) = conn
            .interact(|c| {
                c.query_row(
                    "SELECT o.canonical_transaction_id, \
                            (SELECT COUNT(*) FROM transaction_observations), o.source_pipeline \
                     FROM transaction_observations o WHERE o.id = 'obs_1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            linked.is_some(),
            "the email observation must be linked to the booked transaction"
        );
        assert_eq!(
            obs_count, 1,
            "no separate manual observation may be created"
        );
        assert_eq!(method.as_deref(), Some("gmail_transaction"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// The typed merchant never overwrites the email's text unless the email
    /// contains it verbatim (FRS 413), and a same-day date keeps the email's
    /// own time instead of midnight (audit F9-1, F9-6).
    #[test]
    fn test_complete_review_entry_keeps_source_span_and_time() {
        let conn = crate::db::test_helpers::setup_test_db();
        let instrument_id = uuid::Uuid::new_v4();
        conn.execute(
            "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
             VALUES (?1, 'credit_card', 'HDFC', '4021')",
            params![instrument_id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transaction_observations \
             (id, source_pipeline, source_record_id, merchant_raw, event_time, event_time_confidence, raw_payload_json) \
             VALUES ('obs_r', 'gmail_transaction', 'msg_r', 'SWIGGY BANGALORE', '2026-11-03 14:05:00', 'high', ?1)",
            params![serde_json::json!({ "body": "Rs.420 spent at SWIGGY BANGALORE on 03-11-26" }).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unassigned_transactions (id, observation_id, reason, status) \
             VALUES ('ua_r', 'obs_r', 'gate3_failed:missing_instrument', 'open')",
            [],
        )
        .unwrap();

        let payload = crate::commands::ManualTransactionPayload {
            amount_minor: 42000,
            currency: "INR".to_string(),
            direction: "debit".to_string(),
            event_time: "2026-11-03 00:00:00".to_string(),
            merchant_name: "Swiggy".to_string(),
            instrument_id,
            reference_id: None,
        };
        let (_, obs_id) = complete_review_entry(&conn, "ua_r", &payload)
            .unwrap()
            .expect("an open entry must complete");
        assert_eq!(obs_id, "obs_r");

        let (raw, label, time, conf): (Option<String>, Option<String>, String, Option<String>) =
            conn.query_row(
                "SELECT merchant_raw, merchant_normalized, event_time, event_time_confidence \
                 FROM transaction_observations WHERE id = 'obs_r'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            raw.as_deref(),
            Some("SWIGGY BANGALORE"),
            "the email span must survive"
        );
        assert_eq!(
            label.as_deref(),
            Some("Swiggy"),
            "the typed name becomes the display label"
        );
        assert!(
            time.contains("14:05"),
            "same-day date keeps the email's time, got {time}"
        );
        assert_eq!(conf.as_deref(), Some("high"));

        // Settled: a second save finds nothing open.
        assert!(complete_review_entry(&conn, "ua_r", &payload)
            .unwrap()
            .is_none());
    }

    /// A changed date with a typed time is stored as entered, high confidence
    /// (audit F9-6: the form used to force midnight).
    #[test]
    fn test_complete_review_entry_stores_an_entered_time() {
        let conn = crate::db::test_helpers::setup_test_db();
        let instrument_id = uuid::Uuid::new_v4();
        conn.execute(
            "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
             VALUES (?1, 'credit_card', 'HDFC', '4021')",
            params![instrument_id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, event_time, event_time_confidence) \
             VALUES ('obs_t', 'gmail_transaction', 'msg_t', '2026-11-03 00:00:00', 'low')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unassigned_transactions (id, observation_id, reason, status) \
             VALUES ('ua_t', 'obs_t', 'extraction_failed', 'open')",
            [],
        )
        .unwrap();
        let payload = crate::commands::ManualTransactionPayload {
            amount_minor: 1000,
            currency: "INR".to_string(),
            direction: "debit".to_string(),
            event_time: "2026-11-04 18:45:00".to_string(),
            merchant_name: "Cafe".to_string(),
            instrument_id,
            reference_id: None,
        };
        complete_review_entry(&conn, "ua_t", &payload)
            .unwrap()
            .unwrap();
        let (time, conf): (String, Option<String>) = conn
            .query_row(
                "SELECT event_time, event_time_confidence FROM transaction_observations WHERE id = 'obs_t'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            time.starts_with("2026-11-04") && time.contains("18:45"),
            "{time}"
        );
        assert_eq!(conf.as_deref(), Some("high"));
    }

    /// An entry still held for the local AI can be finished by hand (owner
    /// decision Q-2); it is settled in the same transaction.
    #[test]
    fn test_complete_review_entry_allows_an_entry_held_for_the_ai() {
        let conn = crate::db::test_helpers::setup_test_db();
        let instrument_id = uuid::Uuid::new_v4();
        conn.execute(
            "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
             VALUES (?1, 'bank_account', 'HDFC', '4691')",
            params![instrument_id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id) \
             VALUES ('obs_h', 'gmail_transaction', 'msg_h')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unassigned_transactions (id, observation_id, reason, status) \
             VALUES ('ua_h', 'obs_h', 'pending_llm_enrichment', 'open')",
            [],
        )
        .unwrap();
        crate::db::layer6_jobs::insert(
            &conn,
            &crate::db::layer6_jobs::PendingLayer6Job {
                id: "ua_h".to_string(),
                observation_id: "obs_h".to_string(),
                bank_name: "HDFC Bank".to_string(),
                body_text: "Rs.135.00 debited".to_string(),
                internal_date_seconds: None,
            },
        )
        .unwrap();

        let payload = crate::commands::ManualTransactionPayload {
            amount_minor: 13500,
            currency: "INR".to_string(),
            direction: "debit".to_string(),
            event_time: "2026-11-05 00:00:00".to_string(),
            merchant_name: "Chai Point".to_string(),
            instrument_id,
            reference_id: None,
        };
        assert!(complete_review_entry(&conn, "ua_h", &payload)
            .unwrap()
            .is_some());
        assert!(!crate::db::unassigned_transactions::is_open(&conn, "ua_h").unwrap());
    }

    /// The export carries the direction and neutralises formula-like text.
    #[test]
    fn test_transactions_to_csv_has_direction_and_guards_formulas() {
        let rec = |merchant: &str, direction: &str| TransactionRecord {
            id: "t".to_string(),
            date: "2026-11-01".to_string(),
            merchant: merchant.to_string(),
            amount: 620.0,
            direction: Some(direction.to_string()),
            category: "Shopping".to_string(),
            status: "CLEARED".to_string(),
            source_mix: Some("email_only".to_string()),
            instrument_id: None,
            channel: None,
            currency: None,
            counterparty_kind: None,
        };
        let csv = transactions_to_csv(&[
            rec("Flipkart, Bangalore", "debit"),
            rec("=HYPERLINK(\"x\")", "credit"),
        ]);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(
            lines[0],
            "\"Date\",\"Merchant\",\"Direction\",\"Amount\",\"Category\",\"Status\",\"Source\""
        );
        assert_eq!(lines[1], "\"2026-11-01\",\"Flipkart, Bangalore\",\"debit\",\"620.00\",\"Shopping\",\"CLEARED\",\"email_only\"");
        assert!(
            lines[2].contains("\"'=HYPERLINK(\"\"x\"\")\""),
            "{}",
            lines[2]
        );
        assert!(lines[2].contains("\"credit\""));
    }

    #[tokio::test]
    async fn test_portable_backup_export_restore_round_trips() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("finance.db"))
            .await
            .unwrap();
        let count_marker = |pool: deadpool_sqlite::Pool| async move {
            pool.get()
                .await
                .unwrap()
                .interact(|c| {
                    c.query_row(
                        "SELECT COUNT(*) FROM consent_events WHERE disclosure_text = 'roundtrip-marker'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                })
                .await
                .unwrap()
                .unwrap()
        };
        pool.get()
            .await
            .unwrap()
            .interact(|c| crate::auth::consent::insert_consent_event(c, "test", "roundtrip-marker"))
            .await
            .unwrap()
            .unwrap();

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        app.manage(pool.clone());

        let export_path = temp_dir.join("backup.dinero").to_string_lossy().to_string();
        assert!(settings_export_backup(
            export_path.clone(),
            "short".to_string(),
            app.state::<deadpool_sqlite::Pool>(),
        )
        .await
        .is_err());
        settings_export_backup(
            export_path.clone(),
            "correct horse battery staple".to_string(),
            app.state::<deadpool_sqlite::Pool>(),
        )
        .await
        .unwrap();

        // The file is password-keyed, not device-keyed.
        assert!(
            crate::db::backup::verify_backup_integrity(std::path::Path::new(&export_path)).is_err()
        );

        // A wrong password fails before the live database is touched.
        assert!(
            stage_restore_and_swap(&temp_dir, &export_path, "wrong password!", &pool)
                .await
                .is_err()
        );
        assert!(!pool.is_closed());

        // Remove the marker, then restore it from the backup.
        pool.get()
            .await
            .unwrap()
            .interact(|c| {
                c.execute_batch(
                    "DELETE FROM consent_events WHERE disclosure_text = 'roundtrip-marker';",
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(count_marker(pool.clone()).await, 0);
        stage_restore_and_swap(
            &temp_dir,
            &export_path,
            "correct horse battery staple",
            &pool,
        )
        .await
        .unwrap();
        assert!(pool.is_closed());

        let safety_count = std::fs::read_dir(temp_dir.join("backups"))
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("finance.db.bak.")
            })
            .count();
        assert_eq!(safety_count, 1, "a pre-restore safety backup must exist");

        // The swapped-in database opens with the device key and has the data.
        let reopened = crate::db::init_db(temp_dir.join("finance.db"))
            .await
            .unwrap();
        assert_eq!(count_marker(reopened).await, 1);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn budgets_leave_out_income_and_transfers() {
        assert!(is_spending_category("cat_food", None));
        assert!(is_spending_category("cat_food_coffee", Some("cat_food")));
        assert!(!is_spending_category("cat_income", None));
        assert!(!is_spending_category(
            "cat_income_salary",
            Some("cat_income")
        ));
        assert!(!is_spending_category("cat_transfers", None));
    }

    #[tokio::test]
    async fn test_spending_limits_round_trip_persists_categories() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        app.manage(pool.clone());

        let limits = SpendingLimits {
            global_limit: 60000.0,
            thresholds: SpendingLimitThresholds {
                warn_at_80: true,
                warn_at_90: false,
                warn_at_100: true,
            },
            categories: vec![CategoryBudget {
                name: "Transportation".to_string(),
                budget: 2500.0,
            }],
        };
        update_spending_limits(app.state::<deadpool_sqlite::Pool>(), limits)
            .await
            .unwrap();

        let fetched = fetch_spending_limits(app.state::<deadpool_sqlite::Pool>())
            .await
            .unwrap();
        assert_eq!(fetched.global_limit, 60000.0);
        assert!(fetched.thresholds.warn_at_80);
        assert!(!fetched.thresholds.warn_at_90);
        assert!(fetched.thresholds.warn_at_100);

        let transport = fetched
            .categories
            .iter()
            .find(|c| c.name == "Transportation")
            .expect("Transportation must be present among all seeded system categories");
        assert_eq!(transport.budget, 2500.0);

        let food = fetched
            .categories
            .iter()
            .find(|c| c.name == "Food & Dining")
            .expect("Food & Dining must be present among all seeded system categories");
        assert_eq!(food.budget, 0.0);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_instruments_create_validates_type_enum() {
        assert!(validate_instrument_type("credit_card").is_ok());
        assert!(validate_instrument_type("upi_vpa").is_ok());
        assert!(validate_instrument_type("not_a_real_type").is_err());
        assert!(validate_instrument_type("").is_err());
        assert!(
            validate_instrument_type("CREDIT_CARD").is_err(),
            "must be case-sensitive, matching Document 18 §4.2's exact CHECK values"
        );
    }

    /// The list returns stored money in rupees, keeps a reported balance apart
    /// from the imported-transaction net, and carries every editable field.
    #[tokio::test]
    async fn instruments_list_reports_real_balance_limit_and_all_fields() {
        let dir = std::env::temp_dir().join(format!("dinero_inst_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::init_db(dir.join("t.db")).await.unwrap();
        let conn = pool.get().await.unwrap();
        let list = conn
            .interact(|c| {
                c.execute_batch(
                    "INSERT INTO instruments (id, type, issuer_name, masked_identifier, status, credit_limit, nickname, network, minimum_due, is_deleted) \
                     VALUES ('card', 'credit_card', 'HDFC', '0364', 'active', 10000000, 'Daily card', 'RuPay', 150000, 0); \
                     INSERT INTO instruments (id, type, issuer_name, masked_identifier, status, is_deleted) \
                     VALUES ('bank', 'bank_account', 'Slice', '6969', 'active', 0); \
                     INSERT INTO transactions (id, instrument_id, direction, amount_minor, currency, is_deleted) \
                     VALUES ('t1', 'card', 'debit', 50000, 'INR', 0), ('t2', 'card', 'credit', 80000, 'INR', 0), \
                            ('t3', 'bank', 'credit', 9877527, 'INR', 0);",
                )
                .unwrap();
                do_fetch_instruments(c).unwrap()
            })
            .await
            .unwrap();
        let card = list.iter().find(|i| i.id == "card").unwrap();
        assert_eq!(
            card.credit_limit,
            Some(100_000.0),
            "paise read back as rupees"
        );
        assert_eq!(card.current_balance, None, "no balance was ever reported");
        assert_eq!(card.activity_net, -300.0, "a net refund is not spending");
        assert_eq!(card.nickname.as_deref(), Some("Daily card"));
        assert_eq!(card.network.as_deref(), Some("RuPay"));
        assert_eq!(card.minimum_due, Some(150_000));
        let bank = list.iter().find(|i| i.id == "bank").unwrap();
        assert_eq!(bank.current_balance, None, "inflows are not a balance");
        assert_eq!(bank.activity_net, 98_775.27);
    }

    fn setup_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE instruments (
                id TEXT PRIMARY KEY, 
                type TEXT, 
                issuer_name TEXT, 
                masked_identifier TEXT, 
                status TEXT, 
                current_balance INTEGER,
                credit_limit INTEGER,
                full_identifier TEXT,
                billing_cycle_day INTEGER,
                statement_due_date TEXT,
                bank_ifsc TEXT,
                network TEXT,
                minimum_due INTEGER,
                account_type TEXT,
                upi_vpa TEXT,
                nickname TEXT,
                rewards_summary TEXT,
                created_at DATETIME,
                updated_at DATETIME,
                is_deleted INTEGER DEFAULT 0
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE transactions (
                id TEXT PRIMARY KEY,
                instrument_id TEXT,
                channel TEXT,
                counterparty_kind TEXT,
                direction TEXT,
                authorization_time TEXT,
                best_event_time TEXT,
                merchant_display_name TEXT,
                amount REAL,
                amount_minor INTEGER,
                currency TEXT,
                reference_id TEXT,
                category_id TEXT,
                status TEXT,
                source_mix TEXT,
                is_deleted INTEGER DEFAULT 0
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE statements (id TEXT PRIMARY KEY, source_message_id TEXT, parse_status TEXT, created_at DATETIME DEFAULT CURRENT_TIMESTAMP, instrument_id TEXT)",
            [],
        ).unwrap();
        conn.execute(
            "CREATE TABLE unprocessed_statements (id TEXT PRIMARY KEY, resolved_statement_id TEXT, pdf_retained_until DATETIME)",
            [],
        ).unwrap();
        conn.execute(
            "CREATE TABLE reconciliation_clusters (id TEXT PRIMARY KEY, cluster_status TEXT, reason TEXT, created_at DATETIME DEFAULT CURRENT_TIMESTAMP)",
            [],
        ).unwrap();
        conn.execute(
            "CREATE TABLE reconciliation_cluster_members (id TEXT PRIMARY KEY, cluster_id TEXT, canonical_transaction_id TEXT, observation_id TEXT, member_role TEXT, match_score REAL)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE transaction_observations (id TEXT PRIMARY KEY, amount_minor INTEGER, currency TEXT, source_pipeline TEXT, merchant_raw TEXT, amount REAL, direction TEXT, event_time TEXT, instrument_id TEXT, reference_id TEXT, raw_payload_json TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE unassigned_transactions (id TEXT PRIMARY KEY, observation_id TEXT, reason TEXT, status TEXT, created_at TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE layer6_pending_jobs (id TEXT PRIMARY KEY, dead_at TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE local_profile (id INTEGER PRIMARY KEY, spending_limit_monthly REAL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_profile (id, spending_limit_monthly) VALUES (1, 60000.0)",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn test_fetch_cluster_members_includes_instrument_reference_score_and_source() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO instruments (id, issuer_name, masked_identifier) VALUES ('inst_1', 'HDFC', '4021')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, merchant_display_name, amount, amount_minor, direction, reference_id, is_deleted) \
             VALUES ('txn_1', 'inst_1', 'Amazon', 100.0, 10000, 'debit', 'REF123', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transaction_observations (id, instrument_id, merchant_raw, amount_minor, direction, event_time, raw_payload_json) \
             VALUES ('obs_1', 'inst_1', 'AMAZON', 10000, 'debit', '2026-06-10 12:00:00', '{\"body\":\"You spent Rs 100 at Amazon\"}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason) VALUES ('c1', 'open', 'mid_range_score')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, observation_id, member_role) \
             VALUES ('m_incoming', 'c1', 'obs_1', 'incoming')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role, match_score) \
             VALUES ('m_cand', 'c1', 'txn_1', 'candidate_a', 0.71)",
            [],
        )
        .unwrap();

        let members = fetch_cluster_members(&conn, "c1").unwrap();
        let candidate = members
            .iter()
            .find(|m| m.member_role == "candidate_a")
            .unwrap();
        assert_eq!(candidate.instrument_issuer_name, Some("HDFC".to_string()));
        assert_eq!(
            candidate.instrument_masked_identifier,
            Some("4021".to_string())
        );
        assert_eq!(candidate.reference_id, Some("REF123".to_string()));
        assert_eq!(candidate.match_score, Some(0.71));
        assert_eq!(candidate.source_raw_payload_json, None);

        let incoming = members
            .iter()
            .find(|m| m.member_role == "incoming")
            .unwrap();
        assert_eq!(incoming.match_score, None);
        assert!(incoming.source_raw_payload_json.is_some());
    }

    #[test]
    fn test_list_pending_clusters_returns_only_ambiguous() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason) VALUES ('c_open', 'open', 'multiple_high_score_candidates')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason) VALUES ('c_deferred', 'deferred', 'mid_range_score')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason) VALUES ('c_resolved', 'resolved', 'multiple_high_score_candidates')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason) VALUES ('c_rejected', 'rejected', 'mid_range_score')",
            [],
        )
        .unwrap();

        let clusters = do_fetch_unresolved_clusters(&conn).unwrap();
        let ids: Vec<&str> = clusters.iter().map(|c| c.id.as_str()).collect();

        assert!(ids.contains(&"c_open"));
        assert!(ids.contains(&"c_deferred"));
        assert!(!ids.contains(&"c_resolved"));
        assert!(!ids.contains(&"c_rejected"));
        assert_eq!(clusters.len(), 2);
    }

    #[test]
    fn test_cluster_record_includes_created_at() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason, created_at) VALUES ('c_aged', 'open', 'mid_range_score', '2026-01-01 00:00:00')",
            [],
        )
        .unwrap();

        let clusters = do_fetch_unresolved_clusters(&conn).unwrap();
        let aged = clusters.iter().find(|c| c.id == "c_aged").unwrap();
        assert_eq!(aged.created_at.as_deref(), Some("2026-01-01 00:00:00"));
    }

    #[test]
    fn test_cluster_explanation_uses_real_scores_not_reason_string() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason) VALUES ('c1', 'open', 'mid_range_score')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, observation_id, member_role) \
             VALUES ('m0', 'c1', NULL, 'incoming')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role, match_score) \
             VALUES ('m1', 'c1', 'txn_a', 'candidate_a', 0.71)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role, match_score) \
             VALUES ('m2', 'c1', 'txn_b', 'candidate_b', 0.66)",
            [],
        )
        .unwrap();

        let detail = do_fetch_cluster_detail(&conn, "c1").unwrap().unwrap();
        assert!(!detail.explanation.contains("mid_range_score"));
        assert!(detail.explanation.contains("71"));
        assert!(detail.explanation.contains("66"));
    }

    #[test]
    fn test_cluster_members_carry_minor_units_and_currency() {
        // Audit F10-6: amounts cross IPC as integer minor units plus currency.
        let conn = setup_db();
        conn.execute(
            "INSERT INTO transactions (id, amount, amount_minor, currency, direction) \
             VALUES ('txn_usd', 12.34, 1234, 'USD', 'debit')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, amount, direction) VALUES ('txn_legacy', 99.5, 'debit')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason) VALUES ('c1', 'open', 'mid_range_score')",
            [],
        )
        .unwrap();
        for (id, tx) in [("m1", "txn_usd"), ("m2", "txn_legacy")] {
            conn.execute(
                "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role) \
                 VALUES (?1, 'c1', ?2, 'candidate_a')",
                params![id, tx],
            )
            .unwrap();
        }

        let detail = do_fetch_cluster_detail(&conn, "c1").unwrap().unwrap();
        let usd = detail.members.iter().find(|m| m.id == "m1").unwrap();
        assert_eq!(usd.amount_minor, 1234);
        assert_eq!(usd.currency.as_deref(), Some("USD"));
        // A row with only the old float amount is still converted exactly.
        let legacy = detail.members.iter().find(|m| m.id == "m2").unwrap();
        assert_eq!(legacy.amount_minor, 9950);
    }

    #[test]
    fn test_list_excludes_soft_deleted() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO transactions (id, is_deleted) VALUES ('tx_visible', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, is_deleted) VALUES ('tx_deleted', 1)",
            [],
        )
        .unwrap();

        let results =
            do_fetch_transactions(&conn, &TransactionListFilters::default(), 50, 0).unwrap();
        let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"tx_visible"));
        assert!(!ids.contains(&"tx_deleted"));
    }

    /// D12: the "Paid to" chip filters the list and search by kind group.
    #[test]
    fn paid_to_filter_groups_counterparty_kinds() {
        let conn = setup_db();
        for (id, kind) in [
            ("tx_m", Some("merchant")),
            ("tx_p", Some("person")),
            ("tx_b", Some("bank")),
            ("tx_g", Some("government")),
            ("tx_u", Some("unknown")),
            ("tx_null", None),
        ] {
            conn.execute(
                "INSERT INTO transactions (id, merchant_display_name, counterparty_kind, is_deleted) VALUES (?1, 'Shop', ?2, 0)",
                rusqlite::params![id, kind],
            )
            .unwrap();
        }
        let ids = |group: &str| {
            let filters = TransactionListFilters {
                counterparty_kind: Some(group.to_string()),
                ..Default::default()
            };
            let mut v: Vec<String> = do_fetch_transactions(&conn, &filters, 50, 0)
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect();
            v.sort();
            v
        };
        assert_eq!(ids("merchant"), vec!["tx_m"]);
        assert_eq!(ids("bank_tax"), vec!["tx_b", "tx_g"]);
        assert_eq!(ids("unknown"), vec!["tx_null", "tx_u"]);
        assert_eq!(counterparty_kind_clause("nonsense", "c"), None);
    }

    #[test]
    fn test_list_filters_combine_with_and_logic() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, direction, category_id, is_deleted) VALUES ('tx_match_both', 'inst_1', 'debit', 'cat_food', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, direction, category_id, is_deleted) VALUES ('tx_match_instrument_only', 'inst_1', 'credit', 'cat_food', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, direction, category_id, is_deleted) VALUES ('tx_match_neither', 'inst_2', 'credit', 'cat_shopping', 0)",
            [],
        )
        .unwrap();

        let filters = TransactionListFilters {
            instrument_id: Some("inst_1".to_string()),
            direction: Some("debit".to_string()),
            ..Default::default()
        };
        let results = do_fetch_transactions(&conn, &filters, 50, 0).unwrap();
        let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();

        assert_eq!(
            ids,
            vec!["tx_match_both"],
            "only the row matching BOTH filters (AND) must be returned"
        );
    }

    #[test]
    fn test_dashboard_summary_excludes_ambiguous_clusters() {
        let conn = setup_db();
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_normal', 'debit', ?1, 1000, 0)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_ambiguous', 'debit', ?1, 5000, 0)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status) VALUES ('cl_1', 'open')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id) VALUES ('m_1', 'cl_1', 'tx_ambiguous')",
            [],
        )
        .unwrap();

        let summary = do_fetch_dashboard_summary(&conn).unwrap();
        assert_eq!(
            summary.month_to_date_spend, 10.0,
            "the ambiguous candidate's amount must not be counted"
        );
    }

    #[test]
    fn test_pending_review_count_excluded_from_totals() {
        let conn = setup_db();
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_normal', 'debit', ?1, 1000, 0)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_ambiguous', 'debit', ?1, 5000, 0)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status) VALUES ('cl_1', 'open')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id) VALUES ('m_1', 'cl_1', 'tx_ambiguous')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transaction_observations (id, amount_minor) VALUES ('obs_orphan', 2500)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unassigned_transactions (id, observation_id, status) VALUES ('u_1', 'obs_orphan', 'open')",
            [],
        )
        .unwrap();

        let summary = do_fetch_dashboard_summary(&conn).unwrap();
        let pending = compute_unassigned_amount_pending_review(&conn).unwrap();

        // Only the Review Inbox entry: the cluster has its own count (F14-2).
        assert_eq!(pending.count, 1);
        assert_eq!(pending.debit_minor + pending.credit_minor, 2500);
        assert_eq!(summary.month_to_date_spend, 10.0);
        // The dock badge stands for both: one cluster plus one entry.
        assert_eq!(count_needs_attention(&conn).unwrap(), 2);
    }

    #[test]
    fn test_dashboard_summary_excludes_soft_deleted() {
        let conn = setup_db();
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_live', 'debit', ?1, 1000, 0)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_deleted', 'debit', ?1, 9000, 1)",
            params![now],
        )
        .unwrap();

        let summary = do_fetch_dashboard_summary(&conn).unwrap();
        assert_eq!(
            summary.month_to_date_spend, 10.0,
            "the soft-deleted row's amount must not be counted"
        );
    }

    #[test]
    fn test_spend_aggregation_uses_amount_minor_not_float() {
        let conn = setup_db();
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount, amount_minor, is_deleted) VALUES ('tx_1', 'debit', ?1, 999999.99, 1053, 0)",
            params![now],
        )
        .unwrap();

        let summary = do_fetch_dashboard_summary(&conn).unwrap();
        assert_eq!(
            summary.month_to_date_spend, 10.53,
            "must read amount_minor (1053 paise), never the divergent float amount column"
        );
    }

    #[test]
    fn test_unassigned_and_ambiguous_are_separate_queues() {
        let conn = setup_db();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status, reason) VALUES ('cl_ambiguous', 'open', 'multiple_high_score_candidates')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unassigned_transactions (id, observation_id, reason, status) VALUES ('u_unresolved', 'obs_1', 'issuer_name_not_found', 'open')",
            [],
        )
        .unwrap();

        let clusters = do_fetch_unresolved_clusters(&conn).unwrap();
        let unassigned = crate::db::unassigned_transactions::select_open(&conn).unwrap();

        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].id, "cl_ambiguous");
        assert_eq!(unassigned.len(), 1);
        assert_eq!(unassigned[0].id, "u_unresolved");
        assert!(clusters.iter().all(|c| c.id != "u_unresolved"));
    }

    #[test]
    fn test_seed_and_fetch() {
        let conn = setup_db();

        let insert_tx = "
            INSERT INTO transactions (id, instrument_id, authorization_time, merchant_display_name, amount, category_id, status)
            VALUES 
            ('tx_1', 'inst_1', '2026-06-10T14:32:00Z', 'Amazon Pay India', -1499.00, 'SHOPPING', 'POSTED'),
            ('tx_2', 'inst_1', '2026-06-09T20:15:00Z', 'Swiggy', -450.00, 'FOOD', 'POSTED'),
            ('tx_3', 'inst_1', '2026-06-08T09:00:00Z', 'Uber', -250.00, 'TRANSPORT', 'POSTED')
        ";
        conn.execute_batch(insert_tx).unwrap();

        conn.execute(
            "INSERT INTO statements (id, source_message_id, parse_status) VALUES ('stmt_1', 'HDFC_May_2026.pdf', 'PROCESSED')",
            [],
        ).unwrap();

        conn.execute(
            "INSERT INTO reconciliation_clusters (id, reason, cluster_status) VALUES ('c1', 'Ambiguous match', 'open')",
            [],
        ).unwrap();

        conn.execute(
            "INSERT INTO instruments (id, type, issuer_name, masked_identifier, status) VALUES ('inst_1', 'credit_card', 'HDFC Bank', '4021', 'active')",
            [],
        )
        .unwrap();

        let summary = do_fetch_dashboard_summary(&conn).unwrap();
        assert_eq!(summary.month_to_date_spend, 0.0);
        assert_eq!(summary.income, 0.0);
        assert_eq!(summary.limit, 60000.0);
        assert_eq!(summary.upcoming_bills_count, 0);

        let txs = do_fetch_transactions(&conn, &TransactionListFilters::default(), 50, 0).unwrap();
        assert_eq!(txs.len(), 3);
        assert_eq!(txs[0].id, "tx_1");
        assert_eq!(txs[0].amount, -1499.0);

        let stmts = do_fetch_statement_history(&conn, 50, 0).unwrap();
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].file_name, "HDFC_May_2026.pdf");

        let clusters = do_fetch_unresolved_clusters(&conn).unwrap();
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].reason, "Ambiguous match");

        let instruments = do_fetch_instruments(&conn).unwrap();
        assert_eq!(instruments.len(), 1);
        assert_eq!(instruments[0].issuer_name, "HDFC Bank");

        let metrics = do_get_debug_metrics(&conn).unwrap();
        assert_eq!(metrics.total_transactions, 3);
        assert_eq!(metrics.total_statements, 1);
        assert_eq!(metrics.unresolved_clusters, 1);
        assert_eq!(metrics.llm_fallback_rate, 0.0);
        assert_eq!(metrics.queue_depth, 0);
    }

    #[test]
    fn test_search_uses_fts5() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, merchant_display_name, is_deleted) \
             VALUES ('tx_amazon', 'inst_1', 1000, 'INR', 'debit', 'Amazon Pay India', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, merchant_display_name, is_deleted) \
             VALUES ('tx_uber', 'inst_1', 2000, 'INR', 'debit', 'Uber Trip', 0)",
            [],
        )
        .unwrap();

        let results = do_transactions_search(&conn, "amazon", None, 50).unwrap();
        let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();

        assert!(ids.contains(&"tx_amazon"));
        assert!(
            !ids.contains(&"tx_uber"),
            "FTS5 match must be specific to the query term, not a substring hit on unrelated rows"
        );
    }

    #[test]
    fn test_statements_list_paginated() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        for i in 0..5 {
            conn.execute(
                "INSERT INTO statements (id, instrument_id, statement_type, source_type, billing_period_start, billing_period_end, parse_status, is_duplicate, created_at) \
                 VALUES (?1, NULL, 'credit_card_statement', 'manual_upload', '2026-01-01', '2026-01-31', 'parsed', 0, ?2)",
                rusqlite::params![format!("stmt_{i}"), format!("2026-01-0{}", i + 1)],
            )
            .unwrap();
        }

        let page1 = do_fetch_statement_history(&conn, 2, 0).unwrap();
        let page2 = do_fetch_statement_history(&conn, 2, 2).unwrap();
        let total = count_statements(&conn).unwrap();

        assert_eq!(page1.len(), 2, "page size must be respected");
        assert_eq!(page2.len(), 2);
        assert_eq!(
            total, 5,
            "total count must reflect all rows, independent of the page size"
        );
        assert_ne!(
            page1[0].id, page2[0].id,
            "different pages must return different rows"
        );
    }

    #[test]
    fn test_statement_history_joins_instrument_and_pdf_availability() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        conn.execute(
            "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
             VALUES ('inst_hist', 'credit_card', 'HDFC', '3825')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO statements (id, instrument_id, statement_type, billing_period_start, billing_period_end, source_message_id, parse_status) \
             VALUES ('stmt_hist_available', 'inst_hist', 'credit_card_statement', '2026-06-01', '2026-06-30', 'msg_1', 'parsed')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unprocessed_statements (id, statement_source_json, failure_type, failure_reason, status, resolved_statement_id, pdf_retained_until) \
             VALUES ('unproc_1', '{}', 'password', 'test', 'resolved', 'stmt_hist_available', datetime('now', '+30 days'))",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO statements (id, instrument_id, statement_type, billing_period_start, billing_period_end, source_message_id, parse_status) \
             VALUES ('stmt_hist_expired', 'inst_hist', 'credit_card_statement', '2026-05-01', '2026-05-31', 'msg_2', 'parsed')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unprocessed_statements (id, statement_source_json, failure_type, failure_reason, status, resolved_statement_id, pdf_retained_until) \
             VALUES ('unproc_2', '{}', 'password', 'test', 'resolved', 'stmt_hist_expired', datetime('now', '-1 days'))",
            [],
        )
        .unwrap();

        let records = do_fetch_statement_history(&conn, 10, 0).unwrap();

        let available = records
            .iter()
            .find(|r| r.id == "stmt_hist_available")
            .unwrap();
        assert_eq!(available.issuer_name.as_deref(), Some("HDFC"));
        assert_eq!(available.masked_identifier.as_deref(), Some("3825"));
        assert_eq!(available.instrument_type.as_deref(), Some("credit_card"));
        assert!(available.pdf_available);

        let expired = records
            .iter()
            .find(|r| r.id == "stmt_hist_expired")
            .unwrap();
        assert!(!expired.pdf_available);
    }

    #[tokio::test]
    async fn test_get_pdf_returns_not_found_for_unretained_statement() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        let result = get_pdf_bytes_for_statement(&temp_dir, "nonexistent_stmt", &pool).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_delete_pdf_is_idempotent() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        delete_pdf_for_statement(&temp_dir, "nonexistent_stmt", &pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_stage_parse_pipeline_persists_pdf_before_parsing() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();

        let stmt_id = "stmt_clean_upload".to_string();
        let bytes = b"not a real pdf -- parsing must fail, independent of this test".to_vec();

        let result = crate::commands::stage_parse_pipeline(
            &bytes,
            "statement.pdf",
            "hash_clean",
            &pool,
            app.handle(),
            None,
            None,
            "manual_upload",
            Some(stmt_id.clone()),
            None,
        )
        .await;
        assert!(
            result.is_err(),
            "sanity check: these bytes are not a real PDF and must fail to parse"
        );

        let app_data_dir = app.handle().path().app_data_dir().unwrap();
        let stored = crate::statements::pdf_storage::read_pdf(&app_data_dir, &stmt_id).unwrap();
        assert_eq!(
            stored,
            Some(bytes),
            "the PDF must be persisted under stmt_id before the parse attempt, so the \
             later retention/view logic (commit_staged_draft, statements_get_pdf) can find \
             it regardless of how parsing turns out"
        );
    }

    #[test]
    fn test_dashboard_upcoming_bills_reflects_instrument_due_dates() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        conn.execute(
            "INSERT INTO instruments (id, type, issuer_name, masked_identifier, current_balance, statement_due_date, nickname, status, is_deleted) \
             VALUES ('inst_due', 'credit_card', 'HDFC Bank', '1234', 2450000, '2099-06-25', 'HDFC Regalia', 'active', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO instruments (id, type, issuer_name, masked_identifier, statement_due_date, status, is_deleted) \
             VALUES ('inst_past', 'credit_card', 'ICICI Bank', '5678', '2000-01-01', 'active', 0)",
            [],
        )
        .unwrap();

        let today = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let bills = do_fetch_upcoming_bills(&conn, &today).unwrap();

        assert_eq!(
            bills.len(),
            1,
            "only the future-dated instrument counts as an upcoming bill"
        );
        assert_eq!(bills[0].id, "inst_due");
        assert_eq!(bills[0].description, "HDFC Regalia");
        assert_eq!(bills[0].amount, 24500.0);
        assert_eq!(bills[0].due_date, "2099-06-25");
    }

    #[test]
    fn test_dashboard_categories_aggregates_current_month_spend() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        let now = chrono::Utc::now().naive_utc();
        let month = format!("{}-{:02}", now.date().year(), now.date().month());
        let event_time = now.format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, category_id, is_deleted) \
             VALUES ('tx_food', 'debit', ?1, 42500, 'cat_food', 0)",
            params![event_time],
        )
        .unwrap();

        let categories = do_fetch_category_spend(&conn, &month).unwrap();
        let food = categories
            .iter()
            .find(|c| c.category_id == "cat_food")
            .expect("cat_food must be present");

        assert_eq!(food.total_spend, 425.0);
        assert_eq!(food.name, "Food & Dining");
    }

    #[test]
    fn category_spend_includes_uncategorized_so_slices_add_up() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        let now = chrono::Utc::now().naive_utc();
        let month = format!("{}-{:02}", now.date().year(), now.date().month());
        let event_time = now.format("%Y-%m-%d %H:%M:%S").to_string();
        for (id, cat, amt, kind) in [
            ("t1", Some("cat_food"), 1000, None),
            ("t2", None, 2500, None),
            ("t3", None, 9900, Some("own_account")),
        ] {
            conn.execute(
                "INSERT INTO transactions (id, direction, best_event_time, amount_minor, category_id, counterparty_kind, is_deleted) \
                 VALUES (?1, 'debit', ?2, ?3, ?4, ?5, 0)",
                params![id, event_time, amt, cat, kind],
            )
            .unwrap();
        }

        let categories = do_fetch_category_spend(&conn, &month).unwrap();
        let unc = categories
            .iter()
            .find(|c| c.category_id == UNCATEGORIZED)
            .expect("uncategorized spend must be listed");
        assert_eq!(unc.total_spend, 25.0, "own-account transfer is not spend");
        let total: f64 = categories.iter().map(|c| c.total_spend).sum();
        assert_eq!(total, 35.0);
    }

    #[test]
    fn test_category_spend_excludes_open_cluster_candidates() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        let now = chrono::Utc::now().naive_utc();
        let month = format!("{}-{:02}", now.date().year(), now.date().month());
        let event_time = now.format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, category_id, is_deleted) \
             VALUES ('tx_food_normal', 'debit', ?1, 1000, 'cat_food', 0)",
            params![event_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, category_id, is_deleted) \
             VALUES ('tx_food_ambiguous', 'debit', ?1, 5000, 'cat_food', 0)",
            params![event_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status) VALUES ('cl_cat', 'open')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role) \
             VALUES ('m_cat', 'cl_cat', 'tx_food_ambiguous', 'candidate_a')",
            [],
        )
        .unwrap();

        let categories = do_fetch_category_spend(&conn, &month).unwrap();
        let food = categories
            .iter()
            .find(|c| c.category_id == "cat_food")
            .expect("cat_food must be present");

        assert_eq!(
            food.total_spend, 10.0,
            "the open-cluster candidate's amount must not be counted"
        );
    }

    #[test]
    fn test_spend_trend_monthly_buckets_by_period() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        let now = chrono::Utc::now().naive_utc();
        let event_time = now.format("%Y-%m-%d %H:%M:%S").to_string();
        let expected_period = now.format("%Y-%m").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_1', 'debit', ?1, 1000, 0)",
            params![event_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_2', 'debit', ?1, 500, 0)",
            params![event_time],
        )
        .unwrap();

        let trend = do_fetch_spend_trend(&conn, "monthly", &now).unwrap();
        let bucket = trend
            .iter()
            .find(|p| p.period == expected_period)
            .expect("current month bucket must be present");

        assert_eq!(bucket.total_spend, 15.0);
    }

    #[test]
    fn test_spend_trend_excludes_open_cluster_candidates() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        let now = chrono::Utc::now().naive_utc();
        let event_time = now.format("%Y-%m-%d %H:%M:%S").to_string();
        let expected_period = now.format("%Y-%m").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_normal', 'debit', ?1, 1000, 0)",
            params![event_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, is_deleted) VALUES ('tx_ambiguous', 'debit', ?1, 5000, 0)",
            params![event_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status) VALUES ('cl_trend', 'open')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role) \
             VALUES ('m_trend', 'cl_trend', 'tx_ambiguous', 'candidate_a')",
            [],
        )
        .unwrap();

        let trend = do_fetch_spend_trend(&conn, "monthly", &now).unwrap();
        let bucket = trend
            .iter()
            .find(|p| p.period == expected_period)
            .expect("current month bucket must be present");

        assert_eq!(
            bucket.total_spend, 10.0,
            "the open-cluster candidate's amount must not be counted"
        );
    }

    #[test]
    fn test_top_merchants_orders_by_spend_desc() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        let now = chrono::Utc::now().naive_utc();
        let event_time = now.format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, merchant_display_name, is_deleted) \
             VALUES ('tx_small', 'debit', ?1, 500, 'Small Spend Cafe', 0)",
            params![event_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, merchant_display_name, is_deleted) \
             VALUES ('tx_big', 'debit', ?1, 5000, 'Big Spend Store', 0)",
            params![event_time],
        )
        .unwrap();

        let merchants = do_fetch_top_merchants(&conn, &now).unwrap();

        assert_eq!(
            merchants[0].merchant_display_name, "Big Spend Store",
            "the higher-spend merchant must sort first"
        );
        assert_eq!(merchants[0].total_spend, 50.0);
        assert_eq!(merchants[1].merchant_display_name, "Small Spend Cafe");
    }

    #[test]
    fn test_top_merchants_excludes_open_cluster_candidates() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        let now = chrono::Utc::now().naive_utc();
        let event_time = now.format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, merchant_display_name, is_deleted) \
             VALUES ('tx_normal', 'debit', ?1, 500, 'Real Merchant', 0)",
            params![event_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transactions (id, direction, best_event_time, amount_minor, merchant_display_name, is_deleted) \
             VALUES ('tx_ambiguous', 'debit', ?1, 999999, 'Ambiguous Merchant', 0)",
            params![event_time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_clusters (id, cluster_status) VALUES ('cl_merch', 'open')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role) \
             VALUES ('m_merch', 'cl_merch', 'tx_ambiguous', 'candidate_a')",
            [],
        )
        .unwrap();

        let merchants = do_fetch_top_merchants(&conn, &now).unwrap();

        assert!(
            merchants
                .iter()
                .all(|m| m.merchant_display_name != "Ambiguous Merchant"),
            "the open-cluster candidate's merchant must not appear at all"
        );
        let real = merchants
            .iter()
            .find(|m| m.merchant_display_name == "Real Merchant")
            .expect("Real Merchant must still be present");
        assert_eq!(real.total_spend, 5.0);
    }

    #[test]
    fn test_recurring_payments_summary_resolves_merchant_name() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        conn.execute(
            "INSERT INTO merchants (id, name, normalized_name, source, is_deleted) VALUES ('m_netflix', 'Netflix', 'netflix', 'system', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO recurring_payments (id, merchant_entity_id, amount_minor, currency, cadence, next_predicted_date, confidence, status) \
             VALUES ('rp_1', 'm_netflix', 64900, 'INR', 'monthly', '2026-08-01', 0.95, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO recurring_payments (id, merchant_entity_id, amount_minor, currency, cadence, status) \
             VALUES ('rp_cancelled', 'm_netflix', 64900, 'INR', 'monthly', 'cancelled')",
            [],
        )
        .unwrap();

        let summary = do_fetch_recurring_payments_summary(&conn).unwrap();

        assert_eq!(summary.len(), 1, "only status='active' rows are included");
        assert_eq!(summary[0].merchant_name, "Netflix");
        assert_eq!(summary[0].amount, 649.0);
        assert_eq!(summary[0].cadence, "monthly");
    }
}

#[cfg(test)]
mod source_email_tests {
    /// Review M8: the source panel renders the fetched email as text.
    #[test]
    fn source_email_shows_headers_and_body() {
        use crate::ingestion::gmail_client::{
            Message, MessagePart, MessagePartBody, MessagePartHeader,
        };
        use base64::Engine as _;
        let h = |n: &str, v: &str| MessagePartHeader {
            name: n.into(),
            value: v.into(),
        };
        let msg = Message {
            id: "m1".into(),
            payload: Some(MessagePart {
                part_id: None,
                mime_type: "text/plain".into(),
                filename: None,
                headers: Some(vec![
                    h("From", "alerts@bank.in"),
                    h("Subject", "Debit alert"),
                ]),
                body: Some(MessagePartBody {
                    size: Some(5),
                    data: Some(base64::engine::general_purpose::URL_SAFE.encode("Rs 100 debited")),
                    attachment_id: None,
                }),
                parts: None,
            }),
            thread_id: "t1".into(),
            history_id: None,
            internal_date: None,
            snippet: None,
        };
        let text = super::format_source_email(&msg);
        assert!(text.contains("alerts@bank.in"));
        assert!(text.contains("Debit alert"));
        assert!(text.contains("Rs 100 debited"));
    }
}

#[cfg(test)]
mod resolution_scoring_tests {
    /// M10 follow-up: resolving a review entry scores pending rules for the
    /// bank stored with it; an entry without a stored bank is skipped.
    #[test]
    fn a_skipped_senders_email_previews_its_amount_and_direction() {
        let p =
            super::money_preview("Alert: Rs.589.00 debited from A/c XX1234 on 03-12-26").unwrap();
        assert_eq!((p.amount_minor, p.direction.as_str()), (58_900, "debit"));
        let p = super::money_preview("INR 12,500 credited to your account").unwrap();
        assert_eq!(
            (p.amount_minor, p.currency.as_str(), p.direction.as_str()),
            (1_250_000, "INR", "credit")
        );
        assert!(
            super::money_preview("Flat 50% off, starting Rs 499!").is_none(),
            "no verb, no preview"
        );
        assert!(super::money_preview("Your card has been delivered").is_none());
    }

    #[test]
    fn confirming_a_bank_subdomains_first_entry_trusts_it() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, raw_payload_json)
             VALUES ('o1', 'gmail_transaction', 'm1', 'f1', '{\"review_only\": true, \"sender_email\": \"alerts@custcomm.hsbc.bank.in\"}'),
                    ('o2', 'gmail_transaction', 'm2', 'f2', '{\"review_only\": true, \"sender_email\": \"alerts@dhan.co\"}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unassigned_transactions (id, observation_id, reason, status)
             VALUES ('u1', 'o1', 'r', 'open'), ('u2', 'o2', 'r', 'open')",
            [],
        )
        .unwrap();
        for id in ["u1", "u2"] {
            super::score_rules_from_resolution(&conn, id, "none", Default::default()).unwrap();
        }
        let approved: Vec<String> = crate::db::sender_reputation::select_approved_domains(&conn)
            .unwrap()
            .into_iter()
            .map(|p| p.domain)
            .collect();
        assert_eq!(approved, vec!["custcomm.hsbc.bank.in".to_string()]);
    }

    #[test]
    fn resolving_a_review_entry_scores_pending_rules() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        let body = "Rs 250 debited from your account";
        let hash = crate::extraction::ladder::compute_template_hash(body);
        let now = chrono::Utc::now().naive_utc();
        let rule_id = crate::db::field_rules::upsert_variant(
            &conn,
            &crate::db::field_rules::FieldRuleVariant {
                id: "v1".into(),
                bank_name: "HDFC".into(),
                field_name: "amount".into(),
                source_type: "email".into(),
                template_hash: hash,
                rule_payload_json: serde_json::json!({"regex": r"Rs (\d+)", "capture_group": 1}),
                status: "pending".into(),
                success_count: 0,
                failure_count: 0,
                confidence: 0.0,
                authored_by: "llm".into(),
                learned_from: "drift_llm".into(),
                created_at: Some(now),
                updated_at: Some(now),
            },
            None,
        )
        .unwrap();
        let payload = serde_json::json!({"body": body, "bank": "HDFC"}).to_string();
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, raw_payload_json)
             VALUES ('o1', 'gmail_transaction', 'm1', 'f1', ?1),
                    ('o2', 'gmail_transaction', 'm2', 'f2', '{\"body\": \"Rs 250 debited from your account\"}')",
            [payload],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO unassigned_transactions (id, observation_id, reason, status)
             VALUES ('u1', 'o1', 'r', 'open'), ('u2', 'o2', 'r', 'open')",
            [],
        )
        .unwrap();
        let confirmed = crate::extraction::ladder::ExtractionResult {
            amount_minor: Some(25000),
            ..Default::default()
        };
        assert_eq!(
            super::score_rules_from_resolution(&conn, "u1", "none", confirmed.clone()).unwrap(),
            1
        );
        assert_eq!(
            crate::db::field_rules::select_by_id(&conn, &rule_id)
                .unwrap()
                .unwrap()
                .success_count,
            1
        );
        assert_eq!(
            super::score_rules_from_resolution(&conn, "u2", "none", confirmed).unwrap(),
            0
        );
    }
}
