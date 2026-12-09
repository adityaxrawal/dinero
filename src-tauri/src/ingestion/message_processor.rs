//! Processes one message end to end.
//!
//! The per-message pipeline: extract metadata, sanitise the body, classify it,
//! run extraction, and emit an observation, a mandate event, or nothing at all.
//!
//! Its result type distinguishes those outcomes explicitly, because "not a
//! financial message" is a successful, expected result rather than a failure --
//! most of a mailbox is not financial, and treating that as an error would make
//! the failure counts meaningless.
use crate::db::audit_log::{self, AuditLogRow};
use crate::ingestion::content_classifier::{ContentClass, ContentClassifier};
use crate::ingestion::gmail_client::{FetchFormat, GmailClient, Message};
use crate::ingestion::mime_sanitization::{extract_body_and_attachments, ExtractedMessage};
use crate::ingestion::scan_db_batcher::ScanDbBatcher;
use crate::ingestion::verified_senders::{SenderValidator, SenderVerificationResult};
use anyhow::Result;
use chrono::Utc;
use deadpool_sqlite::Pool;
use regex::Regex;
use serde_json::json;
use std::sync::{Arc, OnceLock};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use uuid::Uuid;

pub type ScanBatcherHandle = Arc<Mutex<ScanDbBatcher>>;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum MandateEventType {
    Registration,
    Cancellation,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EmailMetadata {
    pub sender: String,
    pub recipient: String,
    pub subject: String,
    pub date: String,
    pub snippet: String,
    pub html: Option<String>,
    pub sender_email: Option<String>,
    pub sender_domain: Option<String>,
    pub recipient_email: Option<String>,
    pub recipient_domain: Option<String>,
    /// The RFC 822 Message-ID header (audit N-F4). Defaulted so jobs persisted
    /// before it existed still load.
    #[serde(default)]
    pub rfc822_message_id: Option<String>,
    /// The Gmail message id, when known. Stored on a statement that waits for
    /// a password so a cancelled scan's rollback can find it (gap F4).
    #[serde(default)]
    pub gmail_message_id: Option<String>,
    /// The bank Gate 1 verified this sender as. Used only as a pre-filled hint
    /// when a statement from this email shows no issuer (audit F8-1/P3-K);
    /// the user still confirms it.
    #[serde(default)]
    pub bank_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProcessResult {
    TransactionAlert(
        ExtractedMessage,
        Box<crate::extraction::ladder::ExtractionResult>,
        EmailMetadata,
    ),
    StatementEmail(ExtractedMessage, Option<EmailMetadata>),
    MandateEvent(
        ExtractedMessage,
        crate::extraction::mandate_extractor::MandateExtraction,
        MandateEventType,
    ),
    EnqueuedForEnrichment,
    /// Filed in the review queue (Gate 3 failed); callers notify the UI.
    SentToReview,
}

pub struct MessageProcessor;

/// Longest snippet kept on an ignore record.
///
/// The "snippet" for a message whose body was fetched is the whole body, and an
/// ignore record exists only so a rescan can skip the message cheaply -- storing
/// entire message bodies there bloats the table and spreads the body text into a
/// second place for no benefit.
const IGNORED_SNIPPET_MAX_CHARS: usize = 500;

/// The shared sender validator, built once.
///
/// Holds the compiled registry, so it is not rebuilt per message during a scan.
/// Where a newly filed review entry starts.
#[derive(Clone, Copy)]
pub(crate) enum ReviewRoute {
    /// Visible in the review queue now.
    Review,
    /// Visible now, and flagged `review_only` in the observation's payload:
    /// the sender cannot be trusted (audit E-3 / N-E1), so neither the LLM
    /// nor a re-check may ever book it, only pre-fill it.
    ReviewOnlySender,
    /// Hidden behind an LLM job, written in the same transaction; it shows in
    /// the review queue only if the model's verdict leaves it there.
    AwaitLlm { internal_date_seconds: Option<i64> },
}

/// A message that reached Gate 3 without a bookable result.
struct Incomplete<'a> {
    pool: &'a Pool,
    scan_batcher: Option<&'a ScanBatcherHandle>,
    message_id: &'a str,
    obs: crate::extraction::ladder::ExtractionResult,
    /// Why the rule layers could not book it.
    reason: &'a str,
    body_text: &'a str,
    email_meta: &'a EmailMetadata,
    bank_name: &'a str,
    internal_date_seconds: Option<i64>,
    review_only: bool,
    app_dir: Option<&'a std::path::Path>,
    layer6_tx: Option<&'a tokio::sync::mpsc::Sender<crate::ingestion::queues::Layer6Job>>,
    full_msg: &'a Message,
}

pub(crate) fn get_sender_validator() -> &'static SenderValidator {
    static VALIDATOR: OnceLock<SenderValidator> = OnceLock::new();
    VALIDATOR.get_or_init(SenderValidator::new)
}

/// Where the scan log for a decision is written.
///
/// Under the app data directory rather than the process working directory: a
/// bundled application is launched with the working directory set somewhere it
/// cannot write, where the append fails silently and the log the "view source"
/// screen reads back never exists at all.
/// Debug scan logs rotate at this size, keeping one previous file.
const SCAN_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

pub fn scan_log_path(app_dir: Option<&std::path::Path>, decision: &str) -> std::path::PathBuf {
    // Emails waiting for the local AI are neither selected nor rejected, so
    // they get their own file (audit P3-N).
    let name = match decision {
        "SELECTED" => "email_scan_selected.log",
        "PENDING" => "email_scan_pending.log",
        _ => "email_scan_rejected.log",
    };
    match app_dir {
        Some(dir) => dir.join(name),
        None => std::path::PathBuf::from(name),
    }
}

