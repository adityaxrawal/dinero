//! Benchmarks a local model on the labelled corpus through the app's own
//! Layer 6 path: the same prompt, JSON schema, grounding checks and retry
//! (plan U-21: "benchmark a larger model on the F2 corpus").
//!
//! Usage (from src-tauri/):
//!   DINERO_LLAMA_SERVER=binaries/llama/llama-server \
//!   cargo run --bin llm_bench -- /path/to/model.gguf [tests/corpus/synthetic.jsonl]
//!
//! Scores only emails the corpus expects to be booked or reviewed with an
//! amount; skips (OTPs, marketing) are reported as "not a transaction" rate.
//! The corpus is synthetic, so the per-email lines carry no personal data.
use dinero_app_lib::extraction::llm::{Layer6Outcome, LlmEngine};
use dinero_app_lib::ingestion::verified_senders::{SenderValidator, SenderVerificationResult};
use std::time::Instant;

#[derive(serde::Deserialize)]
struct Case {
    id: String,
    sender: String,
    body: String,
    expect: Expect,
}

#[derive(serde::Deserialize)]
struct Expect {
    outcome: String,
    amount_minor: Option<i64>,
    direction: Option<String>,
    merchant: Option<String>,
    account_last4: Option<String>,
}

#[derive(Default)]
struct Score {
    right: usize,
    asked: usize,
}

impl Score {
    fn add(&mut self, expected: bool, ok: bool) {
        if expected {
            self.asked += 1;
            self.right += ok as usize;
        }
    }
    fn show(&self) -> String {
        if self.asked == 0 {
            return "-".into();
        }
        format!(
            "{}/{} ({:.0}%)",
            self.right,
            self.asked,
            100.0 * self.right as f64 / self.asked as f64
        )
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let model = std::path::PathBuf::from(
        args.next()
            .expect("usage: llm_bench <model.gguf> [corpus.jsonl]"),
    );
    let corpus = args
        .next()
        .unwrap_or_else(|| "tests/corpus/synthetic.jsonl".into());

    // A throwaway app dir holding only the model, linked under a bench id.
    let app_dir = std::env::temp_dir().join(format!("dinero-llm-bench-{}", std::process::id()));
    std::fs::create_dir_all(app_dir.join("models"))?;
    let model_id = "bench_model";
    std::os::unix::fs::symlink(
        std::fs::canonicalize(&model)?,
        app_dir.join("models").join(format!("{model_id}.gguf")),
    )?;
    let engine = LlmEngine::new(&app_dir, model_id);

    let validator = SenderValidator::new();
    let cases: Vec<Case> = std::fs::read_to_string(&corpus)?
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;

    let (mut amount, mut direction, mut merchant, mut last4) = (
        Score::default(),
        Score::default(),
        Score::default(),
        Score::default(),
    );
    let (mut extracted, mut scored, mut skips, mut skips_right) = (0, 0, 0, 0);
    let mut latencies = Vec::new();

    for c in &cases {
        let bank = match validator.verify_sender(&c.sender, None) {
            SenderVerificationResult::VerifiedTransactionCandidate(b)
            | SenderVerificationResult::VerifiedStatementCandidate(b) => b,
            _ => "Unknown Bank".to_string(),
        };
        let started = Instant::now();
        let outcome = engine.extract(&bank, &c.body, None).await;
        latencies.push(started.elapsed().as_secs_f64());

        if c.expect.outcome == "skip" {
            skips += 1;
            let right = !matches!(outcome, Layer6Outcome::Extracted(_));
            skips_right += right as usize;
            println!(
                "{:<34} skip     {}",
                c.id,
                if right {
                    "ok"
                } else {
                    "EXTRACTED A NON-TRANSACTION"
                }
            );
            continue;
        }
        let Some(want_amount) = c.expect.amount_minor else {
            continue;
        };
        scored += 1;
        let Layer6Outcome::Extracted(r) = outcome else {
            println!("{:<34} {:?}", c.id, outcome_name(&outcome));
            amount.add(true, false);
            direction.add(c.expect.direction.is_some(), false);
            merchant.add(c.expect.merchant.is_some(), false);
            last4.add(c.expect.account_last4.is_some(), false);
            continue;
        };
        extracted += 1;
        let a = r.amount_minor == Some(want_amount);
        let d = r.direction == c.expect.direction;
        let m = match (&c.expect.merchant, &r.merchant_raw) {
            (Some(want), Some(got)) => {
                got.to_lowercase().contains(&want.to_lowercase())
                    || want.to_lowercase().contains(&got.to_lowercase())
            }
            _ => false,
        };
        let l = match (&c.expect.account_last4, &r.masked_identifier) {
            (Some(want), Some(got)) => got.ends_with(want.as_str()),
            _ => false,
        };
        amount.add(true, a);
        direction.add(c.expect.direction.is_some(), d);
        merchant.add(c.expect.merchant.is_some(), m);
        last4.add(c.expect.account_last4.is_some(), l);
        let miss: Vec<&str> = [
            (a, "amount"),
            (d || c.expect.direction.is_none(), "direction"),
            (m || c.expect.merchant.is_none(), "merchant"),
            (l || c.expect.account_last4.is_none(), "last4"),
        ]
        .into_iter()
        .filter(|(ok, _)| !ok)
        .map(|(_, f)| f)
        .collect();
        println!(
            "{:<34} {}",
            c.id,
            if miss.is_empty() {
                "ok".to_string()
            } else {
                format!("wrong: {}", miss.join(", "))
            }
        );
    }

    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = latencies.get(latencies.len() / 2).copied().unwrap_or(0.0);
    println!(
        "\nmodel: {}",
        model.file_name().unwrap_or_default().to_string_lossy()
    );
    println!("extracted (grounded)  {extracted}/{scored}");
    println!("amount                {}", amount.show());
    println!("direction             {}", direction.show());
    println!("merchant              {}", merchant.show());
    println!("account last4         {}", last4.show());
    println!("skips left alone      {skips_right}/{skips}");
    println!("median seconds/email  {median:.1}");

    dinero_app_lib::llama_sidecar::shutdown().await;
    let _ = std::fs::remove_dir_all(&app_dir);
    Ok(())
}

fn outcome_name(o: &Layer6Outcome) -> &'static str {
    match o {
        Layer6Outcome::Extracted(_) => "extracted",
        Layer6Outcome::NotATransaction => "said not a transaction",
        Layer6Outcome::TimedOut => "timed out",
        Layer6Outcome::Failed => "infrastructure failure",
        Layer6Outcome::Unavailable => "model unavailable",
        Layer6Outcome::Rejected => "rejected by grounding",
    }
}
