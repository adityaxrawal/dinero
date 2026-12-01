//! Logging infrastructure, with redaction applied at the writer.
//!
//! Redaction sits in the writer rather than at call sites, which is what makes it
//! reliable: a log statement written anywhere in the codebase cannot bypass it by
//! forgetting to sanitise. Financial data will otherwise reach logs simply
//! because it is what this application handles.
//!
//! Logs are categorised into separate files so a diagnostic bundle can include
//! the relevant category without carrying everything, and old files are pruned so
//! they cannot grow without bound.
/// Where log files are written (and read back for diagnostics).
///
/// Debug builds keep the repository root (cargo runs from src-tauri, so that
/// level is stripped). Release builds use ~/Library/Logs/com.dinero.app: the
/// working directory of a bundled app is not writable (review L2).
pub fn log_base_dir() -> std::path::PathBuf {
    if cfg!(debug_assertions) {
        let mut dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        if dir.ends_with("src-tauri") {
            dir = dir
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .to_path_buf();
        }
        return dir;
    }
    let dir = std::env::var_os("HOME")
        .map(|h| {
            std::path::PathBuf::from(h)
                .join("Library")
                .join("Logs")
                .join("com.dinero.app")
        })
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub mod llm_logger;

use regex::Regex;
use std::fs;
use std::io::Write;
use std::path::Path;
use tracing_appender::non_blocking::NonBlocking;
use tracing_subscriber::fmt::writer::MakeWriter;

pub const DEFAULT_LOG_RETENTION_DAYS: u64 = 15;

const LOG_CATEGORY_BASENAMES: [&str; 8] = [
    "backend",
    "frontend",
    "api_calls",
    "network",
    "llm_calls",
    "combined",
    "app-logs",
    "ingestion_extraction",
];

/// Deletes log files past the retention window, bounding disk use.
pub fn prune_old_logs(log_dir: &Path) {
    let retention_days = std::env::var("DINERO_LOG_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_LOG_RETENTION_DAYS);
    let max_age = std::time::Duration::from_secs(retention_days * 24 * 60 * 60);

    let entries = match fs::read_dir(log_dir) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(
                "Failed to read log directory for pruning ({:?}): {}",
                log_dir,
                e
            );
            return;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        let is_target_log = LOG_CATEGORY_BASENAMES.iter().any(|base| {
            file_name.ends_with(&format!("_{base}.md"))
                || file_name.starts_with(&format!("{base}.log"))
        });

        if !is_target_log {
            continue;
        }

        let age = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|modified| modified.elapsed().ok());

        if let Some(age) = age {
            if age > max_age {
                if let Err(e) = fs::remove_file(&path) {
                    tracing::warn!("Failed to prune old log file {:?}: {}", path, e);
                } else {
                    tracing::info!(
                        "Pruned log file older than {} days: {:?}",
                        retention_days,
                        path
                    );
                }
            }
        }
    }
}

