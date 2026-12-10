//! Every Tauri command the frontend can invoke.
//!
//! This is the IPC surface. `get_handlers` registers the complete set at
//! startup, so a command absent from that list is unreachable regardless of
//! whether it exists here.
//!
//! Commands follow a consistent shape: validate arguments, check the licence
//! gate where the operation writes, do the work, and return either a typed
//! response or an `AppError` whose variant name becomes the code the frontend
//! branches on.
pub mod network;
use crate::statements::{
    duplicate_check::{check_file_hash_duplicate, DuplicateCheckResult},
    events,
    validator::validate_and_hash,
};
use tauri::{Emitter, Manager};

pub mod data;
pub mod debug;
pub mod llm;
pub mod merchant_cleanup;
pub mod release_readiness;

#[cfg(test)]
mod data_tests;

#[derive(Debug, Clone)]
pub struct ConfirmedInstrument {
    pub issuer_name: String,
    pub masked_identifier: String,
    pub instrument_type: String,
}

#[tauri::command]
pub async fn auth_google_start(
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    crate::ingestion::oauth::start_oauth_flow_async(
        app,
        pool.inner().clone(),
        crate::db::scoping::LOCAL_PROFILE_ID,
    )
    .await
    .map_err(|e| crate::error::AppError::Auth(e.to_string()))
}

#[tauri::command]
pub async fn auth_get_recovery_phrase(
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    let phrase = crate::db::crypto::get_recovery_phrase()
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| {
        // The phrase is still returned if this fails (showing it matters
        // more), but the failure is logged: the app would otherwise keep
        // treating the phrase as never saved, with no trace of why (S3).
        match crate::db::local_profile::select_by_id(c, 1) {
            Ok(Some(mut profile)) => {
                profile.recovery_phrase_enabled = true;
                if let Err(e) = crate::db::local_profile::update(c, &profile) {
                    tracing::error!("Could not record that the recovery phrase was shown: {}", e);
                }
            }
            Ok(None) => tracing::error!("No local profile to record the recovery phrase on"),
            Err(e) => tracing::error!("Could not read the local profile: {}", e),
        }
        if let Err(e) = crate::db::audit_log::insert(
            c,
            &crate::db::audit_log::AuditLogRow {
                id: uuid::Uuid::new_v4().to_string(),
                actor_type: Some("user".to_string()),
                actor_id: Some("local".to_string()),
                action: Some("recovery_phrase_viewed".to_string()),
                resource_type: Some("local_profile".to_string()),
                resource_id: Some("1".to_string()),
                before_json: None,
                after_json: None,
                created_at: chrono::Utc::now(),
            },
        ) {
            tracing::warn!("Could not audit the recovery phrase view: {}", e);
        }
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

    Ok(phrase)
}

/// Managed when the database could not be opened with the stored key; the app
/// then serves only the recovery commands below.
pub struct RecoveryMode;

#[tauri::command]
/// Whether the app started in recovery mode (database key mismatch).
pub fn app_recovery_mode(app: tauri::AppHandle) -> bool {
    app.try_state::<RecoveryMode>().is_some()
}

#[tauri::command]
/// Relaunches the app after a successful recovery-phrase restore.
pub fn recovery_restart(app: tauri::AppHandle) -> Result<(), crate::error::AppError> {
    if app.try_state::<RecoveryMode>().is_none() {
        return Err(crate::error::AppError::Validation(
            "not in recovery mode".into(),
        ));
    }
    app.restart();
}

#[tauri::command]
/// Deletes all local data and relaunches; offered only in recovery mode, for
/// users without a recovery phrase.
pub async fn recovery_reset_app_data(app: tauri::AppHandle) -> Result<(), crate::error::AppError> {
    if app.try_state::<RecoveryMode>().is_none() {
        return Err(crate::error::AppError::Validation(
            "not in recovery mode".into(),
        ));
    }
    let app_dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    crate::commands::data::perform_account_deletion(&app_dir, None, false).await?;
    app.restart();
}

#[tauri::command]
pub async fn auth_restore_from_recovery_phrase(
    app: tauri::AppHandle,
    recovery_phrase: String,
) -> Result<String, crate::error::AppError> {
    let app_dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;
    let db_path = app_dir.join("finance.db");

    let base_key = crate::db::crypto::restore_base_key_from_phrase(&recovery_phrase, &db_path)
        .map_err(|e| crate::error::AppError::Auth(e.to_string()))?;

    let db_key = crate::db::crypto::derive_database_key_from_base_key(&base_key)
        .map_err(|e| crate::error::AppError::Auth(e.to_string()))?;
    let conn = rusqlite::Connection::open(&db_path)
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.execute_batch(&format!("PRAGMA key = '{}';", db_key))
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let _ = crate::db::audit_log::insert(
        &conn,
        &crate::db::audit_log::AuditLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            actor_type: Some("user".to_string()),
            actor_id: Some("local".to_string()),
            action: Some("recovery_phrase_restore".to_string()),
            resource_type: Some("local_profile".to_string()),
            resource_id: Some("1".to_string()),
            before_json: None,
            after_json: None,
            created_at: chrono::Utc::now(),
        },
    );

    Ok("Database decrypted and Keychain entries recreated.".to_string())
}

#[derive(serde::Serialize)]
pub struct ExportLogsResponse {
    pub success: bool,
    pub file_path: String,
}

#[tauri::command]
pub async fn export_logs(
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<ExportLogsResponse, crate::error::AppError> {
    let app_dir = app.path().app_data_dir().map_err(|e| {
        crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
    })?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let path = conn
        .interact(move |c| crate::diagnostics::generate_diagnostic_bundle(&app_dir, c, None))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Io(e.to_string()))?;

    Ok(ExportLogsResponse {
        success: true,
        file_path: path.display().to_string(),
    })
}

#[tauri::command]
pub fn log_renderer_error(message: String, stack: Option<String>, source: String) {
    tracing::error!(
        "RENDERER ERROR [{}]: {}{}",
        source,
        message,
        stack.map(|s| format!("\nStack: {}", s)).unwrap_or_default(),
    );
}

#[derive(serde::Serialize)]
pub struct UploadResult {
    pub statement_id: String,
    pub filename: String,
    pub status: String,
    /// Stable code for a failed file, so the frontend never matches English
    /// error text (audit F8-7): `duplicate`, `access_denied` or `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<&'static str>,
}

/// The upload error code for a failed file (audit F8-7).
fn upload_error_code(e: &crate::error::AppError) -> &'static str {
    match e {
        crate::error::AppError::Conflict(_) => "duplicate",
        crate::error::AppError::FileAccessDenied(_) => "access_denied",
        _ => "failed",
    }
}

fn validate_upload_files_non_empty(paths: &[String]) -> Result<(), crate::error::AppError> {
    if paths.is_empty() {
        return Err(crate::error::AppError::Validation(
            "at least one file is required".to_string(),
        ));
    }
    Ok(())
}

/// Reads one picked statement from disk (owner decision, audit N-D1: the
/// webview sends paths, not bytes). Only a regular file within the size limit
/// is read; its type is then checked from the `%PDF` magic bytes by
/// `validate_and_hash`, as before.
fn read_upload(path: &str) -> Result<Vec<u8>, crate::error::AppError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| crate::error::AppError::FileAccessDenied(e.to_string()))?;
    if !meta.is_file() {
        return Err(crate::error::AppError::Validation("not a file".to_string()));
    }
    if meta.len() > crate::statements::validator::MAX_PDF_BYTES as u64 {
        return Err(crate::error::AppError::FileTooLarge(
            crate::statements::validator::ValidationError::FileTooLarge.to_string(),
        ));
    }
    std::fs::read(path).map_err(|e| crate::error::AppError::FileAccessDenied(e.to_string()))
}

#[tauri::command]
pub async fn statements_upload(
    paths: Vec<String>,
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
    queues: tauri::State<'_, crate::ingestion::queues::QueueHandles>,
) -> Result<serde_json::Value, crate::error::AppError> {
    validate_upload_files_non_empty(&paths)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    // Statement imports pause with the rest of ingestion (review P5).
    crate::security::incident_response::assert_ingestion_allowed()?;

    if let Ok(app_data_dir) = app.path().app_data_dir() {
        if let Err(e) =
            crate::statements::pdf_storage::cleanup_expired_pdfs(&app_data_dir, pool.inner()).await
        {
            tracing::warn!("Lazy cleanup of expired PDFs failed: {}", e);
        }
    }

    let batch_progress = if paths.len() > 10 {
        Some(std::sync::Arc::new(
            crate::ingestion::queues::BatchProgressTracker::new(paths.len()),
        ))
    } else {
        None
    };

    let mut results = Vec::with_capacity(paths.len());
    for path in paths {
        let filename = std::path::Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let result = match read_upload(&path) {
            Ok(bytes) => {
                upload_one_statement(
                    bytes,
                    filename.clone(),
                    &app,
                    pool.inner(),
                    &queues,
                    batch_progress.clone(),
                )
                .await
            }
            Err(e) => Err(e),
        };
        // The tracker is seeded with the file count, but a duplicate, a
        // password-protected file or a failed upload never becomes a queued job
        // and so never records a completion of its own. Counting it here is what
        // lets the batch reach its total instead of stalling a few short of it
        // for the rest of the session.
        let reaches_the_queue = matches!(&result, Ok(r) if r.status != "awaiting_password");
        results.push(match result {
            Ok(r) => r,
            Err(e) => UploadResult {
                statement_id: String::new(),
                filename,
                error_code: Some(upload_error_code(&e)),
                status: format!("error: {}", e),
            },
        });
        if !reaches_the_queue {
            if let Some(tracker) = &batch_progress {
                let (parsed, total, eta_seconds) = tracker.record_skipped();
                crate::ingestion::queues::emit_batch_progress(&app, parsed, total, eta_seconds);
            }
        }
    }
    Ok(serde_json::json!({ "results": results }))
}

async fn upload_one_statement(
    bytes: Vec<u8>,
    filename: String,
    app: &tauri::AppHandle,
    pool_ref: &deadpool_sqlite::Pool,
    queues: &crate::ingestion::queues::QueueHandles,
    batch_progress: Option<std::sync::Arc<crate::ingestion::queues::BatchProgressTracker>>,
) -> Result<UploadResult, crate::error::AppError> {
    tracing::info!(
        "statements_upload: filename='{}' size={} bytes",
        filename,
        bytes.len()
    );

    let file_hash =
        validate_and_hash(&bytes).map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;
    tracing::info!("File validated. sha256={}", file_hash);

    let hash_dup = check_file_hash_duplicate(&file_hash, None, pool_ref)
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    if hash_dup != DuplicateCheckResult::NoDuplicate {
        tracing::warn!("Duplicate file hash detected: sha256={}", file_hash);
        events::emit(
            events::DUPLICATE_REJECTED,
            serde_json::json!({ "reason": "duplicate_file_hash", "sha256": file_hash }),
        );
        app.emit(
            events::DUPLICATE_REJECTED,
            serde_json::json!({
                "reason": "duplicate_file_hash",
                "sha256": file_hash
            }),
        )
        .ok();
        return Err(crate::error::AppError::Conflict(
            "duplicate_file_hash: statement already imported".to_string(),
        ));
    }

    // No billing-cycle check from the filename here: it can't know whose
    // statement this is, so a "…_2026-09.pdf" was refused whenever any account
    // had a September statement (statement parser audit P-24). The check runs
    // once the statement's account is known, in `stage_parse_pipeline`.

    let stmt_id = uuid::Uuid::new_v4().to_string();
    let resolved_password = match crate::statements::password::resolve_statement_password(
        &stmt_id, &bytes, &filename, &file_hash, pool_ref, app, None,
    )
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    {
        crate::statements::password::StatementPasswordResolution::Proceed(password) => password,
        crate::statements::password::StatementPasswordResolution::PromptCreated => {
            return Ok(UploadResult {
                error_code: None,
                statement_id: stmt_id,
                filename,
                status: "awaiting_password".to_string(),
            });
        }
    };

    {
        let conn = pool_ref
            .get()
            .await
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        let id = stmt_id.clone();
        let hash = file_hash.clone();
        let name = filename.clone();
        conn.interact(move |c| {
            crate::db::statements::insert_queued(c, &id, "manual_upload", None, Some(&hash))?;
            crate::db::statements::set_source_filename(c, &id, &name)
        })
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    }

    {
        let app_data_dir = app.path().app_data_dir().map_err(|e| {
            crate::error::AppError::Io(format!("Failed to resolve app data directory: {}", e))
        })?;
        crate::statements::pdf_storage::store_pdf(&app_data_dir, &stmt_id, &bytes)
            .map_err(|e| crate::error::AppError::Io(e.to_string()))?;
    }
    drop(bytes);

    let job = crate::ingestion::queues::StatementJob {
        filename: filename.clone(),
        file_hash: file_hash.clone(),
        stmt_id: stmt_id.clone(),
        batch_progress,
        password: resolved_password,
        origin: "manual_upload".to_string(),
        issuer_hint: None,
    };
    if queues.statement_tx.send(job).await.is_err() {
        return Err(crate::error::AppError::Unknown(
            "Statement Queue closed".to_string(),
        ));
    }

    tracing::info!(
        "statements_upload: filename='{}' queued as stmt_id='{}'",
        filename,
        stmt_id
    );

    Ok(UploadResult {
        error_code: None,
        statement_id: stmt_id,
        filename,
        status: "queued".to_string(),
    })
}

async fn llm_rows_for_unparsed_pages<R: tauri::Runtime>(
    pages: &[crate::statements::parser::ParsedPage],
    issuer: &str,
    pool: &deadpool_sqlite::Pool,
    app: &tauri::AppHandle<R>,
    start_index: usize,
) -> Vec<crate::statements::row_extractor::StatementRow> {
    let eligible = crate::startup::llm_ready(app);
    if !eligible {
        return Vec::new();
    }
    let Ok(app_dir) = app.path().app_data_dir() else {
        return Vec::new();
    };

    let stored = match pool.get().await {
        Ok(conn) => conn
            .interact(|c| crate::db::local_profile::get_llm_model(c))
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten(),
        Err(_) => None,
    };
    let downloaded: Vec<String> = crate::llm_manager::get_available_models()
        .into_iter()
        .filter(|m| crate::llm_manager::get_model_path(&app_dir, &m.id).is_some())
        .map(|m| m.id)
        .collect();
    let Some(model_id) = crate::llm_manager::resolve_active_model(&downloaded, stored.as_deref())
    else {
        return Vec::new();
    };

    crate::statements::row_llm::extract_unparsed_pages(
        pages,
        issuer,
        &app_dir,
        &model_id,
        start_index,
    )
    .await
}

#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub enum PipelineOutcome {
    Staged(String),
    BlockedAwaitingInstrument(String),
    /// Parked under "Couldn't be read": nothing could be read from it.
    Unreadable(String),
}

/// Why a statement is parked in the Statements queue.
#[derive(Debug, Clone, Copy)]
enum ParkedAs {
    AwaitingInstrument,
    Unreadable,
}

