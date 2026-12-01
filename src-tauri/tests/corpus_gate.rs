//! Corpus gate (plan F2, invariant I4): "measured, not hoped".
//!
//! Every labelled email in `tests/corpus/*.jsonl` is fed through the real
//! `MessageProcessor::process_message` (Gmail mocked, so gates 1, 2a, 2 and 3
//! and the whole extraction ladder run), then again through each mutation in
//! [`mutations`]: rewrites that must not change what a correct pipeline books.
//!
//! Hard gates (CI fails):
//! - **silent loss** = 0: an email expected to be booked or reviewed was skipped;
//! - **false booking** = 0: something was booked that should not have been, or
//!   with any labelled field different from the label.
//!
//! Tracked (printed, and held to `tests/corpus/baseline.json`): how many
//! expected bookings fell back to review, and how many went to the local AI.
//!
//! The private tier (`tests/corpus/private/*.jsonl`, git-ignored) holds the
//! owner's own labelled mail and runs whenever present.
//!
//! `cargo test --test corpus_gate -- --nocapture` prints the full report.
use base64::Engine;
use dinero_app_lib::extraction::ladder::ExtractionResult;
use dinero_app_lib::ingestion::gmail_client::GmailClient;
use dinero_app_lib::ingestion::message_processor::{MessageProcessor, ProcessResult};
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
struct Fixture {
    id: String,
    sender: String,
    #[serde(default)]
    sender_name: Option<String>,
    subject: String,
    body: String,
    #[serde(default)]
    html: bool,
    /// Gmail internalDate in milliseconds; a fixed date when absent.
    #[serde(default)]
    internal_date_ms: Option<i64>,
    /// An open plan issue (e.g. "U-18") this fixture is known to fail on. Its
    /// failures are reported, not gated; once it passes, the tag must go.
    #[serde(default)]
    known_gap: Option<String>,
    expect: Expect,
}

#[derive(Debug, Clone, Deserialize)]
struct Expect {
    /// booked | review | skip | statement | mandate
    outcome: String,
    #[serde(default)]
    amount_minor: Option<i64>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    direction: Option<String>,
    /// The counterparty as printed (compared case- and space-insensitively).
    #[serde(default)]
    merchant: Option<String>,
    /// The user's own account / card: the identifier must end with these.
    #[serde(default)]
    account_last4: Option<String>,
    /// merchant | person | own_account | bank | government | employer. The
    /// pipeline answering `unknown` is "not established", not wrong.
    #[serde(default)]
    counterparty_kind: Option<String>,
    /// upi | imps | neft | rtgs | upi_credit_card | pos | atm ...
    #[serde(default)]
    rail: Option<String>,
}

#[derive(Debug)]
enum Got {
    Booked(Box<ExtractionResult>),
    Review { ai: bool },
    Skip(String),
    Statement,
    Mandate,
}

impl Got {
    fn outcome(&self) -> &'static str {
        match self {
            Got::Booked(_) => "booked",
            Got::Review { .. } => "review",
            Got::Skip(_) => "skip",
            Got::Statement => "statement",
            Got::Mandate => "mandate",
        }
    }
}

/// A variant of a fixture's email.
struct Variant {
    name: &'static str,
    subject: String,
    body: String,
    html: bool,
}

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus")
}

fn load(dir: &Path) -> Vec<(String, Fixture)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
    {
        let tier = path.file_stem().unwrap().to_string_lossy().to_string();
        let text = std::fs::read_to_string(&path).unwrap();
        for (n, line) in text.lines().enumerate() {
            if line.trim().is_empty() || line.trim_start().starts_with("//") {
                continue;
            }
            let f: Fixture = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("{}:{}: {e}", path.display(), n + 1));
            out.push((tier.clone(), f));
        }
    }
    out
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

