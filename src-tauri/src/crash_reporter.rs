//! Local, encrypted crash reporting.
//!
//! Crash reports are written to disk encrypted and are never transmitted
//! anywhere automatically; they exist so a user can choose to include one when
//! contacting support. Encrypting them at rest matters because a panic payload
//! can incidentally capture fragments of financial data from the failing call.

use chrono::Local;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

const CRASH_REPORT_RETENTION_DAYS: u64 = 7;
const CRASH_REPORT_KEY_LABEL: &[u8] = b"dinero-crash-report-key-v1";

/// Decrypts a crash report for inclusion in a diagnostic bundle.
pub fn decrypt_report(blob: &[u8]) -> Option<String> {
    crate::at_rest::decrypt(CRASH_REPORT_KEY_LABEL, blob)
}

/// Installs the crash reporter.
pub fn init(app_data_dir: PathBuf) {
    let crash_dir = app_data_dir.join("audit_log").join("crash_reports");
    if let Err(e) = std::fs::create_dir_all(&crash_dir) {
        tracing::error!("Failed to create crash report directory: {}", e);
        return;
    }

    crate::at_rest::prune_older_than(&crash_dir, CRASH_REPORT_RETENTION_DAYS);

    std::panic::set_hook(Box::new(move |panic_info| {
        let timestamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
        let report_path = crash_dir.join(format!("crash_{}.enc", timestamp));

        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            *s
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.as_str()
        } else {
            "Unknown panic payload"
        };

        let location = if let Some(loc) = panic_info.location() {
            format!("file '{}' at line {}", loc.file(), loc.line())
        } else {
            "unknown location".to_string()
        };

        tracing::error!("PANIC at {}: {}", location, payload);

        let report = format!(
            "Dinero App Crash Report\nTimestamp: {}\n\nPanic occurred at {}:\n{}\n",
            Local::now().to_rfc3339(),
            location,
            payload
        );
        // A panic payload can incidentally capture fragments of financial
        // data, so the report is encrypted rather than written as plain text.
        let encrypted = crate::at_rest::encrypt(CRASH_REPORT_KEY_LABEL, &report, "crash report");

        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&report_path)
        {
            let _ = file.write_all(&encrypted);
        }

        tracing::error!(
            "Application panicked! Wrote encrypted crash report to {}",
            report_path.display()
        );
    }));
}