#[allow(clippy::too_many_arguments)]
pub async fn stage_parse_pipeline<R: tauri::Runtime>(
    bytes: &[u8],
    _filename: &str,
    file_hash: &str,
    pool: &deadpool_sqlite::Pool,
    app: &tauri::AppHandle<R>,
    confirmed_instrument: Option<ConfirmedInstrument>,
    password: Option<&str>,
    origin: &str,
    stmt_id: Option<String>,
    issuer_hint: Option<&str>,
) -> anyhow::Result<PipelineOutcome> {
    use crate::statements::{
        duplicate_check::{check_billing_cycle_duplicate, DuplicateCheckResult},
        metadata_extractor::extract_metadata,
        parser::parse_in_memory_with_password,
        row_extractor::extract_rows,
    };

    // Read before the queued row can be deleted below (U-22).
    let email_source = match (stmt_id.clone(), pool.get().await) {
        (Some(id), Ok(conn)) => conn
            .interact(move |c| crate::db::statements::source_meta(c, &id))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten(),
        _ => None,
    };
    let draft_id = stmt_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Ok(app_data_dir) = app.path().app_data_dir() {
        let _ = crate::statements::pdf_storage::store_pdf(&app_data_dir, &draft_id, bytes);
    }

    let parse_result = parse_in_memory_with_password(bytes, password).await?;
    tracing::info!(
        "Parsed {} pages (method={:?}, ocr_pages={})",
        parse_result.total_pages,
        parse_result.parse_method,
        parse_result.ocr_page_count
    );

    if parse_result.pages.is_empty() {
        return Err(anyhow::anyhow!(
            "No pages extracted from PDF — parse_failed"
        ));
    }
    emit_processing_progress(app, stmt_id.as_deref(), "pending", "parsing", 10);

    let meta = extract_metadata(&parse_result.pages)?;
    tracing::info!(
        "Metadata: issuer={:?} masked={:?} period={:?}→{:?} due={:?}",
        meta.issuer_name,
        meta.masked_identifier,
        meta.billing_period_start,
        meta.billing_period_end,
        meta.due_date
    );
    emit_processing_progress(app, stmt_id.as_deref(), "pending", "metadata", 30);

    // Parks the statement in the Statements queue for the user: its account
    // can't be settled from the statement, or nothing could be read from it.
    let park = |kind: ParkedAs, reason: String, issuer: Option<String>| {
        let stmt_id = stmt_id.clone();
        let email_source = email_source.clone();
        async move {
            delete_orphaned_queued_row(stmt_id.as_deref(), pool).await;
            let unprocessed_id = uuid::Uuid::new_v4().to_string();
            create_parked_row(
                &unprocessed_id,
                kind,
                awaiting_instrument_source(
                    file_hash,
                    _filename,
                    issuer.as_deref(),
                    email_source.as_ref(),
                ),
                password,
                &reason,
                pool,
            )
            .await
            .map_err(|e| anyhow::anyhow!("DB error parking the statement: {}", e))?;
            if let Ok(app_data_dir) = app.path().app_data_dir() {
                let _ = crate::statements::pdf_storage::store_pdf(
                    &app_data_dir,
                    &unprocessed_id,
                    bytes,
                );
            }
            let payload = serde_json::json!({
                "statement_id": unprocessed_id,
                "filename": _filename,
                "issuer": issuer,
                "reason": reason,
            });
            let event = match kind {
                ParkedAs::AwaitingInstrument => events::INSTRUMENT_CONFIRMATION_REQUIRED,
                ParkedAs::Unreadable => events::PARSE_FAILED,
            };
            events::emit(event, payload.clone());
            app.emit(event, payload).ok();
            tracing::warn!(
                "Statement parked ({:?}) — statement_id='{}': {}",
                kind,
                unprocessed_id,
                reason
            );
            Ok::<_, anyhow::Error>(match kind {
                ParkedAs::AwaitingInstrument => {
                    PipelineOutcome::BlockedAwaitingInstrument(unprocessed_id)
                }
                ParkedAs::Unreadable => PipelineOutcome::Unreadable(unprocessed_id),
            })
        }
    };

    let (issuer, masked, instrument_type) = if let Some(confirmed) = confirmed_instrument {
        (
            confirmed.issuer_name,
            confirmed.masked_identifier,
            confirmed.instrument_type,
        )
    } else {
        // The bank named in the header, settled by the verified email sender
        // when there is one (statement parser audit P-1, P-2).
        let candidates =
            crate::statements::metadata_extractor::statement_issuer_candidates(&parse_result.pages);
        let issuer =
            match crate::statements::metadata_extractor::decide_issuer(&candidates, issuer_hint) {
                crate::statements::metadata_extractor::IssuerDecision::Known(issuer) => issuer,
                crate::statements::metadata_extractor::IssuerDecision::Ask {
                    suggestion,
                    reason,
                } => {
                    return park(ParkedAs::AwaitingInstrument, reason, suggestion).await;
                }
            };
        let masked = match meta.masked_identifier.clone() {
            Some(m) if !m.trim().is_empty() => m,
            _ => {
                return park(
                    ParkedAs::AwaitingInstrument,
                    "The card or account number could not be read from this statement.".to_string(),
                    Some(issuer),
                )
                .await;
            }
        };
        let instrument_type = crate::statements::metadata_extractor::classify_statement_instrument(
            &parse_result.pages,
            &meta,
        );
        (issuer, masked, instrument_type.to_string())
    };

    // An existing account only: a new one is created when the statement is
    // committed, after the user has seen it (statement parser audit P-3: the
    // ••6969 account was created for a statement that read 0 rows).
    let instrument_id = {
        let (itype, iss, mask) = (instrument_type.clone(), issuer.clone(), masked.clone());
        let conn = pool
            .get()
            .await
            .map_err(|e| anyhow::anyhow!("DB pool error: {}", e))?;
        let found = conn
            .interact(move |c| crate::db::instruments::existing_instrument(c, &itype, &iss, &mask))
            .await
            .map_err(|e| anyhow::anyhow!("Interact error: {}", e))?;
        match found {
            Ok(id) => id,
            // The statement's card is archived: hold it for the user's
            // confirmation like an unidentified one, never link it silently
            // (owner decision, audit A-2).
            Err(e)
                if e.downcast_ref::<crate::db::instruments::InstrumentArchived>()
                    .is_some() =>
            {
                return park(
                    ParkedAs::AwaitingInstrument,
                    "This statement belongs to an archived card or account. Unarchive it, or confirm a different instrument.".to_string(),
                    Some(issuer),
                )
                .await;
            }
            Err(e) => return Err(e),
        }
    };
    tracing::info!("Instrument resolved: id={:?}", instrument_id);

    // A password is kept for the account; for an account not created yet it
    // waits on the draft until commit.
    let mut pending_password = None;
    if let Some(pwd) = password {
        match &instrument_id {
            Some(id) => {
                crate::statements::password::save_password(id, pwd, pool)
                    .await
                    .ok();
            }
            None => pending_password = crate::statements::password::encrypt_password(pwd).ok(),
        }
    }

    // A new account has no statements yet, so no duplicate cycle.
    if let (Some(id), Some(start), Some(end)) = (
        &instrument_id,
        &meta.billing_period_start,
        &meta.billing_period_end,
    ) {
        let dup = check_billing_cycle_duplicate(id, start, end, pool).await?;
        if dup == DuplicateCheckResult::DuplicateBillingCycle {
            tracing::warn!(
                "Duplicate billing cycle: instrument='{}' period={} → {}",
                id,
                start,
                end
            );
            log_duplicate_skipped_audit(_filename, Some(&(start.clone(), end.clone())), pool).await;
            delete_orphaned_queued_row(stmt_id.as_deref(), pool).await;
            return Err(anyhow::anyhow!(
                "duplicate_billing_cycle: cycle {} → {} already imported for instrument {}",
                start,
                end,
                id
            ));
        }
    }
    let progress_instrument = instrument_id.clone().unwrap_or_default();

    emit_processing_progress(
        app,
        stmt_id.as_deref(),
        &progress_instrument,
        "duplicate_check",
        50,
    );

    let mut rows = extract_rows(&parse_result.pages)?;

    crate::statements::learned_rows::apply_learned_rules_to_rows(pool, &issuer, &mut rows).await;

    let llm_rows =
        llm_rows_for_unparsed_pages(&parse_result.pages, &issuer, pool, app, rows.len()).await;
    if !llm_rows.is_empty() {
        tracing::info!("LLM assist recovered {} additional rows", llm_rows.len());
        rows.extend(llm_rows);
    }
    emit_processing_progress(
        app,
        stmt_id.as_deref(),
        &progress_instrument,
        "extracting_rows",
        65,
    );

    // Nothing read at all, not even the period: not a statement to review
    // (statement parser audit P-4). A statement with a period and no rows is
    // a quiet month, and is staged.
    if rows.is_empty() && meta.billing_period_start.is_none() && meta.billing_period_end.is_none() {
        return park(
            ParkedAs::Unreadable,
            "No transactions and no statement period could be read from this statement."
                .to_string(),
            Some(issuer),
        )
        .await;
    }

    delete_orphaned_queued_row(Some(&draft_id), pool).await;

    // When the header didn't yield them, a verified balance column gives the
    // closing balance and the rows give the period (gap F12: an HDFC account
    // statement staged with neither).
    let current_balance = meta
        .current_balance
        .or_else(|| crate::statements::row_extractor::closing_balance(&rows));
    let row_dates = || rows.iter().map(|r| r.transaction_date.clone());
    let billing_period_start = meta
        .billing_period_start
        .clone()
        .or_else(|| row_dates().min());
    let billing_period_end = meta
        .billing_period_end
        .clone()
        .or_else(|| row_dates().max());

    let opening_balance = crate::statements::row_extractor::opening_balance(&parse_result.pages);
    {
        use crate::statements::row_extractor::{reconcile, RowProof};
        let count = |p: RowProof| rows.iter().filter(|r| r.proof == p).count();
        // Counts and a yes/no only: no amounts in the log.
        tracing::info!(
            rows = rows.len(),
            by_balance = count(RowProof::Balance),
            by_marker = count(RowProof::Marker),
            unproven = count(RowProof::Unproven),
            reconciles = ?reconcile(&instrument_type, &rows, opening_balance, current_balance).map(|gap| gap == 0),
            "Statement rows proved"
        );
    }

    let rows_json = serde_json::to_string(&rows)
        .map_err(|e| anyhow::anyhow!("Failed to serialize statement rows: {}", e))?;
    let draft = crate::db::statement_drafts::StatementDraftRow {
        id: draft_id.clone(),
        origin: origin.to_string(),
        file_hash: file_hash.to_string(),
        instrument_id: instrument_id.clone(),
        issuer_name: Some(issuer.clone()),
        masked_identifier: Some(masked.clone()),
        instrument_type: Some(instrument_type.clone()),
        billing_period_start,
        billing_period_end,
        due_date: meta.due_date.clone(),
        statement_date: meta.statement_date.clone(),
        current_balance,
        minimum_due: meta.minimum_due,
        rows_json,
        status: "pending_review".to_string(),
        created_at: None,
        updated_at: None,
        missing_pages: (!parse_result.missing_pages.is_empty())
            .then(|| serde_json::to_string(&parse_result.missing_pages).unwrap_or_default()),
        // Lines that look like transactions but weren't read (current-issues #4).
        missed_lines: {
            let missed = crate::statements::row_extractor::missed_lines(&parse_result.pages);
            (!missed.is_empty()).then(|| serde_json::to_string(&missed).unwrap_or_default())
        },
        network: meta.network.clone(),
        password_ciphertext: pending_password,
        opening_balance,
    };
    let conn = pool
        .get()
        .await
        .map_err(|e| anyhow::anyhow!("DB pool error: {}", e))?;
    conn.interact(move |c| crate::db::statement_drafts::insert(c, &draft))
        .await
        .map_err(|e| anyhow::anyhow!("Interact error: {}", e))?
        .map_err(|e| anyhow::anyhow!("Failed to write statement draft: {}", e))?;

    tracing::info!(
        "Statement draft staged: id='{}' origin='{}'",
        draft_id,
        origin
    );
    emit_processing_progress(app, Some(&draft_id), &progress_instrument, "staged", 100);

    let staged_payload = serde_json::json!({ "draft_id": draft_id, "origin": origin });
    events::emit(events::STAGED, staged_payload.clone());
    app.emit(events::STAGED, staged_payload).ok();

    Ok(PipelineOutcome::Staged(draft_id))
}

fn emit_processing_progress<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    draft_id: Option<&str>,
    instrument_id: &str,
    stage: &str,
    percent: u8,
) {
    let payload = serde_json::json!({
        "draft_id": draft_id,
        "instrument_id": instrument_id,
        "stage": stage,
        "percent": percent,
    });
    events::emit(events::PROCESSING_PROGRESS, payload.clone());
    let _ = app.emit(events::PROCESSING_PROGRESS, payload);
}

#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct DraftMetadataUpdate {
    pub issuer_name: String,
    pub masked_identifier: String,
    pub instrument_type: String,
    pub billing_period_start: Option<String>,
    pub billing_period_end: Option<String>,
    pub due_date: Option<String>,
    pub statement_date: Option<String>,
    pub current_balance: Option<i64>,
    pub minimum_due: Option<i64>,
}

pub async fn commit_staged_draft<R: tauri::Runtime>(
    draft_id: &str,
    edited_metadata: DraftMetadataUpdate,
    edited_rows: Vec<crate::statements::row_extractor::StatementRow>,
    acknowledge_partial: bool,
    pool: &deadpool_sqlite::Pool,
    app: &tauri::AppHandle<R>,
) -> anyhow::Result<String> {
    let conn = pool
        .get()
        .await
        .map_err(|e| anyhow::anyhow!("DB pool error: {}", e))?;
    let draft_id_owned = draft_id.to_string();
    let draft = conn
        .interact(move |c| crate::db::statement_drafts::select_by_id(c, &draft_id_owned))
        .await
        .map_err(|e| anyhow::anyhow!("Interact error: {}", e))?
        .map_err(|e| anyhow::anyhow!("DB error: {}", e))?
        .ok_or_else(|| anyhow::anyhow!("draft not found: {}", draft_id))?;

    // Pages that could not be read mean rows are missing; committing such a
    // draft needs the user's explicit acknowledgement (review P3).
    if draft.missing_pages.is_some() && !acknowledge_partial {
        return Err(anyhow::anyhow!(
            "statement_partial: pages {} could not be read, so some transactions may be \
             missing. Confirm to commit anyway.",
            draft.missing_pages.as_deref().unwrap_or_default()
        ));
    }

    let draft_id_owned = draft_id.to_string();
    let claimed = conn
        .interact(move |c| crate::db::statement_drafts::claim_for_commit(c, &draft_id_owned))
        .await
        .map_err(|e| anyhow::anyhow!("Interact error: {}", e))?
        .map_err(|e| anyhow::anyhow!("DB error: {}", e))?;
    if !claimed {
        return Err(anyhow::anyhow!(
            "draft '{}' is not pending_review (status='{}') — already committed, being committed or discarded",
            draft_id,
            draft.status
        ));
    }
    drop(conn);

    // Any failure returns the draft to review. Ids are derived from the draft,
    // so committing again rewrites the same rows and dedupe skips observations
    // already booked (review H7).
    let result =
        commit_claimed_draft(draft_id, &draft, edited_metadata, edited_rows, pool, app).await;
    if result.is_err() {
        if let Ok(conn) = pool.get().await {
            let id = draft_id.to_string();
            let _ = conn
                .interact(move |c| {
                    crate::db::statement_drafts::update_status(c, &id, "pending_review")
                })
                .await;
        }
    }
    result
}

async fn commit_claimed_draft<R: tauri::Runtime>(
    draft_id: &str,
    draft: &crate::db::statement_drafts::StatementDraftRow,
    edited_metadata: DraftMetadataUpdate,
    edited_rows: Vec<crate::statements::row_extractor::StatementRow>,
    pool: &deadpool_sqlite::Pool,
    app: &tauri::AppHandle<R>,
) -> anyhow::Result<String> {
    use crate::db::transaction_observations::TransactionObservationsRow;
    use crate::statements::{
        bill_classifier, metadata_extractor::StatementMetadata,
        observation_builder::build_all_observations,
    };

    let meta = StatementMetadata {
        billing_period_start: edited_metadata.billing_period_start,
        billing_period_end: edited_metadata.billing_period_end,
        due_date: edited_metadata.due_date,
        minimum_due: edited_metadata.minimum_due,
        current_balance: edited_metadata.current_balance,
        issuer_name: Some(edited_metadata.issuer_name.clone()),
        masked_identifier: Some(edited_metadata.masked_identifier.clone()),
        network: None,
        rewards_summary_json: None,
        statement_date: edited_metadata.statement_date,
    };
    let stmt_id = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("statement:{}", draft_id).as_bytes(),
    )
    .to_string();

    // Everything that books the statement runs in ONE transaction (review H7):
    // instrument, statement row, entries, observations (each reconciled in a
    // savepoint), the PDF-retention link and the draft's committed status. Any
    // failure rolls all of it back, so the ledger is never half-updated; the
    // caller then returns the draft to review. Ids stay derived from the draft,
    // so a retry after a crash is still idempotent.
    let conn = pool
        .get()
        .await
        .map_err(|e| anyhow::anyhow!("DB pool error: {}", e))?;
    let (instrument_id, entry_ids, observation_ids) = {
        let stmt_id = stmt_id.clone();
        let meta = meta.clone();
        let draft_id = draft_id.to_string();
        let file_hash = draft.file_hash.clone();
        let rows = edited_rows.clone();
        let itype = edited_metadata.instrument_type.clone();
        let issuer = edited_metadata.issuer_name.clone();
        let masked = edited_metadata.masked_identifier.clone();
        let network = draft.network.clone();
        let pending_password = draft.password_ciphertext.clone();
        conn.interact(
            move |c| -> anyhow::Result<(String, Vec<String>, Vec<String>)> {
                c.execute_batch("BEGIN IMMEDIATE")?;
                let result = (|| -> anyhow::Result<(String, Vec<String>, Vec<String>)> {
                    // A new account is created here, once the user has seen
                    // the statement (statement parser audit P-3).
                    let instrument_id = crate::db::instruments::get_or_create_instrument(
                        c,
                        &itype,
                        &issuer,
                        &masked,
                        network.as_deref(),
                    )?;
                    if let Some(ciphertext) = &pending_password {
                        c.execute(
                            "INSERT INTO pdf_passwords \
                             (id, instrument_id, password_ciphertext, success_count, created_at) \
                             VALUES (?1, ?2, ?3, 1, datetime('now'))",
                            rusqlite::params![
                                uuid::Uuid::new_v4().to_string(),
                                instrument_id,
                                ciphertext
                            ],
                        )?;
                    }
                    crate::statements::metadata_extractor::write_statement_row_sync(
                        c,
                        &stmt_id,
                        &instrument_id,
                        &itype,
                        &meta,
                        Some(&file_hash),
                    )?;
                    let entry_ids =
                        crate::statements::row_extractor::insert_statement_entries_sync(
                            c, &stmt_id, &rows,
                        )?;
                    let observations =
                        build_all_observations(&stmt_id, &instrument_id, &rows, &entry_ids);
                    let stmt_id_for_obs = stmt_id.clone();
                    // Running balance per statement entry, in rupees (gap F21:
                    // never stored, so no transaction showed its balance).
                    let balance_by_entry: std::collections::HashMap<&str, f64> = entry_ids
                        .iter()
                        .zip(rows.iter())
                        .filter_map(|(id, r)| {
                            r.balance_after_minor
                                .map(|b| (id.as_str(), b as f64 / 100.0))
                        })
                        .collect();
                    for obs in &observations {
                        let balance_after =
                            balance_by_entry.get(obs.source_record_id.as_str()).copied();
                        let fmt = "%Y-%m-%d %H:%M:%S";
                        let event_time =
                            chrono::NaiveDateTime::parse_from_str(&obs.event_time, fmt)
                                .or_else(|_| {
                                    chrono::NaiveDateTime::parse_from_str(
                                        &format!("{} 00:00:00", obs.event_time),
                                        fmt,
                                    )
                                })
                                .ok();
                        let row = TransactionObservationsRow {
                            id: obs.id.clone(),
                            canonical_transaction_id: None,
                            source_pipeline: Some(obs.source_pipeline.clone()),
                            source_record_id: Some(obs.source_record_id.clone()),
                            source_message_id: None,
                            source_thread_id: None,
                            statement_id: Some(stmt_id_for_obs.clone()),
                            statement_entry_id: Some(obs.source_record_id.clone()),
                            instrument_id: Some(obs.instrument_id.clone()),
                            direction: Some(obs.direction.clone()),
                            amount: None,
                            amount_minor: Some(obs.amount_minor),
                            currency: Some(obs.currency.clone()),
                            event_time,
                            event_time_confidence: obs.event_time_confidence.clone(),
                            posting_date: None,
                            merchant_raw: obs.merchant_raw.clone(),
                            merchant_normalized: None,
                            reference_id: obs.reference_id.clone(),
                            original_amount_minor: None,
                            original_currency: None,
                            exchange_rate: None,
                            balance_after_transaction: balance_after,
                            timezone_at_ingestion: None,
                            fingerprint: obs.fingerprint.clone(),
                            extraction_method: Some("statement_row_parser".to_string()),
                            confidence_score: obs.confidence_score,
                            raw_payload_json: None,
                            parser_version: None,
                            emi_total_installments: obs.emi_total_installments,
                            emi_installment_number: None,
                            emi_original_amount_minor: obs.emi_original_amount_minor,
                            channel: None,
                            counterparty_kind: None,
                            counterparty_vpa: None,
                            counterparty_account: None,
                            is_deleted: false,
                            created_at: None,
                            updated_at: None,
                            rfc822_message_id: None,
                        };
                        crate::reconciliation::engine::ingest_observation(
                            c,
                            &row,
                            crate::db::unassigned_transactions::MISSING_INSTRUMENT,
                        )
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "statement row {} could not be booked: {}",
                                obs.source_record_id,
                                e
                            )
                        })?;
                        if let Some(balance) = balance_after {
                            // The statement's figure is authoritative for the
                            // transaction it matched or created.
                            c.execute(
                                "UPDATE transactions SET balance_after_transaction = ?1 \
                                 WHERE id = (SELECT canonical_transaction_id \
                                             FROM transaction_observations WHERE id = ?2)",
                                rusqlite::params![balance, obs.id],
                            )?;
                        }
                    }
                    c.execute(
                        "INSERT OR IGNORE INTO unprocessed_statements \
                     (id, statement_source_json, failure_type, failure_reason, status) \
                     VALUES (?1, '{}', 'staged_review', '', 'pending_review')",
                        rusqlite::params![draft_id],
                    )?;
                    crate::db::unprocessed_statements::update_status(
                        c,
                        &draft_id,
                        "resolved",
                        Some(&stmt_id),
                    )?;
                    crate::db::statement_drafts::update_status(c, &draft_id, "committed")?;
                    Ok((
                        instrument_id,
                        entry_ids,
                        observations.into_iter().map(|o| o.id).collect(),
                    ))
                })();
                match result {
                    Ok(v) => {
                        c.execute_batch("COMMIT")?;
                        Ok(v)
                    }
                    Err(e) => {
                        let _ = c.execute_batch("ROLLBACK");
                        Err(e)
                    }
                }
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("Interact error: {}", e))?
        .map_err(|e| e.context("statement commit rolled back — the draft was kept for review"))?
    };

    // After the commit: these must not undo a booked statement if they fail.
    if !observation_ids.is_empty() {
        tokio::spawn(
            crate::reconciliation::alert_worker::evaluate_alerts_for_observations(
                pool.clone(),
                app.clone(),
                observation_ids,
            ),
        );
    }
    if let Err(e) =
        bill_classifier::classify_and_update(&instrument_id, &stmt_id, &meta, pool, Some(app)).await
    {
        tracing::warn!(
            "Bill classification failed after commit of '{}': {}",
            stmt_id,
            e
        );
    }

    let rows_extracted = entry_ids.len() as i64;
    let issuer_name_for_event = instrument_id.clone();
    let issuer_name = conn
        .interact(move |c| crate::db::instruments::get_instrument(c, &issuer_name_for_event))
        .await
        .ok()
        .and_then(|r| r.ok())
        .flatten()
        .map(|i| i.issuer_name);
    let parsed_payload = serde_json::json!({
        "statement_id": stmt_id,
        "instrument_id": instrument_id,
        "issuer_name": issuer_name,
        "rows_extracted": rows_extracted,
    });
    events::emit(events::PARSED, parsed_payload.clone());
    app.emit(events::PARSED, parsed_payload).ok();

    Ok(stmt_id)
}

pub async fn discard_staged_draft(
    draft_id: &str,
    app_data_dir: &std::path::Path,
    pool: &deadpool_sqlite::Pool,
) -> anyhow::Result<()> {
    let _ = crate::statements::pdf_storage::delete_pdf(app_data_dir, draft_id);
    let conn = pool
        .get()
        .await
        .map_err(|e| anyhow::anyhow!("DB pool error: {}", e))?;
    let id = draft_id.to_string();
    conn.interact(move |c| crate::db::statement_drafts::delete(c, &id))
        .await
        .map_err(|e| anyhow::anyhow!("Interact error: {}", e))?
        .map_err(|e| anyhow::anyhow!("DB error: {}", e))?;
    Ok(())
}