/// Rewrites a correct pipeline must read the same way. Each is kept only when
/// it actually changes the email.
fn mutations(f: &Fixture) -> Vec<Variant> {
    let body = &f.body;
    let currency = re(r"(?:Rs\.?|INR|₹)\s?(\d)");
    let grouped = re(r"\d{1,3}(?:,\d{2,3})+");
    let masked = re(r"(?:[Xx]{2,}|\*{2,})(\d{4})\b");
    let date = re(r"\b(\d{2})[-/](\d{2})[-/](\d{2}|\d{4})\b");
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let mut out: Vec<Variant> = Vec::new();
    let mut push = |name: &'static str, new_body: String, html: bool| {
        if new_body != *body || html != f.html {
            out.push(Variant {
                name,
                subject: f.subject.clone(),
                body: new_body,
                html,
            });
        }
    };
    for (name, marker) in [
        ("currency_rs_dot", "Rs."),
        ("currency_inr", "INR "),
        ("currency_symbol", "₹"),
    ] {
        push(
            name,
            currency
                .replace_all(body, format!("{marker}$1").as_str())
                .into_owned(),
            f.html,
        );
    }
    push(
        "grouping_none",
        grouped
            .replace_all(body, |c: &regex::Captures| c[0].replace(',', ""))
            .into_owned(),
        f.html,
    );
    push(
        "grouping_zwnj",
        grouped
            .replace_all(body, |c: &regex::Captures| c[0].replace(',', ",\u{200c}"))
            .into_owned(),
        f.html,
    );
    if !f.html {
        push("nbsp", body.replace(' ', "\u{a0}"), false);
        push("line_breaks", body.replace(". ", ".\n"), false);
        let escaped = body
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        push(
            "html_wrapper",
            format!(
                "<html><body><table><tr><td style=\"font-family:Arial\">{}</td></tr></table></body></html>",
                escaped.replace('\n', "<br>")
            ),
            true,
        );
    }
    push("uppercase", body.to_uppercase(), f.html);
    push(
        "masked_stars",
        masked.replace_all(body, "**$1").into_owned(),
        f.html,
    );
    push(
        "masked_long",
        masked.replace_all(body, "XXXXXXXX$1").into_owned(),
        f.html,
    );
    push(
        "date_words",
        date.replace_all(body, |c: &regex::Captures| {
            let month: usize = c[2].parse().unwrap_or(0);
            match months.get(month.wrapping_sub(1)) {
                Some(m) => {
                    let y = if c[3].len() == 2 {
                        format!("20{}", &c[3])
                    } else {
                        c[3].to_string()
                    };
                    format!("{} {m} {y}", &c[1])
                }
                None => c[0].to_string(),
            }
        })
        .into_owned(),
        f.html,
    );
    out
}

struct Runner {
    server: mockito::ServerGuard,
    pool: deadpool_sqlite::Pool,
    client: GmailClient,
    app_dir: PathBuf,
    layer6_tx: tokio::sync::mpsc::Sender<dinero_app_lib::ingestion::queues::Layer6Job>,
    layer6_rx: tokio::sync::mpsc::Receiver<dinero_app_lib::ingestion::queues::Layer6Job>,
    seq: usize,
}