/// Redacts sensitive values from a log line.
///
/// Applied at the writer rather than at call sites, which is what makes it
/// reliable: no log statement anywhere can bypass it by forgetting to sanitise.
pub fn redact(text: &str) -> String {
    // Compiled once (audit C-7): this runs on every log line.
    static PATTERNS: std::sync::OnceLock<[(Regex, &str); 7]> = std::sync::OnceLock::new();
    static NUMBERS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            (
                Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").unwrap(),
                "[REDACTED_EMAIL]",
            ),
            // UPI handles have no TLD ("name@okhdfcbank").
            (
                Regex::new(r"\b[A-Za-z0-9._-]{2,}@[A-Za-z]{2,}\b").unwrap(),
                "[REDACTED_VPA]",
            ),
            (
                Regex::new(r"\b\d{4}[\s-]?\d{4}[\s-]?\d{4}[\s-]?\d{4}\b").unwrap(),
                "[REDACTED_CARD]",
            ),
            // Masked cards and accounts ("XX1234", "xxxx-1234", "**1234").
            (
                Regex::new(r"(?i)(?:x|\*){2,}[\s-]?\d{3,6}\b").unwrap(),
                "[REDACTED_CARD]",
            ),
            // Amounts as Indian bank mail writes them: ₹, Rs, Rs., INR.
            (
                Regex::new(r"(?i)(?:₹|\bRs\.?|\bINR)\s?[\d,]+(?:\.\d{1,2})?").unwrap(),
                "[REDACTED_AMOUNT]",
            ),
            // Structured fields as `{:#?}` prints them, across lines (audit M2).
            (
                Regex::new(r"(amount_minor|balance_after):\s*Some\(\s*-?\d+").unwrap(),
                "$1: Some([REDACTED_AMOUNT]",
            ),
            (
                Regex::new(r#"(masked_identifier|upi_vpa):\s*Some\(\s*"[^"]*""#).unwrap(),
                "$1: Some(\"[REDACTED]\"",
            ),
        ]
    });
    let secrets = SECRETS
        .get_or_init(|| Regex::new(r"(?i)(bearer|token|password|secret)\s*[:=]\s*\S+").unwrap());
    // A run of digits is a number to hide, unless it sits inside a Gmail
    // message id (16 hex digits) or a UUID: those are not personal and must
    // stay whole to trace one email across the logs (audit M1).
    let numbers = NUMBERS.get_or_init(|| Regex::new(r"\b[0-9a-fA-F-]{16,36}\b|\d{6,}").unwrap());
    let mut out = text.to_string();
    for (re, replacement) in patterns {
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out = numbers
        .replace_all(&out, |caps: &regex::Captures| {
            let tok = &caps[0];
            let uuid = tok.len() == 36 && tok.matches('-').count() == 4;
            let hex_id = tok.len() >= 16
                && !tok.contains('-')
                && tok.chars().any(|c| c.is_ascii_alphabetic());
            if uuid || hex_id {
                tok.to_string()
            } else {
                "[REDACTED_NUMBER]".to_string()
            }
        })
        .into_owned();
    secrets.replace_all(&out, "$1: [REDACTED]").into_owned()
}

static SECRETS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();

#[derive(Clone)]
pub struct RedactingWriter<W: Write> {
    inner: W,
}

impl<W: Write> RedactingWriter<W> {
    /// Wraps a writer so everything passing through it is redacted.
    pub fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    /// Redacts the buffer, then writes it to the inner writer.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match std::str::from_utf8(buf) {
            Ok(s) => {
                let redacted = redact(s);
                self.inner.write_all(redacted.as_bytes())?;
                Ok(buf.len())
            }
            Err(_) => self.inner.write(buf),
        }
    }

    /// Flushes the inner writer.
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub struct MultiWrite {
    target_writer: NonBlocking,
    combined_writer: NonBlocking,
}

impl Write for MultiWrite {
    /// Writes to every underlying sink.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.target_writer.write_all(buf);
        let _ = self.combined_writer.write_all(buf);
        Ok(buf.len())
    }

    /// Flushes every underlying sink.
    fn flush(&mut self) -> std::io::Result<()> {
        let _ = self.target_writer.flush();
        let _ = self.combined_writer.flush();
        Ok(())
    }
}

#[derive(Clone)]
pub struct CategorizedLogWriters {
    backend: NonBlocking,
    frontend: NonBlocking,
    api_calls: NonBlocking,
    network: NonBlocking,
    llm_calls: NonBlocking,
    combined: NonBlocking,
    ingestion_extraction: NonBlocking,
}

