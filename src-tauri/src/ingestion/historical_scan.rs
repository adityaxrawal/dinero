//! Backfills months or years of mail on demand.
//!
//! The long-running counterpart to incremental polling, used at onboarding and
//! when a user widens their date range. Because a scan can run for hours it is
//! checkpointed continuously, cancellable, and resumable from where it stopped.
//!
//! The coverage audit exists to answer a question the progress counter cannot:
//! whether a date range was genuinely scanned end to end, or whether a gap was
//! left behind by an interruption.
use chrono::Utc;
use deadpool_sqlite::Pool;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::{AppHandle, Manager, State};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::db::processing_checkpoints::{
    claim_checkpoint_in_progress, get_checkpoint, upsert_checkpoint, ClaimOutcome,
    ProcessingCheckpointRow,
};
use crate::ingestion::gmail_client::GmailClient;
use crate::ingestion::message_processor::{MessageProcessor, ProcessResult};
use crate::ingestion::oauth::get_valid_access_token;

const CHECKPOINT_INTERVAL: usize = 5;

/// Set of accounts whose scans have been asked to stop.
///
/// In-memory: a cancellation applies to the running scan, and a restart begins
/// afresh from its checkpoint rather than inheriting a stale cancellation.
fn cancelled_scans() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static CELL: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Whether this account's scan has been cancelled.
fn is_scan_cancelled(account_id: &str) -> bool {
    cancelled_scans()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(account_id)
}

/// Clears a cancellation once the scan has actually stopped.
fn clear_scan_cancellation(account_id: &str) {
    cancelled_scans()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(account_id);
}

/// Sleeps for `delay`, returning early with `true` if the scan is cancelled.
async fn sleep_unless_cancelled(account_id: &str, delay: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    while tokio::time::Instant::now() < deadline {
        if is_scan_cancelled(account_id) {
            return true;
        }
        let step = std::time::Duration::from_millis(500)
            .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        tokio::time::sleep(step).await;
    }
    is_scan_cancelled(account_id)
}