impl Runner {
    async fn new() -> Self {
        let server = mockito::Server::new_async().await;
        let app_dir = std::env::temp_dir().join(format!("dinero_corpus_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&app_dir).unwrap();
        let pool = dinero_app_lib::db::init_db(app_dir.join("corpus.db"))
            .await
            .unwrap();
        let client =
            GmailClient::new_with_base_url("fake".into(), pool.clone(), server.url(), None);
        let (layer6_tx, layer6_rx) = tokio::sync::mpsc::channel(8);
        Self {
            server,
            pool,
            client,
            app_dir,
            layer6_tx,
            layer6_rx,
            seq: 0,
        }
    }

    async fn run(&mut self, f: &Fixture, v: &Variant) -> Got {
        self.seq += 1;
        let id = format!("corpus{:06}", self.seq);
        let domain = f.sender.rsplit('@').next().unwrap();
        let from = match &f.sender_name {
            Some(n) => format!("\"{n}\" <{}>", f.sender),
            None => f.sender.clone(),
        };
        let headers = serde_json::json!([
            {"name": "From", "value": from},
            {"name": "Subject", "value": v.subject},
            {"name": "Authentication-Results",
             "value": format!("mx.google.com; dkim=pass header.i=@{domain}; spf=pass; dmarc=pass header.from={domain}")}
        ]);
        let data = base64::engine::general_purpose::URL_SAFE.encode(v.body.as_bytes());
        let snippet: String = v.body.chars().take(200).collect();
        let message = serde_json::json!({
            "id": id, "threadId": id, "snippet": snippet,
            "internalDate": f.internal_date_ms.unwrap_or(1_788_000_000_000).to_string(),
            "payload": {
                "mimeType": if v.html { "text/html" } else { "text/plain" },
                "headers": headers,
                "body": {"data": data}
            }
        });
        let mock = self
            .server
            .mock("GET", format!("/gmail/v1/users/me/messages/{id}").as_str())
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(message.to_string())
            .create_async()
            .await;
        let result = MessageProcessor::process_message(
            &self.pool,
            &self.client,
            &id,
            Some(self.app_dir.clone()),
            Some(self.layer6_tx.clone()),
            None,
        )
        .await;
        mock.remove_async().await;
        while self.layer6_rx.try_recv().is_ok() {}
        match result {
            Ok(Some(ProcessResult::TransactionAlert(_, obs, _))) => Got::Booked(obs),
            Ok(Some(ProcessResult::SentToReview)) => Got::Review { ai: false },
            Ok(Some(ProcessResult::EnqueuedForEnrichment)) => Got::Review { ai: true },
            Ok(Some(ProcessResult::StatementEmail(..))) => Got::Statement,
            Ok(Some(ProcessResult::MandateEvent(..))) => Got::Mandate,
            Ok(None) => Got::Skip(self.skip_reason(&id).await),
            Err(e) => panic!("{} / {}: process_message failed: {e:#}", f.id, v.name),
        }
    }
}

impl Runner {
    /// Why a message was skipped, as the pipeline recorded it.
    async fn skip_reason(&self, id: &str) -> String {
        let id = id.to_string();
        let conn = self.pool.get().await.unwrap();
        conn.interact(move |c| {
            c.query_row(
                "SELECT decision FROM processed_messages WHERE message_id = ?1
                 UNION ALL SELECT 'ignored:' || reason FROM ignored_messages WHERE message_id = ?1",
                [&id],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_else(|_| "unrecorded".to_string())
        })
        .await
        .unwrap()
    }
}

fn norm(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Labelled fields the booked result got wrong.
fn field_errors(e: &Expect, r: &ExtractionResult) -> Vec<String> {
    let mut errs = Vec::new();
    if let Some(want) = e.amount_minor {
        if r.amount_minor != Some(want) {
            errs.push(format!("amount {:?} != {want}", r.amount_minor));
        }
    }
    if let Some(want) = &e.currency {
        if !r
            .currency
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(want))
        {
            errs.push(format!("currency {:?} != {want}", r.currency));
        }
    }
    if let Some(want) = &e.direction {
        if r.direction.as_deref() != Some(want.as_str()) {
            errs.push(format!("direction {:?} != {want}", r.direction));
        }
    }
    if let Some(want) = &e.merchant {
        if !r
            .merchant_raw
            .as_deref()
            .is_some_and(|m| norm(m) == norm(want))
        {
            errs.push(format!("merchant {:?} != {want:?}", r.merchant_raw));
        }
    }
    if let Some(want) = &e.counterparty_kind {
        let got = r.counterparty_kind.as_deref().unwrap_or("unknown");
        if got != "unknown" && got != want {
            errs.push(format!("counterparty_kind {got} != {want}"));
        }
    }
    if let Some(want) = &e.rail {
        if r.channel.as_deref() != Some(want.as_str()) {
            errs.push(format!("rail {:?} != {want}", r.channel));
        }
    }
    if let Some(want) = &e.account_last4 {
        if !r
            .masked_identifier
            .as_deref()
            .is_some_and(|m| m.ends_with(want.as_str()))
        {
            errs.push(format!(
                "account {:?} does not end {want}",
                r.masked_identifier
            ));
        }
    }
    errs
}

#[derive(Default, serde::Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
struct Counts {
    runs: usize,
    /// Expected booked, got review.
    review_fallback: usize,
    /// Sent to the local AI.
    ai: usize,
    /// Any other outcome different from the label (never a loss or a booking).
    #[serde(default)]
    misrouted: usize,
    /// Booked, labelled with a counterparty kind, but left `unknown`.
    #[serde(default)]
    kind_unknown: usize,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corpus_meets_the_hard_gates() {
    let mut fixtures = load(&corpus_dir());
    fixtures.extend(
        load(&corpus_dir().join("private"))
            .into_iter()
            .map(|(t, f)| (format!("private/{t}"), f)),
    );
    assert!(
        !fixtures.is_empty(),
        "no corpus found in {}",
        corpus_dir().display()
    );

    let mut runner = Runner::new().await;
    let mut silent_loss: Vec<String> = Vec::new();
    let mut false_booking: Vec<String> = Vec::new();
    let mut counts: BTreeMap<String, Counts> = BTreeMap::new();
    let mut fallbacks: Vec<String> = Vec::new();
    let mut known: BTreeMap<String, usize> = BTreeMap::new();
    let mut stale_gaps: Vec<String> = Vec::new();

    for (tier, f) in &fixtures {
        let gated_before = (silent_loss.len(), false_booking.len());
        let base = Variant {
            name: "base",
            subject: f.subject.clone(),
            body: f.body.clone(),
            html: f.html,
        };
        for v in std::iter::once(base).chain(mutations(f)) {
            let got = runner.run(f, &v).await;
            let label = format!("{tier}/{} [{}]", f.id, v.name);
            let key = if tier.starts_with("private") {
                "private"
            } else {
                tier.as_str()
            };
            let c = counts
                .entry(format!(
                    "{key}/{}",
                    if v.name == "base" { "base" } else { "mutated" }
                ))
                .or_default();
            c.runs += 1;
            let want = f.expect.outcome.as_str();
            match (&got, want) {
                (Got::Skip(why), "booked" | "review" | "statement" | "mandate") => {
                    silent_loss.push(format!("{label}: expected {want}, skipped ({why})"))
                }
                (Got::Booked(r), "booked") => {
                    if f.expect.counterparty_kind.is_some()
                        && r.counterparty_kind.as_deref().unwrap_or("unknown") == "unknown"
                    {
                        c.kind_unknown += 1;
                    }
                    let errs = field_errors(&f.expect, r);
                    if !errs.is_empty() {
                        false_booking.push(format!("{label}: {}", errs.join("; ")));
                    }
                }
                (Got::Booked(r), _) => false_booking.push(format!(
                    "{label}: expected {want}, booked amount={:?} merchant={:?}",
                    r.amount_minor, r.merchant_raw
                )),
                (Got::Review { .. }, "booked") => {
                    c.review_fallback += 1;
                    fallbacks.push(label.clone());
                }
                _ if got.outcome() != want => {
                    // Visible but in the wrong place (noise in review, a
                    // statement read as a transaction): tracked, not a gate.
                    c.misrouted += 1;
                    fallbacks.push(format!("{label}: expected {want}, got {}", got.outcome()));
                }
                _ => {}
            }
            if matches!(got, Got::Review { ai: true }) {
                c.ai += 1;
            }
        }
        if let Some(gap) = &f.known_gap {
            let failures =
                silent_loss.len() - gated_before.0 + false_booking.len() - gated_before.1;
            silent_loss.truncate(gated_before.0);
            false_booking.truncate(gated_before.1);
            if failures == 0 {
                stale_gaps.push(format!(
                    "{tier}/{}: passes now, remove known_gap {gap}",
                    f.id
                ));
            } else {
                *known.entry(format!("{tier}/{} ({gap})", f.id)).or_default() += failures;
            }
        }
    }

    println!("\n=== corpus report ===");
    for (k, c) in &counts {
        println!(
            "{k:<28} runs={:<5} booked->review={:<4} misrouted={:<4} to_ai={:<4} kind_unknown={}",
            c.runs, c.review_fallback, c.misrouted, c.ai, c.kind_unknown
        );
    }
    if std::env::var_os("CORPUS_VERBOSE").is_some() {
        for l in &fallbacks {
            println!("  tracked: {l}");
        }
    }
    for (k, n) in &known {
        println!("  known gap, not gated: {k}: {n} failing runs");
    }
    for l in &silent_loss {
        println!("  SILENT LOSS: {l}");
    }
    for l in &false_booking {
        println!("  FALSE BOOKING: {l}");
    }

    // Tracked counts may only improve. Private mail differs per machine, so
    // only committed tiers are held to the baseline.
    let baseline_path = corpus_dir().join("baseline.json");
    let committed: BTreeMap<String, Counts> = counts
        .iter()
        .filter(|(k, _)| !k.starts_with("private"))
        .map(|(k, c)| (k.clone(), *c))
        .collect();
    if std::env::var_os("CORPUS_UPDATE_BASELINE").is_some() {
        std::fs::write(
            &baseline_path,
            serde_json::to_string_pretty(&committed).unwrap() + "\n",
        )
        .unwrap();
    }
    let baseline: BTreeMap<String, Counts> = std::fs::read_to_string(&baseline_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut regressions = Vec::new();
    for (k, c) in &committed {
        if let Some(b) = baseline.get(k) {
            if c.runs == b.runs
                && (c.review_fallback > b.review_fallback
                    || c.ai > b.ai
                    || c.misrouted > b.misrouted
                    || c.kind_unknown > b.kind_unknown)
            {
                regressions.push(format!("{k}: {c:?} is worse than baseline {b:?}"));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&runner.app_dir);

    assert!(stale_gaps.is_empty(), "{}", stale_gaps.join("\n"));
    assert!(
        silent_loss.is_empty(),
        "silent loss must be 0, got {}",
        silent_loss.len()
    );
    assert!(
        false_booking.is_empty(),
        "false booking must be 0, got {}",
        false_booking.len()
    );
    assert!(
        regressions.is_empty(),
        "tracked counts regressed (rerun with CORPUS_UPDATE_BASELINE=1 if intended):\n{}",
        regressions.join("\n")
    );
}