impl CategorizedLogWriters {
    /// Initialises the categorised log writers and returns their guards.
    ///
    /// The guards must be kept alive for the process's lifetime; dropping them early
    /// truncates the logs.
    pub fn init(base_log_dir: &Path) -> (Self, Vec<tracing_appender::non_blocking::WorkerGuard>) {
        let logs_folder = base_log_dir.join("logs");
        if let Err(e) = fs::create_dir_all(&logs_folder) {
            eprintln!("Failed to create logs directory {:?}: {}", logs_folder, e);
        }

        prune_old_logs(&logs_folder);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs() + 19800;
        let days = secs / 86400;
        let (y, mo, d) = llm_logger::epoch_days_to_ymd(days);
        let h = (secs / 3600) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        let ts_prefix = format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", y, mo, d, h, m, s);

        let (backend_w, g1) = tracing_appender::non_blocking(RedactingWriter::new(
            tracing_appender::rolling::never(&logs_folder, format!("{}_backend.md", ts_prefix)),
        ));
        let (frontend_w, g2) = tracing_appender::non_blocking(RedactingWriter::new(
            tracing_appender::rolling::never(&logs_folder, format!("{}_frontend.md", ts_prefix)),
        ));
        let (api_calls_w, g3) = tracing_appender::non_blocking(RedactingWriter::new(
            tracing_appender::rolling::never(&logs_folder, format!("{}_api_calls.md", ts_prefix)),
        ));
        let (network_w, g4) = tracing_appender::non_blocking(RedactingWriter::new(
            tracing_appender::rolling::never(&logs_folder, format!("{}_network.md", ts_prefix)),
        ));
        let (llm_calls_w, g5) = tracing_appender::non_blocking(RedactingWriter::new(
            tracing_appender::rolling::never(&logs_folder, format!("{}_llm_calls.md", ts_prefix)),
        ));
        let (combined_w, g6) = tracing_appender::non_blocking(RedactingWriter::new(
            tracing_appender::rolling::never(&logs_folder, format!("{}_combined.md", ts_prefix)),
        ));

        let (ingestion_extraction_w, g7) =
            tracing_appender::non_blocking(RedactingWriter::new(tracing_appender::rolling::never(
                &logs_folder,
                format!("{}_ingestion_extraction.md", ts_prefix),
            )));

        let writers = Self {
            backend: backend_w,
            frontend: frontend_w,
            api_calls: api_calls_w,
            network: network_w,
            llm_calls: llm_calls_w,
            combined: combined_w,
            ingestion_extraction: ingestion_extraction_w,
        };

        // Full prompts and outputs carry email bodies and statement text, so
        // they are written only in debug builds (audit C-1, owner decision).
        // Release keeps the redacted one-line metadata per call above.
        let llm_log_path = logs_folder.join(format!("{}_llm_calls.md", ts_prefix));
        crate::logging::llm_logger::init_direct_writer(llm_log_path, cfg!(debug_assertions));

        (writers, vec![g1, g2, g3, g4, g5, g6, g7])
    }
}

impl<'a> MakeWriter<'a> for CategorizedLogWriters {
    type Writer = MultiWrite;

    /// The default writer, used when no category matches.
    fn make_writer(&'a self) -> Self::Writer {
        MultiWrite {
            target_writer: self.backend.clone(),
            combined_writer: self.combined.clone(),
        }
    }

    /// Routes a log event to the writer for its target category.
    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        let target = meta.target();
        let target_writer = match target {
            "frontend" => self.frontend.clone(),
            "api_calls" => self.api_calls.clone(),
            "network" => self.network.clone(),
            "llm_calls" => self.llm_calls.clone(),
            "ingestion_extraction" => self.ingestion_extraction.clone(),
            _ => self.backend.clone(),
        };