async fn log_duplicate_skipped_audit(
    filename: &str,
    period: Option<&(String, String)>,
    pool: &deadpool_sqlite::Pool,
) {
    let after_json = serde_json::json!({
        "filename": filename,
        "billing_period_start": period.map(|(s, _)| s.clone()),
        "billing_period_end": period.map(|(_, e)| e.clone()),
    });
    if let Ok(conn) = pool.get().await {
        let _ = conn
            .interact(move |c| {
                crate::db::audit_log::insert(
                    c,
                    &crate::db::audit_log::AuditLogRow {
                        id: uuid::Uuid::new_v4().to_string(),
                        actor_type: Some("system".to_string()),
                        actor_id: None,
                        action: Some("statement_duplicate_skipped".to_string()),
                        resource_type: Some("statement".to_string()),
                        resource_id: None,
                        before_json: None,
                        after_json: Some(after_json),
                        created_at: chrono::Utc::now(),
                    },
                )
            })
            .await;
    }
}

async fn delete_orphaned_queued_row(stmt_id: Option<&str>, pool: &deadpool_sqlite::Pool) {
    let Some(id) = stmt_id else { return };
    let id = id.to_string();
    if let Ok(conn) = pool.get().await {
        let _ = conn
            .interact(move |c| {
                c.execute(
                    "DELETE FROM statements WHERE id = ?1 AND parse_status = 'queued'",
                    rusqlite::params![id],
                )
            })
            .await;
    }
}

/// The source of a statement parked for card confirmation: the file, plus the
/// email it came from (sender, subject, date) when known, whose verified bank
/// is the issuer hint if the caller has none (U-22, P3-K).
fn awaiting_instrument_source(
    file_hash: &str,
    filename: &str,
    issuer_hint: Option<&str>,
    email_source: Option<&serde_json::Value>,
) -> serde_json::Value {
    let from_email = |k: &str| email_source.and_then(|v| v[k].as_str());
    serde_json::json!({
        "file_hash": file_hash,
        "filename": filename,
        "issuer_hint": issuer_hint.or(from_email("bank_name")),
        "sender": from_email("sender"),
        "subject": from_email("subject"),
        "date": from_email("date"),
    })
}

/// Parks a statement for the user to confirm its instrument. The issuer hint
/// and the reason are stored on the row so the Statements queue can show and
/// act on it after a restart (audit F8-1: it used to live only in a one-off
/// event and an in-memory dialog).
async fn create_parked_row(
    statement_id: &str,
    kind: ParkedAs,
    mut json_obj: serde_json::Value,
    password: Option<&str>,
    reason: &str,
    pool: &deadpool_sqlite::Pool,
) -> anyhow::Result<()> {
    let stmt_id = statement_id.to_string();
    let reason = reason.to_string();

    if let Some(pwd) = password {
        let blob = crate::statements::password::encrypt_password(pwd)?;
        use base64::Engine;
        let base64_blob = base64::engine::general_purpose::STANDARD.encode(&blob);
        json_obj
            .as_object_mut()
            .unwrap()
            .insert("password_blob".to_string(), serde_json::json!(base64_blob));
    }

    let source_json = json_obj.to_string();

    let (failure_type, status, action) = match kind {
        ParkedAs::AwaitingInstrument => (
            "instrument_unresolved",
            "awaiting_instrument_confirmation",
            "instrument_gate_blocked",
        ),
        ParkedAs::Unreadable => ("parse_failed", "failed", "statement_unreadable"),
    };
    let stmt_id_for_log = stmt_id.clone();
    let conn = pool.get().await?;
    conn.interact(move |c| {
        c.execute(
            "INSERT INTO unprocessed_statements \
             (id, statement_source_json, failure_type, failure_reason, status) \
             VALUES (?, ?, ?, ?, ?)",
            rusqlite::params![stmt_id, source_json, failure_type, reason, status],
        )?;
        if let Err(e) = crate::db::audit_log::insert(
            c,
            &crate::db::audit_log::AuditLogRow {
                id: uuid::Uuid::new_v4().to_string(),
                actor_type: Some("system".to_string()),
                actor_id: None,
                action: Some(action.to_string()),
                resource_type: Some("statement".to_string()),
                resource_id: Some(stmt_id_for_log),
                before_json: None,
                after_json: None,
                created_at: chrono::Utc::now(),
            },
        ) {
            tracing::warn!("Failed to record {} audit event: {}", action, e);
        }
        Ok::<(), rusqlite::Error>(())
    })
    .await
    .map_err(|e| anyhow::anyhow!("DB interact error (create_parked_row): {}", e))??;

    tracing::info!("Parked statement_id='{}' as {}", statement_id, status);
    Ok(())
}

#[tauri::command]
pub async fn statements_confirm_instrument(
    statement_id: String,
    issuer_name: String,
    masked_identifier: String,
    instrument_type: Option<String>,
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("statement_id", &statement_id)?;
    crate::ipc::validation::validate_non_empty("issuer_name", &issuer_name)?;
    crate::ipc::validation::validate_non_empty("masked_identifier", &masked_identifier)?;
    let issuer_name = issuer_name.trim().to_string();
    let masked_identifier = masked_identifier.trim().to_string();

    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    // Statement imports pause with the rest of ingestion (review P5).
    crate::security::incident_response::assert_ingestion_allowed()?;

    let app_data_dir = app.path().app_data_dir().map_err(|_| {
        crate::error::AppError::Io("Failed to determine app data directory".to_string())
    })?;
    let bytes = crate::statements::pdf_storage::read_pdf(&app_data_dir, &statement_id)
        .map_err(|_| {
            crate::error::AppError::Unknown(
                "This statement's PDF file could not be read".to_string(),
            )
        })?
        .ok_or_else(|| {
            crate::error::AppError::NotFound(
                "This statement's PDF file could not be found — please re-upload the file"
                    .to_string(),
            )
        })?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let stmt_id_clone = statement_id.clone();
    let source_json = conn
        .interact(move |c| {
            c.query_row(
                "SELECT statement_source_json FROM unprocessed_statements WHERE id = ?",
                [&stmt_id_clone],
                |row| row.get::<_, String>(0),
            )
        })
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|_| {
            crate::error::AppError::NotFound(format!(
                "No unprocessed statement found with statement_id='{}'",
                statement_id
            ))
        })?;

    let parsed: serde_json::Value = serde_json::from_str(&source_json).unwrap_or_default();
    let filename = parsed["filename"]
        .as_str()
        .unwrap_or("statement.pdf")
        .to_string();
    let file_hash = parsed["file_hash"].as_str().unwrap_or_default().to_string();

    let mut decrypted_password = None;
    if let Some(b64) = parsed["password_blob"].as_str() {
        use base64::Engine;
        match base64::engine::general_purpose::STANDARD.decode(b64) {
            Ok(blob) => match crate::statements::password::decrypt_password(&blob) {
                Ok(pwd) => decrypted_password = Some(pwd),
                Err(e) => tracing::error!(
                    "statements_confirm_instrument: failed to decrypt persisted password_blob \
                     for statement_id='{}' — resuming without a password: {}",
                    statement_id,
                    e
                ),
            },
            Err(e) => tracing::error!(
                "statements_confirm_instrument: password_blob for statement_id='{}' is not \
                 valid base64 — resuming without a password: {}",
                statement_id,
                e
            ),
        }
    }

    let confirmed = ConfirmedInstrument {
        issuer_name,
        masked_identifier,
        instrument_type: instrument_type.unwrap_or_else(|| "credit_card".to_string()),
    };

    tracing::info!(
        "Resuming statement_id='{}' with user-confirmed instrument (issuer='{}')",
        statement_id,
        confirmed.issuer_name
    );

    let result = stage_parse_pipeline(
        &bytes,
        &filename,
        &file_hash,
        pool.inner(),
        &app,
        Some(confirmed),
        decrypted_password.as_deref(),
        "password_unlock",
        Some(statement_id.clone()),
        None,
    )
    .await;

    match result {
        Ok(PipelineOutcome::Staged(draft_id)) => Ok(serde_json::json!({
            "status": "staged",
            "draft_id": draft_id
        })),
        Ok(PipelineOutcome::BlockedAwaitingInstrument(unprocessed_id)) => Ok(serde_json::json!({
            "status": "awaiting_instrument_confirmation",
            "statement_id": unprocessed_id
        })),
        Ok(PipelineOutcome::Unreadable(unprocessed_id)) => Ok(serde_json::json!({
            "status": "unreadable",
            "statement_id": unprocessed_id
        })),
        Err(e) => {
            tracing::error!(
                "statements_confirm_instrument: pipeline failed for statement_id='{}': {}",
                statement_id,
                e
            );
            events::emit(
                events::PARSE_FAILED,
                serde_json::json!({ "reason": e.to_string(), "filename": filename }),
            );
            app.emit(
                events::PARSE_FAILED,
                serde_json::json!({ "reason": e.to_string(), "filename": filename }),
            )
            .ok();
            Err(crate::error::AppError::Unknown(e.to_string()))
        }
    }
}

#[tauri::command]
pub async fn statements_submit_password(
    statement_id: String,
    password: String,
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("statement_id", &statement_id)?;
    crate::ipc::validation::validate_non_empty("password", &password)?;

    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    // Statement imports pause with the rest of ingestion (review P5).
    crate::security::incident_response::assert_ingestion_allowed()?;

    use crate::statements::{
        events,
        password::{try_user_password, PasswordResolutionResult},
    };

    let app_data_dir = app.path().app_data_dir().map_err(|_| {
        crate::error::AppError::Io("Failed to determine app data directory".to_string())
    })?;
    let pdf_bytes = crate::statements::pdf_storage::read_pdf(&app_data_dir, &statement_id)
        .map_err(|_| {
            crate::error::AppError::Unknown(
                "This statement's PDF file could not be read".to_string(),
            )
        })?
        .ok_or_else(|| {
            crate::error::AppError::NotFound(
                "This statement's PDF file could not be found — please re-upload the file"
                    .to_string(),
            )
        })?;

    let result = try_user_password(&statement_id, &password, &pdf_bytes, pool.inner())
        .await
        .map_err(|e| crate::error::AppError::Auth(e.to_string()))?;

    match result {
        PasswordResolutionResult::UnlockedWithUserInput => {
            let response =
                stage_unlocked_statement(&statement_id, &password, &pdf_bytes, &app, pool.inner())
                    .await?;
            // A bank usually locks every statement of a customer the same
            // way: try this password on the other locked ones (audit F23).
            tauri::async_runtime::spawn(unlock_other_locked_statements(
                statement_id,
                password,
                app.clone(),
                pool.inner().clone(),
            ));
            Ok(response)
        }
        PasswordResolutionResult::WrongPassword => {
            tracing::warn!(
                "Wrong password for statement_id='{}' — re-prompting",
                statement_id
            );
            record_pdf_password_event(pool.inner(), &statement_id, "pdf_password_wrong").await;

            let conn = pool
                .get()
                .await
                .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
            let stmt_id_for_attempts = statement_id.clone();
            let _attempts = conn
                .interact(move |c| {
                    crate::db::unprocessed_statements::increment_password_attempts(
                        c,
                        &stmt_id_for_attempts,
                    )
                })
                .await
                .map_err(|e| crate::error::AppError::Db(e.to_string()))?
                .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

            app.emit(
                events::PASSWORD_REQUIRED,
                serde_json::json!({
                    "statement_id": statement_id,
                    "error": "wrong_password"
                }),
            )
            .ok();
            Ok(serde_json::json!({
                "status": "wrong_password",
                "statement_id": statement_id
            }))
        }
        _ => Err(crate::error::AppError::Unknown(
            "Unexpected password resolution outcome".to_string(),
        )),
    }
}

/// Parses a statement the user's password just opened: stages its draft, or
/// parks it for account confirmation.
async fn stage_unlocked_statement(
    statement_id: &str,
    password: &str,
    pdf_bytes: &[u8],
    app: &tauri::AppHandle,
    pool: &deadpool_sqlite::Pool,
) -> Result<serde_json::Value, crate::error::AppError> {
    use crate::statements::events;
    let statement_id = statement_id.to_string();
    tracing::info!(
        "Password accepted for statement_id='{}' — resuming parse pipeline",
        statement_id
    );
    record_pdf_password_event(pool, &statement_id, "pdf_password_unlocked").await;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let stmt_id_for_lookup = statement_id.clone();
    let source_json = conn
        .interact(move |c| {
            c.query_row(
                "SELECT statement_source_json FROM unprocessed_statements WHERE id = ?",
                [&stmt_id_for_lookup],
                |row| row.get::<_, String>(0),
            )
        })
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|_| {
            crate::error::AppError::NotFound(format!(
                "No unprocessed statement found with statement_id='{}'",
                statement_id
            ))
        })?;
    let parsed: serde_json::Value = serde_json::from_str(&source_json).unwrap_or_default();
    let filename = parsed["filename"]
        .as_str()
        .unwrap_or("statement.pdf")
        .to_string();
    let file_hash = parsed["file_hash"].as_str().unwrap_or_default().to_string();

    let pipeline_result = stage_parse_pipeline(
        pdf_bytes,
        &filename,
        &file_hash,
        pool,
        app,
        None,
        Some(password),
        "password_unlock",
        Some(statement_id.clone()),
        None,
    )
    .await;

    match pipeline_result {
        Ok(PipelineOutcome::Staged(draft_id)) => Ok(serde_json::json!({
            "status": "unlocked",
            "draft_id": draft_id
        })),
        Ok(
            outcome @ (PipelineOutcome::BlockedAwaitingInstrument(_)
            | PipelineOutcome::Unreadable(_)),
        ) => {
            let (status, unprocessed_id) = match outcome {
                PipelineOutcome::Unreadable(id) => ("unreadable", id),
                PipelineOutcome::BlockedAwaitingInstrument(id) | PipelineOutcome::Staged(id) => {
                    ("awaiting_instrument_confirmation", id)
                }
            };
            let conn = pool
                .get()
                .await
                .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
            let orig_id = statement_id.clone();
            conn.interact(move |c| {
                if let Err(e) = crate::db::unprocessed_statements::delete(c, &orig_id) {
                    tracing::error!(
                        "Failed to remove superseded unprocessed statement '{}': {}",
                        orig_id,
                        e
                    );
                }
            })
            .await
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

            Ok(serde_json::json!({
                "status": status,
                "statement_id": unprocessed_id
            }))
        }
        Err(e) => {
            tracing::error!(
                "statements_submit_password: pipeline failed for statement_id='{}': {}",
                statement_id,
                e
            );
            // The password claimed it (status 'resolved'); without this a
            // statement that then fails to parse left the queue with no draft.
            // A duplicate cycle is done with, so it stays resolved.
            if !e.to_string().starts_with("duplicate_billing_cycle") {
                let (id, reason) = (statement_id.clone(), e.to_string());
                if let Ok(conn) = pool.get().await {
                    let _ = conn
                        .interact(move |c| {
                            c.execute(
                                "UPDATE unprocessed_statements SET status = 'failed', \
                                 failure_type = 'parse_failed', failure_reason = ?2, \
                                 updated_at = datetime('now') WHERE id = ?1",
                                rusqlite::params![id, reason],
                            )
                        })
                        .await;
                }
            }
            app.emit(
                events::PARSE_FAILED,
                serde_json::json!({ "reason": e.to_string(), "filename": filename }),
            )
            .ok();
            Err(crate::error::AppError::Unknown(e.to_string()))
        }
    }
}

/// Serialises background statement batches (re-parse all, a password tried
/// on every locked statement), so two batches never stage one file twice.
static STATEMENT_BATCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Tries a password that just opened one statement on every other statement
/// still waiting for one, and stages each it opens (audit F23). Quiet: a
/// statement it doesn't open keeps waiting, with no prompt and no counted
/// attempt. Progress goes out as `statement_reparse_progress` with
/// `source: "password"`.
async fn unlock_other_locked_statements(
    opened_id: String,
    password: String,
    app: tauri::AppHandle,
    pool: deadpool_sqlite::Pool,
) {
    use crate::ipc::events::{emit_event, AppEvent};
    use crate::statements::password::{try_user_password, PasswordResolutionResult};

    let _batch = STATEMENT_BATCH.lock().await;
    let Ok(app_data_dir) = app.path().app_data_dir() else {
        return;
    };
    let Ok(conn) = pool.get().await else { return };
    let Ok(Ok(rows)) = conn
        .interact(|c| crate::db::unprocessed_statements::select_actionable(c))
        .await
    else {
        return;
    };
    drop(conn);
    let locked: Vec<String> = rows
        .into_iter()
        .filter(|r| r.status == "awaiting_password" && r.id != opened_id)
        .map(|r| r.id)
        .collect();
    let total = locked.len();
    if total == 0 {
        return;
    }

    let mut opened = 0usize;
    for (index, id) in locked.iter().enumerate() {
        // An incident pause stops statement imports mid-batch too (review P5).
        if crate::security::incident_response::assert_ingestion_allowed().is_err() {
            tracing::warn!("password batch: ingestion paused, stopping");
            break;
        }
        let _ = emit_event(
            &app,
            AppEvent::StatementReparseProgress,
            serde_json::json!({
                "processed": index, "total": total, "current": id,
                "done": false, "source": "password",
            }),
        );
        let Ok(Some(bytes)) = crate::statements::pdf_storage::read_pdf(&app_data_dir, id) else {
            continue;
        };
        // Claims the statement (status → resolved) only if the password opens it.
        if !matches!(
            try_user_password(id, &password, &bytes, &pool).await,
            Ok(PasswordResolutionResult::UnlockedWithUserInput)
        ) {
            continue;
        }
        match stage_unlocked_statement(id, &password, &bytes, &app, &pool).await {
            Ok(_) => opened += 1,
            Err(e) => tracing::warn!("password batch: statement_id='{}' failed: {}", id, e),
        }
    }

    tracing::info!(
        "password batch: opened {} of {} other locked statements",
        opened,
        total
    );
    let _ = emit_event(
        &app,
        AppEvent::StatementReparseProgress,
        serde_json::json!({
            "processed": total, "total": total, "parsed": opened,
            "still_locked": total - opened, "done": true, "source": "password",
        }),
    );
}

async fn record_pdf_password_event(pool: &deadpool_sqlite::Pool, statement_id: &str, action: &str) {
    let Ok(conn) = pool.get().await else { return };
    let stmt_id = statement_id.to_string();
    let action = action.to_string();
    let _ = conn
        .interact(move |c| {
            crate::db::audit_log::insert(
                c,
                &crate::db::audit_log::AuditLogRow {
                    id: uuid::Uuid::new_v4().to_string(),
                    actor_type: Some("user".to_string()),
                    actor_id: Some("local".to_string()),
                    action: Some(action),
                    resource_type: Some("statement".to_string()),
                    resource_id: Some(stmt_id),
                    before_json: None,
                    after_json: None,
                    created_at: chrono::Utc::now(),
                },
            )
        })
        .await;
}

