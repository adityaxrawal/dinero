//! User-submitted feedback, optionally bundled with diagnostic logs.
//!
//! Submission is explicit and user-initiated -- nothing is sent in the
//! background. Attaching logs is a separate opt-in, since logs are far more
//! revealing than the feedback text itself.

use chrono::Local;
use std::path::PathBuf;
use tauri::State;
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;

const FEEDBACK_RETENTION_DAYS: u64 = 7;
const FEEDBACK_KEY_LABEL: &[u8] = b"dinero-feedback-note-key-v1";

#[derive(Clone)]
pub struct FeedbackManager {
    app_data_dir: PathBuf,
}

impl FeedbackManager {
    /// Creates a manager rooted at the app data directory.
    pub fn new(app_data_dir: PathBuf) -> Self {
        Self { app_data_dir }
    }

    /// Stores a feedback note, encrypted.
    pub async fn submit_feedback_note(&self, text: String) -> Result<String, String> {
        let feedback_dir = self.app_data_dir.join("audit_log").join("feedback");
        if let Err(e) = tokio::fs::create_dir_all(&feedback_dir).await {
            tracing::error!("Failed to create feedback directory: {}", e);
            return Err("Failed to create feedback directory".into());
        }

        crate::at_rest::prune_older_than(&feedback_dir, FEEDBACK_RETENTION_DAYS);

        let timestamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
        let report_path = feedback_dir.join(format!("feedback_{}.enc", timestamp));

        let report = format!(
            "Dinero User Feedback\nTimestamp: {}\nInclude Logs: false\n\nFeedback:\n{}\n",
            Local::now().to_rfc3339(),
            text
        );
        // Encrypted at rest because a user describing a problem routinely
        // quotes the financial data involved.
        let encrypted = crate::at_rest::encrypt(FEEDBACK_KEY_LABEL, &report, "feedback note");

        match OpenOptions::new()
            .create(true)
            .write(true)
            .append(true)
            .open(&report_path)
            .await
        {
            Ok(mut file) => {
                if let Err(e) = file.write_all(&encrypted).await {
                    tracing::error!("Failed to write feedback: {}", e);
                    return Err("Failed to write feedback".into());
                }
                tracing::info!(
                    "User feedback written (encrypted) to {}",
                    report_path.display()
                );
                Ok(report_path.display().to_string())
            }
            Err(e) => {
                tracing::error!("Failed to open feedback file: {}", e);
                Err("Failed to open feedback file".into())
            }
        }
    }

    /// The app data directory this manager writes into.
    pub fn app_data_dir(&self) -> &std::path::Path {
        &self.app_data_dir
    }
}

#[tauri::command]
/// Submits feedback, optionally attaching diagnostic logs.
///
/// Log attachment is a separate opt-in, since logs reveal far more than the
/// feedback text itself.
pub async fn submit_user_feedback(
    text: String,
    include_logs: bool,
    manager: State<'_, FeedbackManager>,
    pool: State<'_, deadpool_sqlite::Pool>,
) -> Result<String, crate::error::AppError> {
    if include_logs {
        let app_dir = manager.app_data_dir().to_path_buf();
        let conn = pool
            .get()
            .await
            .map_err(|e| crate::error::AppError::Db(e.to_string()))?;
        conn.interact(move |c| {
            crate::diagnostics::generate_diagnostic_bundle(&app_dir, c, Some(&text))
        })
        .await
        .map_err(|e| crate::error::AppError::Internal(e.to_string()))?
        .map_err(|e| crate::error::AppError::Io(e.to_string()))
        .map(|p| p.display().to_string())
    } else {
        manager
            .submit_feedback_note(text)
            .await
            .map_err(crate::error::AppError::Io)
    }
}