        MultiWrite {
            target_writer,
            combined_writer: self.combined.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit C-7: the formats Indian bank mail uses are redacted too.
    #[test]
    fn redact_catches_rs_inr_vpa_and_masked_cards() {
        let out = redact("Rs. 1,250.00 and INR 300 paid to ravi.k@okhdfcbank from card XX1234");
        for leaked in ["1,250.00", "300", "ravi.k@okhdfcbank", "XX1234"] {
            assert!(!out.contains(leaked), "{leaked} leaked: {out}");
        }
        assert!(out.contains("[REDACTED_AMOUNT]") && out.contains("[REDACTED_VPA]"));
        assert!(out.contains("[REDACTED_CARD]"));
        assert_eq!(
            redact("polled 3 accounts"),
            "polled 3 accounts",
            "ordinary text is untouched"
        );
    }

    #[test]
    fn redact_catches_email_card_and_rupee_amount() {
        let input =
            "Contact user@example.com about card 4111 1111 1111 1111 for the ₹49,999.50 charge";
        let redacted = redact(input);
        assert!(!redacted.contains("user@example.com"));
        assert!(!redacted.contains("4111 1111 1111 1111"));
        assert!(!redacted.contains("₹49,999.50"));
        assert!(redacted.contains("[REDACTED_EMAIL]"));
        assert!(redacted.contains("[REDACTED_CARD]"));
        assert!(redacted.contains("[REDACTED_AMOUNT]"));
    }

    /// Audit M1: Gmail message ids and UUIDs survive redaction; numbers do not.
    #[test]
    fn redact_keeps_message_ids_and_uuids_but_not_numbers() {
        let out = redact(
            "msg_id='1a2129f7a0c871cc' id=3f2b8a1c-5d4e-4f6a-9b7c-1d2e3f4a5b6c ref 123456789012",
        );
        assert!(out.contains("1a2129f7a0c871cc"), "{out}");
        assert!(
            out.contains("3f2b8a1c-5d4e-4f6a-9b7c-1d2e3f4a5b6c"),
            "{out}"
        );
        assert!(
            !out.contains("123456789012") && out.contains("[REDACTED_NUMBER]"),
            "{out}"
        );
        assert!(!redact("account 12345678901234567890").contains("12345678901234567890"));
        // A message id that happens to contain a long digit run is still kept whole.
        assert_eq!(redact("17b1234567c98b9d"), "17b1234567c98b9d");
        // A dashed digit run is a phone number, not an id.
        assert!(
            !redact("call 022-6160-6160-1234").contains("6160"),
            "dashed numbers are redacted"
        );
    }

    /// Audit M2: structured fields printed by `{:#?}` are redacted.
    #[test]
    fn redact_hides_structured_extraction_fields() {
        let dump = "ExtractionResult {\n    amount_minor: Some(\n        13100,\n    ),\n    masked_identifier: Some(\n        \"1234\",\n    ),\n    upi_vpa: Some(\"a@ybl\"),\n    balance_after: Some(500000),\n}";
        let out = redact(dump);
        for leaked in ["13100", "\"1234\"", "500000"] {
            assert!(!out.contains(leaked), "{leaked} leaked: {out}");
        }
    }

    #[test]
    fn redact_catches_small_amounts() {
        let redacted = redact("Groceries: ₹499.00");
        assert!(!redacted.contains("499"));
    }

    #[test]
    fn redacting_writer_redacts_before_reaching_inner() {
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut writer = RedactingWriter::new(&mut buf);
            write!(
                writer,
                "user email is realuser@example.com, card 4111-1111-1111-1111"
            )
            .unwrap();
        }
        let written = String::from_utf8(buf).unwrap();
        assert!(!written.contains("realuser@example.com"));
        assert!(!written.contains("4111-1111-1111-1111"));
        assert!(written.contains("[REDACTED_EMAIL]"));
        assert!(written.contains("[REDACTED_CARD]"));
    }