#[tauri::command]
pub async fn statements_retry_unprocessed(
    statement_id: String,
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("statement_id", &statement_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    // Statement imports pause with the rest of ingestion (review P5).
    crate::security::incident_response::assert_ingestion_allowed()?;

    let outcome = retry_one_unprocessed(&statement_id, &app, pool.inner()).await?;

    if let RetryOutcome::StillLocked { ref filename } = outcome {
        app.emit(
            crate::statements::events::PASSWORD_REQUIRED,
            serde_json::json!({ "statement_id": statement_id, "filename": filename }),
        )
        .ok();
    }

    Ok(outcome.into_response(&statement_id))
}

enum RetryOutcome {
    Unlocked { draft_id: String },
    AwaitingInstrument { statement_id: String },
    Unreadable { statement_id: String },
    StillLocked { filename: String },
    BytesExpired { filename: String },
}

impl RetryOutcome {
    fn into_response(self, statement_id: &str) -> serde_json::Value {
        match self {
            Self::Unlocked { draft_id } => {
                serde_json::json!({ "status": "unlocked", "draft_id": draft_id })
            }
            Self::AwaitingInstrument { statement_id } => serde_json::json!({
                "status": "awaiting_instrument_confirmation",
                "statement_id": statement_id
            }),
            Self::Unreadable { statement_id } => serde_json::json!({
                "status": "unreadable",
                "statement_id": statement_id
            }),
            Self::StillLocked { .. } => {
                serde_json::json!({ "status": "retry_queued", "statement_id": statement_id })
            }
            Self::BytesExpired { filename } => serde_json::json!({
                "status": "bytes_expired",
                "statement_id": statement_id,
                "filename": filename,
                "message": "This statement's PDF file could not be found. \
                            Please re-upload the file to continue."
            }),
        }
    }
}

async fn retry_one_unprocessed(
    statement_id: &str,
    app: &tauri::AppHandle,
    pool: &deadpool_sqlite::Pool,
) -> Result<RetryOutcome, crate::error::AppError> {
    use crate::statements::password::try_all_stored_passwords;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let stmt_id_clone = statement_id.to_string();
    let row = conn
        .interact(move |c| crate::db::unprocessed_statements::select_by_id(c, &stmt_id_clone))
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .ok_or_else(|| {
            crate::error::AppError::NotFound(format!(
                "No unprocessed statement found with statement_id='{}'",
                statement_id
            ))
        })?;

    let source = serde_json::from_str::<serde_json::Value>(&row.statement_source_json).ok();
    let field = |key: &str| {
        source
            .as_ref()
            .and_then(|v| v[key].as_str().map(|s| s.to_string()))
            .unwrap_or_default()
    };
    let filename = field("filename");

    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| crate::error::AppError::Io(e.to_string()))?;
    let pdf_bytes = match crate::statements::pdf_storage::read_pdf(&app_data_dir, statement_id) {
        Ok(Some(bytes)) => bytes,
        Ok(None) | Err(_) => {
            tracing::warn!(
                "retry_one_unprocessed: bytes not found on disk for statement_id='{}' \
                 (file deleted or missing) — returning bytes_expired",
                statement_id
            );
            return Ok(RetryOutcome::BytesExpired { filename });
        }
    };

    let stored_result = try_all_stored_passwords(&pdf_bytes, pool)
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

    let crate::statements::password::PasswordResolutionResult::UnlockedWithStored(password) =
        stored_result
    else {
        return Ok(RetryOutcome::StillLocked { filename });
    };

    tracing::info!(
        "Retry found a matching stored password for statement_id='{}' — resuming pipeline",
        statement_id
    );

    let pipeline_result = stage_parse_pipeline(
        &pdf_bytes,
        &filename,
        &field("file_hash"),
        pool,
        app,
        None,
        Some(&password),
        "password_unlock",
        Some(statement_id.to_string()),
        None,
    )
    .await;

    match pipeline_result {
        Ok(PipelineOutcome::Staged(draft_id)) => Ok(RetryOutcome::Unlocked { draft_id }),
        Ok(
            outcome @ (PipelineOutcome::BlockedAwaitingInstrument(_)
            | PipelineOutcome::Unreadable(_)),
        ) => {
            let conn = pool
                .get()
                .await
                .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
            let orig_id = statement_id.to_string();
            conn.interact(move |c| {
                if let Err(e) = crate::db::unprocessed_statements::delete(c, &orig_id) {
                    tracing::error!(
                        "Failed to remove superseded unprocessed statement '{}': {}",
                        orig_id,
                        e
                    );
                }
            })
            .await
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

            Ok(match outcome {
                PipelineOutcome::Unreadable(statement_id) => {
                    RetryOutcome::Unreadable { statement_id }
                }
                PipelineOutcome::BlockedAwaitingInstrument(statement_id)
                | PipelineOutcome::Staged(statement_id) => {
                    RetryOutcome::AwaitingInstrument { statement_id }
                }
            })
        }
        Err(e) => {
            tracing::error!(
                "retry_one_unprocessed: pipeline failed for statement_id='{}': {}",
                statement_id,
                e
            );
            Err(crate::error::AppError::Unknown(e.to_string()))
        }
    }
}

#[tauri::command]
pub async fn statements_reparse_all(
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    // Statement imports pause with the rest of ingestion (review P5).
    crate::security::incident_response::assert_ingestion_allowed()?;

    let _batch = STATEMENT_BATCH.try_lock().map_err(|_| {
        crate::error::AppError::Validation(
            "Statements are already being re-parsed or unlocked.".to_string(),
        )
    })?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let rows = conn
        .interact(|c| crate::db::unprocessed_statements::select_actionable(c))
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    let total = rows.len();
    let (mut parsed, mut still_locked, mut expired, mut failed) = (0usize, 0usize, 0usize, 0usize);

    for (index, row) in rows.iter().enumerate() {
        let _ = crate::ipc::events::emit_event(
            &app,
            crate::ipc::events::AppEvent::StatementReparseProgress,
            serde_json::json!({
                "processed": index,
                "total": total,
                "current": row.id,
                "done": false,
            }),
        );

        match retry_one_unprocessed(&row.id, &app, pool.inner()).await {
            Ok(RetryOutcome::Unlocked { .. }) | Ok(RetryOutcome::AwaitingInstrument { .. }) => {
                parsed += 1
            }
            Ok(RetryOutcome::StillLocked { .. }) => still_locked += 1,
            Ok(RetryOutcome::Unreadable { .. }) => failed += 1,
            Ok(RetryOutcome::BytesExpired { .. }) => expired += 1,
            Err(e) => {
                tracing::warn!(
                    "statements_reparse_all: statement_id='{}' failed: {}",
                    row.id,
                    e
                );
                failed += 1;
            }
        }
    }

    let summary = serde_json::json!({
        "processed": total,
        "total": total,
        "parsed": parsed,
        "still_locked": still_locked,
        "bytes_expired": expired,
        "failed": failed,
        "done": true,
    });
    let _ = crate::ipc::events::emit_event(
        &app,
        crate::ipc::events::AppEvent::StatementReparseProgress,
        summary.clone(),
    );

    tracing::info!(
        "statements_reparse_all: {} queued, {} parsed, {} still locked, {} expired, {} failed",
        total,
        parsed,
        still_locked,
        expired,
        failed
    );
    Ok(summary)
}

#[tauri::command]
pub async fn statements_list_unprocessed(
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<UnprocessedGroups, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let rows = conn
        .interact(|c| crate::db::unprocessed_statements::select_actionable(c))
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let draft_rows = conn
        .interact(|c| crate::db::statement_drafts::select_pending_review(c))
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    let mut grouped = group_unprocessed_by_status(rows);
    grouped.awaiting_review = group_drafts_for_review(draft_rows);
    Ok(grouped)
}

/// Typed response of `statements_list_unprocessed` (Phase 2 2.3: it was
/// untyped JSON). Same shape as before, mirrored by `UnprocessedStatementGroups`
/// in ipc.ts.
#[derive(serde::Serialize, Debug, Default)]
pub struct UnprocessedGroups {
    pub awaiting_password: Vec<UnprocessedEntry>,
    pub awaiting_instrument: Vec<UnprocessedEntry>,
    pub pending_retry: Vec<UnprocessedEntry>,
    pub failed: Vec<UnprocessedEntry>,
    pub awaiting_review: Vec<DraftReviewEntry>,
}

#[derive(serde::Serialize, Debug)]
pub struct UnprocessedEntry {
    pub statement_id: String,
    pub filename: String,
    pub display_name: Option<String>,
    pub failure_type: String,
    pub failure_reason: String,
    pub sender: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    pub date: Option<String>,
    pub snippet: Option<String>,
    pub html: Option<String>,
    pub issuer_hint: Option<String>,
}

#[derive(serde::Serialize, Debug)]
pub struct DraftReviewEntry {
    pub draft_id: String,
    pub issuer_name: Option<String>,
    pub masked_identifier: Option<String>,
    pub origin: String,
    pub created_at: Option<String>,
}

fn group_drafts_for_review(
    rows: Vec<crate::db::statement_drafts::StatementDraftRow>,
) -> Vec<DraftReviewEntry> {
    rows.into_iter()
        .map(|row| DraftReviewEntry {
            draft_id: row.id,
            issuer_name: row.issuer_name,
            masked_identifier: row.masked_identifier,
            origin: row.origin,
            created_at: row.created_at.map(|dt| dt.to_string()),
        })
        .collect()
}

fn group_unprocessed_by_status(
    rows: Vec<crate::db::unprocessed_statements::UnprocessedStatementRow>,
) -> UnprocessedGroups {
    let mut awaiting_password = Vec::new();
    let mut awaiting_instrument = Vec::new();
    let mut pending_retry = Vec::new();
    let mut failed = Vec::new();

    for row in rows {
        let source_json =
            serde_json::from_str::<serde_json::Value>(&row.statement_source_json).ok();
        let filename = source_json
            .as_ref()
            .and_then(|v| v["filename"].as_str().map(|s| s.to_string()))
            .unwrap_or_default();

        let sender = source_json
            .as_ref()
            .and_then(|v| v["sender"].as_str().map(|s| s.to_string()));
        let to = source_json
            .as_ref()
            .and_then(|v| v["to"].as_str().map(|s| s.to_string()));
        let subject = source_json
            .as_ref()
            .and_then(|v| v["subject"].as_str().map(|s| s.to_string()));
        let date = source_json
            .as_ref()
            .and_then(|v| v["date"].as_str().map(|s| s.to_string()));
        let snippet = source_json
            .as_ref()
            .and_then(|v| v["snippet"].as_str().map(|s| s.to_string()));
        let html = source_json
            .as_ref()
            .and_then(|v| v["html"].as_str().map(|s| s.to_string()));
        let issuer_hint = source_json
            .as_ref()
            .and_then(|v| v["issuer_hint"].as_str().map(|s| s.to_string()));

        let display_name = crate::statements::display_name::derive_display_name(
            &crate::statements::display_name::StatementNameSource {
                filename: &filename,
                sender: sender.as_deref(),
                subject: subject.as_deref(),
                snippet: snippet.as_deref(),
                date: date.as_deref(),
            },
        );

        let entry = UnprocessedEntry {
            statement_id: row.id,
            filename,
            display_name,
            failure_type: row.failure_type,
            failure_reason: row.failure_reason,
            sender,
            to,
            subject,
            date,
            snippet,
            html,
            issuer_hint,
        };
        match row.status.as_str() {
            "awaiting_password" => awaiting_password.push(entry),
            // Was dropped by the `_` arm, so these statements could not be
            // reached from the UI at all (audit F8-1).
            "awaiting_instrument_confirmation" => awaiting_instrument.push(entry),
            "pending_retry" => pending_retry.push(entry),
            "failed" => failed.push(entry),
            _ => {}
        }
    }

    UnprocessedGroups {
        awaiting_password,
        awaiting_instrument,
        pending_retry,
        failed,
        awaiting_review: Vec::new(),
    }
}

