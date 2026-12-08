//! Learns bank templates from trusted results (plan F5.2, F5.5, F5.6).
//!
//! Every trusted result teaches, with no drift precondition (U-09):
//! - it is evidence for or against each live template of the bank that
//!   matches the same email (agreement or disagreement);
//! - a grounded AI answer or a user correction is also stored as an example
//!   of the email's cluster, and once a cluster has three examples and no
//!   template, one is synthesised and starts in shadow.
//!
//! Lifecycle: `shadow` never books; three agreements with no disagreement make
//! it `active`; twenty make it `trusted`; any disagreement makes it `flagged`
//! (never booked from again). A template's confidence is the lower bound of
//! its agreement record, so it books only once its own evidence clears the
//! ledger floor.
use crate::db::templates as store;
use crate::extraction::ladder::{
    apply_pattern, compile_pattern, BankPatternTemplate, ExtractionResult,
};
use crate::extraction::template_synthesis::{agrees, synthesise};
use anyhow::Result;
use rusqlite::{params, Connection};

/// Agreements that make a shadow template active.
pub const ACTIVE_AFTER: i64 = 3;
/// Agreements that make an active template trusted.
pub const TRUSTED_AFTER: i64 = 20;

/// Wilson score lower bound with z = 1. With z = 1, three agreements and no
/// disagreement give exactly 0.75, the ledger floor, matching the plan's
/// "active after 3"; the 95% bound (z = 1.96) would need twelve.
pub fn wilson_lower(agreements: i64, disagreements: i64) -> f64 {
    let n = (agreements + disagreements) as f64;
    if n == 0.0 {
        return 0.0;
    }
    let p = agreements as f64 / n;
    let z2 = 1.0;
    (p + z2 / (2.0 * n) - (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt()) / (1.0 + z2 / n)
}

/// Where a trusted result came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    /// Booked by a template (bundled or learned): evidence only.
    Template,
    /// A grounded AI answer that was booked.
    Llm,
    /// A user confirmation or correction.
    User,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Template => "template",
            Source::Llm => "llm",
            Source::User => "user",
        }
    }
}

/// Learns from one trusted result. `producer` is the learned template that
/// produced it, which is not evidence for itself.
pub fn learn(
    conn: &Connection,
    bank: &str,
    body: &str,
    trusted: &ExtractionResult,
    observation_id: Option<&str>,
    source: Source,
    producer: Option<&str>,
) -> Result<()> {
    let labels = store::Labels::from_result(trusted);
    if labels.amount_minor.is_none() || labels.direction.is_none() {
        return Ok(());
    }
    let names: Vec<&str> = labels.merchant.as_deref().into_iter().collect();
    let cluster = store::assign_cluster(conn, bank, body, &names)?;

    for t in store::live_templates(conn, bank)? {
        if Some(t.id.as_str()) == producer || t.status == "flagged" {
            continue;
        }
        let Some(compiled) = compiled(&t) else {
            continue;
        };
        if let Some(r) = apply_pattern(&compiled, body) {
            record_outcome(conn, &t, agrees(&r, &labels))?;
        }
    }

    if source == Source::Template {
        return Ok(());
    }
    // An independent result (the AI, the user) is evidence for the bundled
    // templates too: one that disagrees stops booking.
    record_seed_evidence(conn, bank, body, &labels)?;
    if let Some(r) = crate::extraction::ladder::generic_extract(bank, body) {
        record_generic(conn, bank, agrees(&r, &labels))?;
    }
    let count = store::add_example(
        conn,
        &cluster,
        observation_id,
        source.as_str(),
        body,
        &labels,
    )?;
    if count < crate::extraction::template_synthesis::MIN_EXAMPLES as i64
        || store::template_for_cluster(conn, &cluster)?.is_some()
    {
        return Ok(());
    }
    let examples = store::examples(conn, &cluster)?;
    let Some(pattern) = synthesise(bank, &examples) else {
        return Ok(());
    };
    // F5.4 negative check: it must not match another cluster's examples.
    if matches_other_clusters(conn, bank, &cluster, &pattern)? {
        return Ok(());
    }
    store::insert_learned(conn, &cluster, bank, &serde_json::to_string(&pattern)?)?;
    Ok(())
}