    #[test]
    fn prune_old_logs_applies_retention_window() {
        let dir =
            std::env::temp_dir().join(format!("dinero_log_retention_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let old_file = dir.join("2020-01-01_08-00-00_backend.md");
        let recent_file = dir.join("2026-07-22_08-00-00_backend.md");
        let old_llm_file = dir.join("2020-01-01_08-00-00_llm_calls.md");
        let old_combined_file = dir.join("2020-01-01_08-00-00_combined.md");
        let old_legacy_file = dir.join("backend.log.2020-01-01");
        let unrelated_file = dir.join("not-a-log-file.txt");
        let unrelated_md = dir.join("README.md");

        for f in [
            &old_file,
            &recent_file,
            &old_llm_file,
            &old_combined_file,
            &old_legacy_file,
            &unrelated_file,
            &unrelated_md,
        ] {
            fs::write(f, "x").unwrap();
        }

        let far_past =
            std::time::SystemTime::now() - std::time::Duration::from_secs(400 * 24 * 60 * 60);
        for f in [
            &old_file,
            &old_llm_file,
            &old_combined_file,
            &old_legacy_file,
        ] {
            fs::File::open(f).unwrap().set_modified(far_past).unwrap();
        }
        for f in [&unrelated_file, &unrelated_md] {
            fs::File::open(f).unwrap().set_modified(far_past).unwrap();
        }
        let three_days_ago =
            std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 24 * 60 * 60);
        fs::File::open(&recent_file)
            .unwrap()
            .set_modified(three_days_ago)
            .unwrap();

        std::env::set_var("DINERO_LOG_RETENTION_DAYS", "15");
        prune_old_logs(&dir);
        std::env::remove_var("DINERO_LOG_RETENTION_DAYS");

        assert!(
            !old_file.exists(),
            "a log file older than the retention window must be pruned"
        );
        assert!(
            !old_llm_file.exists(),
            "every log category must be pruned, not just backend"
        );
        assert!(
            !old_combined_file.exists(),
            "every log category must be pruned, not just backend"
        );
        assert!(
            !old_legacy_file.exists(),
            "legacy-named log files must still be pruned on upgraded installs"
        );
        assert!(
            recent_file.exists(),
            "a 3-day-old file must survive the 15-day default window"
        );
        assert!(
            unrelated_file.exists(),
            "pruning must never touch a non-log file in the same directory"
        );
        assert!(
            unrelated_md.exists(),
            "pruning must not delete unrelated .md files"
        );

        std::env::set_var("DINERO_LOG_RETENTION_DAYS", "1");
        prune_old_logs(&dir);
        std::env::remove_var("DINERO_LOG_RETENTION_DAYS");

        assert!(
            !recent_file.exists(),
            "a custom shorter retention window must be honored"
        );
        assert!(
            unrelated_file.exists(),
            "pruning must still never touch a non-log file"
        );
        assert!(
            unrelated_md.exists(),
            "pruning must still not delete unrelated .md files"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

/// A structured trace that accumulates log lines for a single email and emits them as a single block on drop.
#[derive(Debug)]
pub struct EmailTrace {
    pub message_id: String,
    pub lines: Vec<String>,
}

impl EmailTrace {
    pub fn new(message_id: impl Into<String>) -> Self {
        Self {
            message_id: message_id.into(),
            lines: Vec::new(),
        }
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.lines.push(text.into());
    }
}

impl EmailTrace {
    /// The block to log, or `None` when nothing may be logged. Debug builds
    /// only (owner decision, audit N-C1): the trace carries subjects, snippets
    /// and extracted values, and log files are plaintext.
    fn report(&self, debug_build: bool) -> Option<String> {
        if !debug_build || self.lines.is_empty() {
            return None;
        }
        let mut report = format!("### Processing Email ID: `{}`\n", self.message_id);
        for line in &self.lines {
            report.push_str(&format!("- {}\n", line));
        }
        Some(report)
    }
}

impl Drop for EmailTrace {
    fn drop(&mut self) {
        if let Some(report) = self.report(cfg!(debug_assertions)) {
            tracing::info!(target: "ingestion_extraction", "\n{}", report);
        }
    }
}

/// The log filter used when RUST_LOG is not set. The per-email ingestion
/// trace is off in release builds (owner decision, audit N-C1).
pub fn default_log_filter(debug_build: bool) -> String {
    let ingestion_extraction = if debug_build { "info" } else { "off" };
    format!(
        "info,dinero_app_lib=trace,dinero_app=trace,frontend=trace,api_calls=trace,network=trace,llm_calls=info,ingestion_extraction={ingestion_extraction}"
    )
}

#[cfg(test)]
mod release_privacy_tests {
    use super::*;

    #[test]
    fn email_trace_is_never_emitted_in_release() {
        let mut trace = EmailTrace::new("msg1");
        trace.info("Rejected Subject: Rs 500 debited at SWIGGY");
        assert!(trace.report(false).is_none());
        assert!(trace.report(true).unwrap().contains("SWIGGY"));
        trace.lines.clear(); // keep Drop from logging during the test
    }

    #[test]
    fn release_filter_turns_the_ingestion_trace_off() {
        assert!(default_log_filter(false).ends_with("ingestion_extraction=off"));
        assert!(default_log_filter(true).ends_with("ingestion_extraction=info"));
    }
}