#[tauri::command]
pub async fn statements_discard(
    statement_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("statement_id", &statement_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let stmt_id = statement_id.clone();
    let removed = conn
        .interact(move |c| {
            let removed = crate::db::unprocessed_statements::delete(c, &stmt_id)?;
            if removed {
                crate::db::audit_log::insert(
                    c,
                    &crate::db::audit_log::AuditLogRow {
                        id: uuid::Uuid::new_v4().to_string(),
                        actor_type: Some("user".to_string()),
                        actor_id: Some("local".to_string()),
                        action: Some("statement_discarded".to_string()),
                        resource_type: Some("statement".to_string()),
                        resource_id: Some(stmt_id.clone()),
                        before_json: None,
                        after_json: None,
                        created_at: chrono::Utc::now(),
                    },
                )?;
            }
            Ok::<bool, anyhow::Error>(removed)
        })
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    if !removed {
        return Err(crate::error::AppError::NotFound(format!(
            "No unprocessed statement found with statement_id='{}'",
            statement_id
        )));
    }

    Ok(serde_json::json!({ "status": "discarded", "statement_id": statement_id }))
}

#[tauri::command]
pub async fn statements_commit_draft(
    draft_id: String,
    edited_metadata: DraftMetadataUpdate,
    edited_rows: Vec<crate::statements::row_extractor::StatementRow>,
    acknowledge_partial: Option<bool>,
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<StatementCommitResult, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("draft_id", &draft_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    // Statement imports pause with the rest of ingestion (review P5).
    crate::security::incident_response::assert_ingestion_allowed()?;

    let stmt_id = commit_staged_draft(
        &draft_id,
        edited_metadata,
        edited_rows,
        acknowledge_partial.unwrap_or(false),
        pool.inner(),
        &app,
    )
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

    // What the engine did with each row, so the user can see matches and
    // duplicate checks instead of a bare "saved" (audit F8-5).
    let id = stmt_id.clone();
    let summary = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .interact(move |c| -> rusqlite::Result<StatementCommitSummary> {
            let summary = statement_commit_summary(c, &id)?;
            // Persistent record of the import (audit F5-4); best effort.
            let text = format!(
                "Statement imported: {} booked, {} matched to existing, {} {} duplicate check, {} already imported",
                summary.new,
                summary.matched,
                summary.needs_review,
                if summary.needs_review == 1 { "needs" } else { "need" },
                summary.skipped
            );
            let details = serde_json::to_value(&summary).ok();
            let _ = crate::db::activity_log::append(c, "statement", "committed", &text, details.as_ref());
            Ok(summary)
        })
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    Ok(StatementCommitResult {
        status: "committed",
        statement_id: stmt_id,
        summary,
    })
}

/// Typed response of `statements_commit_draft` (Phase 2 2.3), mirrored by
/// `StatementCommitSummary` in ipc.ts.
#[derive(serde::Serialize, Debug)]
pub struct StatementCommitResult {
    pub status: &'static str,
    pub statement_id: String,
    pub summary: StatementCommitSummary,
}

/// What the engine did with a committed statement's rows (audit F8-5).
#[derive(serde::Serialize, Debug, PartialEq)]
pub struct StatementCommitSummary {
    pub new: i64,
    pub matched: i64,
    pub needs_review: i64,
    pub skipped: i64,
}

/// Per-row outcome of a committed statement: new transactions, rows matched
/// to an existing transaction (e.g. the email alert for the same payment),
/// rows waiting in a duplicate-check cluster, and rows skipped as already
/// imported. Read back from `match_decisions`, which the engine writes for
/// every decision.
fn statement_commit_summary(
    c: &rusqlite::Connection,
    statement_id: &str,
) -> rusqlite::Result<StatementCommitSummary> {
    let entries: i64 = c.query_row(
        "SELECT COUNT(*) FROM statement_entries WHERE statement_id = ?1",
        [statement_id],
        |r| r.get(0),
    )?;
    let mut stmt = c.prepare(
        "SELECT md.decision, COUNT(*) FROM transaction_observations o \
         JOIN match_decisions md ON md.observation_id = o.id \
         WHERE o.statement_id = ?1 GROUP BY md.decision",
    )?;
    let (mut new, mut matched, mut needs_review) = (0i64, 0i64, 0i64);
    for row in stmt.query_map([statement_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })? {
        let (decision, n) = row?;
        match decision.as_str() {
            "new_canonical" => new += n,
            "auto_matched_exact" | "auto_matched_scored" => matched += n,
            "ambiguous_pending" => needs_review += n,
            _ => {}
        }
    }
    Ok(StatementCommitSummary {
        new,
        matched,
        needs_review,
        skipped: (entries - new - matched - needs_review).max(0),
    })
}

#[tauri::command]
pub async fn statements_discard_draft(
    draft_id: String,
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("draft_id", &draft_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let app_data_dir = app.path().app_data_dir().map_err(|_| {
        crate::error::AppError::Io("Failed to determine app data directory".to_string())
    })?;
    discard_staged_draft(&draft_id, &app_data_dir, pool.inner())
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

    Ok(serde_json::json!({ "status": "discarded" }))
}

#[tauri::command]
pub async fn statements_get_draft_pdf(
    draft_id: String,
    app: tauri::AppHandle,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("draft_id", &draft_id)?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let id = draft_id.clone();
    let exists = conn
        .interact(move |c| crate::db::statement_drafts::select_by_id(c, &id))
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .is_some();
    if !exists {
        return Err(crate::error::AppError::NotFound(
            "Draft not found".to_string(),
        ));
    }

    let app_data_dir = app.path().app_data_dir().map_err(|_| {
        crate::error::AppError::Io("Failed to determine app data directory".to_string())
    })?;
    let bytes = crate::statements::pdf_storage::read_pdf(&app_data_dir, &draft_id)
        .map_err(|_| {
            crate::error::AppError::Unknown(
                "This statement's PDF file could not be read".to_string(),
            )
        })?
        .ok_or_else(|| {
            crate::error::AppError::NotFound(
                "This statement's PDF file could not be found".to_string(),
            )
        })?;

    let viewable = crate::statements::password::ensure_viewable_pdf_bytes(bytes, pool.inner())
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

    use base64::Engine;
    Ok(base64::engine::general_purpose::STANDARD.encode(&viewable))
}

#[tauri::command]
pub async fn statements_get_draft(
    draft_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("draft_id", &draft_id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let id = draft_id.clone();
    let draft = conn
        .interact(move |c| crate::db::statement_drafts::select_by_id(c, &id))
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .ok_or_else(|| crate::error::AppError::NotFound("Draft not found".to_string()))?;

    let rows: Vec<crate::statements::row_extractor::StatementRow> =
        serde_json::from_str(&draft.rows_json).unwrap_or_default();

    Ok(serde_json::json!({
        "id": draft.id,
        "origin": draft.origin,
        "issuer_name": draft.issuer_name,
        "masked_identifier": draft.masked_identifier,
        "instrument_type": draft.instrument_type,
        "billing_period_start": draft.billing_period_start,
        "billing_period_end": draft.billing_period_end,
        "due_date": draft.due_date,
        "statement_date": draft.statement_date,
        "current_balance": draft.current_balance,
        "minimum_due": draft.minimum_due,
        "opening_balance": draft.opening_balance,
        // No account matched when it was read: committing creates one (P-3).
        "new_account": draft.instrument_id.is_none(),
        "rows": rows,
        "status": draft.status,
        "missing_pages": draft
            .missing_pages
            .as_deref()
            .and_then(|m| serde_json::from_str::<Vec<usize>>(m).ok()),
        "missed_lines": draft
            .missed_lines
            .as_deref()
            .and_then(|m| serde_json::from_str::<Vec<crate::statements::row_extractor::MissedLine>>(m).ok())
            .unwrap_or_default(),
    }))
}

#[tauri::command]
pub async fn reconciliation_clusters_resolve(
    cluster_id: String,
    observation_id: String,
    action: String,
    chosen_canonical_id: Option<String>,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<ClusterResolution, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("cluster_id", &cluster_id)?;
    crate::ipc::validation::validate_uuid("observation_id", &observation_id)?;
    if let Some(ref chosen_canonical_id) = chosen_canonical_id {
        crate::ipc::validation::validate_uuid("chosen_canonical_id", chosen_canonical_id)?;
    }

    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    conn.interact(move |conn| {
        crate::reconciliation::cluster::resolve_cluster(
            conn,
            &cluster_id,
            &observation_id,
            &action,
            chosen_canonical_id.as_deref(),
        )
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

        crate::db::audit_log::insert(
            conn,
            &crate::db::audit_log::AuditLogRow {
                id: uuid::Uuid::new_v4().to_string(),
                actor_type: Some("user".to_string()),
                actor_id: Some("local".to_string()),
                action: Some("resolve_cluster".to_string()),
                resource_type: Some("reconciliation_cluster".to_string()),
                resource_id: Some(cluster_id.clone()),
                before_json: None,
                after_json: Some(serde_json::json!({
                    "action": action,
                    "observation_id": observation_id,
                    "chosen_canonical_id": chosen_canonical_id
                })),
                created_at: chrono::Utc::now(),
            },
        )
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

        // Also in Settings > Recent activity, where it survives a restart
        // (audit F19-3). Best effort: the decision itself is already saved.
        let what = crate::db::activity_log::describe_observation(conn, &observation_id);
        let (outcome, summary) = if action == "confirm_match" {
            (
                "matched",
                format!("Duplicate check: {what} matched to an existing transaction"),
            )
        } else {
            (
                "kept_separate",
                format!("Duplicate check: {what} kept as a separate transaction"),
            )
        };
        let _ = crate::db::activity_log::append(
            conn,
            "cluster",
            outcome,
            &summary,
            Some(
                &serde_json::json!({ "cluster_id": cluster_id, "observation_id": observation_id }),
            ),
        );

        // What happened, so the UI words it from the decision rather than
        // assuming (Phase 2 2.1 typed outcomes).
        let decision = match action.as_str() {
            "mark_unresolved" => "deferred",
            "confirm_match" => "matched",
            _ => "kept_separate",
        };
        let transaction_id = if decision == "deferred" {
            None
        } else {
            conn.query_row(
                "SELECT canonical_transaction_id FROM transaction_observations WHERE id = ?1",
                [&observation_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        };
        Ok::<ClusterResolution, crate::error::AppError>(ClusterResolution {
            decision,
            transaction_id,
        })
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))
}

/// Typed outcome of a duplicate-check decision.
#[derive(serde::Serialize, Debug)]
pub struct ClusterResolution {
    /// `matched`, `kept_separate` or `deferred`.
    pub decision: &'static str,
    /// The ledger transaction the email now belongs to (none when deferred).
    pub transaction_id: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct ManualTransactionPayload {
    pub amount_minor: i64,
    pub currency: String,
    pub direction: String,
    pub event_time: String,
    pub merchant_name: String,
    pub instrument_id: uuid::Uuid,
    pub reference_id: Option<String>,
}

#[tauri::command]
pub async fn transactions_create(
    payload: ManualTransactionPayload,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    create_manual_transaction(payload, pool.inner(), &app_handle).await
}

pub(crate) async fn create_manual_transaction<R: tauri::Runtime>(
    payload: ManualTransactionPayload,
    pool: &deadpool_sqlite::Pool,
    app_handle: &tauri::AppHandle<R>,
) -> Result<String, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    let obs_id = uuid::Uuid::new_v4().to_string();
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: obs_id.clone(),
        instrument_id: payload.instrument_id.to_string(),
        amount_minor: payload.amount_minor,
        currency: payload.currency,
        direction: payload.direction,
        event_time: payload.event_time,
        reference_id: payload.reference_id.clone(),
        merchant_raw: Some(payload.merchant_name),
        source_pipeline: "manual".to_string(),
        source_record_id: format!("manual_{}", obs_id),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: Some(1.0),
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let decision = conn
        .interact(move |conn| {
            let dt = chrono::NaiveDateTime::parse_from_str(&obs.event_time, "%Y-%m-%d %H:%M:%S")
                .unwrap_or_default();
            let obs_row = crate::db::transaction_observations::TransactionObservationsRow {
                id: obs.id.clone(),
                canonical_transaction_id: None,
                source_pipeline: Some(obs.source_pipeline.clone()),
                source_record_id: Some(obs.source_record_id.clone()),
                source_message_id: None,
                source_thread_id: None,
                statement_id: None,
                statement_entry_id: None,
                instrument_id: Some(obs.instrument_id.clone()),
                direction: Some(obs.direction.clone()),
                amount: Some(obs.amount_minor as f64 / 100.0),
                amount_minor: Some(obs.amount_minor),
                currency: Some(obs.currency.clone()),
                event_time: Some(dt),
                event_time_confidence: Some("high".to_string()),
                posting_date: Some(dt.date()),
                merchant_raw: obs.merchant_raw.clone(),
                merchant_normalized: None,
                reference_id: obs.reference_id.clone(),
                original_amount_minor: None,
                original_currency: None,
                exchange_rate: None,
                balance_after_transaction: None,
                timezone_at_ingestion: None,
                fingerprint: None,
                extraction_method: Some("manual".to_string()),
                confidence_score: Some(1.0),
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
                created_at: None,
                updated_at: None,
                rfc822_message_id: None,
            };
            crate::reconciliation::engine::ingest_observation(
                conn,
                &obs_row,
                crate::db::unassigned_transactions::MISSING_INSTRUMENT,
            )
            .map(|res| res.1)
            .map(|opt| opt.unwrap_or(crate::reconciliation::audit::DecisionType::NewCanonical))
        })
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?;

    if let crate::reconciliation::audit::DecisionType::AmbiguousPending(cluster_id) = &decision {
        let _ = crate::ipc::events::emit_event(
            app_handle,
            crate::ipc::events::AppEvent::ReconciliationCluster,
            serde_json::json!({ "cluster_id": cluster_id, "observation_id": obs_id }),
        );
    } else {
        let _ = crate::ipc::events::emit_event(
            app_handle,
            crate::ipc::events::AppEvent::TransactionCreated,
            serde_json::json!({ "observation_id": obs_id }),
        );
    }

    Ok(decision.as_str().to_string())
}

#[derive(serde::Deserialize)]
pub struct TransactionUpdatePayload {
    pub transaction_id: uuid::Uuid,
    pub merchant_display_name: Option<String>,
    pub category_id: Option<String>,
    pub notes: Option<String>,
    pub location: Option<String>,
    pub tags: Option<Vec<String>>,
    pub amount_minor: Option<i64>,
    pub direction: Option<String>,
    pub event_time: Option<String>,
    pub instrument_id: Option<String>,
    /// merchant / person / own_account / bank / government / employer /
    /// unknown (plan F3, owner decision D10).
    #[serde(default)]
    pub counterparty_kind: Option<String>,
}

/// Saves the user's correction of a transaction's counterparty kind and logs
/// it as feedback (D10), like a category change.
fn apply_counterparty_kind_update(
    conn: &rusqlite::Connection,
    tx_id: &str,
    kind: &str,
) -> Result<(), crate::error::AppError> {
    if !crate::extraction::counterparty::KINDS.contains(&kind) {
        return Err(crate::error::AppError::Validation(format!(
            "unknown counterparty kind '{kind}'"
        )));
    }
    let old: Option<String> = conn
        .query_row(
            "SELECT counterparty_kind FROM transactions WHERE id = ?1",
            [tx_id],
            |r| r.get(0),
        )
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let old = old.unwrap_or_else(|| "unknown".to_string());
    if old == kind {
        return Ok(());
    }
    conn.execute(
        "UPDATE transactions SET counterparty_kind = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
        rusqlite::params![kind, tx_id],
    )
    .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let _ = crate::reconciliation::audit::log_user_correction(
        conn,
        tx_id,
        "counterparty_kind",
        &old,
        kind,
    );
    Ok(())
}

const CORRECTABLE_FIELDS: &[(&str, &str)] = &[
    ("merchant_display_name", "merchant"),
    ("amount_minor", "amount"),
    ("direction", "direction"),
    ("best_event_time", "event_time"),
];

#[allow(clippy::too_many_arguments)]
fn apply_transaction_field_update(
    conn: &rusqlite::Connection,
    tx_id: &str,
    merchant_display_name: Option<String>,
    category_id: Option<String>,
    notes: Option<String>,
    location: Option<String>,
    amount_minor: Option<i64>,
    direction: Option<String>,
    event_time: Option<String>,
    instrument_id: Option<String>,
) -> Result<Vec<crate::reconciliation::audit::CorrectionContext>, crate::error::AppError> {
    let old_tx = crate::db::transactions::get_transaction(conn, tx_id)
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .ok_or_else(|| crate::error::AppError::NotFound("Transaction not found".to_string()))?;

    let mut new_merchant = old_tx.merchant_display_name.clone();
    let mut new_merchant_normalized = old_tx.merchant_normalized_name.clone();
    let mut new_merchant_entity_id = old_tx.merchant_entity_id.clone();
    let mut new_category_id = old_tx.category_id.clone();
    let mut new_notes = old_tx.notes.clone();
    let mut new_location = old_tx.location.clone();
    let mut new_amount_minor = old_tx.amount_minor;
    let mut new_direction = old_tx.direction.clone();
    let mut new_event_time = old_tx.best_event_time;
    let mut new_instrument_id = old_tx.instrument_id.clone();

    if let Some(amt_minor) = amount_minor {
        new_amount_minor = Some(amt_minor);
    }
    if let Some(dir) = direction {
        new_direction = Some(dir);
    }
    if let Some(ev_time) = event_time {
        let parsed = chrono::NaiveDateTime::parse_from_str(&ev_time, "%Y-%m-%d %H:%M:%S")
            .or_else(|_| chrono::NaiveDateTime::parse_from_str(&ev_time, "%Y-%m-%dT%H:%M:%S"))
            .ok()
            .or_else(|| {
                chrono::NaiveDate::parse_from_str(&ev_time, "%Y-%m-%d")
                    .ok()
                    .and_then(|d| d.and_hms_opt(0, 0, 0))
            });
        if let Some(dt) = parsed {
            new_event_time = Some(dt);
        }
    }
    if let Some(inst_id) = instrument_id {
        new_instrument_id = Some(inst_id);
    }

    if let Some(cat) = category_id {
        let old_val = old_tx.category_id.clone().unwrap_or_default();
        if old_val != cat {
            let _ = crate::reconciliation::audit::log_user_correction(
                conn,
                tx_id,
                "category_id",
                &old_val,
                &cat,
            );
        }
        new_category_id = Some(cat);
    }
    if let Some(notes) = notes {
        new_notes = Some(notes);
    }
    if let Some(loc) = location {
        new_location = Some(loc);
    }
    if let Some(merch) = merchant_display_name {
        let old_val = old_tx.merchant_display_name.clone().unwrap_or_default();
        if old_val != merch {
            let cleaned = crate::extraction::merchant_normalizer::strip_noise_tokens(&merch);
            if !cleaned.is_empty() {
                if let Ok(Some(existing)) = crate::db::merchants::select_by_alias(conn, &cleaned) {
                    new_merchant_entity_id = Some(existing.id.clone());
                    new_merchant_normalized = Some(existing.normalized_name.clone());
                    if !old_val.is_empty() {
                        let alias = crate::db::merchants::MerchantAliasesRow {
                            id: uuid::Uuid::new_v4().to_string(),
                            merchant_entity_id: existing.id,
                            alias_raw: old_val,
                            alias_normalized:
                                crate::extraction::merchant_normalizer::strip_noise_tokens(&merch),
                            country_code: None,
                            issuer_name: None,
                            confidence: 1.0,
                            created_at: Some(chrono::Utc::now().naive_utc()),
                        };
                        let _ = crate::db::merchants::insert_alias(conn, &alias);
                    }
                } else {
                    let new_merchant_id = uuid::Uuid::new_v4().to_string();
                    let merchant_row = crate::db::merchants::MerchantsRow {
                        id: new_merchant_id.clone(),
                        name: merch.clone(),
                        normalized_name: cleaned.clone(),
                        source: "user".to_string(),
                        created_at: Some(chrono::Utc::now().naive_utc()),
                        updated_at: Some(chrono::Utc::now().naive_utc()),
                        is_deleted: false,
                    };
                    if crate::db::merchants::insert(conn, &merchant_row).is_ok() {
                        new_merchant_entity_id = Some(new_merchant_id.clone());
                        new_merchant_normalized = Some(cleaned.clone());
                        if !old_val.is_empty() {
                            let alias = crate::db::merchants::MerchantAliasesRow {
                                id: uuid::Uuid::new_v4().to_string(),
                                merchant_entity_id: new_merchant_id,
                                alias_raw: old_val,
                                alias_normalized:
                                    crate::extraction::merchant_normalizer::strip_noise_tokens(
                                        &merch,
                                    ),
                                country_code: None,
                                issuer_name: None,
                                confidence: 1.0,
                                created_at: Some(chrono::Utc::now().naive_utc()),
                            };
                            let _ = crate::db::merchants::insert_alias(conn, &alias);
                        }
                    }
                }
            }
        }
        new_merchant = Some(merch);
    }

    conn.execute(
        "UPDATE transactions
         SET merchant_display_name = ?1, merchant_normalized_name = ?2, merchant_entity_id = ?3,
             category_id = ?4, notes = ?5, location = ?6,
             amount_minor = ?7, direction = ?8, best_event_time = ?9, instrument_id = ?10,
             updated_at = CURRENT_TIMESTAMP
         WHERE id = ?11",
        rusqlite::params![
            new_merchant,
            new_merchant_normalized,
            new_merchant_entity_id,
            new_category_id,
            new_notes,
            new_location,
            new_amount_minor,
            new_direction,
            new_event_time,
            new_instrument_id,
            tx_id
        ],
    )
    .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    let changes: Vec<(&str, Option<String>, String)> = CORRECTABLE_FIELDS
        .iter()
        .filter_map(|(column, field)| {
            let (before, after) = match *column {
                "merchant_display_name" => {
                    (old_tx.merchant_display_name.clone(), new_merchant.clone())
                }
                "amount_minor" => (
                    old_tx.amount_minor.map(|v| v.to_string()),
                    new_amount_minor.map(|v| v.to_string()),
                ),
                "direction" => (old_tx.direction.clone(), new_direction.clone()),
                "best_event_time" => (
                    old_tx.best_event_time.map(|v| v.to_string()),
                    new_event_time.map(|v| v.to_string()),
                ),
                _ => (None, None),
            };
            let after = after?;
            if before.as_deref() == Some(after.as_str()) {
                return None;
            }
            Some((*field, before, after))
        })
        .collect();

    let mut contexts = Vec::new();
    for (field, before, after) in changes {
        match crate::reconciliation::audit::log_user_correction(
            conn,
            tx_id,
            field,
            before.as_deref().unwrap_or(""),
            &after,
        ) {
            Ok(Some(ctx)) => contexts.push(ctx),
            Ok(None) => {}
            Err(e) => tracing::warn!("failed to log correction for {field}: {e}"),
        }
    }

    Ok(contexts)
}

/// Applies a transaction edit (fields and tags) in one database transaction.
fn apply_transaction_update(
    conn: &rusqlite::Connection,
    payload: TransactionUpdatePayload,
) -> Result<Vec<crate::reconciliation::audit::CorrectionContext>, crate::error::AppError> {
    // One transaction for the field update and the tag rewrite: a
    // failure part-way (e.g. after the old tags were removed) used to
    // leave the transaction half-edited while the UI reported success.
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let conn: &rusqlite::Connection = &tx;
    let tx_id = payload.transaction_id;
    let contexts = apply_transaction_field_update(
        conn,
        &tx_id.to_string(),
        payload.merchant_display_name,
        payload.category_id,
        payload.notes,
        payload.location,
        payload.amount_minor,
        payload.direction,
        payload.event_time,
        payload.instrument_id,
    )?;
    if let Some(kind) = payload.counterparty_kind.as_deref() {
        apply_counterparty_kind_update(conn, &tx_id.to_string(), kind)?;
    }

    if let Some(tag_names) = payload.tags {
        let existing_tags = crate::db::tags::select_all(conn)
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        let mut tag_ids = Vec::new();
        for name in &tag_names {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(existing) = existing_tags
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(trimmed))
            {
                tag_ids.push(existing.id.clone());
            } else {
                let new_id = uuid::Uuid::new_v4().to_string();
                crate::db::tags::insert(
                    conn,
                    &crate::db::tags::TagsRow {
                        id: new_id.clone(),
                        name: trimmed.to_string(),
                        color_hex: None,
                        created_at: Some(chrono::Utc::now().naive_utc()),
                    },
                )
                .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
                tag_ids.push(new_id);
            }
        }

        let existing_assocs = crate::db::tags::select_by_transaction_id(conn, &tx_id.to_string())
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        for assoc in existing_assocs {
            crate::db::tags::delete_transaction_tag(conn, &assoc.transaction_id, &assoc.tag_id)
                .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        }
        for tag_id in tag_ids {
            crate::db::tags::insert_transaction_tag(
                conn,
                &crate::db::tags::TransactionTagsRow {
                    transaction_id: tx_id.to_string(),
                    tag_id,
                    created_at: Some(chrono::Utc::now().naive_utc()),
                },
            )
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        }
    }

    tx.commit()
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok(contexts)
}

#[tauri::command]
pub async fn transactions_update(
    payload: TransactionUpdatePayload,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
    learning: tauri::State<'_, crate::learning::LearningHandle>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("transaction_id", &payload.transaction_id.to_string())?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    let payload_tx_id = payload.transaction_id.to_string();

    let contexts = conn
        .interact(move |conn| apply_transaction_update(conn, payload))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))??;

    let _ = crate::ipc::events::emit_event(
        &app_handle,
        crate::ipc::events::AppEvent::TransactionUpdated,
        serde_json::json!({ "transaction_id": payload_tx_id }),
    );

    let app_dir = app_handle.path().app_data_dir().ok();
    for ctx in contexts {
        crate::learning::enqueue(
            &learning,
            crate::learning::FeedbackJob {
                feedback_log_id: ctx.feedback_log_id,
                bank_name: ctx.bank_name,
                field_name: ctx.field_name,
                source_type: ctx.source_type,
                source_text: ctx.source_text.unwrap_or_default(),
                old_value: ctx.old_value,
                new_value: ctx.new_value,
                observation_id: ctx.observation_id,
                learned_from: "user_edit".to_string(),
                app_dir: app_dir.clone(),
            },
        )
        .await;
    }

    Ok("updated".to_string())
}

#[tauri::command]
pub async fn settings_pdf_passwords_list(
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::pdf_passwords::PdfPasswordSummary>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::pdf_passwords::select_all_with_instrument(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn settings_pdf_passwords_delete(
    id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<(), crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::db::pdf_passwords::delete(c, &id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

fn apply_wrong_bank_report(
    conn: &rusqlite::Connection,
    transaction_id: &str,
    domain: &str,
    bank_name: &str,
) -> Result<(), crate::error::AppError> {
    let domain = domain.trim();
    let bank_name = bank_name.trim();
    if domain.is_empty() || bank_name.is_empty() {
        return Err(crate::error::AppError::Validation(
            "a wrong-bank report needs both a sender domain and a bank name".to_string(),
        ));
    }

    let observation_id: Option<String> = conn
        .query_row(
            "SELECT id FROM transaction_observations
             WHERE canonical_transaction_id = ?1 LIMIT 1",
            rusqlite::params![transaction_id],
            |r| r.get(0),
        )
        .ok();

    let _ = crate::db::feedback_log::record_manual_correction(
        conn,
        transaction_id,
        observation_id.as_deref(),
        "sender_bank",
        None,
        bank_name,
    );

    let feedback_id: Option<String> = conn
        .query_row(
            "SELECT id FROM feedback_log
             WHERE transaction_id = ?1 AND field_name = 'sender_bank'
             ORDER BY created_at DESC LIMIT 1",
            rusqlite::params![transaction_id],
            |r| r.get(0),
        )
        .ok();

    crate::db::sender_bank_overrides::upsert(conn, domain, bank_name, None, feedback_id.as_deref())
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok(())
}

#[tauri::command]
pub async fn feedback_report_wrong_bank(
    transaction_id: String,
    domain: String,
    bank_name: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<(), crate::error::AppError> {
    crate::ipc::validation::validate_uuid("transaction_id", &transaction_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| apply_wrong_bank_report(c, &transaction_id, &domain, &bank_name))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
}

#[tauri::command]
pub async fn settings_known_bank_names() -> Result<Vec<String>, crate::error::AppError> {
    Ok(crate::ingestion::verified_senders::SenderValidator::new().all_display_names())
}

#[tauri::command]
pub async fn settings_learned_rules_list(
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::field_rules::FieldRuleVariant>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::field_rules::select_all(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn settings_learned_rules_revert(
    rule_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<(), crate::error::AppError> {
    crate::ipc::validation::validate_uuid("rule_id", &rule_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::db::field_rules::revert(c, &rule_id, "reverted from Settings"))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
/// Templates learned from the user's mail (plan F5), for Settings.
pub async fn settings_learned_templates_list(
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::templates::TemplateSummary>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::templates::list_all(c))
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
/// Retires a learned template; it never books again.
pub async fn settings_learned_templates_retire(
    template_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<(), crate::error::AppError> {
    crate::ipc::validation::validate_uuid("template_id", &template_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::db::templates::retire(c, &template_id))
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn settings_sender_overrides_list(
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::sender_bank_overrides::SenderBankOverride>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::sender_bank_overrides::select_all(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn settings_sender_overrides_revert(
    id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<(), crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::db::sender_bank_overrides::deactivate(c, &id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn tags_list(
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<crate::db::tags::TagsRow>, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(|c| crate::db::tags::select_all(c))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[derive(serde::Deserialize)]
pub struct TagCreatePayload {
    pub name: String,
    pub color_hex: Option<String>,
}

#[tauri::command]
pub async fn tags_create(
    payload: TagCreatePayload,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<serde_json::Value, crate::error::AppError> {
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    crate::ipc::validation::validate_non_empty("name", &payload.name)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let id = uuid::Uuid::new_v4().to_string();
    let row = crate::db::tags::TagsRow {
        id: id.clone(),
        name: payload.name,
        color_hex: payload.color_hex,
        created_at: None,
    };
    conn.interact(move |c| crate::db::tags::insert(c, &row))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok(serde_json::json!({ "id": id, "status": "created" }))
}

#[tauri::command]
pub async fn tags_delete(
    id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::db::tags::delete(c, &id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok("deleted".to_string())
}

#[tauri::command]
pub async fn fetch_transaction_tags(
    transaction_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<Vec<String>, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("transaction_id", &transaction_id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    let tx_id = transaction_id.clone();
    let names = conn
        .interact(move |c| -> anyhow::Result<Vec<String>> {
            let assocs = crate::db::tags::select_by_transaction_id(c, &tx_id)?;
            let all_tags = crate::db::tags::select_all(c)?;
            Ok(assocs
                .into_iter()
                .filter_map(|a| {
                    all_tags
                        .iter()
                        .find(|t| t.id == a.tag_id)
                        .map(|t| t.name.clone())
                })
                .collect())
        })
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok(names)
}

#[derive(serde::Serialize)]
pub struct TransactionDetail {
    pub transaction: crate::db::transactions::TransactionsRow,
    pub observations: Vec<crate::db::transaction_observations::TransactionObservationsRow>,
    pub match_decisions: Vec<crate::db::match_decisions::MatchDecisionsRow>,
    /// The other leg when this is a linked self-transfer (plan F4).
    pub transfer_other_leg: Option<crate::reconciliation::transfers::OtherLeg>,
}

#[tauri::command]
pub async fn transactions_get(
    id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<TransactionDetail, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("id", &id)?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        let transaction = crate::db::transactions::get_transaction(c, &id)
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?
            .ok_or_else(|| {
                crate::error::AppError::Validation("transaction not found".to_string())
            })?;
        let observations =
            crate::db::transaction_observations::get_observations_for_transaction(c, &id)
                .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        let mut match_decisions = Vec::new();
        for obs in &observations {
            if let Ok(decisions) = crate::db::match_decisions::select_by_observation_id(c, &obs.id)
            {
                match_decisions.extend(decisions);
            }
        }
        let transfer_other_leg = crate::reconciliation::transfers::other_leg(c, &id)
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        Ok(TransactionDetail {
            transaction,
            observations,
            match_decisions,
            transfer_other_leg,
        })
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
}

#[tauri::command]
pub async fn transactions_add_tag(
    transaction_id: String,
    tag_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("transaction_id", &transaction_id)?;
    crate::ipc::validation::validate_uuid("tag_id", &tag_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| {
        crate::db::tags::insert_transaction_tag(
            c,
            &crate::db::tags::TransactionTagsRow {
                transaction_id,
                tag_id,
                created_at: Some(chrono::Utc::now().naive_utc()),
            },
        )
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
    .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok("tag_added".to_string())
}

#[tauri::command]
pub async fn transactions_remove_tag(
    transaction_id: String,
    tag_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("transaction_id", &transaction_id)?;
    crate::ipc::validation::validate_uuid("tag_id", &tag_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::db::tags::delete_transaction_tag(c, &transaction_id, &tag_id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    Ok("tag_removed".to_string())
}

#[tauri::command]
pub async fn transactions_get_emi_group(
    emi_group_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
) -> Result<crate::extraction::emi_detector::EmiGroupSummary, crate::error::AppError> {
    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    conn.interact(move |c| crate::extraction::emi_detector::get_emi_group_summary(c, &emi_group_id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))
}

#[tauri::command]
pub async fn transactions_delete(
    transaction_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("transaction_id", &transaction_id)?;

    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;

    let conn = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;

    let tx_id = transaction_id.clone();
    conn.interact(move |conn| -> Result<(), crate::error::AppError> {
        let source_mix: rusqlite::Result<Option<String>> = conn.query_row(
            "SELECT source_mix FROM transactions WHERE id = ?1 AND is_deleted = 0",
            rusqlite::params![tx_id],
            |row| row.get(0),
        );
        match source_mix {
            Ok(Some(ref mix)) if mix.as_str() != "manual" => {
                return Err(crate::error::AppError::Forbidden(
                    "delete_restricted: only manually-entered transactions (source_mix='manual') can be deleted"
                        .to_string(),
                ));
            }
            Err(rusqlite::Error::QueryReturnedNoRows) | Ok(None) => {}
            Err(e) => return Err(crate::error::AppError::Db(e.to_string())),
            Ok(_) => {}
        }
        conn.execute(
            "UPDATE transactions SET is_deleted = 1, updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            rusqlite::params![tx_id],
        )
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        Ok(())
    })
    .await
    .map_err(|e| crate::error::AppError::Unknown(e.to_string()))??;

    let _ = crate::ipc::events::emit_event(
        &app_handle,
        crate::ipc::events::AppEvent::TransactionDeleted,
        serde_json::json!({ "transaction_id": transaction_id }),
    );

    Ok("deleted".to_string())
}

/// Undoes a transaction delete from the "Transaction deleted" toast (audit
/// F12-1: the delete is soft, but the copy used to say it could not be undone).
#[tauri::command]
pub async fn transactions_restore(
    transaction_id: String,
    pool: tauri::State<'_, deadpool_sqlite::Pool>,
    app_handle: tauri::AppHandle,
) -> Result<String, crate::error::AppError> {
    crate::ipc::validation::validate_uuid("transaction_id", &transaction_id)?;
    crate::licensing::gate::assert_write_allowed(pool.inner()).await?;
    let id = transaction_id.clone();
    let restored = pool
        .get()
        .await
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?
        .interact(move |c| crate::db::transactions::restore_transaction(c, &id))
        .await
        .map_err(|e| crate::error::AppError::Unknown(e.to_string()))?
        .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
    if !restored {
        return Err(crate::error::AppError::NotFound(
            "That transaction can no longer be restored.".to_string(),
        ));
    }
    // Ledger, dashboard and instrument totals refresh on this event.
    let _ = crate::ipc::events::emit_event(
        &app_handle,
        crate::ipc::events::AppEvent::TransactionCreated,
        serde_json::json!({ "transaction_id": transaction_id }),
    );
    Ok("restored".to_string())
}

#[tauri::command]
pub fn check_system_ram() -> Result<f64, crate::error::AppError> {
    use sysinfo::System;
    let mut sys = System::new_all();
    sys.refresh_all();
    let total_ram_gb = sys.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0);
    Ok(total_ram_gb)
}

#[tauri::command]
pub fn log_frontend_event(
    target: Option<String>,
    level: String,
    message: String,
    data: Option<String>,
) {
    let t = target.as_deref().unwrap_or("frontend");

    let mut log_content = format!("\n### [{}] {}\n", level.to_uppercase(), message);
    log_content.push_str(&format!("**Target**: `{}`\n", t));

    if let Some(d) = data {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&d) {
            let pretty = serde_json::to_string_pretty(&json).unwrap_or(d.clone());
            log_content.push_str(&format!("```json\n{}\n```", pretty));
        } else {
            log_content.push_str(&format!("```\n{}\n```", d));
        }
    }

    match t {
        "api_calls" => match level.to_lowercase().as_str() {
            "error" => tracing::error!(target: "api_calls", "{}", log_content),
            "warn" => tracing::warn!(target: "api_calls", "{}", log_content),
            "debug" => tracing::debug!(target: "api_calls", "{}", log_content),
            "trace" => tracing::trace!(target: "api_calls", "{}", log_content),
            _ => tracing::info!(target: "api_calls", "{}", log_content),
        },
        "network" => match level.to_lowercase().as_str() {
            "error" => tracing::error!(target: "network", "{}", log_content),
            "warn" => tracing::warn!(target: "network", "{}", log_content),
            "debug" => tracing::debug!(target: "network", "{}", log_content),
            "trace" => tracing::trace!(target: "network", "{}", log_content),
            _ => tracing::info!(target: "network", "{}", log_content),
        },
        _ => match level.to_lowercase().as_str() {
            "error" => tracing::error!(target: "frontend", "{}", log_content),
            "warn" => tracing::warn!(target: "frontend", "{}", log_content),
            "debug" => tracing::debug!(target: "frontend", "{}", log_content),
            "trace" => tracing::trace!(target: "frontend", "{}", log_content),
            _ => tracing::info!(target: "frontend", "{}", log_content),
        },
    }
}

pub fn get_handlers() -> impl Fn(tauri::ipc::Invoke) -> bool {
    tauri::generate_handler![
        crate::updater::updater_confirm_install,
        data::settings_get_menu_bar_extra_enabled,
        data::settings_set_menu_bar_extra_enabled,
        data::settings_get_launch_at_login,
        data::settings_set_launch_at_login,
        data::settings_get_background_sync_enabled,
        data::settings_set_background_sync_enabled,
        data::settings_get_low_battery_poll_threshold_percent,
        data::settings_get_holder_names,
        data::settings_set_holder_names,
        data::settings_set_low_battery_poll_threshold_percent,
        auth_google_start,
        reconciliation_clusters_resolve,
        transactions_create,
        transactions_update,
        transactions_delete,
        transactions_restore,
        transactions_get,
        transactions_add_tag,
        transactions_remove_tag,
        transactions_get_emi_group,
        tags_list,
        tags_create,
        tags_delete,
        fetch_transaction_tags,
        feedback_report_wrong_bank,
        settings_known_bank_names,
        settings_learned_rules_list,
        settings_learned_templates_list,
        settings_learned_templates_retire,
        settings_learned_rules_revert,
        settings_sender_overrides_list,
        settings_sender_overrides_revert,
        settings_pdf_passwords_list,
        settings_pdf_passwords_delete,
        statements_upload,
        statements_submit_password,
        statements_retry_unprocessed,
        statements_reparse_all,
        statements_list_unprocessed,
        statements_discard,
        statements_commit_draft,
        statements_discard_draft,
        statements_get_draft_pdf,
        statements_get_draft,
        statements_confirm_instrument,
        log_frontend_event,
        data::settings_delete_account,
        data::settings_export_backup,
        data::settings_restore_backup,
        data::dashboard_summary,
        data::dashboard_upcoming_bills,
        data::dashboard_categories,
        data::analytics_spend_trend,
        data::analytics_pending_review_count,
        data::categories_list,
        data::categories_create,
        data::categories_update,
        data::categories_delete,
        data::transactions_list,
        data::transactions_search,
        data::transactions_export_csv,
        data::instrument_rules_create,
        data::instrument_rules_list,
        data::instrument_rules_revert,
        data::skipped_emails_list,
        data::skipped_emails_trust_sender,
        data::skipped_emails_mark_transaction,
        data::skipped_emails_missed_report,
        data::activity_list,
        data::fetch_spending_limits,
        data::update_spending_limits,
        data::onboarding_save_preferences,
        data::db_restore_backup,
        data::fetch_transaction_observations,
        data::fetch_transaction_source_log,
        data::statements_list,
        data::statements_get_entries,
        data::statements_get_pdf,
        data::statements_delete_pdf,
        data::reconciliation_clusters_list,
        data::reconciliation_clusters_get,
        data::reconciliation_get_unassigned_transactions,
        data::reconciliation_dismiss_unassigned_transaction,
        data::reconciliation_restore_unassigned_transaction,
        data::reconciliation_recheck_unassigned_transaction,
        data::reconciliation_preview_recheck,
        data::reconciliation_ask_ai_now,
        data::reconciliation_recheck_all_unassigned_transactions,
        data::reconciliation_resolve_unassigned_transaction_manually,
        data::reconciliation_clusters_unmerge,
        llm::llm_get_available_models,
        llm::llm_download_model,
        llm::llm_delete_model,
        llm::llm_cancel_download,
        llm::llm_get_downloaded_models,
        llm::llm_get_active_model,
        llm::llm_set_active_model,
        llm::llm_get_hardware_info,
        llm::llm_set_parallel_slots,
        llm::llm_set_ram_override,
        merchant_cleanup::merchant_cleanup_preview,
        merchant_cleanup::merchant_cleanup_start,
        merchant_cleanup::merchant_cleanup_cancel,
        merchant_cleanup::merchant_cleanup_revert,
        merchant_cleanup::merchant_cleanup_runs,
        merchant_cleanup::merchant_cleanup_revert_correction,
        data::instruments_list,
        data::instruments_get,
        data::instruments_create,
        data::instruments_update,
        data::instruments_archive,
        data::get_debug_metrics,
        data::check_backend_status,
        crate::health::get_health_report,
        data::auth_get_consent_history,
        data::record_consent_event,
        data::onboarding_status,
        check_system_ram,
        crate::ingestion::oauth::is_gmail_connected,
        crate::ingestion::oauth::settings_get_connected_accounts,
        crate::ingestion::oauth::auth_google_disconnect,
        auth_get_recovery_phrase,
        auth_restore_from_recovery_phrase,
        app_recovery_mode,
        recovery_restart,
        recovery_reset_app_data,
        export_logs,
        log_renderer_error,
        crate::ingestion::historical_scan::scans_historical,
        crate::ingestion::historical_scan::scans_status,
        crate::ingestion::historical_scan::scans_cancel,
        crate::ingestion::historical_scan::scans_failed_count,
        crate::ingestion::historical_scan::scans_retry_failed,
        crate::ingestion::polling::sync_force_poll_now,
        crate::ingestion::polling::sync_poll_status,
        crate::ingestion::queues::pipeline_status,
        // Debug tooling only exists in debug builds (review M11).
        #[cfg(debug_assertions)]
        debug::debug_fetch_parse_errors,
        #[cfg(debug_assertions)]
        debug::debug_fetch_unprocessed_statements,
        #[cfg(debug_assertions)]
        debug::debug_fetch_audit_log,
        #[cfg(debug_assertions)]
        debug::debug_fetch_reconciliation_clusters,
        #[cfg(debug_assertions)]
        debug::debug_get_pipeline_state,
        #[cfg(debug_assertions)]
        debug::debug_scan_health,
        #[cfg(debug_assertions)]
        debug::debug_set_gmail_poll_paused,
        #[cfg(debug_assertions)]
        debug::debug_set_scan_queue_paused,
        #[cfg(debug_assertions)]
        debug::debug_audit_scan_coverage,
        release_readiness::release_readiness_capture_snapshot,
        release_readiness::release_readiness_list_snapshots,
        crate::feedback::submit_user_feedback,
        network::settings_get_network_activity,
        crate::licensing::commands::license_get_status,
        crate::licensing::commands::license_activate,
        crate::licensing::commands::license_restore,
        crate::licensing::commands::license_deactivate,
        crate::licensing::commands::billing_start_checkout,
        crate::ipc::system_warnings::get_active_system_warnings,
        crate::ipc::system_warnings::settings_dismiss_system_warning,
        crate::background_tasks::indicator::get_active_background_tasks,
        crate::licensing::commands::license_refresh
    ]
}

#[cfg(test)]
mod tests {
    /// Upload failures carry a stable code instead of English text (F8-7).
    #[test]
    fn upload_errors_map_to_stable_codes() {
        use crate::error::AppError;
        assert_eq!(
            super::upload_error_code(&AppError::Conflict("x".into())),
            "duplicate"
        );
        assert_eq!(
            super::upload_error_code(&AppError::FileAccessDenied("x".into())),
            "access_denied"
        );
        assert_eq!(
            super::upload_error_code(&AppError::Parse("duplicate".into())),
            "failed"
        );
    }

    use super::*;

    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn test_all_commands_produce_documented_apperror_variants() {
        let src_dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
        let mut files = Vec::new();
        collect_rs_files(src_dir, &mut files);
        assert!(
            !files.is_empty(),
            "the source scan itself must find files, or this test is vacuous"
        );

        let marker = format!("#[{}::{}]", "tauri", "command");

        let mut offenders = Vec::new();
        for path in &files {
            let src = std::fs::read_to_string(path).unwrap();
            let mut search_from = 0usize;
            while let Some(marker_pos) = src[search_from..].find(&marker) {
                let abs_marker = search_from + marker_pos;
                let Some(brace_offset) = src[abs_marker..]
                    .find("{\n")
                    .or_else(|| src[abs_marker..].find("{ "))
                else {
                    search_from = abs_marker + marker.len();
                    continue;
                };
                let block = &src[abs_marker..abs_marker + brace_offset];
                if block.contains("Result<") {
                    let is_documented = block.contains("AppError");
                    let is_raw_string_or_anyhow = block.contains(", String>")
                        || block.contains(", String,")
                        || block.contains("anyhow::Error>");
                    if is_raw_string_or_anyhow && !is_documented {
                        offenders.push((path.display().to_string(), block.trim().to_string()));
                    }
                }
                search_from = abs_marker + marker.len();
            }
        }

        assert!(
            offenders.is_empty(),
            "every Tauri command must return Result<_, AppError>, not a raw String/anyhow::Error: {:#?}",
            offenders
        );
    }

    fn find_function_body(name: &str) -> Option<String> {
        let src_dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
        let mut files = Vec::new();
        collect_rs_files(src_dir, &mut files);
        let needle_plain = format!("fn {name}(");
        let needle_generic = format!("fn {name}<");
        for path in &files {
            let src = std::fs::read_to_string(path).ok()?;
            let found = src
                .find(&needle_plain)
                .or_else(|| src.find(&needle_generic));
            if let Some(fn_pos) = found {
                let brace_start = src[fn_pos..].find('{')? + fn_pos;
                let mut depth = 0i32;
                for (i, ch) in src[brace_start..].char_indices() {
                    match ch {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                return Some(src[brace_start..brace_start + i + 1].to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        None
    }

    /// Commands that deliberately do not call the licence write gate, each
    /// with its reason (audit E-4). Every other registered command must call
    /// it, so a new write command cannot slip through by being left off a list.
    const UNGATED: &[(&str, &str)] = &[
        ("analytics_pending_review_count", "read-only query"),
        ("analytics_spend_trend", "read-only query"),
        ("auth_get_consent_history", "read-only query"),
        ("categories_list", "read-only query"),
        ("dashboard_categories", "read-only query"),
        ("dashboard_summary", "read-only query"),
        ("dashboard_upcoming_bills", "read-only query"),
        ("fetch_spending_limits", "read-only query"),
        ("fetch_transaction_observations", "read-only query"),
        ("fetch_transaction_source_log", "read-only query"),
        ("fetch_transaction_tags", "read-only query"),
        ("get_active_background_tasks", "read-only query"),
        ("get_active_system_warnings", "read-only query"),
        ("get_debug_metrics", "read-only query"),
        ("get_health_report", "read-only query"),
        ("instruments_get", "read-only query"),
        ("instruments_list", "read-only query"),
        ("is_gmail_connected", "read-only query"),
        ("license_get_status", "read-only query"),
        ("llm_get_active_model", "read-only query"),
        ("llm_get_available_models", "read-only query"),
        ("llm_get_downloaded_models", "read-only query"),
        ("llm_get_hardware_info", "read-only query"),
        ("merchant_cleanup_preview", "read-only query"),
        ("merchant_cleanup_runs", "read-only query"),
        ("onboarding_status", "read-only query"),
        ("pipeline_status", "read-only query"),
        ("reconciliation_clusters_get", "read-only query"),
        ("reconciliation_clusters_list", "read-only query"),
        (
            "reconciliation_get_unassigned_transactions",
            "read-only query",
        ),
        ("release_readiness_list_snapshots", "read-only query"),
        ("scans_failed_count", "read-only query"),
        ("scans_status", "read-only query"),
        ("settings_get_background_sync_enabled", "read-only query"),
        ("settings_get_connected_accounts", "read-only query"),
        ("settings_get_holder_names", "read-only query"),
        ("settings_get_launch_at_login", "read-only query"),
        (
            "settings_get_low_battery_poll_threshold_percent",
            "read-only query",
        ),
        ("settings_get_menu_bar_extra_enabled", "read-only query"),
        ("settings_get_network_activity", "read-only query"),
        ("settings_known_bank_names", "read-only query"),
        ("settings_learned_rules_list", "read-only query"),
        ("skipped_emails_missed_report", "read-only query"),
        ("settings_learned_templates_list", "read-only query"),
        ("settings_pdf_passwords_list", "read-only query"),
        ("settings_sender_overrides_list", "read-only query"),
        ("statements_get_draft", "read-only query"),
        ("statements_get_draft_pdf", "read-only query"),
        ("statements_get_entries", "read-only query"),
        ("statements_get_pdf", "read-only query"),
        ("statements_list", "read-only query"),
        ("statements_list_unprocessed", "read-only query"),
        ("tags_list", "read-only query"),
        ("transactions_get", "read-only query"),
        ("transactions_get_emi_group", "read-only query"),
        ("transactions_list", "read-only query"),
        ("transactions_search", "read-only query"),
        (
            "transactions_export_csv",
            "read-only export of the user's own data: never held hostage",
        ),
        ("instrument_rules_list", "read-only query"),
        ("skipped_emails_list", "read-only query"),
        ("activity_list", "read-only query"),
        ("reconciliation_preview_recheck", "read-only query"),
        ("sync_poll_status", "read-only query"),
        ("check_backend_status", "read-only query"),
        ("check_system_ram", "read-only query"),
        ("auth_get_recovery_phrase", "read-only query"),
        (
            "license_activate",
            "licensing itself: must work while locked to (re)activate, restore or pay",
        ),
        (
            "license_deactivate",
            "licensing itself: must work while locked to (re)activate, restore or pay",
        ),
        (
            "license_refresh",
            "licensing itself: must work while locked to (re)activate, restore or pay",
        ),
        (
            "license_restore",
            "licensing itself: must work while locked to (re)activate, restore or pay",
        ),
        (
            "billing_start_checkout",
            "licensing itself: must work while locked to (re)activate, restore or pay",
        ),
        (
            "app_recovery_mode",
            "recovery and backup: the user's way out, never held hostage",
        ),
        (
            "auth_restore_from_recovery_phrase",
            "recovery and backup: the user's way out, never held hostage",
        ),
        (
            "db_restore_backup",
            "recovery and backup: the user's way out, never held hostage",
        ),
        (
            "recovery_restart",
            "recovery and backup: the user's way out, never held hostage",
        ),
        (
            "settings_export_backup",
            "recovery and backup: the user's way out, never held hostage",
        ),
        (
            "record_consent_event",
            "consent and diagnostics records, not financial data",
        ),
        (
            "log_frontend_event",
            "consent and diagnostics records, not financial data",
        ),
        (
            "log_renderer_error",
            "consent and diagnostics records, not financial data",
        ),
        (
            "export_logs",
            "consent and diagnostics records, not financial data",
        ),
        (
            "submit_user_feedback",
            "consent and diagnostics records, not financial data",
        ),
        (
            "release_readiness_capture_snapshot",
            "consent and diagnostics records, not financial data",
        ),
        (
            "settings_dismiss_system_warning",
            "consent and diagnostics records, not financial data",
        ),
        (
            "llm_set_active_model",
            "app/machine preference, not ledger data",
        ),
        (
            "llm_set_ram_override",
            "app/machine preference, not ledger data",
        ),
        (
            "llm_set_parallel_slots",
            "app/machine preference, not ledger data",
        ),
        (
            "llm_download_model",
            "app/machine preference, not ledger data",
        ),
        (
            "llm_delete_model",
            "app/machine preference, not ledger data",
        ),
        (
            "llm_cancel_download",
            "app/machine preference, not ledger data",
        ),
        (
            "settings_set_background_sync_enabled",
            "app/machine preference, not ledger data",
        ),
        (
            "settings_set_launch_at_login",
            "app/machine preference, not ledger data",
        ),
        (
            "settings_set_low_battery_poll_threshold_percent",
            "app/machine preference, not ledger data",
        ),
        (
            "settings_set_menu_bar_extra_enabled",
            "app/machine preference, not ledger data",
        ),
        (
            "updater_confirm_install",
            "app/machine preference, not ledger data",
        ),
        (
            "scans_cancel",
            "stops or pauses work rather than starting it",
        ),
        (
            "merchant_cleanup_cancel",
            "stops or pauses work rather than starting it",
        ),
        ("debug_audit_scan_coverage", "debug-build diagnostics"),
        ("debug_fetch_audit_log", "debug-build diagnostics"),
        ("debug_fetch_parse_errors", "debug-build diagnostics"),
        (
            "debug_fetch_reconciliation_clusters",
            "debug-build diagnostics",
        ),
        (
            "debug_fetch_unprocessed_statements",
            "debug-build diagnostics",
        ),
        ("debug_get_pipeline_state", "debug-build diagnostics"),
        ("debug_scan_health", "debug-build diagnostics"),
        ("debug_set_gmail_poll_paused", "debug-build diagnostics"),
        ("debug_set_scan_queue_paused", "debug-build diagnostics"),
    ];

    #[test]
    fn test_write_commands_check_license_locked() {
        let caps: serde_json::Value =
            serde_json::from_str(include_str!("../../capabilities/app-commands.json"))
                .expect("generated capability file");
        let commands: Vec<String> = caps["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| {
                p.as_str()?
                    .strip_prefix("allow-")
                    .map(|c| c.replace('-', "_"))
            })
            .collect();
        assert!(commands.len() > 100, "capability file looks incomplete");

        const GATE_ENFORCING_DELEGATES: [&str; 1] = ["perform_account_deletion"];
        let gated = |body: &str| {
            body.contains("assert_write_allowed")
                || GATE_ENFORCING_DELEGATES.iter().any(|delegate| {
                    body.contains(delegate)
                        && find_function_body(delegate)
                            .is_some_and(|d| d.contains("assert_write_allowed"))
                })
        };

        let mut problems = Vec::new();
        for name in &commands {
            let allowed = UNGATED.iter().any(|(n, _)| n == name);
            match find_function_body(name) {
                None => problems.push(format!("{name}: function not found by the source scan")),
                Some(body) if gated(&body) && allowed => {
                    problems.push(format!("{name}: gated, so remove it from UNGATED"))
                }
                Some(body) if !gated(&body) && !allowed => problems.push(format!(
                    "{name}: calls no assert_write_allowed and is not on UNGATED (add the gate, or list it with a reason)"
                )),
                Some(_) => {}
            }
        }
        for (name, _) in UNGATED {
            if !commands.iter().any(|c| c == name) {
                problems.push(format!("{name}: on UNGATED but not a registered command"));
            }
        }
        assert!(
            problems.is_empty(),
            "write-gate coverage problems: {problems:#?}"
        );
    }

    #[test]
    fn test_read_commands_available_when_locked() {
        let read_commands = [
            "transactions_list",
            "transactions_get",
            "transactions_search",
            "transactions_export_csv",
            "instruments_list",
            "instruments_get",
            "categories_list",
            "tags_list",
            "dashboard_summary",
            "statements_list",
            "statements_get_pdf",
            "reconciliation_clusters_list",
            "reconciliation_clusters_get",
            "reconciliation_get_unassigned_transactions",
            "scans_status",
            "scans_failed_count",
            "pipeline_status",
            "license_get_status",
            "auth_get_consent_history",
            "settings_export_backup",
        ];

        let mut wrongly_gated = Vec::new();
        for name in read_commands {
            if let Some(body) = find_function_body(name) {
                if body.contains("assert_write_allowed") {
                    wrongly_gated.push(name);
                }
            }
        }

        assert!(
            wrongly_gated.is_empty(),
            "these read-only commands must remain available when LOCKED, but call assert_write_allowed: {:#?}",
            wrongly_gated
        );
    }

    fn setup_tx_test_db() -> rusqlite::Connection {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, merchant_display_name, category_id, is_deleted) \
             VALUES ('tx_1', 'inst_1', 1000, 'INR', 'debit', 'ZZZTEST MKTP', 'cat_old', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transaction_observations (id, canonical_transaction_id, source_pipeline, source_record_id, fingerprint) \
             VALUES ('obs_1', 'tx_1', 'gmail_transaction', 'msg_1', 'fp_1')",
            [],
        )
        .unwrap();
        conn
    }

    /// D10: the user can correct a transaction's counterparty kind; the
    /// correction is logged as feedback for the learning loop.
    #[test]
    fn counterparty_kind_correction_is_saved_and_logged() {
        let conn = setup_tx_test_db();
        apply_counterparty_kind_update(&conn, "tx_1", "person").unwrap();
        let (kind, logged): (Option<String>, i64) = conn
            .query_row(
                "SELECT counterparty_kind, (SELECT COUNT(*) FROM feedback_log
                    WHERE transaction_id = 'tx_1' AND field_name = 'counterparty_kind')
                 FROM transactions WHERE id = 'tx_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind.as_deref(), Some("person"));
        assert_eq!(logged, 1);

        // Unchanged value: no new feedback row.
        apply_counterparty_kind_update(&conn, "tx_1", "person").unwrap();
        let logged: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM feedback_log WHERE transaction_id = 'tx_1' AND field_name = 'counterparty_kind'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(logged, 1);

        assert!(apply_counterparty_kind_update(&conn, "tx_1", "alien").is_err());
    }

    #[test]
    fn test_category_update_writes_feedback_log() {
        let conn = setup_tx_test_db();
        apply_transaction_field_update(
            &conn,
            "tx_1",
            None,
            Some("cat_new".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM feedback_log WHERE transaction_id = 'tx_1' AND field_name = 'category_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        let new_cat: String = conn
            .query_row(
                "SELECT category_id FROM transactions WHERE id = 'tx_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_cat, "cat_new");
    }

    #[test]
    fn test_merchant_update_creates_alias() {
        let conn = setup_tx_test_db();
        apply_transaction_field_update(
            &conn,
            "tx_1",
            Some("Acme Streaming".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let alias_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM merchant_aliases WHERE alias_raw = 'ZZZTEST MKTP'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            alias_count, 1,
            "the old raw merchant text must be recorded as a new alias"
        );

        let (merchant, entity_id): (String, Option<String>) = conn
            .query_row(
                "SELECT merchant_display_name, merchant_entity_id FROM transactions WHERE id = 'tx_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(merchant, "Acme Streaming");
        assert!(
            entity_id.is_some(),
            "the transaction must be linked to a resolved merchant entity"
        );
    }

    #[test]
    fn test_unchanged_value_produces_no_feedback() {
        let conn = setup_tx_test_db();
        let contexts = apply_transaction_field_update(
            &conn,
            "tx_1",
            Some("ZZZTEST MKTP".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(
            contexts.is_empty(),
            "a no-op edit must not enqueue learning work"
        );

        let logged: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM feedback_log WHERE transaction_id = 'tx_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(logged, 0);
    }

    #[test]
    fn test_amount_and_date_corrections_are_captured() {
        let conn = setup_tx_test_db();
        let contexts = apply_transaction_field_update(
            &conn,
            "tx_1",
            None,
            None,
            None,
            None,
            Some(99900),
            Some("credit".to_string()),
            Some("2026-07-14".to_string()),
            None,
        )
        .unwrap();

        let fields: std::collections::HashSet<&str> =
            contexts.iter().map(|c| c.field_name.as_str()).collect();
        assert!(fields.contains("amount"), "got {fields:?}");
        assert!(fields.contains("direction"), "got {fields:?}");
        assert!(fields.contains("event_time"), "got {fields:?}");
    }

    #[test]
    fn test_category_is_logged_but_never_queued_for_learning() {
        let conn = setup_tx_test_db();
        let contexts = apply_transaction_field_update(
            &conn,
            "tx_1",
            None,
            Some("cat_new".to_string()),
            Some("a note".to_string()),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        assert!(
            contexts
                .iter()
                .all(|c| c.field_name != "category_id" && c.field_name != "notes"),
            "classification fields must not reach the rule synthesizer"
        );
        let logged: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM feedback_log
                 WHERE transaction_id = 'tx_1' AND field_name = 'category_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(logged, 1, "but the audit trail must still record it");
    }

    #[test]
    fn test_wrong_bank_report_writes_override_and_feedback() {
        let conn = setup_tx_test_db();
        apply_wrong_bank_report(&conn, "tx_1", "alerts.example.net", "Kotak Bank").unwrap();

        let overrides = crate::db::sender_bank_overrides::select_active(&conn).unwrap();
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].domain, "alerts.example.net");
        assert_eq!(overrides[0].bank_name, "Kotak Bank");

        let logged: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM feedback_log
                 WHERE transaction_id = 'tx_1' AND field_name = 'sender_bank'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(logged, 1);

        let instrument: Option<String> = conn
            .query_row(
                "SELECT instrument_id FROM transactions WHERE id = 'tx_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            instrument.as_deref(),
            Some("inst_1"),
            "a wrong-bank report must not reassign the instrument"
        );
    }

    #[test]
    fn test_wrong_bank_report_rejects_an_empty_domain() {
        let conn = setup_tx_test_db();
        assert!(apply_wrong_bank_report(&conn, "tx_1", "   ", "Kotak Bank").is_err());
    }

    #[test]
    fn test_wrong_bank_report_is_idempotent_per_domain() {
        let conn = setup_tx_test_db();
        apply_wrong_bank_report(&conn, "tx_1", "alerts.example.net", "Kotak Bank").unwrap();
        apply_wrong_bank_report(&conn, "tx_1", "alerts.example.net", "Axis Bank").unwrap();

        let overrides = crate::db::sender_bank_overrides::select_all(&conn).unwrap();
        assert_eq!(overrides.len(), 1, "one domain, one override");
        assert_eq!(overrides[0].bank_name, "Axis Bank", "the newer report wins");
    }

    #[test]
    fn test_upload_command_rejects_missing_file() {
        assert!(validate_upload_files_non_empty(&[]).is_err());
        assert!(validate_upload_files_non_empty(&["/tmp/a.pdf".to_string()]).is_ok());
    }

    /// Audit N-D1: the size limit is checked from the file's metadata before
    /// anything is read; a missing path or a directory is refused.
    #[test]
    fn test_read_upload_checks_size_before_reading() {
        let dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = dir.join("ok.pdf");
        std::fs::write(&ok, b"%PDF-1.4 small").unwrap();
        assert_eq!(
            read_upload(ok.to_str().unwrap()).unwrap(),
            b"%PDF-1.4 small"
        );

        let big = dir.join("big.pdf");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(crate::statements::validator::MAX_PDF_BYTES as u64 + 1)
            .unwrap();
        assert!(matches!(
            read_upload(big.to_str().unwrap()),
            Err(crate::error::AppError::FileTooLarge(_))
        ));
        assert!(read_upload(dir.join("missing.pdf").to_str().unwrap()).is_err());
        assert!(read_upload(dir.to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_no_command_returns_pdf_bytes() {
        fn struct_field_block(src: &str, struct_name: &str) -> String {
            let marker = format!("struct {struct_name} {{");
            let start = src
                .find(&marker)
                .unwrap_or_else(|| panic!("struct {struct_name} not found"));
            let body_start = start + marker.len();
            let end = src[body_start..].find('}').unwrap();
            src[body_start..body_start + end].to_string()
        }

        let commands_mod_src =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/commands/mod.rs"))
                .unwrap();
        let commands_data_src =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/commands/data.rs"))
                .unwrap();
        let statement_entries_src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/db/statement_entries.rs"
        ))
        .unwrap();

        {
            let (src, name) = (&commands_mod_src, "UploadResult");
            let block = struct_field_block(src, name);
            assert!(
                !block.contains("Vec<u8>"),
                "{name} must never carry raw byte content: {block}"
            );
        }
        for (src, name) in [
            (&commands_data_src, "StatementRecord"),
            (&commands_data_src, "StatementsPage"),
        ] {
            let block = struct_field_block(src, name);
            assert!(
                !block.contains("Vec<u8>"),
                "{name} must never carry raw byte content: {block}"
            );
        }
        let entries_block = struct_field_block(&statement_entries_src, "StatementEntriesRow");
        assert!(
            !entries_block.contains("Vec<u8>"),
            "StatementEntriesRow must never carry raw byte content"
        );
    }

    #[tokio::test]
    async fn test_no_pdf_bytes_written_to_sqlite_or_disk() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test.db");
        let pool = crate::db::init_db(db_path.clone()).await.unwrap();

        let conn = pool.get().await.unwrap();

        let column_types: Vec<String> = conn
            .interact(|c| {
                let mut stmt = c.prepare("PRAGMA table_info(statements)").unwrap();
                let types: Vec<String> = stmt
                    .query_map([], |row| row.get::<_, String>(2))
                    .unwrap()
                    .filter_map(|r| r.ok())
                    .collect();
                Ok::<_, rusqlite::Error>(types)
            })
            .await
            .unwrap()
            .unwrap();

        let has_blob_column = column_types
            .iter()
            .any(|t| t.to_uppercase().contains("BLOB"));
        assert!(
            !has_blob_column,
            "statements table must not have any BLOB column that could store raw PDF bytes. \
             Found BLOB columns: {:?}",
            column_types
        );

        let entry_types: Vec<String> = conn
            .interact(|c| {
                let mut stmt = c.prepare("PRAGMA table_info(statement_entries)").unwrap();
                let types: Vec<String> = stmt
                    .query_map([], |row| row.get::<_, String>(2))
                    .unwrap()
                    .filter_map(|r| r.ok())
                    .collect();
                Ok::<_, rusqlite::Error>(types)
            })
            .await
            .unwrap()
            .unwrap();

        let entry_has_blob = entry_types.iter().any(|t| t.to_uppercase() == "BLOB");
        assert!(
            !entry_has_blob,
            "statement_entries table must not have any BLOB column for PDF storage. \
             Found types: {:?}",
            entry_types
        );

        let db_bytes = std::fs::read(&db_path).unwrap();
        let pdf_magic = b"%PDF";
        let db_contains_pdf = db_bytes.windows(4).any(|w| w == pdf_magic);
        assert!(
            !db_contains_pdf,
            "SQLite database file must not contain raw PDF magic bytes — \
             this would indicate PDF bytes were written to disk"
        );
    }

    #[tokio::test]
    async fn test_duplicate_skip_writes_audit_log_with_period() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        super::log_duplicate_skipped_audit(
            "HDFC_Jan_2026.pdf",
            Some(&("2026-01-01".to_string(), "2026-01-31".to_string())),
            &pool,
        )
        .await;

        let conn = pool.get().await.unwrap();
        let (action, after_json): (String, String) = conn
            .interact(|c| {
                c.query_row(
                    "SELECT action, after_json FROM audit_log WHERE action = 'statement_duplicate_skipped'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap()
            .unwrap();

        assert_eq!(action, "statement_duplicate_skipped");
        let parsed: serde_json::Value = serde_json::from_str(&after_json).unwrap();
        assert_eq!(parsed["billing_period_start"], "2026-01-01");
        assert_eq!(parsed["billing_period_end"], "2026-01-31");
        assert_eq!(parsed["filename"], "HDFC_Jan_2026.pdf");
    }

    /// The commit summary counts what the engine decided per row (audit F8-5).
    #[test]
    fn test_statement_commit_summary_counts_engine_decisions() {
        let c = crate::db::test_helpers::setup_test_db();
        c.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        for (i, decision) in [
            "new_canonical",
            "new_canonical",
            "auto_matched_scored",
            "ambiguous_pending",
        ]
        .iter()
        .enumerate()
        {
            c.execute(
                "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, statement_id) \
                 VALUES (?1, 'statement_pdf', ?1, 'st1')",
                [format!("o{i}")],
            )
            .unwrap();
            c.execute(
                "INSERT INTO match_decisions (id, observation_id, score, decision, review_status, created_at) \
                 VALUES (?1, ?2, 0, ?3, 'not_required', CURRENT_TIMESTAMP)",
                rusqlite::params![format!("md{i}"), format!("o{i}"), decision],
            )
            .unwrap();
        }
        for i in 0..5 {
            c.execute(
                "INSERT INTO statement_entries (id, statement_id) VALUES (?1, 'st1')",
                [format!("e{i}")],
            )
            .unwrap();
        }
        let summary = super::statement_commit_summary(&c, "st1").unwrap();
        assert_eq!(
            summary,
            super::StatementCommitSummary {
                new: 2,
                matched: 1,
                needs_review: 1,
                skipped: 1
            }
        );
    }

    #[test]
    fn test_list_unprocessed_grouped_by_status() {
        use crate::db::unprocessed_statements::UnprocessedStatementRow;

        fn make_row(id: &str, status: &str) -> UnprocessedStatementRow {
            UnprocessedStatementRow {
                id: id.to_string(),
                statement_source_json: serde_json::json!({ "filename": format!("{id}.pdf") })
                    .to_string(),
                failure_type: "password_required".to_string(),
                failure_reason: String::new(),
                status: status.to_string(),
                resolved_statement_id: None,
                created_at: None,
                updated_at: None,
            }
        }

        let rows = vec![
            make_row("s1", "awaiting_password"),
            make_row("s2", "pending_retry"),
            make_row("s3", "failed"),
            make_row("s4", "awaiting_password"),
        ];

        let grouped = serde_json::to_value(super::group_unprocessed_by_status(rows)).unwrap();
        assert_eq!(grouped["awaiting_password"].as_array().unwrap().len(), 2);
        assert_eq!(grouped["pending_retry"].as_array().unwrap().len(), 1);
        assert_eq!(grouped["failed"].as_array().unwrap().len(), 1);
        assert_eq!(grouped["awaiting_password"][0]["statement_id"], "s1");
        assert_eq!(grouped["awaiting_password"][0]["filename"], "s1.pdf");
    }

    /// A statement parked at the Instrument Gate must be listed, with its
    /// issuer hint and reason, so it can be confirmed after a restart. It used
    /// to fall into the `_` arm and vanish from the UI (audit F8-1).
    #[test]
    fn test_awaiting_instrument_statements_are_listed_with_hint() {
        use crate::db::unprocessed_statements::UnprocessedStatementRow;
        let row = UnprocessedStatementRow {
            id: "s9".to_string(),
            statement_source_json: serde_json::json!({
                "filename": "slice Credit Card Statement - November 2026.pdf",
                "issuer_hint": "Slice",
            })
            .to_string(),
            failure_type: "instrument_unresolved".to_string(),
            failure_reason: "The card or account number could not be read from this statement."
                .to_string(),
            status: "awaiting_instrument_confirmation".to_string(),
            resolved_statement_id: None,
            created_at: None,
            updated_at: None,
        };
        let grouped = serde_json::to_value(super::group_unprocessed_by_status(vec![row])).unwrap();
        let entries = grouped["awaiting_instrument"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["statement_id"], "s9");
        assert_eq!(entries[0]["issuer_hint"], "Slice");
        assert_eq!(
            entries[0]["failure_reason"],
            "The card or account number could not be read from this statement."
        );
    }

    /// U-22: the parked statement keeps the email it came from, and that
    /// email's bank is the hint when the parser gave none.
    #[test]
    fn a_parked_statement_keeps_its_source_email() {
        let email = serde_json::json!({
            "sender": "slice <statements@sliceit.com>",
            "subject": "Your November statement",
            "date": "Tue, 2 Dec 2026 09:00:00 +0530",
            "bank_name": "Slice (North East Small Finance Bank)",
        });
        let v = super::awaiting_instrument_source("h", "s.pdf", None, Some(&email));
        assert_eq!(v["sender"], "slice <statements@sliceit.com>");
        assert_eq!(v["subject"], "Your November statement");
        assert_eq!(v["issuer_hint"], "Slice (North East Small Finance Bank)");
        let v = super::awaiting_instrument_source("h", "s.pdf", Some("Slice"), Some(&email));
        assert_eq!(v["issuer_hint"], "Slice");
        let v = super::awaiting_instrument_source("h", "s.pdf", None, None);
        assert!(v["sender"].is_null());
    }

    #[tokio::test]
    async fn test_retry_reuses_saved_password() {
        use crate::statements::password::{
            try_all_stored_passwords, try_stored_passwords, PasswordResolutionResult,
        };

        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES ('inst_a', 'credit_card', 'HDFC', '1111')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES ('inst_b', 'credit_card', 'ICICI', '2222')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO pdf_passwords (id, instrument_id, password_ciphertext, success_count, created_at) \
                 VALUES ('pw_a', 'inst_a', X'0102030405060708090A0B0C0D0E0F1011121314', 0, datetime('now'))",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO pdf_passwords (id, instrument_id, password_ciphertext, success_count, created_at) \
                 VALUES ('pw_b', 'inst_b', X'0102030405060708090A0B0C0D0E0F1011121314', 0, datetime('now'))",
                [],
            )
            .unwrap();
        })
        .await
        .unwrap();

        let old_bug_result = try_stored_passwords("", b"%PDF-1.4 fake", &pool)
            .await
            .unwrap();
        assert_eq!(old_bug_result, PasswordResolutionResult::PromptRequired);

        let scoped_count: i64 = conn
            .interact(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM pdf_passwords WHERE instrument_id = ''",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(scoped_count, 0, "no real instrument has an empty-string id");

        let result = try_all_stored_passwords(b"%PDF-1.4 fake", &pool)
            .await
            .unwrap();
        assert_eq!(result, PasswordResolutionResult::PromptRequired);
    }

    #[tokio::test]
    async fn test_discard_removes_row_and_logs_audit() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            c.execute(
                "INSERT INTO unprocessed_statements \
                 (id, statement_source_json, failure_type, failure_reason, status) \
                 VALUES ('11111111-1111-4111-8111-111111111111', '{}', 'password_required', '', 'awaiting_password')",
                [],
            )
            .unwrap();
        })
        .await
        .unwrap();

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        app.manage(pool.clone());

        let result = statements_discard(
            "11111111-1111-4111-8111-111111111111".to_string(),
            app.state::<deadpool_sqlite::Pool>(),
        )
        .await
        .unwrap();
        assert_eq!(result["status"], "discarded");

        let conn2 = pool.get().await.unwrap();
        let remaining: i64 = conn2
            .interact(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM unprocessed_statements WHERE id = '11111111-1111-4111-8111-111111111111'",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remaining, 0, "row must be permanently removed");

        let (action, resource_id): (String, Option<String>) = conn2
            .interact(|c| {
                c.query_row(
                    "SELECT action, resource_id FROM audit_log WHERE action = 'statement_discarded'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(action, "statement_discarded");
        assert_eq!(
            resource_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );

        let second_attempt = statements_discard(
            "11111111-1111-4111-8111-111111111111".to_string(),
            app.state::<deadpool_sqlite::Pool>(),
        )
        .await;
        assert!(second_attempt.is_err());
    }

    /// Review P3: a draft with unreadable pages commits only once the user
    /// acknowledges that rows may be missing.
    #[tokio::test]
    async fn test_partial_draft_needs_acknowledgement_to_commit() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        seed_test_draft(&pool, "draft_partial", "inst_partial", "3333").await;
        pool.get()
            .await
            .unwrap()
            .interact(|c| {
                c.execute(
                    "UPDATE statement_drafts SET missing_pages = '[3]' WHERE id = 'draft_partial'",
                    [],
                )
            })
            .await
            .unwrap()
            .unwrap();

        let refused = commit_staged_draft(
            "draft_partial",
            edited_metadata_fixture(),
            edited_rows_fixture(),
            false,
            &pool,
            app.handle(),
        )
        .await;
        assert!(refused
            .unwrap_err()
            .to_string()
            .contains("statement_partial"));

        commit_staged_draft(
            "draft_partial",
            edited_metadata_fixture(),
            edited_rows_fixture(),
            true,
            &pool,
            app.handle(),
        )
        .await
        .expect("an acknowledged partial draft commits");
    }

    async fn seed_test_draft(pool: &deadpool_sqlite::Pool, id: &str, inst_id: &str, masked: &str) {
        let conn = pool.get().await.unwrap();
        let id = id.to_string();
        let inst_id_owned = inst_id.to_string();
        let masked_owned = masked.to_string();
        conn.interact(move |c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) VALUES (?1, 'credit_card', 'HDFC', ?2)",
                rusqlite::params![inst_id_owned, masked_owned],
            )
            .unwrap();
            let row = crate::db::statement_drafts::StatementDraftRow {
                id: id.clone(),
                origin: "manual_upload".to_string(),
                file_hash: format!("hash_{}", id),
                instrument_id: Some(inst_id_owned.clone()),
                issuer_name: Some("HDFC".to_string()),
                masked_identifier: Some(masked_owned.clone()),
                instrument_type: Some("credit_card".to_string()),
                billing_period_start: Some("2026-06-01".to_string()),
                billing_period_end: Some("2026-06-30".to_string()),
                due_date: Some("2026-07-10".to_string()),
                statement_date: None,
                current_balance: Some(100_000),
                minimum_due: Some(5_000),
                rows_json: serde_json::to_string(&vec![crate::statements::row_extractor::StatementRow {
                    transaction_date: "2026-06-05".to_string(),
                    merchant_raw: "ORIGINAL MERCHANT".to_string(),
                    amount_minor: 10000,
                    currency: "INR".to_string(),
                    direction: "debit".to_string(),
                    reference_id: None,
                    row_index: 0,
                    llm_extracted: false,
                    balance_after_minor: None,
                    proof: crate::statements::row_extractor::RowProof::Unproven,
                }])
                .unwrap(),
                status: "pending_review".to_string(),
                created_at: None,
                updated_at: None,
                missing_pages: None,
                missed_lines: None,
                network: None,
                password_ciphertext: None,
                opening_balance: None,
            };
            crate::db::statement_drafts::insert(c, &row).unwrap();
        })
        .await
        .unwrap();
    }

    fn edited_metadata_fixture() -> DraftMetadataUpdate {
        DraftMetadataUpdate {
            issuer_name: "HDFC".to_string(),
            masked_identifier: "3333".to_string(),
            instrument_type: "credit_card".to_string(),
            billing_period_start: Some("2026-06-01".to_string()),
            billing_period_end: Some("2026-06-30".to_string()),
            due_date: Some("2026-07-20".to_string()),
            statement_date: Some("2026-06-30".to_string()),
            current_balance: Some(100_000),
            minimum_due: Some(5_000),
        }
    }

    fn edited_rows_fixture() -> Vec<crate::statements::row_extractor::StatementRow> {
        vec![crate::statements::row_extractor::StatementRow {
            transaction_date: "2026-06-05".to_string(),
            merchant_raw: "CORRECTED MERCHANT".to_string(),
            amount_minor: 10000,
            currency: "INR".to_string(),
            direction: "debit".to_string(),
            reference_id: None,
            row_index: 0,
            llm_extracted: false,
            balance_after_minor: None,
            proof: crate::statements::row_extractor::RowProof::Unproven,
        }]
    }

    #[tokio::test]
    async fn test_commit_staged_draft_persists_edited_values_not_original() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();

        seed_test_draft(&pool, "draft_commit", "inst_commit", "3333").await;

        let stmt_id = commit_staged_draft(
            "draft_commit",
            edited_metadata_fixture(),
            edited_rows_fixture(),
            false,
            &pool,
            app.handle(),
        )
        .await
        .unwrap();

        let conn2 = pool.get().await.unwrap();
        let (due_date, statement_date): (Option<String>, Option<String>) = {
            let sid = stmt_id.clone();
            conn2
                .interact(move |c| {
                    c.query_row(
                        "SELECT due_date, statement_date FROM statements WHERE id = ?",
                        [&sid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                })
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(due_date.as_deref(), Some("2026-07-20"));
        assert_eq!(statement_date.as_deref(), Some("2026-06-30"));

        let merchant: String = conn2
            .interact(move |c| {
                c.query_row(
                    "SELECT merchant_raw FROM statement_entries WHERE statement_id = ?",
                    [&stmt_id],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(merchant, "CORRECTED MERCHANT");

        let draft_status: String = conn2
            .interact(|c| {
                c.query_row(
                    "SELECT status FROM statement_drafts WHERE id = 'draft_commit'",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(draft_status, "committed");
    }

    #[tokio::test]
    async fn test_commit_staged_draft_twice_errors_second_time() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();

        seed_test_draft(&pool, "draft_commit2", "inst_commit2", "4444").await;

        let _ = commit_staged_draft(
            "draft_commit2",
            edited_metadata_fixture(),
            edited_rows_fixture(),
            false,
            &pool,
            app.handle(),
        )
        .await
        .unwrap();

        let second = commit_staged_draft(
            "draft_commit2",
            edited_metadata_fixture(),
            edited_rows_fixture(),
            false,
            &pool,
            app.handle(),
        )
        .await;
        assert!(second.is_err());
    }

    /// Review H7: a double click (two concurrent commits) books once, and
    /// re-committing a draft returned to review rewrites the same statement,
    /// entries and observations instead of duplicating them.
    #[tokio::test]
    async fn test_commit_is_claimed_once_and_recommit_is_idempotent() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        seed_test_draft(&pool, "draft_h7", "inst_h7", "7777").await;

        let (a, b) = tokio::join!(
            commit_staged_draft(
                "draft_h7",
                edited_metadata_fixture(),
                edited_rows_fixture(),
                false,
                &pool,
                app.handle()
            ),
            commit_staged_draft(
                "draft_h7",
                edited_metadata_fixture(),
                edited_rows_fixture(),
                false,
                &pool,
                app.handle()
            ),
        );
        assert_eq!([a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(), 1);
        let first_id = a.or(b).unwrap();

        // Simulate a commit that failed part-way and was returned to review.
        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            crate::db::statement_drafts::update_status(c, "draft_h7", "pending_review")
        })
        .await
        .unwrap()
        .unwrap();
        let second_id = commit_staged_draft(
            "draft_h7",
            edited_metadata_fixture(),
            edited_rows_fixture(),
            false,
            &pool,
            app.handle(),
        )
        .await
        .unwrap();
        assert_eq!(
            first_id, second_id,
            "statement id is derived from the draft"
        );

        let sid = second_id.clone();
        let (stmts, entries, obs): (i64, i64, i64) = conn
            .interact(move |c| {
                let q = |sql: &str| c.query_row(sql, [&sid], |r| r.get::<_, i64>(0)).unwrap();
                (
                    q("SELECT COUNT(*) FROM statements WHERE id = ?1"),
                    q("SELECT COUNT(*) FROM statement_entries WHERE statement_id = ?1"),
                    q("SELECT COUNT(*) FROM transaction_observations WHERE statement_id = ?1"),
                )
            })
            .await
            .unwrap();
        assert_eq!((stmts, entries, obs), (1, 1, 1));
    }

    /// Review H7 follow-up: one row that cannot be booked rolls back the whole
    /// commit — no statement, entries or observations remain — and the draft
    /// goes back to review.
    #[tokio::test]
    async fn test_failed_row_rolls_back_the_whole_commit() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        seed_test_draft(&pool, "draft_rb", "inst_rb", "8888").await;
        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            c.execute_batch(
                "CREATE TRIGGER fail_one_row BEFORE INSERT ON transaction_observations
                 WHEN NEW.merchant_raw = 'BOOM'
                 BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
            )
        })
        .await
        .unwrap()
        .unwrap();

        let mut rows = edited_rows_fixture();
        let mut bad = rows[0].clone();
        bad.row_index = 1;
        bad.merchant_raw = "BOOM".into();
        bad.amount_minor = 777;
        rows.push(bad);
        let res = commit_staged_draft(
            "draft_rb",
            edited_metadata_fixture(),
            rows,
            false,
            &pool,
            app.handle(),
        )
        .await;
        assert!(res.is_err());

        let (stmts, entries, obs, status): (i64, i64, i64, String) = conn
            .interact(|c| {
                let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
                (
                    n("SELECT COUNT(*) FROM statements WHERE parse_status = 'parsed'"),
                    n("SELECT COUNT(*) FROM statement_entries"),
                    n("SELECT COUNT(*) FROM transaction_observations"),
                    c.query_row(
                        "SELECT status FROM statement_drafts WHERE id = 'draft_rb'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap(),
                )
            })
            .await
            .unwrap();
        assert_eq!(
            (stmts, entries, obs),
            (0, 0, 0),
            "nothing may be half-booked"
        );
        assert_eq!(status, "pending_review");
    }

    /// A tag rewrite that fails part-way rolls the whole edit back, so the
    /// transaction keeps its old tags instead of losing them silently.
    #[test]
    fn failed_tag_edit_keeps_the_old_tags() {
        let conn = crate::db::test_helpers::setup_test_db();
        let tx_id = uuid::Uuid::new_v4();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO transactions (id, amount_minor) VALUES (?1, 100)",
            [tx_id.to_string()],
        )
        .unwrap();
        conn.execute("INSERT INTO tags (id, name) VALUES ('t_old', 'old')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO transaction_tags (transaction_id, tag_id) VALUES (?1, 't_old')",
            [tx_id.to_string()],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_new_tag BEFORE INSERT ON transaction_tags
             WHEN NEW.tag_id != 't_old'
             BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
        )
        .unwrap();

        let res = super::apply_transaction_update(
            &conn,
            super::TransactionUpdatePayload {
                transaction_id: tx_id,
                merchant_display_name: None,
                category_id: None,
                notes: None,
                location: None,
                tags: Some(vec!["new".into()]),
                amount_minor: None,
                direction: None,
                event_time: None,
                instrument_id: None,
                counterparty_kind: None,
            },
        );
        assert!(res.is_err(), "the failure must be reported, not swallowed");
        let tags: Vec<String> = conn
            .prepare("SELECT tag_id FROM transaction_tags WHERE transaction_id = ?1")
            .unwrap()
            .query_map([tx_id.to_string()], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            tags,
            vec!["t_old".to_string()],
            "old tags survive a failed edit"
        );
    }

    #[test]
    fn stuck_committing_drafts_return_to_review() {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute(
            "INSERT INTO statement_drafts (id, origin, file_hash, rows_json, status)
             VALUES ('d1', 'manual_upload', 'h', '[]', 'committing'),
                    ('d2', 'manual_upload', 'h2', '[]', 'committed')",
            [],
        )
        .unwrap();
        assert_eq!(
            crate::db::statement_drafts::reset_stuck_committing(&conn).unwrap(),
            1
        );
        let status = |id: &str| -> String {
            conn.query_row(
                "SELECT status FROM statement_drafts WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(status("d1"), "pending_review");
        assert_eq!(status("d2"), "committed");
    }

    #[tokio::test]
    async fn test_discard_staged_draft_removes_row_and_pdf() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let app_data_dir = temp_dir.join("app_data");
        std::fs::create_dir_all(&app_data_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        seed_test_draft(&pool, "draft_discard", "inst_discard", "5555").await;
        crate::statements::pdf_storage::store_pdf(&app_data_dir, "draft_discard", b"%PDF-fake")
            .unwrap();

        discard_staged_draft("draft_discard", &app_data_dir, &pool)
            .await
            .unwrap();

        let conn = pool.get().await.unwrap();
        let gone = conn
            .interact(|c| crate::db::statement_drafts::select_by_id(c, "draft_discard"))
            .await
            .unwrap()
            .unwrap();
        assert!(gone.is_none());
        assert!(
            crate::statements::pdf_storage::read_pdf(&app_data_dir, "draft_discard")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_list_unprocessed_includes_awaiting_review_drafts() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        seed_test_draft(&pool, "draft_lu", "inst_lu", "6666").await;

        let conn = pool.get().await.unwrap();
        let rows = conn
            .interact(|c| crate::db::statement_drafts::select_pending_review(c))
            .await
            .unwrap()
            .unwrap();
        let grouped = serde_json::to_value(group_drafts_for_review(rows)).unwrap();
        assert_eq!(grouped.as_array().unwrap().len(), 1);
        assert_eq!(grouped[0]["issuer_name"], "HDFC");
        assert_eq!(grouped[0]["masked_identifier"], "6666");
    }

    #[tokio::test]
    async fn test_manual_transaction_persists_reference_id() {
        use tauri::test::{mock_builder, mock_context};

        let app_handle = mock_builder()
            .build(mock_context(tauri::test::noop_assets()))
            .unwrap()
            .handle()
            .clone();

        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        let instrument_id = uuid::Uuid::new_v4();
        let conn = pool.get().await.unwrap();
        conn.interact(move |c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES (?1, 'credit_card', 'HDFC', '4021')",
                rusqlite::params![instrument_id.to_string()],
            )
        })
        .await
        .unwrap()
        .unwrap();

        let payload = ManualTransactionPayload {
            amount_minor: 10000,
            currency: "INR".to_string(),
            direction: "debit".to_string(),
            event_time: "2026-06-10 12:00:00".to_string(),
            merchant_name: "Amazon".to_string(),
            instrument_id,
            reference_id: Some("REF999".to_string()),
        };

        create_manual_transaction(payload, &pool, &app_handle)
            .await
            .unwrap();

        let conn = pool.get().await.unwrap();
        let stored: Option<String> = conn
            .interact(|c| {
                c.query_row(
                    "SELECT reference_id FROM transaction_observations WHERE merchant_raw = 'Amazon'",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored, Some("REF999".to_string()));
    }
}