fn record_seed_evidence(
    conn: &Connection,
    bank: &str,
    body: &str,
    labels: &store::Labels,
) -> Result<()> {
    let Some(patterns) = crate::extraction::ladder::bank_templates().get(bank) else {
        return Ok(());
    };
    for p in patterns {
        if p.txn_type.as_deref() == Some("mandate") {
            continue;
        }
        if let Some(r) = apply_pattern(p, body) {
            let seed = store::seed(conn, bank, &p.name)?;
            if seed.status != "retired" && seed.status != "flagged" {
                record_outcome(conn, &seed, agrees(&r, labels))?;
            }
        }
    }
    Ok(())
}

fn record_generic(conn: &Connection, bank: &str, agree: bool) -> Result<()> {
    conn.execute(
        "INSERT INTO generic_pattern_record (bank_name, agreements, disagreements)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(bank_name) DO UPDATE SET agreements = agreements + ?2,
             disagreements = disagreements + ?3, updated_at = CURRENT_TIMESTAMP",
        params![bank, agree as i64, (!agree) as i64],
    )?;
    Ok(())
}

/// The generic pattern's confidence for a bank: the Wilson lower bound of its
/// record (U-12). No record, no confidence.
pub fn generic_confidence(conn: &Connection, bank: &str) -> Result<f64> {
    let record: Option<(i64, i64)> = conn
        .query_row(
            "SELECT agreements, disagreements FROM generic_pattern_record WHERE bank_name = ?1",
            params![bank],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    Ok(record.map_or(0.0, |(a, d)| wilson_lower(a, d)))
}

/// Learns from a user's correction of a booked email transaction (F5.2c):
/// the observation's values with the corrected field replaced are trusted.
pub fn learn_from_correction(
    conn: &Connection,
    bank: &str,
    body: &str,
    observation_id: &str,
    field: &str,
    new_value: &str,
) -> Result<()> {
    let Some(obs) = crate::db::transaction_observations::get_observation(conn, observation_id)?
    else {
        return Ok(());
    };
    let instrument: Option<(String, String)> = match obs.instrument_id.as_deref() {
        Some(id) => conn
            .query_row(
                "SELECT type, masked_identifier FROM instruments WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok(),
        None => None,
    };
    let mut trusted = ExtractionResult {
        amount_minor: obs.amount_minor,
        currency: obs.currency.clone(),
        direction: obs.direction.clone(),
        merchant_raw: obs.merchant_raw.clone(),
        reference_id: obs.reference_id.clone(),
        counterparty_account: obs.counterparty_account.clone(),
        counterparty_vpa: obs.counterparty_vpa.clone(),
        instrument_type: instrument.as_ref().map(|i| i.0.clone()),
        masked_identifier: instrument.map(|i| i.1),
        ..Default::default()
    };
    match field {
        // Only a name the email prints can label a merchant slot.
        "merchant" => {
            trusted.merchant_raw = body.contains(new_value).then(|| new_value.to_string())
        }
        "amount" => trusted.amount_minor = crate::extraction::money::parse_amount_minor(new_value),
        "direction" => trusted.direction = Some(new_value.to_string()),
        _ => return Ok(()),
    }
    learn(
        conn,
        bank,
        body,
        &trusted,
        Some(observation_id),
        Source::User,
        None,
    )
}

fn compiled(t: &store::LearnedTemplate) -> Option<crate::extraction::ladder::CompiledBankPattern> {
    let p: BankPatternTemplate = serde_json::from_str(&t.pattern_json).ok()?;
    compile_pattern(p).ok()
}

fn matches_other_clusters(
    conn: &Connection,
    bank: &str,
    cluster: &str,
    pattern: &BankPatternTemplate,
) -> Result<bool> {
    let Ok(compiled) = compile_pattern(pattern.clone()) else {
        return Ok(true);
    };
    let mut stmt = conn.prepare(
        "SELECT e.body FROM template_examples e JOIN template_clusters c ON c.id = e.cluster_id
         WHERE c.bank_name = ?1 AND c.id != ?2",
    )?;
    let bodies = stmt.query_map(params![bank, cluster], |r| r.get::<_, String>(0))?;
    for body in bodies {
        if compiled.regex.is_match(&body?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Records one agreement or disagreement and moves the template along its
/// lifecycle.
pub fn record_outcome(conn: &Connection, t: &store::LearnedTemplate, agree: bool) -> Result<()> {
    let (agreements, disagreements) = if agree {
        (t.agreements + 1, t.disagreements)
    } else {
        (t.agreements, t.disagreements + 1)
    };
    let status = match t.status.as_str() {
        _ if disagreements > 0 => "flagged",
        "shadow" if agreements >= ACTIVE_AFTER => "active",
        "active" if agreements >= TRUSTED_AFTER => "trusted",
        s => s,
    };
    conn.execute(
        "UPDATE learned_templates SET agreements = ?2, disagreements = ?3, status = ?4,
                last_matched_at = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP
         WHERE id = ?1",
        params![t.id, agreements, disagreements, status],
    )?;
    if status != t.status {
        crate::db::audit_log::insert(
            conn,
            &crate::db::audit_log::AuditLogRow {
                id: uuid::Uuid::new_v4().to_string(),
                actor_type: Some("system".to_string()),
                actor_id: Some("template_learning".to_string()),
                action: Some("template_status_changed".to_string()),
                resource_type: Some("learned_template".to_string()),
                resource_id: Some(t.id.clone()),
                before_json: Some(serde_json::json!({ "status": t.status })),
                after_json: Some(serde_json::json!({ "status": status })),
                created_at: chrono::Utc::now(),
            },
        )?;
    }
    Ok(())
}

/// Runs a bank's active and trusted templates over an email (the ladder's
/// learned-template layer). The result carries the template's id in
/// `parser_version` and its evidence as confidence.
pub fn extract(conn: &Connection, bank: &str, body: &str) -> Result<Option<ExtractionResult>> {
    let mut first: Option<ExtractionResult> = None;
    for t in store::live_templates(conn, bank)? {
        if !matches!(t.status.as_str(), "active" | "trusted") {
            continue;
        }
        let Some(compiled) = compiled(&t) else {
            continue;
        };
        let Some(mut r) = apply_pattern(&compiled, body) else {
            continue;
        };
        r.extraction_method = "learned_template".to_string();
        r.parser_version = Some(t.id.clone());
        r.confidence_score = Some(wilson_lower(t.agreements, t.disagreements));
        if r.merchant_raw.is_none() {
            // Learned from emails with no merchant: the other party is read
            // deterministically, as finalising the result would.
            crate::extraction::counterparty::annotate(&mut r, body);
        }
        if r.is_valid() {
            return Ok(Some(r));
        }
        first.get_or_insert(r);
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(amount: i64, merchant: &str) -> ExtractionResult {
        ExtractionResult {
            amount_minor: Some(amount),
            currency: Some("INR".into()),
            direction: Some("debit".into()),
            merchant_raw: Some(merchant.into()),
            masked_identifier: Some("4691".into()),
            instrument_type: Some("bank_account".into()),
            ..Default::default()
        }
    }

    fn email(amount: &str, merchant: &str, day: u32) -> String {
        format!("Dear Customer, Rs.{amount} has been debited from your HDFC Bank account ending in 4691 to {merchant} on {day:02}-11-26. UPI Ref 6301122334{day:02}. Not you? Call 18002586161.")
    }

    /// U-12: the generic pattern earns a per-bank record from trusted
    /// results; three clean agreements reach the ledger floor.
    #[test]
    fn the_generic_pattern_books_for_a_bank_once_it_has_a_record() {
        let conn = crate::db::test_helpers::setup_test_db();
        let body = email("450.00", "RAMESH KUMAR", 1);
        let generic = crate::extraction::ladder::generic_extract("Jupiter", &body).unwrap();
        assert!(
            generic.confidence_score.unwrap() < crate::extraction::ladder::MIN_LEDGER_CONFIDENCE
        );
        assert_eq!(generic_confidence(&conn, "Jupiter").unwrap(), 0.0);
        let trusted = ExtractionResult {
            masked_identifier: None,
            instrument_type: None,
            ..generic.clone()
        };
        for i in 0..3 {
            learn(
                &conn,
                "Jupiter",
                &body,
                &trusted,
                Some(&format!("o{i}")),
                Source::Llm,
                None,
            )
            .unwrap();
        }
        assert!(
            generic_confidence(&conn, "Jupiter").unwrap()
                >= crate::extraction::ladder::MIN_LEDGER_CONFIDENCE
        );
        assert_eq!(generic_confidence(&conn, "HDFC").unwrap(), 0.0, "per bank");
        // One AI answer that disagrees pulls it back below the floor.
        let other = ExtractionResult {
            amount_minor: Some(1),
            ..trusted
        };
        learn(
            &conn,
            "Jupiter",
            &body,
            &other,
            Some("o9"),
            Source::Llm,
            None,
        )
        .unwrap();
        assert!(
            generic_confidence(&conn, "Jupiter").unwrap()
                < crate::extraction::ladder::MIN_LEDGER_CONFIDENCE
        );
    }

    #[test]
    fn the_confidence_bound_reaches_the_floor_at_three_clean_agreements() {
        assert_eq!(wilson_lower(0, 0), 0.0);
        assert!(wilson_lower(2, 0) < 0.75);
        assert!((wilson_lower(3, 0) - 0.75).abs() < 1e-9);
        assert!(wilson_lower(20, 1) > 0.85);
        assert!(wilson_lower(3, 1) < 0.75);
    }

    /// U-09 end to end: three AI answers teach a template, three more
    /// agreements activate it, and it then reads the email with no AI.
    #[test]
    fn ai_answers_teach_a_template_that_then_books_on_its_own() {
        let conn = crate::db::test_helpers::setup_test_db();
        let teach = [
            ("450.00", 45_000, "RAMESH KUMAR"),
            ("1,299.00", 129_900, "BIGBASKET"),
            ("80.00", 8_000, "T JYOSHNA"),
        ];
        for (i, (s, a, m)) in teach.iter().enumerate() {
            let body = email(s, m, i as u32 + 1);
            learn(
                &conn,
                "HDFC",
                &body,
                &result(*a, m),
                Some(&format!("o{i}")),
                Source::Llm,
                None,
            )
            .unwrap();
        }
        let t = &store::live_templates(&conn, "HDFC").unwrap()[0];
        assert_eq!(t.status, "shadow");
        let probe = email("25,000.00", "SWIGGY", 21);
        assert!(
            extract(&conn, "HDFC", &probe).unwrap().is_none(),
            "shadow never books"
        );

        for (i, (s, a, m)) in [
            ("10.00", 1_000, "ZEPTO"),
            ("20.00", 2_000, "OLA"),
            ("30.00", 3_000, "UBER"),
        ]
        .iter()
        .enumerate()
        {
            let body = email(s, m, i as u32 + 10);
            learn(
                &conn,
                "HDFC",
                &body,
                &result(*a, m),
                None,
                Source::Template,
                None,
            )
            .unwrap();
        }
        let t = &store::live_templates(&conn, "HDFC").unwrap()[0];
        assert_eq!((t.status.as_str(), t.agreements), ("active", 3));

        let r = extract(&conn, "HDFC", &probe)
            .unwrap()
            .expect("active template reads it");
        assert_eq!(r.amount_minor, Some(2_500_000));
        assert_eq!(r.merchant_raw.as_deref(), Some("SWIGGY"));
        assert_eq!(r.extraction_method, "learned_template");
        assert!(crate::extraction::ladder::meets_confidence_floor(
            r.confidence_score
        ));
    }

    /// Phase 4 leftover: transfers to another account name no merchant; a
    /// template learned from them books with the other party's account.
    #[test]
    fn a_template_learned_from_merchant_less_emails_books() {
        let conn = crate::db::test_helpers::setup_test_db();
        let mail = |amt: &str, acct: &str, day: u32| {
            format!("Dear Customer, Rs.{amt} has been debited from your HDFC Bank account ending in 4691 to A/c XX{acct} on {day:02}-11-26. Ref 6301122334{day:02}.")
        };
        let answer = |amount: i64, acct: &str| ExtractionResult {
            merchant_raw: None,
            counterparty_account: Some(acct.into()),
            ..result(amount, "unused")
        };
        let teach = [
            ("450.00", 45_000, "5544"),
            ("1,299.00", 129_900, "7711"),
            ("80.00", 8_000, "2290"),
        ];
        for round in 0..2 {
            for (i, (s, a, acct)) in teach.iter().enumerate() {
                let day = (round * 10 + i + 1) as u32;
                learn(
                    &conn,
                    "HDFC",
                    &mail(s, acct, day),
                    &answer(*a, acct),
                    Some(&format!("o{round}{i}")),
                    Source::Llm,
                    None,
                )
                .unwrap();
            }
        }
        let t = &store::live_templates(&conn, "HDFC").unwrap()[0];
        assert_eq!(t.status, "active");
        let r = extract(&conn, "HDFC", &mail("25,000.00", "8080", 21))
            .unwrap()
            .expect("active template reads it");
        assert_eq!(r.amount_minor, Some(2_500_000));
        assert!(r.is_valid(), "{r:?}");
        assert!(r
            .counterparty_account
            .as_deref()
            .is_some_and(|a| a.ends_with("8080")));
    }

    #[test]
    fn a_disagreement_flags_the_template_and_it_stops_booking() {
        let conn = crate::db::test_helpers::setup_test_db();
        for (i, (s, a, m)) in [
            ("450.00", 45_000, "RAMESH KUMAR"),
            ("1,299.00", 129_900, "BIGBASKET"),
            ("80.00", 8_000, "T JYOSHNA"),
        ]
        .iter()
        .enumerate()
        {
            learn(
                &conn,
                "HDFC",
                &email(s, m, i as u32 + 1),
                &result(*a, m),
                Some(&format!("o{i}")),
                Source::Llm,
                None,
            )
            .unwrap();
        }
        // The AI says this one was ₹1 more than the template reads.
        learn(
            &conn,
            "HDFC",
            &email("50.00", "OLA", 15),
            &result(5_001, "OLA"),
            None,
            Source::Llm,
            None,
        )
        .unwrap();
        let t = &store::live_templates(&conn, "HDFC").unwrap()[0];
        assert_eq!(t.status, "flagged");
        assert!(extract(&conn, "HDFC", &email("9.00", "X Y", 20))
            .unwrap()
            .is_none());
    }

    /// Owner, 2026-12-05: bundled templates keep booking and learn quietly;
    /// one that disagrees with an independent result stops.
    #[test]
    fn a_bundled_template_that_disagrees_with_the_ai_stops_booking() {
        let conn = crate::db::test_helpers::setup_test_db();
        let body = "Dear Card Member, Thank you for using your HDFC Bank Credit Card ending 4321 for Rs 1,250.00 at AMAZON PAY INDIA on 14-09-2026 10:15:32. Authorization code:- 012345.";
        let mut right = result(125_000, "AMAZON PAY INDIA");
        right.masked_identifier = Some("4321".into());
        right.instrument_type = Some("credit_card".into());
        learn(
            &conn,
            "HDFC Bank",
            body,
            &right,
            Some("o1"),
            Source::Llm,
            None,
        )
        .unwrap();
        assert!(store::stopped_seed_names(&conn, "HDFC Bank")
            .unwrap()
            .is_empty());

        let mut wrong = right.clone();
        wrong.amount_minor = Some(12_500);
        learn(
            &conn,
            "HDFC Bank",
            body,
            &wrong,
            Some("o2"),
            Source::Llm,
            None,
        )
        .unwrap();
        assert!(!store::stopped_seed_names(&conn, "HDFC Bank")
            .unwrap()
            .is_empty());
    }

    /// F5.2c: correcting an amount the bundled template got wrong stops it.
    #[test]
    fn a_user_correction_is_evidence_against_the_template_that_booked() {
        let conn = crate::db::test_helpers::setup_test_db();
        let body = "Dear Card Member, Thank you for using your HDFC Bank Credit Card ending 4321 for Rs 1,250.00 at AMAZON PAY INDIA on 14-09-2026 10:15:32. Authorization code:- 012345.";
        let row = crate::db::transaction_observations::TransactionObservationsRow {
            id: "obs".into(),
            source_pipeline: Some("gmail_transaction".into()),
            source_record_id: Some("m".into()),
            amount_minor: Some(125_000),
            currency: Some("INR".into()),
            direction: Some("debit".into()),
            merchant_raw: Some("AMAZON PAY INDIA".into()),
            ..Default::default()
        };
        crate::db::transaction_observations::insert_observation(&conn, &row).unwrap();
        learn_from_correction(&conn, "HDFC Bank", body, "obs", "amount", "12.50").unwrap();
        assert!(!store::stopped_seed_names(&conn, "HDFC Bank")
            .unwrap()
            .is_empty());
        // An edit of a field templates do not read teaches nothing.
        let conn = crate::db::test_helpers::setup_test_db();
        crate::db::transaction_observations::insert_observation(&conn, &row).unwrap();
        learn_from_correction(&conn, "HDFC Bank", body, "obs", "event_time", "x").unwrap();
        assert!(store::stopped_seed_names(&conn, "HDFC Bank")
            .unwrap()
            .is_empty());
    }

    /// Plan F5 acceptance: a bank changes its wording; the old template stops
    /// matching, the new wording falls through to the AI, and three of its
    /// answers plus three agreements make a template that books it.
    #[test]
    fn a_changed_wording_is_learned_again_from_ai_answers() {
        let conn = crate::db::test_helpers::setup_test_db();
        let teach =
            |conn: &Connection, make: &dyn Fn(&str, &str, u32) -> String, base: u32, source| {
                for (i, (s, a, m)) in [
                    ("450.00", 45_000, "RAMESH KUMAR"),
                    ("1,299.00", 129_900, "BIGBASKET"),
                    ("80.00", 8_000, "T JYOSHNA"),
                    ("10.00", 1_000, "ZEPTO"),
                    ("20.00", 2_000, "OLA"),
                    ("30.00", 3_000, "UBER"),
                ]
                .iter()
                .enumerate()
                {
                    let day = base + i as u32;
                    let obs = format!("o{day}");
                    learn(
                        conn,
                        "HDFC",
                        &make(s, m, day),
                        &result(*a, m),
                        Some(&obs),
                        source,
                        None,
                    )
                    .unwrap();
                }
            };
        teach(&conn, &email, 1, Source::Llm);
        let changed = |amount: &str, merchant: &str, day: u32| {
            format!("Hello, your a/c XX4691 is debited for INR {amount} on {day:02}/11/26 towards {merchant}. UPI reference 6301122334{day:02}. Report fraud: 18002586161.")
        };
        let probe = changed("25,000.00", "SWIGGY", 27);
        assert!(
            extract(&conn, "HDFC", &probe).unwrap().is_none(),
            "old template does not read the new wording"
        );

        teach(&conn, &changed, 10, Source::Llm);
        let r = extract(&conn, "HDFC", &probe)
            .unwrap()
            .expect("new wording learned");
        assert_eq!(
            (r.amount_minor, r.merchant_raw.as_deref()),
            (Some(2_500_000), Some("SWIGGY"))
        );
        assert!(
            extract(&conn, "HDFC", &email("5.00", "PAYTM", 28))
                .unwrap()
                .is_some(),
            "old wording still read"
        );
    }
}