/// Blocks while the scan is paused, reporting whether it was cancelled meanwhile.
async fn wait_while_paused(account_id: &str) -> bool {
    loop {
        // Also held while ingestion is paused after an integrity failure
        // (review P5); the scan resumes where it was, or can be cancelled.
        let paused = crate::commands::debug::SCAN_QUEUE_PAUSED
            .load(std::sync::atomic::Ordering::Relaxed)
            || crate::security::incident_response::ingestion_paused();
        if !paused {
            return false;
        }
        if is_scan_cancelled(account_id) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

#[tauri::command]
/// Requests cancellation of a running scan.
///
/// Cooperative: the flag is set here and the scan loop stops at its next
/// checkpoint, so it halts at a consistent point rather than mid-write.
pub async fn scans_cancel(account_id: String) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_account_id("account_id", &account_id)?;
    cancelled_scans()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(account_id);
    Ok("cancel_requested".to_string())
}

#[derive(Serialize)]
pub struct ScanStatusResponse {
    pub status: String,
    pub processed: usize,
    pub total: usize,
    pub transactions_found: usize,
    pub statements_found: usize,
    pub mandate_events_found: usize,
    pub errors: usize,
    pub pending_enrichment: usize,
    pub sent_to_review: usize,
}

/// Projects a checkpoint into the status the frontend displays.
fn checkpoint_to_status(checkpoint: Option<ProcessingCheckpointRow>) -> ScanStatusResponse {
    match checkpoint {
        None => ScanStatusResponse {
            status: "not_started".to_string(),
            processed: 0,
            total: 0,
            transactions_found: 0,
            statements_found: 0,
            mandate_events_found: 0,
            errors: 0,
            pending_enrichment: 0,
            sent_to_review: 0,
        },
        Some(cp) => {
            let state: ScanCheckpointState =
                serde_json::from_str(&cp.checkpoint_state_json).unwrap_or_default();
            ScanStatusResponse {
                status: cp.status,
                processed: state.processed_count,
                total: state.all_message_ids.len(),
                transactions_found: state.transactions_found,
                statements_found: state.statements_found,
                mandate_events_found: state.mandate_events_found,
                errors: state.errors,
                pending_enrichment: state.pending_enrichment,
                sent_to_review: state.sent_to_review,
            }
        }
    }
}

#[tauri::command]
/// Reports the current scan status for an account.
pub async fn scans_status(
    account_id: String,
    pool: State<'_, Pool>,
) -> Result<ScanStatusResponse, crate::error::AppError> {
    crate::ipc::validation::validate_account_id("account_id", &account_id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let checkpoint = conn
        .interact(move |c| get_checkpoint(c, "historical_scan", &account_id))
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok(checkpoint_to_status(checkpoint))
}

/// Whether enough messages have been processed to warrant a checkpoint.
///
/// Checkpointing every message would dominate the scan's cost; too rarely and an
/// interruption discards more work than necessary.
fn should_checkpoint(batch_count: usize) -> bool {
    batch_count >= CHECKPOINT_INTERVAL
}

/// Messages being processed at once. Gmail traffic itself is paced by the
/// shared gate in `gmail_client` (rate, in-flight cap, shared cooldown); this
/// only lets local work (gates, extraction, DB writes) overlap the fetches.
const MAX_CONCURRENT_FETCHES: usize = 8;

/// Statement-attachment downloads in flight at once during a scan.
const MAX_CONCURRENT_ATTACHMENT_FETCHES: usize = 2;

/// Concurrency for retrying failed messages, kept low since they most likely
/// failed from throttling.
const RETRY_CONCURRENCY: usize = 2;

/// Pause before the automatic retry pass, giving Gmail's limits time to reset.
const RETRY_PASS_DELAY: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(50)
} else {
    std::time::Duration::from_secs(60)
};

const MAX_SENDER_CLAUSE_CHARS: usize = 1500;

/// Builds Gmail queries scoped to known financial sender domains.
///
/// Querying by sender is far cheaper than fetching a date range and filtering
/// locally, since it moves the selection to Gmail's index.
fn build_sender_scoped_queries(date_range: &str, domains: &[String]) -> Vec<String> {
    if domains.is_empty() {
        return vec![date_range.to_string()];
    }

    let mut queries = Vec::new();
    let mut chunk: Vec<&str> = Vec::new();
    let mut chunk_len = 0usize;

    for domain in domains {
        let cost = domain.len() + 9;
        if !chunk.is_empty() && chunk_len + cost > MAX_SENDER_CLAUSE_CHARS {
            queries.push(format_sender_query(date_range, &chunk));
            chunk.clear();
            chunk_len = 0;
        }
        chunk.push(domain);
        chunk_len += cost;
    }
    if !chunk.is_empty() {
        queries.push(format_sender_query(date_range, &chunk));
    }
    queries.push(build_rescue_subject_query(date_range));
    queries
}

/// Formats one sender-scoped Gmail query.
fn format_sender_query(date_range: &str, domains: &[&str]) -> String {
    let clause = domains
        .iter()
        .map(|d| format!("from:{d}"))
        .collect::<Vec<_>>()
        .join(" OR ");
    format!("({clause}) {date_range}")
}

/// Builds a subject-based query to catch mail from unknown senders.
///
/// The rescue pass: a bank whose domain is not yet known would be missed entirely
/// by sender-scoped queries alone.
fn build_rescue_subject_query(date_range: &str) -> String {
    let clause = crate::ingestion::content_classifier::RESCUE_SUBJECT_TERMS
        .iter()
        .map(|t| format!("subject:({t})"))
        .collect::<Vec<_>>()
        .join(" OR ");
    format!("({clause}) {date_range}")
}

#[derive(Debug, Serialize)]
pub struct ScanCoverageAudit {
    pub unfiltered_total: usize,
    pub filtered_total: usize,
    pub excluded_total: usize,
    pub excluded_checked: usize,
    pub missed_total: usize,
    pub missed_samples: Vec<String>,
}

/// Audits whether a date range was genuinely scanned end to end.
///
/// Answers what the progress counter cannot -- whether an interruption left a gap
/// in coverage that would otherwise show up only as permanently missing
/// transactions.
pub async fn audit_scan_coverage(
    pool: &Pool,
    client: &GmailClient,
    start_date: &str,
    end_date: &str,
) -> anyhow::Result<ScanCoverageAudit> {
    let parsed_end = chrono::NaiveDate::parse_from_str(end_date, "%Y-%m-%d")
        .unwrap_or_else(|_| chrono::Utc::now().naive_utc().date());
    let inclusive_end = parsed_end + chrono::Duration::days(1);
    let date_range = format!(
        "after:{} before:{}",
        start_date,
        inclusive_end.format("%Y-%m-%d")
    );

    let mut sender_domains =
        crate::ingestion::message_processor::get_sender_validator().registry_domains();
    if let Ok(conn) = pool.get().await {
        if let Ok(Ok(rows)) = conn
            .interact(|c| crate::db::sender_reputation::select_approved_domains(c))
            .await
        {
            sender_domains.extend(rows.into_iter().map(|r| r.domain.to_lowercase()));
        }
    }
    sender_domains.sort();
    sender_domains.dedup();

    let filtered: std::collections::HashSet<String> = {
        let mut acc = std::collections::HashSet::new();
        for q in build_sender_scoped_queries(&date_range, &sender_domains) {
            acc.extend(client.search_messages(&q, |_| {}).await?);
        }
        acc
    };

    let unfiltered = client.search_messages(&date_range, |_| {}).await?;
    let unfiltered_total = unfiltered.len();

    let excluded: Vec<String> = unfiltered
        .into_iter()
        .filter(|id| !filtered.contains(id))
        .collect();
    let excluded_total = excluded.len();

    let mut excluded_checked = 0usize;
    let mut missed_total = 0usize;
    let mut missed_samples = Vec::new();

    for msg_id in &excluded {
        let Ok(msg) = client
            .fetch_message(
                msg_id,
                crate::ingestion::gmail_client::FetchFormat::Metadata,
            )
            .await
        else {
            continue;
        };
        excluded_checked += 1;

        let domain =
            crate::ingestion::message_processor::MessageProcessor::extract_sender_domain(&msg);
        let (approved, overrides) = match (&domain, pool.get().await) {
            (Some(_), Ok(conn)) => conn
                .interact(move |c| {
                    (
                        crate::db::sender_reputation::select_approved_domains(c)
                            .unwrap_or_default(),
                        crate::db::sender_bank_overrides::select_active(c).unwrap_or_default(),
                    )
                })
                .await
                .unwrap_or((Vec::new(), Vec::new())),
            _ => (Vec::new(), Vec::new()),
        };

        let verdict = crate::ingestion::message_processor::MessageProcessor::evaluate_metadata_gate(
            &msg, &approved, &overrides,
        );
        if matches!(
            verdict,
            crate::ingestion::verified_senders::SenderVerificationResult::VerifiedTransactionCandidate(_)
                | crate::ingestion::verified_senders::SenderVerificationResult::VerifiedStatementCandidate(_)
        ) {
            missed_total += 1;
            if missed_samples.len() < 50 {
                missed_samples.push(format!(
                    "{} | {} | {}",
                    msg_id,
                    domain.unwrap_or_else(|| "?".into()),
                    crate::ingestion::message_processor::MessageProcessor::header_value(
                        &msg, "subject"
                    )
                ));
            }
        }
    }

    Ok(ScanCoverageAudit {
        unfiltered_total,
        filtered_total: filtered.len(),
        excluded_total,
        excluded_checked,
        missed_total,
        missed_samples,
    })
}

#[derive(Clone, Serialize)]
struct ScanProgressPayload {
    account_id: String,
    processed: usize,
    total: usize,
    transactions_found: usize,
    statements_found: usize,
    mandate_events_found: usize,
    non_financial: usize,
    errors: usize,
    pending_enrichment: usize,
    /// Emails filed straight to the Review Inbox (audit F5-1); they used to be
    /// counted as non_financial and shown as "Ignored".
    sent_to_review: usize,
    error_message: Option<String>,
    /// Still listing the mailbox: `total` is a running count of emails found
    /// so far, not the scan's size (gap F7: the UI showed "0 / 396" then
    /// "0 / 723" as if the job were growing).
    searching: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ScanCheckpointState {
    pub start_date: String,
    pub end_date: String,
    pub all_message_ids: Vec<String>,
    pub processed_count: usize,
    #[serde(default)]
    pub transactions_found: usize,
    #[serde(default)]
    pub statements_found: usize,
    #[serde(default)]
    pub mandate_events_found: usize,
    #[serde(default)]
    pub non_financial: usize,
    #[serde(default)]
    pub errors: usize,
    #[serde(default)]
    pub pending_enrichment: usize,
    #[serde(default)]
    pub sent_to_review: usize,
    /// Set for a manual "Retry failed" run: every id is a previously failed
    /// message whose `scan_failed_messages` row already exists.
    #[serde(default)]
    pub retry_of_failed: bool,
    /// Index up to which every id has finished, so resume can safely skip
    /// that many. `processed_count` cannot be used: fetches complete out of
    /// order, so the first N ids are not necessarily the N finished ones.
    /// Absent in older checkpoints, which fall back to `processed_count`.
    #[serde(default)]
    pub resume_from: Option<usize>,
    /// When this scan first started (UTC, `YYYY-MM-DD HH:MM:SS`). Cancel
    /// rolls back only rows created since then, never older or user-triaged
    /// ones (review M3).
    #[serde(default)]
    pub started_at: Option<String>,
}

#[tauri::command]
/// Entry point that starts a historical scan for an account.
pub async fn scans_historical<R: tauri::Runtime>(
    app: AppHandle<R>,
    pool: State<'_, Pool>,
    account_id: String,
    start_date: String,
    end_date: String,
    recheck_rejected: Option<bool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_account_id("account_id", &account_id)?;
    crate::ipc::validation::validate_date_range(&start_date, &end_date)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    // Opt-in: forget earlier rejection decisions so this scan evaluates those
    // emails again, e.g. after extraction improved (M2 follow-up). Messages
    // that produced transactions, statements or ignored rows stay deduped.
    if recheck_rejected == Some(true) {
        pool.inner()
            .get()
            .await
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?
            .interact(|c| crate::db::processed_messages::forget_rejections(c))
            .await
            .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    }

    start_historical_scan(
        app,
        pool.inner().clone(),
        account_id,
        start_date,
        end_date,
        crate::ingestion::gmail_client::GMAIL_API_BASE_URL.to_string(),
    )
    .await
}

#[tauri::command]
/// Number of distinct messages that failed in earlier scans and can be retried.
pub async fn scans_failed_count(
    pool: State<'_, Pool>,
    account_id: String,
) -> Result<usize, crate::error::AppError> {
    crate::ipc::validation::validate_account_id("account_id", &account_id)?;
    pool.get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .interact(move |c| crate::db::scan_failed_messages::distinct_msg_ids(c, &account_id))
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map(|ids| ids.len())
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
/// Re-processes every message recorded in `scan_failed_messages`.
///
/// Runs as a scan over just those ids: it seeds the scan checkpoint with them
/// (as a paused run for today's date) and starts the normal scan, which
/// resumes that state. Successes delete their failure rows; failures keep them.
pub async fn scans_retry_failed<R: tauri::Runtime>(
    app: AppHandle<R>,
    pool: State<'_, Pool>,
    account_id: String,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_account_id("account_id", &account_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let pool = pool.inner().clone();
    let today = Utc::now().date_naive().format("%Y-%m-%d").to_string();

    let seeded = {
        let acc = account_id.clone();
        let today = today.clone();
        pool.get()
            .await
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?
            .interact(move |c| -> anyhow::Result<Option<usize>> {
                if get_checkpoint(c, "historical_scan", &acc)?
                    .is_some_and(|cp| cp.status == "in_progress")
                {
                    return Ok(None);
                }
                let ids = crate::db::scan_failed_messages::distinct_msg_ids(c, &acc)?;
                let n = ids.len();
                let state = ScanCheckpointState {
                    start_date: today.clone(),
                    end_date: today,
                    all_message_ids: ids,
                    errors: n,
                    retry_of_failed: true,
                    ..Default::default()
                };
                upsert_checkpoint(
                    c,
                    &ProcessingCheckpointRow {
                        id: Uuid::new_v4().to_string(),
                        job_type: "historical_scan".to_string(),
                        job_key: acc,
                        checkpoint_state_json: serde_json::to_string(&state)?,
                        last_processed_token: None,
                        status: "paused".to_string(),
                        updated_at: None,
                    },
                )?;
                Ok(Some(n))
            })
            .await
            .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?
    };
    match seeded {
        None => Err(crate::error::AppError::ScanAlreadyRunning(
            "A historical scan is already in progress for this account".into(),
        )),
        Some(0) => Err(crate::error::AppError::Validation(
            "There are no failed messages to retry".into(),
        )),
        Some(_) => {
            start_historical_scan(
                app,
                pool,
                account_id,
                today.clone(),
                today,
                crate::ingestion::gmail_client::GMAIL_API_BASE_URL.to_string(),
            )
            .await
        }
    }
}

/// Claims the scan checkpoint and starts the scan in the background.
///
/// Shared by the IPC command and the poller's catch-up after an expired
/// history id. Returns `ScanAlreadyRunning` if a scan holds the checkpoint.
pub(crate) async fn start_historical_scan<R: tauri::Runtime>(
    app: AppHandle<R>,
    pool: Pool,
    account_id: String,
    start_date: String,
    end_date: String,
    base_url: String,
) -> Result<String, crate::error::AppError> {
    crate::security::incident_response::assert_ingestion_allowed()?;
    let access_token = get_valid_access_token(&app, &pool, &account_id)
        .await
        .map_err(|e| crate::error::AppError::Auth(e.to_string()))?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    let parsed_start =
        chrono::NaiveDate::parse_from_str(&start_date, "%Y-%m-%d").map_err(|_| {
            crate::error::AppError::Validation("Invalid start_date format. Use YYYY-MM-DD".into())
        })?;
    let parsed_end = chrono::NaiveDate::parse_from_str(&end_date, "%Y-%m-%d").map_err(|_| {
        crate::error::AppError::Validation("Invalid end_date format. Use YYYY-MM-DD".into())
    })?;

    if parsed_start > parsed_end {
        return Err(crate::error::AppError::Validation(
            "start_date cannot be after end_date".into(),
        ));
    }

    let existing = conn
        .interact({
            let account_id_clone = account_id.clone();
            move |c| claim_checkpoint_in_progress(c, "historical_scan", &account_id_clone)
        })
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    let existing = match existing {
        ClaimOutcome::AlreadyInProgress => {
            return Err(crate::error::AppError::ScanAlreadyRunning(
                "A historical scan is already in progress for this account".into(),
            ));
        }
        ClaimOutcome::Claimed(existing) => existing,
    };

    if let Some(registry) =
        app.try_state::<crate::background_tasks::indicator::BackgroundTaskRegistry>()
    {
        registry.register_or_update(
            &app,
            &account_id,
            "historical_scan",
            &format!("Historical scan: {}", account_id),
            0,
            0,
            "Starting historical scan…",
        );
    }

    tokio::spawn(async move {
        let scan_result = run_scan(
            app.clone(),
            pool.clone(),
            account_id.clone(),
            start_date,
            end_date,
            access_token,
            existing,
            base_url,
        )
        .await;

        if let Some(registry) =
            app.try_state::<crate::background_tasks::indicator::BackgroundTaskRegistry>()
        {
            use crate::background_tasks::indicator::TaskStatus;
            match &scan_result {
                Ok(_) => registry.deregister(
                    &app,
                    &account_id,
                    TaskStatus::Completed,
                    "Historical scan completed",
                ),
                Err(e) => {
                    registry.deregister(&app, &account_id, TaskStatus::Failed, &e.to_string())
                }
            }
        }

        if let Err(e) = scan_result {
            tracing::error!("Historical scan failed: {}", e);

            if let Ok(conn) = pool.get().await {
                // If this does not persist, the checkpoint stays in_progress
                // and refuses new scans until the next restart, so log it.
                let marked = conn
                    .interact({
                        let acc_id = account_id.clone();
                        move |c| -> anyhow::Result<()> {
                            if let Some(mut cp) = get_checkpoint(c, "historical_scan", &acc_id)? {
                                cp.status = "failed".to_string();
                                cp.updated_at = Some(chrono::Utc::now().naive_utc());
                                upsert_checkpoint(c, &cp)?;
                            }
                            Ok(())
                        }
                    })
                    .await;
                if !matches!(marked, Ok(Ok(()))) {
                    tracing::error!(
                        "Could not mark the failed scan for '{}' as failed",
                        account_id
                    );
                }
            }

            let failed = ScanProgressPayload {
                account_id,
                processed: 0,
                total: 0,
                transactions_found: 0,
                statements_found: 0,
                mandate_events_found: 0,
                non_financial: 0,
                errors: 1,
                pending_enrichment: 0,
                sent_to_review: 0,
                error_message: Some(e.to_string()),
                searching: false,
            };
            record_scan_activity(&pool, crate::db::activity_log::SCAN_FAILED, &failed).await;
            let _ = crate::ipc::events::emit_event(
                &app,
                crate::ipc::events::AppEvent::ScanFailed,
                failed,
            );
        }
    });

    Ok("Scan started".to_string())
}

/// Writes a scan run's outcome to the persistent activity log (audit F5-4).
/// Best effort: a failed write never fails the scan.
async fn record_scan_activity(pool: &Pool, outcome: &str, p: &ScanProgressPayload) {
    let summary = match outcome {
        crate::db::activity_log::SCAN_FAILED => format!(
            "Scan failed: {}",
            p.error_message.as_deref().unwrap_or("unknown error")
        ),
        _ => format!(
            // Same words as the UI (src/lib/outcomeVocabulary.ts).
            "Scan {outcome}: {} emails checked, {} booked, {} {} review, {} waiting for AI, {} statements, {} skipped, {} failed",
            p.processed,
            p.transactions_found,
            p.sent_to_review,
            if p.sent_to_review == 1 { "needs" } else { "need" },
            p.pending_enrichment,
            p.statements_found,
            p.non_financial,
            p.errors
        ),
    };
    let details = serde_json::to_value(p).ok();
    let outcome = outcome.to_string();
    if let Ok(conn) = pool.get().await {
        let _ = conn
            .interact(move |c| {
                crate::db::activity_log::append(c, "scan", &outcome, &summary, details.as_ref())
            })
            .await;
    }
}

/// Runs the scan, checkpointing as it progresses.
#[allow(clippy::too_many_arguments)]
async fn run_scan<R: tauri::Runtime>(
    app: AppHandle<R>,
    pool: Pool,
    account_id: String,
    start_date: String,
    end_date: String,
    access_token: String,
    existing_checkpoint: Option<ProcessingCheckpointRow>,
    base_url: String,
) -> anyhow::Result<()> {
    clear_scan_cancellation(&account_id);

    let refresher = crate::ingestion::oauth::create_token_refresher(&app, &pool, &account_id);
    let client = GmailClient::new_with_base_url(access_token, pool.clone(), base_url, refresher);

    let mut state = if let Some(cp) = existing_checkpoint {
        // Restore state from the checkpoint for paused, failed or in-progress
        // runs. The "in_progress" case covers a crash: the app never updated
        // the status before it exited (startup normally rewrites it to
        // "failed", but either way it resumes). Treating it like any other
        // resumable status lets a post-crash restart continue from where it stopped
        // rather than re-scanning the entire date range from scratch.
        // `paused` is written by scans_retry_failed to seed a retry run.
        // There is no `cancelled` status: cancel deletes the checkpoint.
        if cp.status == "paused" || cp.status == "failed" || cp.status == "in_progress" {
            // Only a run over the same date range is resumed. A different
            // range (for example a catch-up scan after a stale paused scan)
            // starts fresh rather than silently scanning the old range.
            serde_json::from_str::<ScanCheckpointState>(&cp.checkpoint_state_json)
                .ok()
                .filter(|st| st.start_date == start_date && st.end_date == end_date)
                .unwrap_or_else(|| ScanCheckpointState {
                    start_date: start_date.clone(),
                    end_date: end_date.clone(),
                    ..Default::default()
                })
        } else {
            ScanCheckpointState {
                start_date: start_date.clone(),
                end_date: end_date.clone(),
                ..Default::default()
            }
        }
    } else {
        ScanCheckpointState {
            start_date: start_date.clone(),
            end_date: end_date.clone(),
            ..Default::default()
        }
    };

    if state.started_at.is_none() {
        state.started_at = Some(Utc::now().format("%Y-%m-%d %H:%M:%S").to_string());
    }

    if state.all_message_ids.is_empty() {
        let parsed_end = chrono::NaiveDate::parse_from_str(&end_date, "%Y-%m-%d")
            .unwrap_or_else(|_| chrono::Utc::now().naive_utc().date());
        let inclusive_end = parsed_end + chrono::Duration::days(1);

        let date_range = format!(
            "after:{} before:{}",
            start_date,
            inclusive_end.format("%Y-%m-%d")
        );

        let mut sender_domains =
            crate::ingestion::message_processor::get_sender_validator().registry_domains();
        if let Ok(conn) = pool.get().await {
            if let Ok(Ok(rows)) = conn
                .interact(|c| crate::db::sender_reputation::select_approved_domains(c))
                .await
            {
                sender_domains.extend(rows.into_iter().map(|r| r.domain.to_lowercase()));
            }
        }
        sender_domains.sort();
        sender_domains.dedup();

        let queries = build_sender_scoped_queries(&date_range, &sender_domains);
        tracing::info!(
            domains = sender_domains.len(),
            queries = queries.len(),
            "Scoping scan to known sender domains"
        );
        let mut ids: Vec<String> = Vec::new();
        let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        for query in &queries {
            let account_id_for_search_progress = account_id.clone();
            let app_for_search_progress = app.clone();
            let carried = ids.len();
            tracing::info!("Starting search_messages with query: {}", query);
            let chunk = client
                .search_messages(query, move |found_so_far| {
                    let running = carried + found_so_far;
                    tracing::info!("search_messages found so far: {}", running);
                    let _ = crate::ipc::events::emit_event(
                        &app_for_search_progress,
                        crate::ipc::events::AppEvent::ScanProgress,
                        ScanProgressPayload {
                            account_id: account_id_for_search_progress.clone(),
                            processed: 0,
                            total: running,
                            transactions_found: 0,
                            statements_found: 0,
                            mandate_events_found: 0,
                            non_financial: 0,
                            errors: 0,
                            pending_enrichment: 0,
                            sent_to_review: 0,
                            error_message: None,
                            searching: true,
                        },
                    );
                })
                .await?;
            for id in chunk {
                if seen_ids.insert(id.clone()) {
                    ids.push(id);
                }
            }
        }
        tracing::info!(
            "search_messages completed. Total messages found: {}",
            ids.len()
        );
        state.all_message_ids = ids;
        state.processed_count = 0;

        let initial_cp = ProcessingCheckpointRow {
            id: Uuid::new_v4().to_string(),
            job_type: "historical_scan".to_string(),
            job_key: account_id.clone(),
            checkpoint_state_json: serde_json::to_string(&state)?,
            last_processed_token: None,
            status: "in_progress".to_string(),
            updated_at: Some(Utc::now().naive_utc()),
        };

        let conn = pool.get().await?;
        conn.interact(move |c| upsert_checkpoint(c, &initial_cp))
            .await
            .map_err(|e| anyhow::anyhow!("Interact error: {}", e))??;
    } else {
        let cp = ProcessingCheckpointRow {
            id: Uuid::new_v4().to_string(),
            job_type: "historical_scan".to_string(),
            job_key: account_id.clone(),
            checkpoint_state_json: serde_json::to_string(&state)?,
            last_processed_token: None,
            status: "in_progress".to_string(),
            updated_at: Some(Utc::now().naive_utc()),
        };

        let conn = pool.get().await?;
        conn.interact(move |c| upsert_checkpoint(c, &cp))
            .await
            .map_err(|e| anyhow::anyhow!("Interact error: {}", e))??;
    }

    let _total = state.all_message_ids.len();

    run_scan_batches(app, pool, account_id, state, client).await
}

/// Processes the scan in batches, honouring pause and cancellation.
pub async fn run_scan_batches<R: tauri::Runtime>(
    app: AppHandle<R>,
    pool: Pool,
    account_id: String,
    mut state: ScanCheckpointState,
    client: GmailClient,
) -> anyhow::Result<()> {
    let total = state.all_message_ids.len();
    let to_process = state.all_message_ids.clone();
    let started_at = state
        .started_at
        .get_or_insert_with(|| Utc::now().format("%Y-%m-%d %H:%M:%S").to_string())
        .clone();
    let resume_from = state
        .resume_from
        .unwrap_or(state.processed_count)
        .min(total);
    // On resume the counter restarts at the low-water mark, since ids between
    // it and the old count are processed (and counted) again.
    let mut processed_count = resume_from;
    let index_of: std::collections::HashMap<String, usize> = to_process
        .iter()
        .enumerate()
        .map(|(i, id)| (id.clone(), i))
        .collect();
    let mut done = vec![false; total];
    done[..resume_from].iter_mut().for_each(|d| *d = true);
    let mut low_water = resume_from;

    let client = Arc::new(client);
    let pool_arc = Arc::new(pool.clone());

    let scan_batcher: crate::ingestion::message_processor::ScanBatcherHandle = Arc::new(
        tokio::sync::Mutex::new(crate::ingestion::scan_db_batcher::ScanDbBatcher::new()),
    );

    let app_dir = app.path().app_data_dir().ok();
    let layer6_tx = app
        .state::<crate::ingestion::queues::QueueHandles>()
        .layer6_tx
        .clone();

    let mut join_set: JoinSet<(String, anyhow::Result<Option<ProcessResult>>)> = JoinSet::new();

    let mut was_cancelled = false;
    // Set when the database itself became unusable and could not be recovered
    // (audit C2): the scan stops and reports failure instead of "completed".
    let mut storage_lost = false;
    let mut batch_count = 0;
    // Statement attachment downloads in flight at once (follow-up to C1).
    let attachment_slots = Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_ATTACHMENT_FETCHES,
    ));

    let mut batch_start_time = std::time::Instant::now();

    let _ = crate::ipc::events::emit_event(
        &app,
        crate::ipc::events::AppEvent::ScanProgress,
        ScanProgressPayload {
            account_id: account_id.clone(),
            processed: processed_count,
            total,
            transactions_found: state.transactions_found,
            statements_found: state.statements_found,
            mandate_events_found: state.mandate_events_found,
            non_financial: state.non_financial,
            errors: state.errors,
            pending_enrichment: state.pending_enrichment,
            sent_to_review: state.sent_to_review,
            error_message: None,
            searching: false,
        },
    );

    #[allow(clippy::too_many_arguments)]
    /// Spawns the concurrent message-fetch task.
    ///
    /// Fetching runs ahead of processing so network latency and extraction overlap
    /// rather than alternating.
    fn spawn_fetch(
        join_set: &mut JoinSet<(String, anyhow::Result<Option<ProcessResult>>)>,
        client: Arc<GmailClient>,
        pool_arc: Arc<Pool>,
        msg_id: String,
        app_dir: Option<std::path::PathBuf>,
        layer6_tx: tokio::sync::mpsc::Sender<crate::ingestion::queues::Layer6Job>,
        scan_batcher: crate::ingestion::message_processor::ScanBatcherHandle,
    ) {
        tracing::info!("Spawning fetch for msg_id='{}'", msg_id);
        join_set.spawn(async move {
            let res = MessageProcessor::process_message(
                &pool_arc,
                &client,
                &msg_id,
                app_dir,
                Some(layer6_tx),
                Some(&scan_batcher),
            )
            .await;
            (msg_id, res)
        });
    }

    let mut ids_iter: Box<dyn Iterator<Item = String> + Send> =
        Box::new(to_process.into_iter().skip(resume_from));

    // Failed ids are collected per pass. Once the main pass drains, they get
    // one automatic retry pass; whatever still fails marks the scan
    // `completed_with_errors`. In a retry (automatic or manual) a success
    // deletes the failure row and a failure keeps the existing row.
    let manual_retry = state.retry_of_failed;
    let mut auto_retry_pass = false;
    let mut failed_this_pass: Vec<String> = Vec::new();
    let initial_concurrency = if manual_retry {
        RETRY_CONCURRENCY
    } else {
        MAX_CONCURRENT_FETCHES
    };

    for _ in 0..initial_concurrency {
        if wait_while_paused(&account_id).await {
            break;
        }
        match ids_iter.next() {
            Some(msg_id) => spawn_fetch(
                &mut join_set,
                Arc::clone(&client),
                Arc::clone(&pool_arc),
                msg_id,
                app_dir.clone(),
                layer6_tx.clone(),
                Arc::clone(&scan_batcher),
            ),
            None => break,
        }
    }

    let mut cancel_poll = tokio::time::interval(std::time::Duration::from_secs(1));
    cancel_poll.tick().await;

    loop {
        let join_res = tokio::select! {
            res = join_set.join_next() => match res {
                Some(r) => r,
                None if !manual_retry && !auto_retry_pass && !failed_this_pass.is_empty() => {
                    auto_retry_pass = true;
                    let retry_ids = std::mem::take(&mut failed_this_pass);
                    tracing::info!(
                        "Retrying {} failed messages for account_id='{}' after {:?}",
                        retry_ids.len(),
                        account_id,
                        RETRY_PASS_DELAY
                    );
                    if sleep_unless_cancelled(&account_id, RETRY_PASS_DELAY).await {
                        clear_scan_cancellation(&account_id);
                        was_cancelled = true;
                        break;
                    }
                    ids_iter = Box::new(retry_ids.into_iter());
                    for _ in 0..RETRY_CONCURRENCY {
                        if let Some(msg_id) = ids_iter.next() {
                            spawn_fetch(
                                &mut join_set,
                                Arc::clone(&client),
                                Arc::clone(&pool_arc),
                                msg_id,
                                app_dir.clone(),
                                layer6_tx.clone(),
                                Arc::clone(&scan_batcher),
                            );
                        }
                    }
                    continue;
                }
                None => break,
            },
            _ = cancel_poll.tick() => {
                if is_scan_cancelled(&account_id) {
                    tracing::warn!("Scan cancelled by user for account_id='{}'", account_id);
                    clear_scan_cancellation(&account_id);
                    was_cancelled = true;
                    break;
                }
                continue;
            }
        };

        match join_res {
            Ok((msg_id, result)) => {
                tracing::info!("Finished processing msg_id='{}'", msg_id);
                if !auto_retry_pass {
                    if let Some(&i) = index_of.get(&msg_id) {
                        done[i] = true;
                        while low_water < total && done[low_water] {
                            low_water += 1;
                        }
                    }
                }
                let retrying = manual_retry || auto_retry_pass;
                // A message whose job could not be saved is a failed message
                // like any other (owner decision, audit N-A2).
                let mut failure: Option<String> = None;
                match result {
                    Ok(Some(ProcessResult::TransactionAlert(extracted, boxed_obs, email_meta))) => {
                        tracing::info!("Classified msg_id='{}' as Transaction", msg_id);
                        state.transactions_found += 1;
                        if let Err(e) = crate::ingestion::queues::dispatch_transaction_alert(
                            &app,
                            &pool,
                            &account_id,
                            &msg_id,
                            extracted.text_body,
                            *boxed_obs,
                            email_meta,
                        )
                        .await
                        {
                            failure = Some(format!("{e:#}"));
                        }
                    }
                    Ok(Some(ProcessResult::StatementEmail(extracted, email_meta))) => {
                        tracing::info!("Classified msg_id='{}' as Statement", msg_id);
                        state.statements_found += 1;
                        if extracted.pdf_attachments.is_empty() {
                            tracing::warn!(
                                "StatementEmail for msg_id='{}' has has_pdf_attachment=true \
                                     but no downloadable attachment_ids — skipping parse. \
                                     skipped_parts=[{}]",
                                msg_id,
                                extracted.skipped_pdf_parts.join("; ")
                            );
                            // Recorded so it is traceable and rescans skip it
                            // (audit N-F3); a failed write is a failed message
                            // (audit N-A2).
                            if let Err(e) =
                                crate::db::processed_messages::record_statement_without_attachment(
                                    &pool, &msg_id,
                                )
                                .await
                            {
                                failure = Some(format!("{e:#}"));
                            }
                        } else {
                            let client = Arc::clone(&client);
                            let pool = pool.clone();
                            let app = app.clone();
                            let msg_id = msg_id.clone();
                            let email_meta = email_meta.clone();
                            let attachments = extracted.pdf_attachments.clone();
                            let attachment_slots = Arc::clone(&attachment_slots);
                            let account_id = account_id.clone();
                            tokio::spawn(async move {
                                // Bounded like the message fetches: each
                                // statement email used to start its own
                                // unthrottled download task.
                                let Ok(_slot) = attachment_slots.acquire_owned().await else {
                                    return;
                                };
                                crate::ingestion::statement_intake::intake_email_statement(
                                    &app,
                                    &pool,
                                    &client,
                                    &account_id,
                                    &msg_id,
                                    &attachments,
                                    email_meta,
                                )
                                .await;
                            });
                        }
                    }
                    Ok(Some(ProcessResult::MandateEvent(
                        extracted,
                        mandate_extraction,
                        event_type,
                    ))) => {
                        tracing::info!("Classified msg_id='{}' as Mandate", msg_id);
                        state.mandate_events_found += 1;
                        if let Err(e) = crate::ingestion::queues::dispatch_mandate_event(
                            &app,
                            &pool,
                            &account_id,
                            &msg_id,
                            extracted.text_body,
                            mandate_extraction,
                            event_type,
                        )
                        .await
                        {
                            failure = Some(format!("{e:#}"));
                        }
                    }
                    Ok(None) => {
                        tracing::info!("Classified msg_id='{}' as Non-Financial", msg_id);
                        state.non_financial += 1;
                    }
                    Ok(Some(ProcessResult::EnqueuedForEnrichment)) => {
                        tracing::info!(
                            "msg_id='{}' enqueued for background Layer 6 enrichment",
                            msg_id
                        );
                        state.pending_enrichment += 1;
                        crate::ingestion::polling::notify_unassigned_changed(&app, &msg_id);
                    }
                    // Its own counter, so the summary shows "Needs review"
                    // instead of folding it into "Ignored" (audit F5-1).
                    Ok(Some(ProcessResult::SentToReview)) => {
                        state.sent_to_review += 1;
                        crate::ingestion::polling::notify_unassigned_changed(&app, &msg_id);
                    }
                    Err(e) => failure = Some(e.to_string()),
                }
                if failure
                    .as_deref()
                    .is_some_and(crate::db::health::is_fatal_text)
                    && crate::db::health::recover(&pool).await.is_err()
                {
                    storage_lost = true;
                }
                match failure {
                    // A retried message that now went through: its failure
                    // row is cleared only after its job is saved.
                    None if retrying => {
                        state.errors = state.errors.saturating_sub(1);
                        let (acc, id) = (account_id.clone(), msg_id.clone());
                        if let Ok(conn) = pool.get().await {
                            let _ = conn
                                .interact(move |c| {
                                    crate::db::scan_failed_messages::delete_for_message(
                                        c, &acc, &id,
                                    )
                                })
                                .await;
                        }
                    }
                    None => {}
                    Some(e) if retrying => {
                        tracing::error!("Retry failed for message {}: {}", msg_id, e);
                        failed_this_pass.push(msg_id.clone());
                    }
                    Some(e) => {
                        state.errors += 1;
                        tracing::error!("Failed to process message {}: {}", msg_id, e);
                        failed_this_pass.push(msg_id.clone());

                        let failed_row = crate::db::scan_failed_messages::ScanFailedMessageRow {
                            id: Uuid::new_v4().to_string(),
                            account_id: account_id.clone(),
                            msg_id: msg_id.clone(),
                            error: e,
                            failed_at: None,
                        };
                        if let Ok(conn) = pool.get().await {
                            let _ = conn
                                .interact(move |c| {
                                    crate::db::scan_failed_messages::insert(c, &failed_row)
                                })
                                .await;
                        }
                    }
                }
            }
            Err(e) => {
                state.errors += 1;
                tracing::error!("Join error: {}", e);
            }
        }

        // The automatic retry pass re-processes ids already counted.
        if !auto_retry_pass {
            processed_count += 1;
            batch_count += 1;
        }

        if should_checkpoint(batch_count) {
            state.processed_count = processed_count;
            state.resume_from = Some(low_water);

            if let Err(e) = scan_batcher.lock().await.flush(&pool).await {
                tracing::warn!("scan_batcher flush failed (best-effort): {}", e);
            }
            // A checkpoint is also the scan's heartbeat: per-row writes are
            // best-effort, so storage loss would otherwise go unnoticed.
            if crate::db::health::recover(&pool).await.is_err() {
                storage_lost = true;
            }

            let key = account_id.clone();
            let (p, r, t, s, m, n, e, pe, sr) = (
                processed_count,
                low_water,
                state.transactions_found,
                state.statements_found,
                state.mandate_events_found,
                state.non_financial,
                state.errors,
                state.pending_enrichment,
                state.sent_to_review,
            );
            if let Ok(conn) = pool.get().await {
                let _ = conn
                    .interact(move |c| {
                        crate::db::processing_checkpoints::patch_scan_progress(
                            c, &key, p, r, t, s, m, n, e, pe, sr,
                        )
                    })
                    .await;
            }

            batch_count = 0;
            let elapsed = batch_start_time.elapsed();
            tracing::info!(
                elapsed_ms = elapsed.as_millis(),
                batch_size = CHECKPOINT_INTERVAL,
                processed = processed_count,
                total = total,
                "Historical scan batch completed"
            );
            batch_start_time = std::time::Instant::now();

            let _ = crate::ipc::events::emit_event(
                &app,
                crate::ipc::events::AppEvent::ScanProgress,
                ScanProgressPayload {
                    account_id: account_id.clone(),
                    processed: processed_count,
                    total,
                    transactions_found: state.transactions_found,
                    statements_found: state.statements_found,
                    mandate_events_found: state.mandate_events_found,
                    non_financial: state.non_financial,
                    errors: state.errors,
                    pending_enrichment: state.pending_enrichment,
                    sent_to_review: state.sent_to_review,
                    error_message: None,
                    searching: false,
                },
            );
        }

        if storage_lost {
            tracing::error!("Database unusable and recovery failed — stopping the scan");
            break;
        }

        wait_while_paused(&account_id).await;

        if is_scan_cancelled(&account_id) {
            clear_scan_cancellation(&account_id);
            was_cancelled = true;
            break;
        }

        if let Some(next_id) = ids_iter.next() {
            spawn_fetch(
                &mut join_set,
                Arc::clone(&client),
                Arc::clone(&pool_arc),
                next_id,
                app_dir.clone(),
                layer6_tx.clone(),
                Arc::clone(&scan_batcher),
            );
        }
    }

    if let Err(e) = scan_batcher.lock().await.flush(&pool).await {
        tracing::warn!("scan_batcher final flush failed (best-effort): {}", e);
    }

    join_set.abort_all();

    state.processed_count = processed_count;
    state.resume_from = Some(low_water);

    if was_cancelled {
        if let Ok(conn) = pool.get().await {
            let acct_id = account_id.clone();
            let msg_ids = state.all_message_ids.clone();
            let started_at = started_at.clone();

            let acct_for_fallback = account_id.clone();
            let result = conn.interact(move |c| -> rusqlite::Result<()> {
                // All-or-nothing (S4): any failed step rolls the whole cleanup
                // back instead of committing a partial undo.
                let tx = c.transaction()?;
                {
                    tx.execute(
                        "DELETE FROM processing_checkpoints WHERE job_type = 'historical_scan' AND job_key = ?",
                        rusqlite::params![acct_id],
                    )?;

                    for chunk in msg_ids.chunks(900) {
                        // ?1 is the scan's start time: only rows this scan
                        // created are rolled back.
                        let params = || {
                            std::iter::once(started_at.as_str()).chain(chunk.iter().map(String::as_str))
                        };
                        let placeholders = (2..chunk.len() + 2)
                            .map(|i| format!("?{i}"))
                            .collect::<Vec<_>>()
                            .join(", ");

                        let sql_unassigned = format!(
                            // Only still-open entries: anything the user already
                            // resolved or dismissed during the scan is kept.
                            "DELETE FROM unassigned_transactions WHERE created_at >= ?1 AND status = 'open' AND observation_id IN (
                                SELECT id FROM transaction_observations WHERE source_record_id IN ({})
                            )",
                            placeholders
                        );
                        tx.execute(&sql_unassigned, rusqlite::params_from_iter(params()))?;

                        let sql_obs = format!(
                            "DELETE FROM transaction_observations
                             WHERE created_at >= ?1
                             AND source_record_id IN ({})
                             AND canonical_transaction_id IS NULL
                             AND id NOT IN (SELECT observation_id FROM match_decisions)
                             AND id NOT IN (SELECT observation_id FROM unassigned_transactions)",
                            placeholders
                        );
                        tx.execute(&sql_obs, rusqlite::params_from_iter(params()))?;

                        for table_sql in [
                            "DELETE FROM ignored_messages WHERE created_at >= ?1 AND message_id IN ({})",
                            "DELETE FROM processed_messages WHERE created_at >= ?1 AND message_id IN ({})",
                            "DELETE FROM unprocessed_statements WHERE created_at >= ?1 AND json_extract(statement_source_json, '$.message_id') IN ({})",
                        ] {
                            let sql = table_sql.replace("{}", &placeholders);
                            tx.execute(&sql, rusqlite::params_from_iter(params()))?;
                        }
                    }
                    // Layer 6 jobs whose unassigned row was rolled back.
                    tx.execute(
                        "DELETE FROM layer6_pending_jobs WHERE id NOT IN (SELECT id FROM unassigned_transactions)",
                        [],
                    )?;

                }
                tx.commit()
            }).await;
            let failed = match result {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(e) => Some(e.to_string()),
            };
            if let Some(e) = failed {
                tracing::error!(
                    "Cancel cleanup for '{}' was rolled back: {}",
                    acct_for_fallback,
                    e
                );
                // Leave a resumable state instead of an in_progress claim that
                // would refuse new scans until the next restart.
                if let Ok(conn) = pool.get().await {
                    let _ = conn
                        .interact(move |c| {
                            c.execute(
                                "UPDATE processing_checkpoints SET status = 'failed' WHERE job_type = 'historical_scan' AND job_key = ?1",
                                rusqlite::params![acct_for_fallback],
                            )
                        })
                        .await;
                }
            }
        }
    } else if !storage_lost {
        let final_cp = ProcessingCheckpointRow {
            id: Uuid::new_v4().to_string(),
            job_type: "historical_scan".to_string(),
            job_key: account_id.clone(),
            checkpoint_state_json: serde_json::to_string(&state).unwrap_or_default(),
            last_processed_token: None,
            status: if failed_this_pass.is_empty() {
                "completed".to_string()
            } else {
                "completed_with_errors".to_string()
            },
            updated_at: Some(Utc::now().naive_utc()),
        };

        if let Ok(conn) = pool.get().await {
            let _ = conn
                .interact(move |c| upsert_checkpoint(c, &final_cp))
                .await;
        }
    }

    let final_payload = ScanProgressPayload {
        account_id: account_id.clone(),
        processed: processed_count,
        total,
        transactions_found: state.transactions_found,
        statements_found: state.statements_found,
        mandate_events_found: state.mandate_events_found,
        non_financial: state.non_financial,
        errors: state.errors,
        pending_enrichment: state.pending_enrichment,
        sent_to_review: state.sent_to_review,
        error_message: storage_lost.then(|| crate::db::health::STORAGE_LOST_MESSAGE.to_string()),
        searching: false,
    };
    let (outcome, event) = if was_cancelled {
        (
            crate::db::activity_log::SCAN_CANCELLED,
            crate::ipc::events::AppEvent::ScanCancelled,
        )
    } else if storage_lost {
        (
            crate::db::activity_log::SCAN_FAILED,
            crate::ipc::events::AppEvent::ScanFailed,
        )
    } else {
        (
            crate::db::activity_log::SCAN_COMPLETED,
            crate::ipc::events::AppEvent::ScanCompleted,
        )
    };
    record_scan_activity(&pool, outcome, &final_payload).await;
    let _ = crate::ipc::events::emit_event(&app, event, final_payload);

    #[cfg(debug_assertions)]
    {
        if !was_cancelled {
            if let Err(e) = export_unassigned_transactions_for_dev(&app, &pool).await {
                tracing::warn!("Failed to export unassigned transactions for dev: {}", e);
            }
        }
    }

    Ok(())
}

#[cfg(debug_assertions)]
async fn export_unassigned_transactions_for_dev<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pool: &deadpool_sqlite::Pool,
) -> anyhow::Result<()> {
    let unassigned = pool
        .get()
        .await?
        .interact(|conn| crate::db::unassigned_transactions::select_open_with_context(conn))
        .await
        .map_err(|e| anyhow::anyhow!("Interact error: {}", e))??;

    tracing::info!(
        "DEV ONLY: export_unassigned_transactions_for_dev called, found {} unassigned transactions",
        unassigned.len()
    );

    if unassigned.is_empty() {
        tracing::info!("DEV ONLY: No unassigned transactions to export");
        return Ok(());
    }

    match app.path().app_data_dir() {
        Ok(app_dir) => {
            let file_path = app_dir
                .join("logs")
                .join("unassigned_transactions_dump.json");
            if let Some(parent) = file_path.parent() {
                std::fs::create_dir_all(parent)?;
            }

            let json_data = serde_json::to_string_pretty(&unassigned)?;
            std::fs::write(&file_path, json_data)?;

            tracing::info!(
                "DEV ONLY: Exported {} unassigned transactions to {:?}",
                unassigned.len(),
                file_path
            );
        }
        Err(e) => {
            tracing::error!("DEV ONLY: Failed to get app_data_dir: {}", e);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local Gmail stand-in so scan tests never call the real API. Every
    /// message fetch answers `status`; 200 returns a minimal non-financial
    /// message.
    async fn mock_gmail(status: usize) -> mockito::ServerGuard {
        let mut server = mockito::Server::new_async().await;
        server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/gmail/v1/users/me/messages/".into()),
            )
            .match_query(mockito::Matcher::Any)
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(MINIMAL_MESSAGE)
            .create_async()
            .await;
        server
    }

    /// Audit N-A2 (owner decision): a message whose job cannot be saved is a
    /// failed message -- listed under Retry failed, scan completed_with_errors.
    #[tokio::test]
    async fn test_unsaved_job_is_recorded_as_failed_message() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let pool = init_db(temp_dir.join("t.db"))
            .await
            .expect("DB init failed");
        pool.get()
            .await
            .unwrap()
            .interact(|c| {
                c.execute_batch(
                    "CREATE TRIGGER fail_jobs BEFORE INSERT ON pending_ingest_jobs \
                     BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
                )
            })
            .await
            .unwrap()
            .unwrap();

        let mut gmail = mockito::Server::new_async().await;
        gmail
            .mock(
                "GET",
                mockito::Matcher::Regex("^/gmail/v1/users/me/messages/".into()),
            )
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(HDFC_ALERT)
            .create_async()
            .await;
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), gmail.url(), None);
        let account_id = "acc_na2_scan".to_string();
        let state = ScanCheckpointState {
            start_date: "2026-06-01".into(),
            end_date: "2026-06-30".into(),
            all_message_ids: vec!["msg_ok".to_string()],
            ..Default::default()
        };
        run_scan_batches(app, pool.clone(), account_id.clone(), state, client)
            .await
            .expect("run_scan_batches failed");

        let acc = account_id.clone();
        let (failed, status) = pool
            .get()
            .await
            .unwrap()
            .interact(move |c| {
                let failed = crate::db::scan_failed_messages::select_by_account(c, &acc).unwrap();
                let cp = get_checkpoint(c, "historical_scan", &acc).unwrap().unwrap();
                (failed, cp.status)
            })
            .await
            .unwrap();
        assert_eq!(
            failed.len(),
            1,
            "the unsaved message must be listed for retry"
        );
        assert_eq!(failed[0].msg_id, "msg_ok");
        assert!(
            failed[0].error.contains("persist"),
            "got: {}",
            failed[0].error
        );
        assert_eq!(status, "completed_with_errors");
        let _ = fs::remove_dir_all(&temp_dir);
    }

    const HDFC_ALERT: &str = r#"{"id":"msg_ok","threadId":"t","internalDate":"1750000000000","snippet":"Rs 450.00 spent",
        "payload":{"mimeType":"text/plain","headers":[
        {"name":"From","value":"\"HDFC Bank\" <alerts@hdfcbank.net>"},
        {"name":"Subject","value":"Payment Notification"},
        {"name":"Authentication-Results","value":"mx.google.com; dkim=pass header.i=@hdfcbank.net; spf=pass; dmarc=pass header.from=hdfcbank.net"}],
        "body":{"data":"UnMgNDUwLjAwIHNwZW50IG9uIHlvdXIgSERGQyBCYW5rIENSRURJVCBDYXJkIGVuZGluZyAxMjM0IGF0IE1lcmNoYW50NyBvbiAwNS1KdW4tMjYu"}}}"#;

    const MINIMAL_MESSAGE: &str = r#"{"id":"m","threadId":"t","snippet":"hello",
        "payload":{"mimeType":"text/plain","headers":[{"name":"From","value":"friend@example.com"},
        {"name":"Subject","value":"Lunch?"}],"body":{"size":5,"data":"aGVsbG8"}}}"#;
    use crate::db::init_db;
    use std::fs;
    use tauri::test::{mock_builder, mock_context};

    #[tokio::test]
    async fn paused_scan_still_observes_cancellation() {
        use std::sync::atomic::Ordering;
        let account_id = "acct_paused_cancel";
        let paused = &crate::commands::debug::SCAN_QUEUE_PAUSED;

        paused.store(false, Ordering::Relaxed);
        assert!(!wait_while_paused(account_id).await);

        paused.store(true, Ordering::Relaxed);
        cancelled_scans()
            .lock()
            .unwrap()
            .insert(account_id.to_string());
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_while_paused(account_id),
        )
        .await
        .expect("a cancelled scan must not block on the pause flag");
        assert!(cancelled);

        assert!(is_scan_cancelled(account_id));

        clear_scan_cancellation(account_id);
        paused.store(false, Ordering::Relaxed);
    }

    #[test]
    fn sender_scoped_queries_cover_every_domain_within_the_size_budget() {
        let date_range = "after:2026-05-28 before:2026-07-29";

        assert_eq!(
            build_sender_scoped_queries(date_range, &[]),
            vec![date_range.to_string()]
        );

        let domains: Vec<String> = (0..204)
            .map(|i| format!("bank{i:03}.example.com"))
            .collect();
        let queries = build_sender_scoped_queries(date_range, &domains);

        assert!(queries.len() > 1, "204 domains must split into chunks");
        for q in &queries {
            assert!(
                q.len() <= MAX_SENDER_CLAUSE_CHARS + date_range.len() + 16,
                "chunk overshot the URL budget: {} chars",
                q.len()
            );
            assert!(q.ends_with(date_range), "every chunk keeps the date range");
        }
        for d in &domains {
            assert!(
                queries.iter().any(|q| q.contains(&format!("from:{d}"))),
                "domain {d} was dropped from the query set"
            );
        }

        assert!(
            queries.iter().any(|q| q.contains("subject:(debited)")),
            "sender-scoped queries must still include the Gate 1 subject rescue"
        );
    }

    #[test]
    fn subject_terms_cover_classifier_phrases() {
        use crate::ingestion::content_classifier::{ContentClassifier, RESCUE_SUBJECT_TERMS};

        // The invariant that stops a transaction being lost outright: anything
        // classify() would accept must be retrievable from an unknown sender.
        let unreachable = ContentClassifier::phrases_unreachable_by(RESCUE_SUBJECT_TERMS);
        assert!(
            unreachable.is_empty(),
            "classifier accepts phrases the rescue query can never fetch: {unreachable:?}"
        );

        let q = build_rescue_subject_query("after:2026-01-01 before:2026-07-29");
        for term in RESCUE_SUBJECT_TERMS {
            assert!(
                q.contains(&format!("subject:({term})")),
                "rescue query is missing {term:?}"
            );
        }
        assert!(
            q.len() <= MAX_SENDER_CLAUSE_CHARS,
            "rescue query overshot the URL budget: {} chars",
            q.len()
        );
    }

    fn test_queue_handles() -> crate::ingestion::queues::QueueHandles {
        let (transaction_tx, _) = tokio::sync::mpsc::channel(1);
        let (statement_tx, _) = tokio::sync::mpsc::channel(1);
        let (mandate_tx, _) = tokio::sync::mpsc::channel(1);
        let (layer6_tx, _) = tokio::sync::mpsc::channel(1);
        let (layer6_priority_tx, _) = tokio::sync::mpsc::channel(1);
        crate::ingestion::queues::QueueHandles {
            transaction_tx,
            statement_tx,
            mandate_tx,
            layer6_tx,
            layer6_priority_tx,
        }
    }

    #[test]
    fn test_historical_scan_checkpoints_every_5() {
        for n in 0..CHECKPOINT_INTERVAL {
            assert!(
                !should_checkpoint(n),
                "must not checkpoint before {} processed",
                CHECKPOINT_INTERVAL
            );
        }
        assert!(should_checkpoint(CHECKPOINT_INTERVAL));
        assert!(should_checkpoint(CHECKPOINT_INTERVAL + 1));
    }

    #[test]
    fn test_scan_status_reflects_checkpoint_state() {
        let not_started = checkpoint_to_status(None);
        assert_eq!(not_started.status, "not_started");
        assert_eq!(not_started.processed, 0);

        let state = ScanCheckpointState {
            start_date: "2026-01-01".to_string(),
            end_date: "2026-02-01".to_string(),
            all_message_ids: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            processed_count: 2,
            transactions_found: 1,
            statements_found: 0,
            mandate_events_found: 0,
            non_financial: 1,
            errors: 0,
            pending_enrichment: 0,
            sent_to_review: 0,
            retry_of_failed: false,
            resume_from: None,
            started_at: None,
        };
        let cp = ProcessingCheckpointRow {
            id: "cp_status".into(),
            job_type: "historical_scan".into(),
            job_key: "acc_1".into(),
            checkpoint_state_json: serde_json::to_string(&state).unwrap(),
            last_processed_token: None,
            status: "in_progress".into(),
            updated_at: None,
        };

        let status = checkpoint_to_status(Some(cp));
        assert_eq!(status.status, "in_progress");
        assert_eq!(status.processed, 2);
        assert_eq!(status.total, 3);
        assert_eq!(status.transactions_found, 1);
    }

    #[test]
    fn test_scan_status_reflects_pending_enrichment_count() {
        let state = ScanCheckpointState {
            start_date: "2026-01-01".to_string(),
            end_date: "2026-02-01".to_string(),
            all_message_ids: vec!["a".to_string()],
            processed_count: 1,
            pending_enrichment: 3,
            ..Default::default()
        };
        let cp = ProcessingCheckpointRow {
            id: "cp_pending".into(),
            job_type: "historical_scan".into(),
            job_key: "acc_1".into(),
            checkpoint_state_json: serde_json::to_string(&state).unwrap(),
            last_processed_token: None,
            status: "completed".into(),
            updated_at: None,
        };
        let status = checkpoint_to_status(Some(cp));
        assert_eq!(status.pending_enrichment, 3);
    }

    #[tokio::test]
    async fn test_concurrent_scan_claim_rejected() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test_claim.db");
        let pool = init_db(db_path.clone()).await.expect("DB init failed");
        let conn = pool.get().await.unwrap();

        let first = conn
            .interact(|c| claim_checkpoint_in_progress(c, "historical_scan", "acc_1"))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, ClaimOutcome::Claimed(None)));

        let second = conn
            .interact(|c| claim_checkpoint_in_progress(c, "historical_scan", "acc_1"))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(second, ClaimOutcome::AlreadyInProgress));

        conn.interact(|c| {
            upsert_checkpoint(
                c,
                &ProcessingCheckpointRow {
                    id: "cp1".into(),
                    job_type: "historical_scan".into(),
                    job_key: "acc_1".into(),
                    checkpoint_state_json: "{}".into(),
                    last_processed_token: None,
                    status: "completed".into(),
                    updated_at: None,
                },
            )
        })
        .await
        .unwrap()
        .unwrap();

        let third = conn
            .interact(|c| claim_checkpoint_in_progress(c, "historical_scan", "acc_1"))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(third, ClaimOutcome::Claimed(Some(_))));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn patching_scan_progress_updates_counters_without_touching_the_id_list() {
        let conn = crate::db::test_helpers::setup_test_db();

        let ids: Vec<String> = (0..500).map(|i| format!("msg_{i}")).collect();
        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: ids.clone(),
            processed_count: 0,
            ..Default::default()
        };
        crate::db::processing_checkpoints::upsert_checkpoint(
            &conn,
            &ProcessingCheckpointRow {
                id: "cp_1".into(),
                job_type: "historical_scan".into(),
                job_key: "acct_1".into(),
                checkpoint_state_json: serde_json::to_string(&state).unwrap(),
                last_processed_token: None,
                status: "in_progress".into(),
                updated_at: None,
            },
        )
        .unwrap();

        crate::db::processing_checkpoints::patch_scan_progress(
            &conn, "acct_1", 42, 40, 7, 3, 2, 11, 1, 5, 4,
        )
        .unwrap();

        let cp =
            crate::db::processing_checkpoints::get_checkpoint(&conn, "historical_scan", "acct_1")
                .unwrap()
                .unwrap();
        let patched: ScanCheckpointState =
            serde_json::from_str(&cp.checkpoint_state_json).expect("must still deserialize");

        assert_eq!(patched.all_message_ids, ids, "the work queue must survive");
        assert_eq!(patched.start_date, "2023-01-01");
        assert_eq!(patched.processed_count, 42);
        assert_eq!(patched.resume_from, Some(40));
        assert_eq!(patched.transactions_found, 7);
        assert_eq!(patched.statements_found, 3);
        assert_eq!(patched.mandate_events_found, 2);
        assert_eq!(patched.non_financial, 11);
        assert_eq!(patched.errors, 1);
        assert_eq!(patched.pending_enrichment, 5);
        assert_eq!(patched.sent_to_review, 4);

        crate::db::processing_checkpoints::patch_scan_progress(
            &conn,
            "acct_missing",
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn test_historical_scan_completes_and_checkpoints_final_state() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());

        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test_scan.db");
        let pool = init_db(db_path.clone()).await.expect("DB init failed");

        let account_id = "acc_test_1".to_string();

        let mut ids = vec![];
        for i in 0..7 {
            ids.push(format!("msg_{}", i));
        }

        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: ids,
            processed_count: 0,
            transactions_found: 0,
            statements_found: 0,
            mandate_events_found: 0,
            non_financial: 0,
            errors: 0,
            pending_enrichment: 0,
            sent_to_review: 0,
            retry_of_failed: false,
            resume_from: None,
            started_at: None,
        };

        let gmail = mock_gmail(200).await;
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), gmail.url(), None);

        run_scan_batches(app, pool.clone(), account_id.clone(), state, client)
            .await
            .expect("run_scan_batches failed");

        let conn = pool.get().await.unwrap();
        let cp = conn
            .interact(move |c| {
                get_checkpoint(c, "historical_scan", &account_id)
                    .unwrap()
                    .unwrap()
            })
            .await
            .unwrap();

        assert_eq!(cp.status, "completed");
        let final_state: ScanCheckpointState =
            serde_json::from_str(&cp.checkpoint_state_json).unwrap();
        assert_eq!(final_state.processed_count, 7);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    /// Audit C2: when the database becomes unusable mid-scan the scan stops
    /// and reports failure, instead of finishing as "completed" with nothing
    /// saved.
    #[tokio::test]
    async fn scan_reports_failure_when_the_database_is_lost() {
        use tauri::Listener;
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let pool = init_db(temp_dir.join("test_scan.db"))
            .await
            .expect("DB init failed");

        let events = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        for name in ["scan_failed", "scan_completed"] {
            let events = Arc::clone(&events);
            app.listen(name, move |e| {
                events
                    .lock()
                    .unwrap()
                    .push((name.to_string(), e.payload().to_string()));
            });
        }

        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: (0..7).map(|i| format!("msg_{i}")).collect(),
            processed_count: 0,
            transactions_found: 0,
            statements_found: 0,
            mandate_events_found: 0,
            non_financial: 0,
            errors: 0,
            pending_enrichment: 0,
            sent_to_review: 0,
            retry_of_failed: false,
            resume_from: None,
            started_at: None,
        };
        let gmail = mock_gmail(200).await;
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), gmail.url(), None);

        // Every connection request now fails, as it does once storage is gone.
        pool.close();
        let _ = run_scan_batches(app, pool, "acc_lost".into(), state, client).await;

        let events = events.lock().unwrap();
        assert!(
            events.iter().all(|(n, _)| n != "scan_completed"),
            "reported success: {events:?}"
        );
        let failed = events
            .iter()
            .find(|(n, _)| n == "scan_failed")
            .expect("no scan_failed event");
        assert!(
            failed.1.contains("lost access to its database"),
            "{}",
            failed.1
        );
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_exhausted_fetch_failure_is_persisted_to_scan_failed_messages() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());

        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test_scan_failed.db");
        let pool = init_db(db_path.clone()).await.expect("DB init failed");

        let account_id = "acc_failed_test".to_string();
        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: vec!["msg_a".to_string(), "msg_b".to_string()],
            processed_count: 0,
            ..Default::default()
        };

        let gmail = mock_gmail(401).await;
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), gmail.url(), None);

        run_scan_batches(app, pool.clone(), account_id.clone(), state, client)
            .await
            .expect("run_scan_batches failed");

        let conn = pool.get().await.unwrap();
        let account_id_for_query = account_id.clone();
        let failed = conn
            .interact(move |c| {
                crate::db::scan_failed_messages::select_by_account(c, &account_id_for_query)
            })
            .await
            .unwrap()
            .unwrap();

        assert_eq!(failed.len(), 2);
        let mut msg_ids: Vec<String> = failed.iter().map(|r| r.msg_id.clone()).collect();
        msg_ids.sort();
        assert_eq!(msg_ids, vec!["msg_a".to_string(), "msg_b".to_string()]);
        assert!(
            failed[0].error.contains("401") || failed[0].error.contains("Unauthorized"),
            "expected a 401/Unauthorized error string, got: {}",
            failed[0].error
        );

        // Review C1: the automatic retry pass must not duplicate rows, and a
        // scan that still has failures must not report plain "completed".
        let conn = pool.get().await.unwrap();
        let acc = account_id.clone();
        let cp = conn
            .interact(move |c| get_checkpoint(c, "historical_scan", &acc).unwrap().unwrap())
            .await
            .unwrap();
        assert_eq!(cp.status, "completed_with_errors");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    /// Review H5: resume skips only the contiguous finished prefix
    /// (`resume_from`), not `processed_count`, because fetches finish out of
    /// order. Here 5 were counted but only the first 2 were contiguous, so 4
    /// of the 6 ids must be fetched again.
    #[tokio::test]
    async fn test_resume_uses_low_water_mark_not_processed_count() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let pool = init_db(temp_dir.join("test_lowwater.db"))
            .await
            .expect("DB init failed");

        let mut server = mockito::Server::new_async().await;
        let fetches = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/gmail/v1/users/me/messages/m[2-5]".into()),
            )
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(MINIMAL_MESSAGE)
            .expect_at_least(4)
            .create_async()
            .await;
        let untouched = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/gmail/v1/users/me/messages/m[01]".into()),
            )
            .match_query(mockito::Matcher::Any)
            .with_status(500)
            .expect(0)
            .create_async()
            .await;

        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: (0..6).map(|i| format!("m{i}")).collect(),
            processed_count: 5,
            resume_from: Some(2),
            ..Default::default()
        };
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);
        run_scan_batches(app, pool.clone(), "acc_lw".to_string(), state, client)
            .await
            .expect("run_scan_batches failed");

        let conn = pool.get().await.unwrap();
        let cp = conn
            .interact(|c| {
                get_checkpoint(c, "historical_scan", "acc_lw")
                    .unwrap()
                    .unwrap()
            })
            .await
            .unwrap();
        let final_state: ScanCheckpointState =
            serde_json::from_str(&cp.checkpoint_state_json).unwrap();
        assert_eq!(
            final_state.processed_count, 6,
            "counter restarts at the low-water mark"
        );
        assert_eq!(final_state.resume_from, Some(6));
        fetches.assert_async().await;
        untouched.assert_async().await;
        let _ = fs::remove_dir_all(&temp_dir);
    }

    /// Review C1: a message that fails in the main pass and succeeds in the
    /// automatic retry pass leaves no failure row and a clean "completed".
    #[tokio::test]
    async fn test_retry_pass_recovers_transiently_failed_message() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let pool = init_db(temp_dir.join("test_retry.db"))
            .await
            .expect("DB init failed");

        let mut server = mockito::Server::new_async().await;
        let path = mockito::Matcher::Regex("^/gmail/v1/users/me/messages/".into());
        let fail_once = server
            .mock("GET", path.clone())
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let ok = server
            .mock("GET", path)
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(MINIMAL_MESSAGE)
            .create_async()
            .await;

        let account_id = "acc_retry".to_string();
        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: vec!["msg_r".to_string()],
            ..Default::default()
        };
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);
        run_scan_batches(app, pool.clone(), account_id.clone(), state, client)
            .await
            .expect("run_scan_batches failed");

        let conn = pool.get().await.unwrap();
        let acc = account_id.clone();
        let (failed, cp) = conn
            .interact(move |c| {
                (
                    crate::db::scan_failed_messages::select_by_account(c, &acc).unwrap(),
                    get_checkpoint(c, "historical_scan", &acc).unwrap().unwrap(),
                )
            })
            .await
            .unwrap();
        assert!(
            failed.is_empty(),
            "recovered message must leave no failure row"
        );
        assert_eq!(cp.status, "completed");
        let final_state: ScanCheckpointState =
            serde_json::from_str(&cp.checkpoint_state_json).unwrap();
        assert_eq!(final_state.errors, 0);
        assert_eq!(final_state.processed_count, 1);
        fail_once.assert_async().await;
        ok.assert_async().await;
        let _ = fs::remove_dir_all(&temp_dir);
    }

    /// Review C1: a manual "Retry failed" run (retry_of_failed) deletes the
    /// rows of messages that now succeed, keeps rows for those that still
    /// fail without duplicating them, and reports the remainder.
    #[tokio::test]
    async fn test_manual_retry_clears_recovered_and_keeps_failing_rows() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let pool = init_db(temp_dir.join("test_manual_retry.db"))
            .await
            .expect("DB init failed");
        let account_id = "acc_manual".to_string();

        let conn = pool.get().await.unwrap();
        let acc = account_id.clone();
        conn.interact(move |c| {
            for id in ["msg_ok", "msg_bad"] {
                crate::db::scan_failed_messages::insert(
                    c,
                    &crate::db::scan_failed_messages::ScanFailedMessageRow {
                        id: Uuid::new_v4().to_string(),
                        account_id: acc.clone(),
                        msg_id: id.to_string(),
                        error: "403 rateLimitExceeded".to_string(),
                        failed_at: None,
                    },
                )
                .unwrap();
            }
        })
        .await
        .unwrap();

        let mut server = mockito::Server::new_async().await;
        let _bad = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/gmail/v1/users/me/messages/msg_bad".into()),
            )
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;
        let _ok = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/gmail/v1/users/me/messages/msg_ok".into()),
            )
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(MINIMAL_MESSAGE)
            .create_async()
            .await;

        let state = ScanCheckpointState {
            start_date: "2026-11-23".into(),
            end_date: "2026-11-23".into(),
            all_message_ids: vec!["msg_ok".to_string(), "msg_bad".to_string()],
            errors: 2,
            retry_of_failed: true,
            ..Default::default()
        };
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);
        run_scan_batches(app, pool.clone(), account_id.clone(), state, client)
            .await
            .expect("run_scan_batches failed");

        let conn = pool.get().await.unwrap();
        let acc = account_id.clone();
        let (failed, cp) = conn
            .interact(move |c| {
                (
                    crate::db::scan_failed_messages::select_by_account(c, &acc).unwrap(),
                    get_checkpoint(c, "historical_scan", &acc).unwrap().unwrap(),
                )
            })
            .await
            .unwrap();
        let ids: Vec<_> = failed.iter().map(|r| r.msg_id.as_str()).collect();
        assert_eq!(ids, vec!["msg_bad"]);
        assert_eq!(cp.status, "completed_with_errors");
        let final_state: ScanCheckpointState =
            serde_json::from_str(&cp.checkpoint_state_json).unwrap();
        assert_eq!(final_state.errors, 1);
        assert_eq!(final_state.processed_count, 2);
        let _ = fs::remove_dir_all(&temp_dir);
    }

    /// Review M3: cancel rolls back only rows this scan created; a row that
    /// existed before the scan (for example one the user already triaged)
    /// survives even though its message id was in the scan.
    #[tokio::test]
    async fn test_cancel_keeps_rows_older_than_the_scan() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let pool = init_db(temp_dir.join("t.db"))
            .await
            .expect("DB init failed");
        let account_id = format!("gmail_{}", uuid::Uuid::new_v4());

        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            c.execute(
                "INSERT INTO processed_messages (message_id, decision, created_at)
                 VALUES ('old_msg', 'rejected:x', datetime('now', '-1 day')),
                        ('new_msg', 'rejected:x', datetime('now', '+1 minute'))",
                [],
            )
            .unwrap();
            c.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, created_at)
                 VALUES ('o_res', 'gmail_transaction', 'new_msg', 'fp_res', datetime('now', '+1 minute')),
                        ('o_open', 'gmail_transaction', 'old_msg', 'fp_open', datetime('now', '+1 minute'));
                 INSERT INTO unassigned_transactions (id, observation_id, reason, status, created_at)
                 VALUES ('u_resolved', 'o_res', 'r', 'resolved', datetime('now', '+1 minute')),
                        ('u_open', 'o_open', 'r', 'open', datetime('now', '+1 minute'));",
            )
            .unwrap();
        })
        .await
        .unwrap();

        scans_cancel(account_id.clone()).await.unwrap();
        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: vec!["old_msg".into(), "new_msg".into()],
            ..Default::default()
        };
        let gmail = mock_gmail(200).await;
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), gmail.url(), None);
        run_scan_batches(app, pool.clone(), account_id, state, client)
            .await
            .unwrap();

        let left: Vec<String> = conn
            .interact(|c| {
                let mut s = c
                    .prepare("SELECT message_id FROM processed_messages")
                    .unwrap();
                s.query_map([], |r| r.get(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            })
            .await
            .unwrap();
        assert_eq!(left, vec!["old_msg".to_string()]);

        // A review entry the user resolved during the scan survives cancel;
        // an untouched one is rolled back.
        let triage: Vec<(String, String)> = conn
            .interact(|c| {
                let mut s = c
                    .prepare("SELECT id, status FROM unassigned_transactions ORDER BY id")
                    .unwrap();
                s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            })
            .await
            .unwrap();
        assert_eq!(
            triage,
            vec![("u_resolved".to_string(), "resolved".to_string())]
        );
        let _ = fs::remove_dir_all(&temp_dir);
    }

    /// S4: a cancel cleanup step that fails rolls the whole cleanup back and
    /// leaves the checkpoint `failed` (resumable) instead of a half-undone
    /// scan with a stuck in_progress claim.
    #[tokio::test]
    async fn test_failed_cancel_cleanup_rolls_back_and_frees_the_claim() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let pool = init_db(temp_dir.join("t.db"))
            .await
            .expect("DB init failed");
        let account_id = format!("gmail_{}", uuid::Uuid::new_v4());

        let conn = pool.get().await.unwrap();
        let acc = account_id.clone();
        conn.interact(move |c| {
            c.execute_batch(
                "INSERT INTO processed_messages (message_id, decision, created_at)
                 VALUES ('m1', 'rejected:x', datetime('now', '+1 minute'));
                 CREATE TRIGGER fail_cleanup BEFORE DELETE ON ignored_messages
                 BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;
                 INSERT INTO ignored_messages (id, message_id, reason, created_at, expires_at)
                 VALUES ('i1', 'm1', 'r', datetime('now', '+1 minute'), datetime('now', '+30 days'));",
            )
            .unwrap();
            upsert_checkpoint(
                c,
                &ProcessingCheckpointRow {
                    id: Uuid::new_v4().to_string(),
                    job_type: "historical_scan".into(),
                    job_key: acc,
                    checkpoint_state_json: "{}".into(),
                    last_processed_token: None,
                    status: "in_progress".into(),
                    updated_at: None,
                },
            )
            .unwrap();
        })
        .await
        .unwrap();

        scans_cancel(account_id.clone()).await.unwrap();
        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: vec!["m1".into()],
            ..Default::default()
        };
        let gmail = mock_gmail(200).await;
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), gmail.url(), None);
        run_scan_batches(app, pool.clone(), account_id.clone(), state, client)
            .await
            .unwrap();

        let acc = account_id.clone();
        let (processed, cp) = conn
            .interact(move |c| {
                (
                    c.query_row("SELECT COUNT(*) FROM processed_messages", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap(),
                    get_checkpoint(c, "historical_scan", &acc).unwrap(),
                )
            })
            .await
            .unwrap();
        assert_eq!(processed, 1, "nothing is deleted when a cleanup step fails");
        assert_eq!(cp.map(|c| c.status).as_deref(), Some("failed"));
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_historical_scan_cancellation_emits_scan_cancelled_not_scan_completed() {
        use tauri::Listener;

        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());

        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test_scan_cancel.db");
        let pool = init_db(db_path.clone()).await.expect("DB init failed");

        let account_id = format!("gmail_{}", uuid::Uuid::new_v4());

        scans_cancel(account_id.clone()).await.unwrap();

        let ids: Vec<String> = (0..7).map(|i| format!("msg_{i}")).collect();
        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: ids,
            processed_count: 0,
            transactions_found: 0,
            statements_found: 0,
            mandate_events_found: 0,
            non_financial: 0,
            errors: 0,
            pending_enrichment: 0,
            sent_to_review: 0,
            retry_of_failed: false,
            resume_from: None,
            started_at: None,
        };

        let gmail = mock_gmail(200).await;
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), gmail.url(), None);

        let captured_events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured_clone = captured_events.clone();
        app.listen_any("scan_cancelled", move |_| {
            captured_clone
                .lock()
                .unwrap()
                .push("scan_cancelled".to_string());
        });
        let captured_clone2 = captured_events.clone();
        app.listen_any("scan_completed", move |_| {
            captured_clone2
                .lock()
                .unwrap()
                .push("scan_completed".to_string());
        });

        run_scan_batches(app, pool.clone(), account_id.clone(), state, client)
            .await
            .expect("run_scan_batches failed");

        let conn = pool.get().await.unwrap();
        let cp_opt = conn
            .interact(move |c| get_checkpoint(c, "historical_scan", &account_id).unwrap())
            .await
            .unwrap();

        assert!(cp_opt.is_none(), "Checkpoint should be deleted on cancel");

        let captured = captured_events.lock().unwrap();
        assert!(
            captured.contains(&"scan_cancelled".to_string()),
            "expected scan_cancelled to fire, got {:?}",
            *captured
        );
        assert!(
            !captured.contains(&"scan_completed".to_string()),
            "scan_completed must NOT fire for a cancelled scan, got {:?}",
            *captured
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_historical_scan_resumes_from_checkpoint() {
        let app = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();
        app.manage(test_queue_handles());

        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test_scan_resume.db");
        let pool = init_db(db_path.clone()).await.expect("DB init failed");

        let account_id = "acc_test_2".to_string();

        let mut ids = vec![];
        for i in 0..12 {
            ids.push(format!("msg_{}", i));
        }

        let state = ScanCheckpointState {
            start_date: "2023-01-01".into(),
            end_date: "2023-01-31".into(),
            all_message_ids: ids,
            processed_count: 5,
            transactions_found: 0,
            statements_found: 0,
            mandate_events_found: 0,
            non_financial: 0,
            errors: 0,
            pending_enrichment: 0,
            sent_to_review: 0,
            retry_of_failed: false,
            resume_from: None,
            started_at: None,
        };

        let gmail = mock_gmail(200).await;
        let client =
            GmailClient::new_with_base_url("fake_token".into(), pool.clone(), gmail.url(), None);

        run_scan_batches(app, pool.clone(), account_id.clone(), state, client)
            .await
            .expect("run_scan_batches failed");

        let conn = pool.get().await.unwrap();
        let cp = conn
            .interact(move |c| {
                get_checkpoint(c, "historical_scan", &account_id)
                    .unwrap()
                    .unwrap()
            })
            .await
            .unwrap();

        assert_eq!(cp.status, "completed");
        let final_state: ScanCheckpointState =
            serde_json::from_str(&cp.checkpoint_state_json).unwrap();

        assert_eq!(final_state.processed_count, 12);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_overlapping_scan_dedupes_at_observation_layer() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test_scan_dedupe.db");
        let pool = init_db(db_path.clone()).await.expect("DB init failed");

        let msg_id = "msg_dup_123".to_string();
        let fingerprint = format!("hist_scan_{}", msg_id);

        let row = crate::db::transaction_observations::TransactionObservationsRow {
            id: Uuid::new_v4().to_string(),
            canonical_transaction_id: None,
            source_pipeline: Some("gmail_transaction".to_string()),
            source_record_id: Some(msg_id.clone()),
            source_message_id: Some(msg_id.clone()),
            source_thread_id: None,
            statement_id: None,
            statement_entry_id: None,
            instrument_id: None,
            direction: None,
            amount: None,
            amount_minor: Some(100),
            currency: None,
            event_time: None,
            event_time_confidence: None,
            posting_date: None,
            merchant_raw: Some("Test Merchant".to_string()),
            merchant_normalized: None,
            reference_id: None,
            original_amount_minor: None,
            original_currency: None,
            exchange_rate: None,
            balance_after_transaction: None,
            timezone_at_ingestion: None,
            fingerprint: Some(fingerprint.clone()),
            extraction_method: Some("historical_scan".to_string()),
            confidence_score: None,
            raw_payload_json: None,
            parser_version: None,
            emi_total_installments: None,
            emi_installment_number: None,
            emi_original_amount_minor: None,
            channel: None,
            counterparty_kind: None,
            counterparty_vpa: None,
            counterparty_account: None,
            is_deleted: false,
            created_at: Some(Utc::now().naive_utc()),
            updated_at: Some(Utc::now().naive_utc()),
            rfc822_message_id: None,
        };

        let conn = pool.get().await.unwrap();
        conn.interact({
            let row = row.clone();
            move |c| crate::db::transaction_observations::insert_observation(c, &row).unwrap()
        })
        .await
        .unwrap();

        let res = conn
            .interact({
                let row2 = row.clone();
                move |c| crate::db::transaction_observations::insert_observation(c, &row2)
            })
            .await
            .unwrap();

        assert!(res.is_err());

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