/// Whether a message already has a final outcome, so a rescan can skip it.
pub(crate) fn message_already_processed(
    c: &rusqlite::Connection,
    message_id: &str,
) -> Result<bool, rusqlite::Error> {
    for sql in [
        "SELECT 1 FROM ignored_messages WHERE message_id = ?1",
        "SELECT 1 FROM transaction_observations WHERE source_pipeline = 'gmail_transaction' AND source_record_id = ?1",
        "SELECT 1 FROM statements WHERE source_message_id = ?1",
        "SELECT 1 FROM processed_messages WHERE message_id = ?1",
    ] {
        if c.prepare_cached(sql)?.exists([message_id])? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl MessageProcessor {
    /// Processes one message end to end.
    ///
    /// The per-message pipeline: verify the sender, sanitise the body, classify the
    /// content, extract, and emit an observation, a mandate event, or nothing.
    ///
    /// Returning "not financial" is a success, not a failure -- most of a mailbox is
    /// not financial, and counting that as an error would make the failure statistics
    /// meaningless.
    async fn is_message_already_processed(pool: &Pool, message_id: &str) -> bool {
        let msg_id_owned = message_id.to_string();
        if let Ok(conn) = pool.get().await {
            let exists = conn
                .interact(move |c| message_already_processed(c, &msg_id_owned))
                .await;
            if let Ok(Ok(true)) = exists {
                return true;
            }
        }
        false
    }

    pub async fn process_message(
        pool: &Pool,
        client: &GmailClient,
        message_id: &str,
        app_dir: Option<std::path::PathBuf>,
        layer6_tx: Option<tokio::sync::mpsc::Sender<crate::ingestion::queues::Layer6Job>>,
        scan_batcher: Option<&ScanBatcherHandle>,
    ) -> Result<Option<ProcessResult>> {
        let mut trace = crate::logging::EmailTrace::new(message_id);

        if Self::is_message_already_processed(pool, message_id).await {
            trace.info(format!(
                "  ↳ ⏭️ Skipped: Email ID {} has already been processed or ignored.",
                message_id
            ));
            return Ok(None);
        }

        // The user marked this email "I missed this" (plan F2 loop): the
        // content gates read it as a transaction; the worst case is review.
        let user_marked = match pool.get().await {
            Ok(conn) => {
                let id = message_id.to_string();
                conn.interact(move |c| crate::db::ignored_messages::is_marked_missed(c, &id))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(false)
            }
            Err(_) => false,
        };

        trace.info(format!(
            "  ↳ 📥 Fetching message (Gate 1 reads its headers) for Email ID: {}",
            message_id
        ));

        // One `format=full` request per message. Headers and snippet are enough
        // for Gates 1 and 2a, but a separate metadata request first cost a second
        // round trip for every message that passed (audit L4).
        let metadata_msg = client.fetch_message(message_id, FetchFormat::Full).await?;

        let sender_domain = Self::extract_sender_domain(&metadata_msg);

        let (approved_senders, bank_overrides) = match &sender_domain {
            Some(_domain) => {
                let conn = pool.get().await?;
                conn.interact(move |c| {
                    let approved = crate::db::sender_reputation::select_approved_domains(c)
                        .unwrap_or_default();
                    let overrides =
                        crate::db::sender_bank_overrides::select_active(c).unwrap_or_default();
                    (approved, overrides)
                })
                .await
                .unwrap_or((Vec::new(), Vec::new()))
            }
            None => (Vec::new(), Vec::new()),
        };

        // A sender the user approved but the registry does not verify is
        // still read, but what it yields goes to review, never straight to
        // the ledger (audit E-3, owner decision).
        // So is mail Gmail's own authentication cannot tie to the From domain
        // (no trusted Authentication-Results, or no DMARC header.from): owner
        // decision, audit N-E1.
        let review_only = sender_domain.as_deref().is_some_and(|domain| {
            Self::is_review_only_sender(domain, &approved_senders)
                || metadata_msg
                    .payload
                    .as_ref()
                    .and_then(|p| p.headers.as_deref())
                    .is_none_or(|h| crate::ingestion::auth_results::sender_unverifiable(h, domain))
        });
        let review_only_reason = Self::review_only_reason(sender_domain.as_deref());
        let gate_result =
            Self::evaluate_metadata_gate(&metadata_msg, &approved_senders, &bank_overrides);

        if let Some(domain) = &sender_domain {
            let tag = Self::classification_tag(&gate_result).to_string();
            let is_rejection_candidate = matches!(
                gate_result,
                SenderVerificationResult::UnverifiedReject(_)
                    | SenderVerificationResult::SpoofReject(_)
            ) && Self::subject_looks_like_transaction(&metadata_msg);

            if let Some(batcher) = scan_batcher {
                batcher
                    .lock()
                    .await
                    .record_sighting(domain, &tag, is_rejection_candidate);
            } else {
                let domain_owned = domain.clone();
                if let Ok(conn) = pool.get().await {
                    let _ = conn
                        .interact(move |c| -> anyhow::Result<()> {
                            crate::db::sender_reputation::record_sighting(c, &domain_owned, &tag)?;
                            if is_rejection_candidate {
                                crate::db::sender_reputation::record_rejection_candidate(
                                    c,
                                    &Uuid::new_v4().to_string(),
                                    &domain_owned,
                                    &domain_owned,
                                    "transaction_candidate",
                                )?;
                            }
                            Ok(())
                        })
                        .await;
                }
            }
        }

        let current_bank_name = match gate_result {
            SenderVerificationResult::VerifiedTransactionCandidate(bank_name)
            | SenderVerificationResult::VerifiedStatementCandidate(bank_name) => bank_name,
            SenderVerificationResult::VerifiedNoise => {
                crate::ingestion::gmail_telemetry::gmail_telemetry().record_gate_rejection("gate1");
                Self::append_to_scan_log(
                    app_dir.as_deref(),
                    message_id,
                    "REJECTED",
                    "gate1_verified_noise",
                    Some(&metadata_msg),
                    None,
                )
                .await;
                let metadata_subject = Self::header_value(&metadata_msg, "subject");
                let metadata_snippet = metadata_msg.snippet.clone().unwrap_or_default();
                Self::record_skipped(
                    pool,
                    scan_batcher,
                    message_id,
                    None,
                    &metadata_subject,
                    &metadata_snippet,
                    "gate1_verified_noise",
                    sender_domain.as_deref(),
                    "sender",
                )
                .await;
                trace.info(format!(
                    "  ↳ ❌ Gate 1 Rejected (Verified Noise): Sender {:?} does not send actionable emails.",
                    sender_domain
                ));
                trace.info(format!("       Rejected Subject: {}", metadata_subject));
                trace.info(format!("       Rejected Snippet: {}", metadata_snippet));
                return Ok(None);
            }
            SenderVerificationResult::UnverifiedReject(reason)
            | SenderVerificationResult::SpoofReject(reason) => {
                crate::ingestion::gmail_telemetry::gmail_telemetry().record_gate_rejection("gate1");
                Self::log_rejection(pool, scan_batcher, message_id, &reason).await?;
                Self::append_to_scan_log(
                    app_dir.as_deref(),
                    message_id,
                    "REJECTED",
                    &reason,
                    Some(&metadata_msg),
                    None,
                )
                .await;
                let metadata_subject = Self::header_value(&metadata_msg, "subject");
                let metadata_snippet = metadata_msg.snippet.clone().unwrap_or_default();
                Self::record_skipped(
                    pool,
                    scan_batcher,
                    message_id,
                    None,
                    &metadata_subject,
                    &metadata_snippet,
                    &reason,
                    sender_domain.as_deref(),
                    "sender",
                )
                .await;
                trace.info(format!("  ↳ ❌ Gate 1 Rejected: {}", reason));
                trace.info(format!("       Rejected Subject: {}", metadata_subject));
                trace.info(format!("       Rejected Snippet: {}", metadata_snippet));
                return Ok(None);
            }
        };

        trace.info(format!(
            "  ↳ ✅ Gate 1 Passed: Identified Sender as '{}'. Evaluating fast Content Class...",
            current_bank_name
        ));

        let metadata_subject = Self::header_value(&metadata_msg, "subject");
        let metadata_snippet = metadata_msg.snippet.clone().unwrap_or_default();
        let fast_class = ContentClassifier::classify(&metadata_subject, &metadata_snippet);
        if !user_marked && !Self::gate2a_needs_full_body(&fast_class) {
            crate::ingestion::gmail_telemetry::gmail_telemetry().record_gate_rejection("gate2a");
            let reason = format!("gate2a_reject_{:?}", fast_class);
            if !matches!(fast_class, ContentClass::Noise) {
                Self::log_rejection(pool, scan_batcher, message_id, &reason).await?;
            }
            Self::record_skipped(
                pool,
                scan_batcher,
                message_id,
                Some(&current_bank_name),
                &metadata_subject,
                &metadata_snippet,
                &reason,
                sender_domain.as_deref(),
                "content",
            )
            .await;
            Self::append_to_scan_log(
                app_dir.as_deref(),
                message_id,
                "REJECTED",
                &reason,
                Some(&metadata_msg),
                None,
            )
            .await;
            trace.info(format!(
                "  ↳ ❌ Gate 2a Rejected: Subject/Snippet indicated '{:?}' rather than transactional content.",
                fast_class
            ));
            trace.info(format!("       Rejected Subject: {}", metadata_subject));
            trace.info(format!("       Rejected Snippet: {}", metadata_snippet));
            return Ok(None);
        }

        trace.info(format!(
            "  ↳ ✅ Gate 2a Passed: Content class is {:?}. Reading the email body...",
            fast_class
        ));

        let full_msg = metadata_msg;

        let mut subject = String::new();
        let mut sender = String::new();
        let mut recipient = String::new();
        let mut date = String::new();
        let mut rfc822_message_id: Option<String> = None;

        if let Some(payload) = &full_msg.payload {
            if let Some(headers) = &payload.headers {
                for header in headers {
                    if header.name.eq_ignore_ascii_case("subject") {
                        subject = header.value.clone();
                    } else if header.name.eq_ignore_ascii_case("from") {
                        sender = header.value.clone();
                    } else if header.name.eq_ignore_ascii_case("to") {
                        recipient = header.value.clone();
                    } else if header.name.eq_ignore_ascii_case("date") {
                        date = header.value.clone();
                    } else if header.name.eq_ignore_ascii_case("message-id") {
                        // Identical in every inbox the email reached (audit N-F4).
                        rfc822_message_id =
                            Some(header.value.trim().to_string()).filter(|v| !v.is_empty());
                    }
                }
            }
        }

        let mut body_string = String::new();
        let extracted_opt = if let Some(payload) = &full_msg.payload {
            let ext = extract_body_and_attachments(payload);
            body_string = ext.text_body.clone().unwrap_or_default();
            Some(ext)
        } else {
            None
        };

        let snippet_text = if !body_string.trim().is_empty() {
            body_string.clone()
        } else {
            full_msg.snippet.clone().unwrap_or_default()
        };

        let html_for_display = extracted_opt
            .as_ref()
            .and_then(|ext| ext.html_body.as_deref())
            .map(crate::ingestion::mime_sanitization::sanitize_html_for_display);

        let (sender_email, sender_domain) = Self::extract_email_and_domain(&sender);
        let (recipient_email, recipient_domain) = Self::extract_email_and_domain(&recipient);

        let email_meta = EmailMetadata {
            sender,
            recipient,
            subject: subject.clone(),
            date,
            snippet: snippet_text,
            html: html_for_display,
            sender_email,
            sender_domain,
            recipient_email,
            recipient_domain,
            rfc822_message_id,
            gmail_message_id: None,
            bank_name: Some(current_bank_name.clone()),
        };

        if let Some(extracted) = extracted_opt {
            let body_text = body_string.as_str();

            let content_class = match ContentClassifier::classify(&subject, body_text) {
                // Unknown is a lack of evidence, not evidence of "not a
                // transaction" (I1, D3). With an amount and an instrument
                // named, the ladder and gate 3 decide; at worst it is
                // reviewed, or the local AI says it is not a transaction.
                ContentClass::Unknown
                    if ContentClassifier::has_money_signal(&subject, body_text) =>
                {
                    trace.info("  ↳ ℹ️ Gate 2: no known transaction wording, but an amount and an instrument are named. Extracting.");
                    ContentClass::TransactionAlert
                }
                other if user_marked && !Self::content_class_may_be_transactional(&other) => {
                    trace.info(
                        "  ↳ ℹ️ Gate 2: the user marked this email as a transaction. Extracting.",
                    );
                    ContentClass::TransactionAlert
                }
                other => other,
            };

            match content_class {
                ContentClass::Otp
                | ContentClass::Marketing
                | ContentClass::Kyc
                | ContentClass::Reminder => {
                    crate::ingestion::gmail_telemetry::gmail_telemetry()
                        .record_gate_rejection("gate2");
                    let reason = format!("gate2_reject_{:?}", content_class);
                    Self::log_rejection(pool, scan_batcher, message_id, &reason).await?;
                    Self::record_skipped(
                        pool,
                        scan_batcher,
                        message_id,
                        Some(&current_bank_name),
                        &subject,
                        &email_meta.snippet,
                        &reason,
                        email_meta.sender_domain.as_deref(),
                        "content",
                    )
                    .await;
                    Self::append_to_scan_log(
                        app_dir.as_deref(),
                        message_id,
                        "REJECTED",
                        &reason,
                        Some(&full_msg),
                        Some(body_text),
                    )
                    .await;
                    trace.info(format!(
                        "  ↳ ❌ Gate 2 Rejected: Full body analysis indicated '{:?}' rather than transactional content.",
                        content_class
                    ));
                    trace.info(format!("       Rejected Subject: {}", subject));
                    trace.info(format!("       Rejected Snippet: {}", email_meta.snippet));
                    return Ok(None);
                }
                ContentClass::Noise | ContentClass::ServiceNotice | ContentClass::Unknown => {
                    crate::ingestion::gmail_telemetry::gmail_telemetry()
                        .record_gate_rejection("gate2");
                    let reason = format!("gate2_reject_{:?}", content_class);
                    Self::record_skipped(
                        pool,
                        scan_batcher,
                        message_id,
                        Some(&current_bank_name),
                        &subject,
                        &email_meta.snippet,
                        &reason,
                        email_meta.sender_domain.as_deref(),
                        "content",
                    )
                    .await;
                    Self::append_to_scan_log(
                        app_dir.as_deref(),
                        message_id,
                        "REJECTED",
                        &reason,
                        Some(&full_msg),
                        Some(body_text),
                    )
                    .await;
                    trace.info(format!(
                        "  ↳ ❌ Gate 2 Rejected: Full body analysis indicated '{:?}' rather than transactional content.",
                        content_class
                    ));
                    trace.info(format!("       Rejected Subject: {}", subject));
                    trace.info(format!("       Rejected Snippet: {}", email_meta.snippet));
                    return Ok(None);
                }
                ContentClass::StatementEmail => {
                    Self::append_to_scan_log(
                        app_dir.as_deref(),
                        message_id,
                        "SELECTED",
                        "statement_email",
                        Some(&full_msg),
                        Some(body_text),
                    )
                    .await;
                    trace.info("  ↳ ✅ Gate 2 Passed: Full body confirmed as StatementEmail. Routing to Statement processing.");
                    return Ok(Some(ProcessResult::StatementEmail(
                        extracted,
                        Some(email_meta),
                    )));
                }
                ContentClass::MandateRegistration | ContentClass::MandateCancellation => {
                    let event_type = if content_class == ContentClass::MandateRegistration {
                        MandateEventType::Registration
                    } else {
                        MandateEventType::Cancellation
                    };
                    trace.info(format!(
                        "  ↳ ✅ Gate 2 Passed: Full body confirmed as {:?}. Extracting mandate fields...",
                        event_type
                    ));
                    // Same debug trace as transaction alerts (N-C1): without it
                    // a mandate that fails to match cannot be diagnosed (U-14).
                    trace.info(format!("       Subject: {}", subject));
                    trace.info(format!("       Snippet: {}", email_meta.snippet));
                    let mandate_fields =
                        crate::extraction::mandate_extractor::bank_mandate_template(
                            &current_bank_name,
                            body_text,
                        )
                        .or_else(|| {
                            crate::extraction::mandate_extractor::extract_mandate_fields(
                                &current_bank_name,
                                body_text,
                            )
                        });
                    match mandate_fields {
                        Some(extraction) => {
                            Self::append_to_scan_log(
                                app_dir.as_deref(),
                                message_id,
                                "SELECTED",
                                "mandate_event",
                                Some(&full_msg),
                                Some(body_text),
                            )
                            .await;
                            // Recorded so rescans skip it; the mandate job itself
                            // is persisted until processed (H4).
                            if let Ok(conn) = pool.get().await {
                                let msg_id = message_id.to_string();
                                let _ = conn
                                    .interact(move |c| {
                                        crate::db::processed_messages::record(
                                            c,
                                            &msg_id,
                                            "mandate_event",
                                        )
                                    })
                                    .await;
                            }
                            return Ok(Some(ProcessResult::MandateEvent(
                                extracted, extraction, event_type,
                            )));
                        }
                        None => {
                            crate::ingestion::gmail_telemetry::gmail_telemetry()
                                .record_gate_rejection("gate3");
                            Self::log_rejection(
                                pool,
                                scan_batcher,
                                message_id,
                                "mandate_missing_merchant",
                            )
                            .await?;
                            Self::append_to_scan_log(
                                app_dir.as_deref(),
                                message_id,
                                "REJECTED",
                                "mandate_missing_merchant",
                                Some(&full_msg),
                                Some(body_text),
                            )
                            .await;
                            return Ok(None);
                        }
                    }
                }
                ContentClass::TransactionAlert | ContentClass::BalanceUpdate => {
                    trace.info(format!(
                        "  ↳ ✅ Gate 2 Passed: Full body confirmed as {:?}. Running Extraction Ladder...",
                        content_class
                    ));
                    // Logged for every laddered email, booked or not (debug
                    // trace only, owner decision N-C1): without it a booked
                    // transaction could not be checked against its email
                    // (audit P3-N).
                    trace.info(format!("       Subject: {}", subject));
                    trace.info(format!("       Snippet: {}", email_meta.snippet));
                    let internal_date_seconds =
                        Self::internal_date_fallback(&full_msg.internal_date);
                    let mut _layer6_timed_out_unused = false;
                    let extracted_data = crate::extraction::ladder::run_extraction_ladder(
                        pool,
                        &current_bank_name,
                        body_text,
                        app_dir.clone(),
                        false,
                        internal_date_seconds,
                        &mut _layer6_timed_out_unused,
                        &mut trace,
                    )
                    // An error is a failed message (recorded for retry by the
                    // caller), not "nothing extracted" (audit A-11).
                    .await?;

                    // Balance-only mail is not a transaction: it updates the
                    // account's balance and stops here (owner decision Q-3; it
                    // used to be booked as a zero-amount ledger row).
                    if content_class == ContentClass::BalanceUpdate {
                        Self::record_balance_update(pool, extracted_data.as_ref()).await;
                        Self::log_rejection(pool, scan_batcher, message_id, "balance_update")
                            .await?;
                        Self::append_to_scan_log(
                            app_dir.as_deref(),
                            message_id,
                            "REJECTED",
                            "balance_update",
                            Some(&full_msg),
                            Some(body_text),
                        )
                        .await;
                        trace.info("  ↳ ℹ️ Balance update: recorded on the account (if identified), not booked.");
                        return Ok(None);
                    }

                    if let Some(mut obs) = extracted_data {
                        if obs.event_time.is_none() {
                            obs.event_time = Self::internal_date_fallback(&full_msg.internal_date);
                        }

                        if let Some(dest_account) =
                            Self::self_transfer_destination_account(obs.merchant_raw.as_deref())
                        {
                            obs.merchant_label =
                                Some(format!("Internal Transfer (A/c {dest_account})"));
                        }

                        // A card-bill payment names the card's product as its
                        // "merchant"; label it for what it is (audit H5).
                        if crate::extraction::ladder::is_card_bill_payment(body_text) {
                            obs.merchant_label = Some("Credit card payment".to_string());
                        }

                        Self::clean_merchant(&mut obs, body_text);
                        if obs.merchant_raw.is_none() && obs.merchant_label.is_none() {
                            obs.merchant_label = crate::extraction::counterparty::fallback_label(
                                obs.direction.as_deref(),
                                obs.counterparty_account.as_deref(),
                                obs.counterparty_vpa.as_deref(),
                            );
                        }

                        let confident =
                            crate::extraction::ladder::meets_confidence_floor(obs.confidence_score);
                        if obs.passes_gate3() && confident && !review_only {
                            trace.info("  ↳ ✅ Gate 3 Passed: All mandatory fields present. Routing to Transaction Queue.");
                            trace.info("       Booked Extraction Data:");
                            for line in format!("{:#?}", obs).lines() {
                                trace.info(format!("         {}", line));
                            }
                            Self::append_to_scan_log(
                                app_dir.as_deref(),
                                message_id,
                                "SELECTED",
                                "transaction_alert",
                                Some(&full_msg),
                                Some(body_text),
                            )
                            .await;
                            Self::learn_from_booking(pool, &current_bank_name, body_text, &obs)
                                .await;
                            return Ok(Some(ProcessResult::TransactionAlert(
                                extracted,
                                Box::new(obs),
                                email_meta.clone(),
                            )));
                        } else {
                            crate::ingestion::gmail_telemetry::gmail_telemetry()
                                .record_gate_rejection("gate3");
                            let reason = if obs.passes_gate3() && confident {
                                review_only_reason
                            } else if obs.passes_gate3() {
                                "low_confidence"
                            } else {
                                Self::gate3_failure_reason(&obs)
                            };
                            // Where it really goes (audit P3-N): the local AI
                            // queue, unless the sender is review-only.
                            let destination =
                                if !review_only && app_dir.is_some() && layer6_tx.is_some() {
                                    "the local AI queue"
                                } else {
                                    "the Review Inbox"
                                };
                            trace.info(format!(
                                "  ↳ ❌ Gate 3 Failed: {}. Routing to {}.",
                                reason, destination
                            ));
                            trace.info("       Rejected Extraction Data:");
                            let debug_str = format!("{:#?}", obs);
                            for line in debug_str.lines() {
                                trace.info(format!("         {}", line));
                            }
                            return Self::file_incomplete(Incomplete {
                                pool,
                                scan_batcher,
                                message_id,
                                obs,
                                reason,
                                body_text,
                                email_meta: &email_meta,
                                bank_name: &current_bank_name,
                                internal_date_seconds,
                                review_only,
                                app_dir: app_dir.as_deref(),
                                layer6_tx: layer6_tx.as_ref(),
                                full_msg: &full_msg,
                            })
                            .await;
                        }
                    } else {
                        return Self::file_incomplete(Incomplete {
                            pool,
                            scan_batcher,
                            message_id,
                            obs: crate::extraction::ladder::ExtractionResult::default(),
                            reason: "extraction_failed",
                            body_text,
                            email_meta: &email_meta,
                            bank_name: &current_bank_name,
                            internal_date_seconds,
                            review_only,
                            app_dir: app_dir.as_deref(),
                            layer6_tx: layer6_tx.as_ref(),
                            full_msg: &full_msg,
                        })
                        .await;
                    }
                }
            }
        } else {
            Self::append_to_scan_log(
                app_dir.as_deref(),
                message_id,
                "REJECTED",
                "no_payload",
                Some(&full_msg),
                None,
            )
            .await;
        }

        Ok(None)
    }

    /// Files a transaction alert the rule layers could not complete.
    ///
    /// Mail from a review-only sender goes straight to review (audit E-3 /
    /// N-E1): its result is never booked, so enrichment cannot change where it
    /// ends up. Everything else waits for the LLM, hidden from the review queue
    /// until the model gives its verdict, whether or not a model can run yet
    /// (owner decision 2026-11-25). Only without a queue to hand it to (tests,
    /// replay tools) is it filed for review directly.
    async fn file_incomplete(m: Incomplete<'_>) -> Result<Option<ProcessResult>> {
        let llm = if m.review_only {
            None
        } else {
            m.app_dir.zip(m.layer6_tx)
        };
        let (reason, route) = match llm {
            Some(_) => (
                "pending_llm_enrichment",
                ReviewRoute::AwaitLlm {
                    internal_date_seconds: m.internal_date_seconds,
                },
            ),
            None if m.review_only => (m.reason, ReviewRoute::ReviewOnlySender),
            None => (m.reason, ReviewRoute::Review),
        };
        // Review row first, rejection second (audit N-A1): a recorded
        // rejection makes every later pass skip the message, so it must
        // never exist without the review row it points to.
        let ids = Self::record_unassigned_transaction(
            m.pool,
            m.message_id,
            m.obs,
            m.body_text,
            Some(m.email_meta),
            reason,
            Some(m.bank_name),
            route,
        )
        .await?;
        Self::log_rejection(m.pool, m.scan_batcher, m.message_id, reason).await?;
        // The job row was written with the review row; this only hands it to
        // a worker now (overflow is refilled from the table).
        let queued = match (&ids, llm) {
            (Some((observation_id, unassigned_id)), Some((dir, tx))) => {
                crate::ingestion::queues::offer_layer6_job(
                    tx,
                    crate::ingestion::queues::Layer6Job {
                        observation_id: observation_id.clone(),
                        unassigned_id: unassigned_id.clone(),
                        bank_name: m.bank_name.to_string(),
                        body_text: m.body_text.to_string(),
                        app_dir: dir.to_path_buf(),
                        internal_date_seconds: m.internal_date_seconds,
                    },
                );
                true
            }
            _ => false,
        };
        Self::append_to_scan_log(
            m.app_dir,
            m.message_id,
            if queued { "PENDING" } else { "REJECTED" },
            if queued { reason } else { m.reason },
            Some(m.full_msg),
            Some(m.body_text),
        )
        .await;
        Ok(if queued {
            Some(ProcessResult::EnqueuedForEnrichment)
        } else {
            ids.is_some().then_some(ProcessResult::SentToReview)
        })
    }

    /// A result booked by the rule layers is evidence for or against the
    /// bank's learned templates (plan F5.2); best-effort.
    async fn learn_from_booking(
        pool: &Pool,
        bank: &str,
        body: &str,
        obs: &crate::extraction::ladder::ExtractionResult,
    ) {
        let Ok(conn) = pool.get().await else { return };
        let (bank, body, obs) = (bank.to_string(), body.to_string(), obs.clone());
        let producer = (obs.extraction_method == "learned_template")
            .then(|| obs.parser_version.clone())
            .flatten();
        let outcome = conn
            .interact(move |c| {
                crate::learning::templates::learn(
                    c,
                    &bank,
                    &body,
                    &obs,
                    None,
                    crate::learning::templates::Source::Template,
                    producer.as_deref(),
                )
            })
            .await;
        if let Ok(Err(e)) = outcome {
            tracing::warn!("Template learning failed: {e:#}");
        }
    }

    /// Drops a merchant the email does not contain, or one too generic to be
    /// a counterparty, so it routes as missing instead of being booked.
    /// Shared by the scan and the review re-check.
    pub(crate) fn clean_merchant(
        obs: &mut crate::extraction::ladder::ExtractionResult,
        body_text: &str,
    ) {
        Self::drop_merchant_not_in_source(obs, body_text);
        if let Some(raw) = obs.merchant_raw.clone() {
            let cleaned = crate::extraction::merchant_normalizer::strip_noise_tokens(&raw);
            if !crate::extraction::merchant_normalizer::is_plausible_merchant_name(&cleaned) {
                // The merchant is email content: debug builds only (audit N-C1).
                if cfg!(debug_assertions) {
                    tracing::debug!(
                        merchant_raw = %raw,
                        "Rejected generic merchant candidate; routing as missing counterparty"
                    );
                }
                obs.merchant_raw = None;
                // The kind was read with the rejected name; read it again.
                obs.counterparty_kind = None;
                crate::extraction::counterparty::annotate(obs, body_text);
            }
        }
    }

    /// Falls back to the message's own timestamp when no date was extracted.
    ///
    /// The delivery time is a reasonable approximation for an alert, which banks send
    /// within moments of the transaction.
    pub(crate) fn internal_date_fallback(internal_date: &Option<String>) -> Option<i64> {
        internal_date
            .as_ref()
            .and_then(|s| s.parse::<i64>().ok())
            .map(|ts_millis| ts_millis / 1000)
    }

    /// Detects a self-transfer and returns the destination account.
    ///
    /// Money moved between the user's own accounts is not spending, so recognising it
    /// prevents an internal transfer inflating the spending totals.
    pub(crate) fn self_transfer_destination_account(merchant_raw: Option<&str>) -> Option<String> {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            Regex::new(r"(?i)^(?:account|a/c|acct)\s*(?:no\.?|number|#)?\s*[Xx*\s\-.]*(\d{2,})$")
                .unwrap()
        });
        re.captures(merchant_raw?.trim())
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_string())
    }

    /// Records a balance-only update as a placeholder observation.
    ///
    /// Some alerts report a balance without any transaction. Keeping the balance is
    /// still useful, so it is stored without fabricating a transaction to attach it to.
    ///
    /// The placeholder is a display label only; `merchant_raw` is never
    /// invented (audit A-6).
    /// Drops a `merchant_raw` that is not an exact span of the message (Doc 12
    /// §6.4, audit A-6), so it is never stored as if the email said it.
    /// Layer 5 is exempt: its merchant comes from the matched statement entry.
    pub(crate) fn drop_merchant_not_in_source(
        obs: &mut crate::extraction::ladder::ExtractionResult,
        body_text: &str,
    ) {
        if obs.extraction_method == "layer5_statement_crossref" {
            return;
        }
        if obs
            .merchant_raw
            .as_deref()
            .is_some_and(|raw| !body_text.contains(raw))
        {
            tracing::warn!(
                method = %obs.extraction_method,
                "merchant_raw is not a span of the message; dropped"
            );
            obs.merchant_raw = None;
        }
    }

    /// Writes a balance-only alert's balance onto the account it names.
    /// Only an existing account matched on type, issuer and masked number is
    /// updated; nothing is created or guessed. An alert older than the balance
    /// already held is ignored, so a historical scan reading mail out of order
    /// can't roll the balance back (gap F20). Best effort: a failure only
    /// costs the balance, never the scan.
    pub(crate) async fn record_balance_update(
        pool: &Pool,
        extracted: Option<&crate::extraction::ladder::ExtractionResult>,
    ) {
        let Some(obs) = extracted else { return };
        let (Some(balance), Some(kind), Some(issuer), Some(masked)) = (
            obs.balance_after,
            obs.instrument_type.clone(),
            obs.issuer_name.clone(),
            obs.masked_identifier.clone(),
        ) else {
            return;
        };
        let as_of = obs
            .event_time
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string());
        let Ok(conn) = pool.get().await else { return };
        let _ = conn
            .interact(move |c| -> anyhow::Result<()> {
                if let Some(id) =
                    crate::db::instruments::find_instrument_by_key(c, &kind, &issuer, &masked)?
                {
                    crate::db::instruments::set_reported_balance(
                        c,
                        &id,
                        balance,
                        as_of.as_deref(),
                    )?;
                }
                Ok(())
            })
            .await;
    }

    // evaluate_mandatory_field_gate has been moved to ExtractionResult::passes_gate3

    /// Names precisely which part of gate 3 failed.
    ///
    /// Ordered by dependency: a missing amount is reported before a missing
    /// counterparty, because the amount is the more fundamental absence. The specific
    /// reason drives the diagnosis the user is shown in the unassigned queue.
    ///
    /// IMPORTANT: the arms here must exactly mirror what `passes_gate3()` in
    /// `ladder.rs` tests. Any field checked here that `passes_gate3` does not test
    /// is a lie — it names a failure reason for an observation that actually passed
    /// the gate. `event_time` and `confidence_score` are intentionally absent for
    /// that reason.
    pub(crate) fn gate3_failure_reason(
        obs: &crate::extraction::ladder::ExtractionResult,
    ) -> &'static str {
        let has_amount = obs.amount_minor.is_some();
        let has_entity = obs.has_counterparty();
        let has_instrument = obs.instrument_type.is_some()
            && obs.issuer_name.is_some()
            && obs.masked_identifier.is_some();
        match (has_amount, has_entity, has_instrument) {
            (false, _, _) => "gate3_failed:missing_amount",
            (true, false, _) => "gate3_failed:missing_counterparty",
            (true, true, false) => "gate3_failed:missing_instrument",
            (true, true, true) => "gate3_failed",
        }
    }

    /// Gate 1: verifies sender identity from message headers.
    ///
    /// Missing headers are an immediate rejection -- authenticity cannot be
    /// established without them, and an unverifiable sender is treated as untrusted
    /// rather than given the benefit of the doubt.
    pub(crate) fn evaluate_metadata_gate(
        msg: &Message,
        approved_senders: &[crate::db::sender_reputation::PendingSenderRow],
        bank_overrides: &[crate::db::sender_bank_overrides::SenderBankOverride],
    ) -> SenderVerificationResult {
        let headers = match &msg.payload {
            Some(payload) => match &payload.headers {
                Some(h) => h,
                None => return SenderVerificationResult::UnverifiedReject("No headers".into()),
            },
            None => return SenderVerificationResult::UnverifiedReject("No payload".into()),
        };

        // Exactly one From header: a message carrying two is rejected below,
        // so it can never be verified against one domain while its reputation
        // is recorded against the other (`extract_sender_domain` and
        // `header_value` read the first).
        let from_headers: Vec<_> = headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("from"))
            .collect();

        if from_headers.is_empty() {
            return SenderVerificationResult::UnverifiedReject(
                "Empty or missing From header".into(),
            );
        }

        if from_headers.len() > 1 {
            return SenderVerificationResult::SpoofReject(
                "Multiple From headers detected (RFC 5322 violation, possible header smuggling)"
                    .into(),
            );
        }

        let from_header = from_headers[0].value.as_str();

        if from_header.trim().is_empty() {
            return SenderVerificationResult::UnverifiedReject("Empty From header".into());
        }

        let (email, display_name) = Self::parse_from_header(from_header);

        let domain = Self::address_domain(&email).unwrap_or_default();
        let approved_match = if domain.is_empty() {
            None
        } else {
            approved_senders
                .iter()
                .find(|p| Self::normalize_domain(&p.domain) == domain)
        };

        // An unlisted subdomain of a registry bank that Gmail authenticated as
        // the bank's own mail is read as that bank (owner decision D2, U-18).
        let bank_subdomain = get_sender_validator()
            .parent_of_subdomain(&domain)
            .filter(|p| {
                crate::ingestion::auth_results::authenticated_within(headers, &domain, &p.domain)
            });

        let verify_result = if let Some(parent) = bank_subdomain {
            match parent.classification.as_str() {
                "transaction_candidate" => {
                    SenderVerificationResult::VerifiedTransactionCandidate(parent.bank_name.clone())
                }
                "statement_candidate" => {
                    SenderVerificationResult::VerifiedStatementCandidate(parent.bank_name.clone())
                }
                _ => SenderVerificationResult::VerifiedNoise,
            }
        } else if let Some(approved) = approved_match {
            match approved.classification.as_str() {
                "statement_candidate" => {
                    SenderVerificationResult::VerifiedStatementCandidate(approved.bank_name.clone())
                }
                _ => SenderVerificationResult::VerifiedTransactionCandidate(
                    approved.bank_name.clone(),
                ),
            }
        } else {
            get_sender_validator().verify_sender(&email, display_name.as_deref())
        };

        let verify_result = crate::ingestion::auth_results::apply_auth_results_check(
            verify_result,
            headers,
            &domain,
        );

        Self::apply_bank_override(verify_result, &domain, bank_overrides)
    }

    /// The review reason for a complete result from a review-only sender: a
    /// bank's new address (confirming it trusts the address, D2) or a sender
    /// the user approved.
    pub(crate) fn review_only_reason(domain: Option<&str>) -> &'static str {
        if domain.is_some_and(|d| get_sender_validator().parent_of_subdomain(d).is_some()) {
            "new_bank_address"
        } else {
            "unverified_sender"
        }
    }

    /// Whether a sender is trusted only by the user's approval, not by the
    /// verified registry: its mail is read, but goes to review (audit E-3).
    pub(crate) fn is_review_only_sender(
        domain: &str,
        approved_senders: &[crate::db::sender_reputation::PendingSenderRow],
    ) -> bool {
        let approved = approved_senders
            .iter()
            .any(|p| Self::normalize_domain(&p.domain) == Self::normalize_domain(domain));
        // A bank's unlisted subdomain: review-only until the user trusts it,
        // by confirming its first transaction or from Skipped emails (D2).
        if get_sender_validator().parent_of_subdomain(domain).is_some() {
            return !approved;
        }
        approved
            && !matches!(
                get_sender_validator().verify_sender(&format!("sender@{domain}"), None),
                SenderVerificationResult::VerifiedTransactionCandidate(_)
                    | SenderVerificationResult::VerifiedStatementCandidate(_)
            )
    }

    /// Applies a user-configured sender-to-bank override.
    ///
    /// The manual correction path, which takes precedence over automatic
    /// identification because the user has explicitly stated the truth.
    pub(crate) fn apply_bank_override(
        result: SenderVerificationResult,
        domain: &str,
        overrides: &[crate::db::sender_bank_overrides::SenderBankOverride],
    ) -> SenderVerificationResult {
        let domain = Self::normalize_domain(domain);
        if domain.is_empty() {
            return result;
        }
        // Both sides are normalised: the stored domain is whatever the user
        // typed, so comparing it raw makes an override with stray capitals or
        // surrounding whitespace silently never apply.
        let Some(o) = overrides
            .iter()
            .find(|o| Self::normalize_domain(&o.domain) == domain)
        else {
            return result;
        };
        match result {
            SenderVerificationResult::VerifiedTransactionCandidate(_) => {
                SenderVerificationResult::VerifiedTransactionCandidate(o.bank_name.clone())
            }
            SenderVerificationResult::VerifiedStatementCandidate(_) => {
                SenderVerificationResult::VerifiedStatementCandidate(o.bank_name.clone())
            }
            other => other,
        }
    }

    /// Canonical form of a domain, for comparing one against another.
    pub(crate) fn normalize_domain(domain: &str) -> String {
        use unicode_normalization::UnicodeNormalization;
        domain
            .trim()
            .trim_matches(|c| c == '[' || c == ']')
            .trim_end_matches('.')
            .trim()
            .to_lowercase()
            .nfkc()
            .collect::<String>()
    }

    /// The domain of an address, or `None` if it is not one well-formed address.
    ///
    /// Requiring exactly one `@` is what makes this safe to compare against the
    /// approved-sender and override tables. Taking the text after the *last* `@`
    /// instead would read `victim@evil.example@hdfcbank.net` as `hdfcbank.net`,
    /// handing a verified verdict to an address the bank never sent.
    pub(crate) fn address_domain(email: &str) -> Option<String> {
        let (_local, domain) = email.trim().split_once('@')?;
        if domain.contains('@') {
            return None;
        }
        let domain = Self::normalize_domain(domain);
        if domain.is_empty() {
            None
        } else {
            Some(domain)
        }
    }

    /// Extracts the sending domain from a message.
    pub(crate) fn extract_sender_domain(msg: &Message) -> Option<String> {
        let from_header = Self::header_value(msg, "from");
        if from_header.trim().is_empty() {
            return None;
        }
        let (email, _display_name) = Self::parse_from_header(&from_header);
        Self::address_domain(&email)
    }

    /// Parses an address and domain out of a header value.
    ///
    /// Strips a leading `From:`/`To:` label, which appears when the value comes from
    /// a forwarded or re-serialised message rather than a raw header.
    pub fn extract_email_and_domain(header_val: &str) -> (Option<String>, Option<String>) {
        let mut trimmed = header_val.trim();
        if trimmed.is_empty() {
            return (None, None);
        }
        if let Some(rest) = trimmed
            .strip_prefix("From:")
            .or_else(|| trimmed.strip_prefix("from:"))
            .or_else(|| trimmed.strip_prefix("To:"))
            .or_else(|| trimmed.strip_prefix("to:"))
        {
            trimmed = rest.trim();
        }

        // Angle brackets are honoured before splitting on a comma. A display
        // name may legitimately contain one -- `"Doe, John" <j@d.example>` --
        // and splitting first leaves `"Doe`, which has no address in it at all.
        let raw_email = Self::first_angle_addr(trimmed)
            .unwrap_or_else(|| trimmed.split(',').next().unwrap_or(trimmed))
            .trim();

        let email_clean = raw_email
            .trim_matches(|c| c == '"' || c == '\'' || c == ' ')
            .to_lowercase();
        if email_clean.is_empty() || !email_clean.contains('@') {
            return (None, None);
        }

        let domain = Self::address_domain(&email_clean);
        (Some(email_clean), domain)
    }

    /// The text inside the first `<...>` pair, if there is one.
    ///
    /// Bounded by the first `>` after the opening bracket rather than the last
    /// one in the string, so a header listing several recipients yields the
    /// first address instead of everything between the outermost brackets.
    ///
    /// A `<` inside a quoted display name or a `( )` comment is not an
    /// address (RFC 5322 §3.2.4-3.2.5): `"HDFC <alerts@hdfcbank.net>"
    /// <x@evil.example>` is from evil.example, not hdfcbank.net (audit N-E1).
    fn first_angle_addr(value: &str) -> Option<&str> {
        let (mut in_quote, mut comment_depth, mut escaped) = (false, 0usize, false);
        let mut start = None;
        for (i, c) in value.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match c {
                '\\' if in_quote || comment_depth > 0 => escaped = true,
                '"' if comment_depth == 0 => in_quote = !in_quote,
                '(' if !in_quote => comment_depth += 1,
                ')' if !in_quote && comment_depth > 0 => comment_depth -= 1,
                '<' if !in_quote && comment_depth == 0 => {
                    start = Some(i + 1);
                    break;
                }
                _ => {}
            }
        }
        let start = start?;
        let end = value[start..].find('>')? + start;
        Some(&value[start..end])
    }

    /// Whether a content class could plausibly describe a transaction.
    /// Whether gate 2a must fetch the full body rather than reject on the
    /// subject and Gmail snippet alone. The snippet is cut at ~200 characters,
    /// often before the verb ("Rs.91.54 has been" -- scan verification
    /// 2026-12-01), so Unknown means "cannot tell yet", never "not a
    /// transaction". Only a positive non-transaction class is rejected here;
    /// a service notice is judged on the full body too, where the money
    /// signal that rules it out may sit past the snippet (plan F6.4).
    pub(crate) fn gate2a_needs_full_body(class: &ContentClass) -> bool {
        Self::content_class_may_be_transactional(class)
            || matches!(class, ContentClass::Unknown | ContentClass::ServiceNotice)
    }

    fn content_class_may_be_transactional(class: &ContentClass) -> bool {
        matches!(
            class,
            ContentClass::TransactionAlert
                | ContentClass::BalanceUpdate
                | ContentClass::StatementEmail
                | ContentClass::MandateRegistration
                | ContentClass::MandateCancellation
        )
    }

    /// Records a skipped email: a rescan skips it cheaply, and it is listed
    /// under Settings > Skipped emails for its 30-day window (owner decision
    /// Q-8), with the sender domain so a wrongly rejected sender can be trusted.
    #[allow(clippy::too_many_arguments)]
    async fn record_skipped(
        pool: &Pool,
        scan_batcher: Option<&ScanBatcherHandle>,
        message_id: &str,
        bank_name: Option<&str>,
        subject: &str,
        snippet: &str,
        reason: &str,
        sender_domain: Option<&str>,
        gate: &str,
    ) {
        // Truncated here rather than at each call site: the gate-2 path passes
        // the message body, which is the whole email once a body has been
        // fetched, and an ignore record only has to identify the message.
        let snippet: String = snippet.chars().take(IGNORED_SNIPPET_MAX_CHARS).collect();
        let snippet = snippet.as_str();
        if let Some(batcher) = scan_batcher {
            batcher.lock().await.record_ignored(
                message_id,
                bank_name,
                reason,
                subject,
                snippet,
                sender_domain,
                gate,
            );
            return;
        }
        let row = crate::db::ignored_messages::IgnoredMessageRow::new(
            message_id, bank_name, reason, subject, snippet,
        )
        .with_source(sender_domain, gate);
        if let Ok(conn) = pool.get().await {
            let _ = conn
                .interact(move |c| crate::db::ignored_messages::insert(c, &row))
                .await;
        }
    }

    /// Reads one header value from a message, or empty if absent.
    pub(crate) fn header_value(msg: &Message, name: &str) -> String {
        msg.payload
            .as_ref()
            .and_then(|p| p.headers.as_ref())
            .and_then(|hs| hs.iter().find(|h| h.name.eq_ignore_ascii_case(name)))
            .map(|h| h.value.clone())
            .unwrap_or_default()
    }

    /// Short tag naming the verification outcome, for logs and telemetry.
    fn classification_tag(result: &SenderVerificationResult) -> &'static str {
        match result {
            SenderVerificationResult::VerifiedTransactionCandidate(_) => {
                "verified_transaction_candidate"
            }
            SenderVerificationResult::VerifiedStatementCandidate(_) => {
                "verified_statement_candidate"
            }
            SenderVerificationResult::VerifiedNoise => "verified_noise",
            SenderVerificationResult::UnverifiedReject(_) => "unverified_reject",
            SenderVerificationResult::SpoofReject(_) => "spoof_reject",
        }
    }

    /// Whether the subject alone suggests a transaction.
    ///
    /// A cheap pre-filter applied before the body is fetched, since retrieving full
    /// message bodies is the expensive part of a scan.
    fn subject_looks_like_transaction(msg: &Message) -> bool {
        let Some(headers) = msg.payload.as_ref().and_then(|p| p.headers.as_ref()) else {
            return false;
        };
        let subject = headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("subject"))
            .map(|h| h.value.as_str())
            .unwrap_or("");
        matches!(
            crate::ingestion::content_classifier::ContentClassifier::classify(subject, ""),
            crate::ingestion::content_classifier::ContentClass::TransactionAlert
                | crate::ingestion::content_classifier::ContentClass::BalanceUpdate
        )
    }

    /// Splits a From header into display name and address.
    fn parse_from_header(from: &str) -> (String, Option<String>) {
        if let Some(addr) = Self::first_angle_addr(from) {
            let start = from.find('<').unwrap_or(0);
            let name_part = from[..start].trim();
            let display_name = if name_part.is_empty() {
                None
            } else {
                Some(
                    name_part
                        .trim_matches(|c| c == '"' || c == ' ' || c == '\'')
                        .to_string(),
                )
            };
            return (addr.trim().to_string(), display_name);
        }

        (from.trim().to_string(), None)
    }

    /// Records why a message was rejected, feeding sender reputation.
    async fn log_rejection(
        pool: &Pool,
        scan_batcher: Option<&ScanBatcherHandle>,
        message_id: &str,
        reason: &str,
    ) -> Result<()> {
        if let Some(batcher) = scan_batcher {
            batcher.lock().await.record_rejection(message_id, reason);
            return Ok(());
        }
        let row = AuditLogRow {
            id: Uuid::new_v4().to_string(),
            actor_type: Some("system".to_string()),
            actor_id: Some("message_processor".to_string()),
            action: Some("reject_message".to_string()),
            resource_type: Some("gmail_message".to_string()),
            resource_id: Some(message_id.to_string()),
            before_json: None,
            after_json: Some(json!({ "reason": reason })),
            created_at: Utc::now(),
        };

        let conn = pool.get().await?;
        let decision = format!("rejected:{}", reason);
        let msg_id = message_id.to_string();
        // One transaction, retried while a long statement commit holds the
        // write lock (audit N-D2).
        conn.interact(move |c| -> anyhow::Result<()> {
            crate::db::retry_on_busy(c, || {
                let tx = c.unchecked_transaction()?;
                audit_log::insert(&tx, &row)?;
                crate::db::processed_messages::record(&tx, &msg_id, &decision)?;
                tx.commit()?;
                Ok(())
            })
        })
        .await
        .map_err(|e| anyhow::anyhow!("Interact error: {}", e))??;

        Ok(())
    }

    /// Records a transaction that could not be attributed to an instrument.
    ///
    /// Held for the user to resolve rather than guessed into an account, which would
    /// silently corrupt that account's balance.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_unassigned_transaction(
        pool: &Pool,
        message_id: &str,
        obs: crate::extraction::ladder::ExtractionResult,
        body_text: &str,
        email_meta: Option<&EmailMetadata>,
        reason: &str,
        bank_name: Option<&str>,
        route: ReviewRoute,
    ) -> Result<Option<(String, String)>> {
        let body_owned = body_text.to_string();
        let bank_owned = bank_name.unwrap_or_default().to_string();
        // Kept so a manual pick can offer an "always use this card" rule for
        // exactly this issuer and card type (owner decision Q-6).
        let (rule_issuer, rule_type) = (obs.issuer_name.clone(), obs.instrument_type.clone());
        let mut obs_row = crate::extraction::normalization::normalize_observation(
            obs,
            "gmail_transaction",
            message_id,
            Some(body_text),
            email_meta,
        );
        // The bank is kept with the review entry so that resolving it can
        // score pending learned rules for that bank (M10 follow-up) and a
        // re-check can rerun extraction; `review_only` is what stops either
        // the LLM or a re-check from booking an untrusted sender.
        if let Some(raw) = obs_row.raw_payload_json.as_deref() {
            if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(raw) {
                if let Some(bank) = bank_name {
                    v["bank"] = serde_json::json!(bank);
                }
                if matches!(route, ReviewRoute::ReviewOnlySender) {
                    v["review_only"] = serde_json::json!(true);
                }
                if let (Some(issuer), Some(kind)) = (&rule_issuer, &rule_type) {
                    v["issuer_name"] = serde_json::json!(issuer);
                    v["instrument_type"] = serde_json::json!(kind);
                }
                obs_row.raw_payload_json = Some(v.to_string());
            }
        }
        let observation_id = obs_row.id.clone();
        let unassigned_id = Uuid::new_v4().to_string();
        let reason_owned = reason.to_string();

        let conn = pool.get().await?;
        let inserted = conn
            .interact({
                let unassigned_id = unassigned_id.clone();
                let observation_id = observation_id.clone();
                move |c| -> Result<bool> {
                    // Retried while a long statement commit holds the write
                    // lock (audit N-D2); a failed attempt rolls back first.
                    crate::db::retry_on_busy(c, || {
                        use crate::db::transaction_observations::InsertObservationOutcome;
                        // One transaction around both inserts. The observation is
                        // what makes a rescan treat the message as already seen, so
                        // committing it without its unassigned row would hide the
                        // message from the queue permanently.
                        let tx = c.unchecked_transaction()?;
                        let outcome =
                            crate::db::transaction_observations::insert_observation_idempotent(
                                &tx, &obs_row,
                            )?;
                        let inserted = if let InsertObservationOutcome::Inserted = outcome {
                            crate::db::unassigned_transactions::insert(
                                &tx,
                                &crate::db::unassigned_transactions::UnassignedTransactionRow {
                                    id: unassigned_id.clone(),
                                    observation_id: observation_id.clone(),
                                    reason: reason_owned.clone(),
                                    status: "open".to_string(),
                                    created_at: None,
                                },
                            )?;
                            // Same transaction, so the entry is never visible in
                            // the review queue before its LLM job exists.
                            if let ReviewRoute::AwaitLlm {
                                internal_date_seconds,
                            } = route
                            {
                                crate::db::layer6_jobs::insert(
                                    &tx,
                                    &crate::db::layer6_jobs::PendingLayer6Job {
                                        id: unassigned_id.clone(),
                                        observation_id: observation_id.clone(),
                                        bank_name: bank_owned.clone(),
                                        body_text: body_owned.clone(),
                                        internal_date_seconds,
                                    },
                                )?;
                            }
                            true
                        } else {
                            false
                        };
                        tx.commit()?;
                        Ok(inserted)
                    })
                }
            })
            .await
            .map_err(|e| anyhow::anyhow!("Interact error: {}", e))??;

        Ok(if inserted {
            Some((observation_id, unassigned_id))
        } else {
            None
        })
    }

    /// Appends a line to the scan log, for diagnosing a scan after the fact.
    async fn append_to_scan_log(
        app_dir: Option<&std::path::Path>,
        message_id: &str,
        decision: &str,
        reason: &str,
        raw_msg: Option<&Message>,
        _body_text: Option<&str>,
    ) {
        // Debug builds only, and only metadata (review M8): these logs used to
        // keep From, Subject, snippet and 500 characters of every email body in
        // plaintext, unbounded, in release builds too. Without an app dir
        // (tests) nothing is written, rather than dropping a file in the
        // current directory.
        let Some(app_dir) = app_dir.filter(|_| cfg!(debug_assertions)) else {
            return;
        };
        let sender_domain = raw_msg
            .map(|msg| Self::header_value(msg, "from"))
            .and_then(|from| {
                from.rsplit('@')
                    .next()
                    .map(|d| d.trim_end_matches('>').trim().to_lowercase())
            })
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let line = format!(
            "{}\t{}\t{}\t{}\t{}\n",
            chrono::Utc::now().to_rfc3339(),
            message_id,
            decision,
            reason,
            sender_domain
        );

        let path = scan_log_path(Some(app_dir), decision);
        if tokio::fs::metadata(&path)
            .await
            .is_ok_and(|m| m.len() > SCAN_LOG_MAX_BYTES)
        {
            let _ = tokio::fs::rename(&path, path.with_extension("log.1")).await;
        }
        if let Ok(mut file) = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
        {
            let _ = file.write_all(line.as_bytes()).await;
        }
    }
}
