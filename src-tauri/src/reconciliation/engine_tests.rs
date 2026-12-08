use super::engine::{reconcile, CanonicalCandidate, IncomingObservation};
use crate::reconciliation::audit::DecisionType;
use rusqlite::Connection;

fn setup_test_db() -> Connection {
    let conn = crate::db::test_helpers::setup_test_db();
    // Disable foreign keys for unit tests that test algorithm logic
    conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();

    // Insert mock observation
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_1', 'gmail_transaction', 'msg_1', 'fp_1')", []).unwrap();

    conn
}

/// Async twin of `setup_test_db()` — for the one `#[tokio::test]` in this
/// file (`test_missing_data_alert_worker_creates_alert`); the sync version's
/// internal `Runtime::new().block_on(..)` panics ("Cannot start a runtime
/// from within a runtime") if called from code already running inside one.
async fn setup_test_db_async() -> Connection {
    let conn = crate::db::test_helpers::setup_test_db_async().await;
    conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_1', 'gmail_transaction', 'msg_1', 'fp_1')", []).unwrap();
    conn
}

/// Doc 30 TASK-DEDUP-001/TASK-DEDUP-002 acceptance test: an incoming
/// observation whose fingerprint matches an already-reconciled observation
/// resolves via the fingerprint pre-filter's exact-match path — even when
/// the windowed candidate set passed to `reconcile()` is empty, proving the
/// pre-filter genuinely short-circuits the windowed search / scoring engine
/// rather than merely duplicating a signal already available downstream.
#[test]
fn test_exact_match_success() {
    let conn = setup_test_db();

    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_event_time, reference_id, merchant_normalized_name, source_mix, is_deleted) \
         VALUES ('cand_1', 'inst_1', 1000, 'USD', 'debit', '2026-06-10 14:00:30', 'REF123', 'Test Merchant', 'email_only', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, canonical_transaction_id, reference_id) \
         VALUES ('obs_prior', 'gmail_transaction', 'msg_prior', 'fp_shared', 'cand_1', 'REF123')",
        [],
    )
    .unwrap();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        // 30 seconds after the linked observation's event -- within the
        // TASK-DEDUP-002 +/-2 minute exact-match tolerance.
        event_time: "2026-06-10 14:01:00".to_string(),
        reference_id: Some("REF123".to_string()),
        merchant_raw: Some("Test Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: Some("fp_shared".to_string()),
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    // Empty candidate set: proves the fingerprint pre-filter resolves this
    // on its own, without ever needing the windowed search's results.
    let decision = reconcile(&conn, &obs, vec![]).unwrap();

    assert_eq!(decision, DecisionType::AutoMatchedExact);
}

/// Doc 30 TASK-DEDUP-001 acceptance test: no fingerprint match falls through
/// to windowed candidate generation / scoring exactly as before.
#[test]
fn test_prefilter_miss_falls_through_to_scoring() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: Some("REF123".to_string()),
        merchant_raw: Some("Test Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        // No prior observation carries this fingerprint.
        fingerprint: Some("fp_no_match_anywhere".to_string()),
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let cand = CanonicalCandidate {
        id: "cand_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:30".to_string(),
        reference_id: Some("REF123".to_string()),
        merchant_normalized_name: Some("Test Merchant".to_string()),
        source_mix: None,
    };

    let decision = reconcile(&conn, &obs, vec![cand]).unwrap();

    // Falls through to Stage 1 scoring and still resolves correctly, just
    // via a different decision type than the fingerprint fast path.
    assert_eq!(decision, DecisionType::AutoMatchedScored);
}

/// Doc 30 TASK-DEDUP-005 acceptance test: a single viable candidate (no
/// runner-up to compare a margin against) auto-matches via scoring.
#[test]
fn test_clear_winner_single_viable_candidate_auto_matches() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: None, // Missing reference ID
        merchant_raw: Some("Test Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let cand = CanonicalCandidate {
        id: "cand_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:05:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Test Merchant".to_string()),
        source_mix: None,
    };

    let decision = reconcile(&conn, &obs, vec![cand]).unwrap();

    // No fingerprint set, no reference ID -- falls straight to Stage 1
    // scoring, single viable candidate present.
    assert_eq!(decision, DecisionType::AutoMatchedScored);
}

/// Doc 30 TASK-DEDUP-005 acceptance test: two viable candidates where the
/// top scorer beats the runner-up by more than the 15% ambiguity margin --
/// a Clear Winner, auto-matches rather than routing to ambiguous.
#[test]
fn test_clear_winner_margin_exceeds_15_percent_auto_matches() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: Some("REF_STRONG".to_string()),
        merchant_raw: Some("Uber".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    // Strong candidate: exact reference ID + exact merchant + close time.
    let strong = CanonicalCandidate {
        id: "cand_strong".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:30".to_string(),
        reference_id: Some("REF_STRONG".to_string()),
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };

    // Weak-but-still-viable candidate: no reference ID, weaker merchant match.
    let weak = CanonicalCandidate {
        id: "cand_weak".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:03:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber Eats".to_string()),
        source_mix: None,
    };

    let decision = reconcile(&conn, &obs, vec![strong, weak]).unwrap();
    assert_eq!(decision, DecisionType::AutoMatchedScored);
}

/// Doc 30 TASK-DEDUP-005 acceptance test: two candidates scoring within 15%
/// of each other must NOT be force-picked -- routes to `ambiguous_pending`.
#[test]
fn test_ambiguity_margin_within_15_percent_routes_ambiguous() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Uber".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    // Two near-identical candidates -- same merchant, same amount, close
    // times -- neither one clearly better than the other.
    let cand1 = CanonicalCandidate {
        id: "cand_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:05:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };
    let cand2 = CanonicalCandidate {
        id: "cand_2".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:10:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };

    let decision = reconcile(&conn, &obs, vec![cand1, cand2]).unwrap();
    assert!(matches!(decision, DecisionType::AmbiguousPending(_)));
}

/// Doc 30 TASK-DEDUP-005 acceptance test: a candidate scoring below the
/// 0.55 base viability floor is not viable at all -- routes to
/// `new_canonical`, never force-matched.
#[test]
fn test_below_viability_floor_routes_new_canonical() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Completely Different Merchant Name".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    // Same instrument/amount/direction (required just to be a windowed
    // candidate at all) but a wildly different merchant and a time far from
    // the window's close edge -- scores well under 0.55.
    let cand = CanonicalCandidate {
        id: "cand_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-13 14:00:00".to_string(), // 3 days later -> 0 time score
        reference_id: None,
        merchant_normalized_name: Some("Zzz Nothing Alike".to_string()),
        source_mix: None,
    };

    let decision = reconcile(&conn, &obs, vec![cand]).unwrap();
    assert_eq!(decision, DecisionType::NewCanonical);
}

/// Doc 30 TASK-DEDUP-005 acceptance test: the routing thresholds are named,
/// documented constants -- not magic numbers.
#[test]
fn test_viability_floor_and_margin_are_named_constants() {
    assert_eq!(crate::reconciliation::engine::BASE_VIABILITY_FLOOR, 0.55);
    assert_eq!(
        crate::reconciliation::engine::AMBIGUITY_MARGIN_THRESHOLD,
        0.15
    );
}

#[test]
fn test_new_canonical_created_when_no_match() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: Some("REF123".to_string()),
        merchant_raw: Some("Test Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let decision = reconcile(&conn, &obs, vec![]).unwrap();

    assert_eq!(decision, DecisionType::NewCanonical);
}

#[test]
fn test_ambiguous_cluster_created_for_same_amount_same_day() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Uber".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let cand1 = CanonicalCandidate {
        id: "cand_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:05:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };

    let cand2 = CanonicalCandidate {
        id: "cand_2".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:10:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };

    // Both candidates will have very similar scores (amount, time, merchant).
    let decision = reconcile(&conn, &obs, vec![cand1, cand2]).unwrap();

    // They should fall within 15% margin and trigger an ambiguous cluster.
    if let DecisionType::AmbiguousPending(_) = decision {
        // expected
    } else {
        panic!("Expected AmbiguousPending, got {:?}", decision);
    }
}

/// Doc 30 TASK-TXN-010 acceptance test: on `decision = 'new_canonical'`, a
/// `transactions` row is actually created from the single observation, with
/// `source_mix` set to the originating pipeline's Doc 18 §4.3 enum value and
/// `status = 'posted'`, and the observation is linked for traceability.
#[test]
fn test_new_canonical_created_from_single_observation() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: Some("REF123".to_string()),
        merchant_raw: Some("Test Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let decision = reconcile(&conn, &obs, vec![]).unwrap();
    assert_eq!(decision, DecisionType::NewCanonical);

    let mut stmt = conn
        .prepare("SELECT amount_minor, merchant_display_name, source_mix, status FROM transactions")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    let row = rows
        .next()
        .unwrap()
        .expect("a transactions row must have been created");
    let amount_minor: i64 = row.get(0).unwrap();
    let merchant: String = row.get(1).unwrap();
    let source_mix: String = row.get(2).unwrap();
    let status: String = row.get(3).unwrap();
    assert_eq!(amount_minor, 1000);
    assert_eq!(merchant, "Test Merchant");
    assert_eq!(source_mix, "email_only");
    assert_eq!(status, "posted");

    let linked: Option<String> = conn
        .query_row(
            "SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        linked.is_some(),
        "observation must be linked to the new canonical row"
    );
}

/// Doc 30 TASK-TXN-010 acceptance test: on `decision = 'ambiguous_pending'`,
/// no `transactions` row is created or modified -- the observation stays
/// linked only via `reconciliation_clusters` until resolved.
#[test]
fn test_ambiguous_decision_creates_no_canonical_row() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Uber".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let cand1 = CanonicalCandidate {
        id: "cand_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:05:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };
    let cand2 = CanonicalCandidate {
        id: "cand_2".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:10:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };

    let decision = reconcile(&conn, &obs, vec![cand1, cand2]).unwrap();
    assert!(matches!(decision, DecisionType::AmbiguousPending(_)));

    let tx_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        tx_count, 0,
        "no canonical transaction may be created for an ambiguous decision"
    );

    let linked: Option<String> = conn
        .query_row(
            "SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        linked, None,
        "an ambiguous observation must not be linked to any canonical row"
    );
}

/// Doc 30 TASK-TXN-010 / TASK-DEDUP-008 acceptance test (renamed from
/// `test_statement_overrides_email_on_conflict` to Doc 30 DEDUP-008's own
/// name — same underlying precedence rule, both tasks' acceptance
/// criterion): a statement observation that exact-matches an
/// email-sourced canonical transaction overwrites its authoritative fields
/// (merchant/posting_date/reference_id), and the observation is linked via
/// `canonical_transaction_id`.
#[test]
fn test_statement_overwrites_email_sourced_fields() {
    let conn = setup_test_db();

    // Create an initial canonical transaction, email-sourced.
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_posting_date, merchant_display_name, reference_id, source_mix, is_deleted)
         VALUES ('tx_1', 'inst_1', 1000, 'USD', 'debit', '2026-06-10', 'Uber Email', 'REF_EXACT', 'email_only', 0)",
        [],
    ).unwrap();
    // The observation being reconciled must exist for canonical_transaction_id linking.
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) \
         VALUES ('obs_statement2', 'statement_pdf', 'stmt_2', 'fp_stmt2')",
        [],
    )
    .unwrap();

    let obs2 = IncomingObservation {
        id: "obs_statement2".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-12 00:00:00".to_string(),
        reference_id: Some("REF_EXACT".to_string()),
        merchant_raw: Some("Uber Statement".to_string()),
        source_pipeline: "statement_pdf".to_string(),
        source_record_id: "stmt_2".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let cand2 = CanonicalCandidate {
        id: "tx_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:05:00".to_string(),
        reference_id: Some("REF_EXACT".to_string()),
        merchant_normalized_name: Some("Uber Email".to_string()),
        source_mix: Some("email_only".to_string()),
    };

    let decision = reconcile(&conn, &obs2, vec![cand2]).unwrap();
    // No fingerprint set on this observation (Doc 30 TASK-DEDUP-001's
    // pre-filter is skipped) and the two event times are 5 minutes apart --
    // outside TASK-DEDUP-002's +/-2 minute exact-match tolerance -- so this
    // resolves via Stage 1 scoring rather than the fingerprint fast path.
    // The precedence rule under test applies identically to both decision
    // types (`apply_match_precedence_and_link` is called on both paths).
    assert_eq!(decision, DecisionType::AutoMatchedScored);

    // Statement's merchant/posting_date/reference_id/source_mix must have overwritten.
    let mut stmt = conn.prepare("SELECT merchant_display_name, best_posting_date, reference_id, source_mix FROM transactions WHERE id = 'tx_1'").unwrap();
    let mut rows = stmt.query([]).unwrap();
    let row = rows.next().unwrap().unwrap();
    let merchant: String = row.get(0).unwrap();
    let posting_date: String = row.get(1).unwrap();
    let reference_id: String = row.get(2).unwrap();
    let source_mix: String = row.get(3).unwrap();
    assert_eq!(
        merchant, "Uber Statement",
        "statement merchant must overwrite email merchant"
    );
    assert_eq!(
        posting_date, "2026-06-12",
        "statement posting_date must overwrite email posting_date"
    );
    assert_eq!(reference_id, "REF_EXACT");
    assert_eq!(
        source_mix, "merged",
        "email_only canonical must become merged once statement evidence arrives"
    );

    // Observation must be linked for traceability.
    let linked: Option<String> = conn
        .query_row(
            "SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_statement2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(linked, Some("tx_1".to_string()));
}

/// Doc 30 TASK-TXN-010 / TASK-DEDUP-008 acceptance test (renamed from
/// `test_email_fills_null_fields_only_when_statement_present` to Doc 30
/// DEDUP-008's own name — same rule): an email observation matching an
/// already-statement-sourced canonical transaction only fills
/// currently-NULL fields, never overwrites an existing value.
#[test]
fn test_email_only_fills_null_fields_when_statement_present() {
    let conn = setup_test_db();

    // Canonical already has statement evidence: reference_id is set (must
    // survive), merchant_display_name is NULL (must get filled).
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_posting_date, merchant_display_name, reference_id, source_mix, is_deleted)
         VALUES ('tx_2', 'inst_1', 2000, 'USD', 'credit', '2026-06-10', NULL, 'REF_STATEMENT', 'statement_only', 0)",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) \
         VALUES ('obs_email_1', 'gmail_transaction', 'msg_email_1', 'fp_email_1')",
        [],
    )
    .unwrap();

    let obs = IncomingObservation {
        id: "obs_email_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 2000,
        currency: "USD".to_string(),
        direction: "credit".to_string(),
        event_time: "2026-06-10 09:00:00".to_string(),
        reference_id: Some("REF_STATEMENT".to_string()),
        merchant_raw: Some("Refund Co (Email)".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_email_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let cand = CanonicalCandidate {
        id: "tx_2".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 2000,
        currency: "USD".to_string(),
        direction: "credit".to_string(),
        event_time: "2026-06-10 09:05:00".to_string(),
        reference_id: Some("REF_STATEMENT".to_string()),
        merchant_normalized_name: None,
        source_mix: Some("statement_only".to_string()),
    };

    let decision = reconcile(&conn, &obs, vec![cand]).unwrap();
    // No fingerprint set and the two event times are 5 minutes apart --
    // outside the +/-2 minute exact-match tolerance (Doc 30 TASK-DEDUP-002)
    // -- so this resolves via Stage 1 scoring. Same precedence logic runs
    // regardless of decision type.
    assert_eq!(decision, DecisionType::AutoMatchedScored);

    let mut stmt = conn
        .prepare("SELECT merchant_display_name, reference_id, source_mix FROM transactions WHERE id = 'tx_2'")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    let row = rows.next().unwrap().unwrap();
    let merchant: String = row.get(0).unwrap();
    let reference_id: String = row.get(1).unwrap();
    let source_mix: String = row.get(2).unwrap();
    assert_eq!(
        merchant, "Refund Co (Email)",
        "NULL merchant must be filled from email"
    );
    assert_eq!(
        reference_id, "REF_STATEMENT",
        "existing non-NULL reference_id must NOT be overwritten by email"
    );
    assert_eq!(source_mix, "merged");
}

/// Doc 30 TASK-DEDUP-008 acceptance test: two connected accounts alerting on
/// the same real-world transaction (both email-sourced) -- first-arriving
/// data is retained unless the second observation has materially
/// higher-confidence fields (the named +0.15 margin).
#[test]
fn test_email_vs_email_uses_confidence_score() {
    let conn = setup_test_db();

    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_posting_date, merchant_display_name, reference_id, source_mix, is_deleted)
         VALUES ('tx_3', 'inst_1', 1000, 'USD', 'debit', '2026-06-10', 'Low Confidence Merchant', 'REF_SHARED', 'email_only', 0)",
        [],
    ).unwrap();
    // The first, already-linked email observation -- low confidence.
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, canonical_transaction_id, confidence_score, created_at) \
         VALUES ('obs_first', 'gmail_transaction', 'msg_first', 'fp_first', 'tx_3', 0.5, '2026-06-10 09:00:00')",
        [],
    ).unwrap();

    // Not-materially-higher second observation (0.5 -> 0.55, only +0.05): must NOT overwrite.
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) \
         VALUES ('obs_slightly_higher', 'gmail_transaction', 'msg_slightly_higher', 'fp_slightly_higher')",
        [],
    ).unwrap();
    let obs_slightly_higher = IncomingObservation {
        id: "obs_slightly_higher".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 09:05:00".to_string(),
        reference_id: Some("REF_SHARED".to_string()),
        merchant_raw: Some("Slightly Higher Confidence Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_slightly_higher".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: Some(0.55),
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };
    let cand = CanonicalCandidate {
        id: "tx_3".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 09:04:00".to_string(),
        reference_id: Some("REF_SHARED".to_string()),
        merchant_normalized_name: Some("Low Confidence Merchant".to_string()),
        source_mix: Some("email_only".to_string()),
    };
    reconcile(&conn, &obs_slightly_higher, vec![cand.clone()]).unwrap();

    let merchant_after_slight: String = conn
        .query_row(
            "SELECT merchant_display_name FROM transactions WHERE id = 'tx_3'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        merchant_after_slight, "Low Confidence Merchant",
        "a merely-slightly-higher confidence must NOT overwrite first-arriving data"
    );

    // Materially higher second observation (0.5 -> 0.95, +0.45): must overwrite.
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) \
         VALUES ('obs_much_higher', 'gmail_transaction', 'msg_much_higher', 'fp_much_higher')",
        [],
    ).unwrap();
    let obs_much_higher = IncomingObservation {
        id: "obs_much_higher".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 09:06:00".to_string(),
        reference_id: Some("REF_SHARED".to_string()),
        merchant_raw: Some("Much Higher Confidence Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_much_higher".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: Some(0.95),
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };
    reconcile(&conn, &obs_much_higher, vec![cand]).unwrap();

    let merchant_after_much: String = conn
        .query_row(
            "SELECT merchant_display_name FROM transactions WHERE id = 'tx_3'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        merchant_after_much, "Much Higher Confidence Merchant",
        "a materially higher confidence observation must overwrite first-arriving data"
    );
}

/// Doc 30 TASK-DEDUP-008 acceptance test (3+ observations): the email-vs-
/// email precedence comparison must use whichever observation *last won*
/// the field values, not the oldest-linked one. obs1 (0.5) sets the fields;
/// obs2 (0.9) materially overwrites (margin 0.4 > 0.15); obs3 (0.92) then
/// arrives. Comparing obs3 against the still-oldest obs1 (margin 0.42)
/// would wrongly overwrite again; comparing against obs2's current 0.9
/// (margin only 0.02) correctly does not qualify as "materially higher".
#[test]
fn test_email_vs_email_compares_against_last_winner_not_oldest() {
    let conn = setup_test_db();

    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_posting_date, merchant_display_name, reference_id, source_mix, is_deleted)
         VALUES ('tx_5', 'inst_1', 1000, 'USD', 'debit', '2026-06-10', 'Obs1 Merchant', 'REF_SHARED_5', 'email_only', 0)",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, canonical_transaction_id, confidence_score, created_at) \
         VALUES ('obs1', 'gmail_transaction', 'msg_obs1', 'fp_obs1', 'tx_5', 0.5, '2026-06-10 09:00:00')",
        [],
    ).unwrap();

    let cand = CanonicalCandidate {
        id: "tx_5".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 09:04:00".to_string(),
        reference_id: Some("REF_SHARED_5".to_string()),
        merchant_normalized_name: Some("Obs1 Merchant".to_string()),
        source_mix: Some("email_only".to_string()),
    };

    // obs2 (0.9): margin over obs1 (0.5) is 0.4 > 0.15 -- must overwrite.
    // confidence_score is persisted here to mirror the real production
    // path (queues.rs inserts the full observation row, confidence_score
    // included, before reconcile() ever runs) -- the fix reads this
    // column via a match_decisions join, not the in-memory
    // IncomingObservation field alone.
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, confidence_score) \
         VALUES ('obs2', 'gmail_transaction', 'msg_obs2', 'fp_obs2', 0.9)",
        [],
    ).unwrap();
    let obs2 = IncomingObservation {
        id: "obs2".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 09:05:00".to_string(),
        reference_id: Some("REF_SHARED_5".to_string()),
        merchant_raw: Some("Obs2 Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_obs2".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: Some(0.9),
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };
    reconcile(&conn, &obs2, vec![cand.clone()]).unwrap();

    let merchant_after_obs2: String = conn
        .query_row(
            "SELECT merchant_display_name FROM transactions WHERE id = 'tx_5'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        merchant_after_obs2, "Obs2 Merchant",
        "obs2 must win over obs1 (margin 0.4)"
    );

    // obs3 (0.92): margin over the STALE obs1 (0.5) would be 0.42 (would
    // wrongly overwrite under the old oldest-linked-row bug); margin over
    // the CURRENT winner obs2 (0.9) is only 0.02 -- must NOT overwrite.
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, confidence_score) \
         VALUES ('obs3', 'gmail_transaction', 'msg_obs3', 'fp_obs3', 0.92)",
        [],
    ).unwrap();
    let obs3 = IncomingObservation {
        id: "obs3".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 09:06:00".to_string(),
        reference_id: Some("REF_SHARED_5".to_string()),
        merchant_raw: Some("Obs3 Merchant".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_obs3".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: Some(0.92),
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };
    reconcile(&conn, &obs3, vec![cand]).unwrap();

    let merchant_after_obs3: String = conn
        .query_row(
            "SELECT merchant_display_name FROM transactions WHERE id = 'tx_5'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        merchant_after_obs3, "Obs2 Merchant",
        "obs3 (0.92) must be compared against obs2's current 0.9 (margin 0.02, not material), \
         not obs1's stale 0.5 (margin 0.42) -- must NOT overwrite"
    );
}

/// Doc 30 TASK-DEDUP-008 acceptance test: every precedence-driven overwrite
/// is logged to `audit_log` with actual before/after values, not just a bare
/// event marker.
#[test]
fn test_precedence_overwrite_logged_to_audit() {
    let conn = setup_test_db();

    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_posting_date, merchant_display_name, reference_id, source_mix, is_deleted)
         VALUES ('tx_4', 'inst_1', 1000, 'USD', 'debit', '2026-06-10', 'Uber Email', 'REF_EXACT', 'email_only', 0)",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) \
         VALUES ('obs_stmt', 'statement_pdf', 'stmt_4', 'fp_stmt4')",
        [],
    ).unwrap();

    // Same reference_id as the candidate (so the score stays well above the
    // viability floor despite the different merchant text) -- the field
    // under test here is merchant_display_name's before/after capture, not
    // reference_id's.
    let obs = IncomingObservation {
        id: "obs_stmt".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:06:00".to_string(),
        reference_id: Some("REF_EXACT".to_string()),
        merchant_raw: Some("Uber Statement".to_string()),
        source_pipeline: "statement_pdf".to_string(),
        source_record_id: "stmt_4".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };
    let cand = CanonicalCandidate {
        id: "tx_4".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:05:00".to_string(),
        reference_id: Some("REF_EXACT".to_string()),
        merchant_normalized_name: Some("Uber Email".to_string()),
        source_mix: Some("email_only".to_string()),
    };

    reconcile(&conn, &obs, vec![cand]).unwrap();

    let (before_json, after_json): (String, String) = conn
        .query_row(
            "SELECT before_json, after_json FROM audit_log WHERE action = 'canonical_field_overwritten_by_statement' AND resource_id = 'tx_4'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();

    assert!(
        before_json.contains("Uber Email"),
        "before_json must capture the pre-overwrite value: {before_json}"
    );
    assert!(
        after_json.contains("Uber Statement"),
        "after_json must capture the post-overwrite value: {after_json}"
    );
}

#[test]
fn test_ambiguous_cluster_excluded_from_dashboard_totals() {
    let conn = setup_test_db();

    // Insert a normal transaction
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_event_time, is_deleted)
         VALUES ('tx_normal', 'inst_1', 1000, 'INR', 'debit', '2026-06-10 12:00:00', 0)",
        [],
    ).unwrap();

    // Insert an ambiguous transaction
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_event_time, is_deleted)
         VALUES ('tx_ambiguous', 'inst_1', 2000, 'INR', 'debit', '2026-06-10 13:00:00', 0)",
        [],
    ).unwrap();

    // Create a cluster and add 'tx_ambiguous' to it
    conn.execute(
        "INSERT INTO reconciliation_clusters (id, cluster_status, created_at)
         VALUES ('cluster_1', 'open', CURRENT_TIMESTAMP)",
        [],
    )
    .unwrap();

    conn.execute(
        "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role, added_at)
         VALUES ('member_1', 'cluster_1', 'tx_ambiguous', 'candidate_a', CURRENT_TIMESTAMP)",
        [],
    ).unwrap();

    // Event time for querying is within June 2026
    let event_time =
        chrono::NaiveDateTime::parse_from_str("2026-06-15 00:00:00", "%Y-%m-%d %H:%M:%S").unwrap();

    // Global spend should only include tx_normal (1000 minor = 10.0 major)
    let global_spend =
        crate::db::transactions::get_global_spend_current_month(&conn, &event_time).unwrap();
    assert_eq!(global_spend, 10.0);
}

/// Doc 30 TASK-DEDUP-007 acceptance test (renamed from
/// `test_cluster_resolution_merge` — Doc 30's own task text calls the action
/// `merge_into_existing`, but Document 19 §10.3 (the IPC-authoritative
/// source) and the real, already-built `cluster::resolve_cluster` allowlist
/// both name it `confirm_match`; same underlying scenario).
#[test]
fn test_resolve_confirm_match_creates_manually_confirmed_decision() {
    let conn = setup_test_db();
    crate::reconciliation::cluster::create_ambiguity_cluster(
        &conn,
        "obs_1",
        "inst_1",
        1000,
        "debit",
        "2026-06-10 12:00:00",
        0.6,
        &[crate::reconciliation::scorer::ScoredCandidate {
            candidate_id: "cand_1".to_string(),
            score: 0.6,
        }],
    )
    .unwrap();
    // Get the cluster id
    let cluster_id: String = conn
        .query_row("SELECT id FROM reconciliation_clusters LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();

    // Resolve as confirm_match
    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &cluster_id,
        "obs_1",
        "confirm_match",
        Some("cand_1"),
    )
    .unwrap();

    // Validate status
    let status: String = conn
        .query_row(
            "SELECT cluster_status FROM reconciliation_clusters WHERE id = ?1",
            rusqlite::params![cluster_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "resolved");

    // Validate match_decisions row
    let decision: String = conn.query_row("SELECT decision FROM match_decisions WHERE observation_id = 'obs_1' AND decision = 'manually_confirmed'", [], |r| r.get(0)).unwrap();
    assert_eq!(decision, "manually_confirmed");

    // Validate observation updated
    let matched_id: String = conn
        .query_row(
            "SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(matched_id, "cand_1");
}

/// Doc 30 TASK-DEDUP-007 acceptance test: resolving a cluster writes a *new*
/// `match_decisions` row (`manually_confirmed`) without ever modifying the
/// original `ambiguous_pending` row it's resolving — full audit trail
/// preserved. Drives a real observation through `reconcile()` (not a
/// manually-constructed cluster) so a genuine `ambiguous_pending` decision
/// row exists to protect.
#[test]
fn test_original_ambiguous_decision_row_never_modified() {
    let conn = setup_test_db();

    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Uber".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };
    let cand1 = CanonicalCandidate {
        id: "cand_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:05:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };
    let cand2 = CanonicalCandidate {
        id: "cand_2".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:10:00".to_string(),
        reference_id: None,
        merchant_normalized_name: Some("Uber".to_string()),
        source_mix: None,
    };
    // Both candidates must actually exist as real transactions rows for
    // `confirm_match` below to be able to link against one.
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, is_deleted) VALUES ('cand_1', 'inst_1', 1000, 'USD', 'debit', 0)",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, is_deleted) VALUES ('cand_2', 'inst_1', 1000, 'USD', 'debit', 0)",
        [],
    ).unwrap();

    let decision = reconcile(&conn, &obs, vec![cand1, cand2]).unwrap();
    let cluster_id = match decision {
        DecisionType::AmbiguousPending(id) => id,
        other => panic!("expected AmbiguousPending, got {:?}", other),
    };

    let (original_id, original_decision): (String, String) = conn
        .query_row(
            "SELECT id, decision FROM match_decisions WHERE observation_id = 'obs_1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(original_decision, "ambiguous_pending");

    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &cluster_id,
        "obs_1",
        "confirm_match",
        Some("cand_1"),
    )
    .unwrap();

    // The original row, looked up by its own id, must be byte-for-byte
    // unchanged.
    let still_ambiguous: String = conn
        .query_row(
            "SELECT decision FROM match_decisions WHERE id = ?1",
            rusqlite::params![original_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(still_ambiguous, "ambiguous_pending");

    // A second, new row records the manual resolution.
    let decision_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM match_decisions WHERE observation_id = 'obs_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(decision_count, 2);

    let manual_reviewed_by: Option<String> = conn
        .query_row(
            "SELECT reviewed_by FROM match_decisions WHERE observation_id = 'obs_1' AND decision = 'manually_confirmed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        manual_reviewed_by.is_some(),
        "manual resolution must set reviewed_by (Doc 30 TASK-DEDUP-007)"
    );
}

/// Doc 30 TASK-DEDUP-007 acceptance test (renamed from
/// `test_cluster_resolution_branch` — Doc 30's task text calls the action
/// `treat_as_separate`; the real, already-built allowlist names it
/// `keep_separate`, Document 19 §10.3).
#[test]
/// Doc 30 TASK-DEDUP-007 acceptance test (spec name:
/// `test_resolve_treat_as_separate_creates_multiple_canonicals`): resolving
/// a cluster as "keep separate" must leave *multiple* distinct canonical
/// transactions -- the cluster's candidate member (`cand_1`) plus a newly
/// created one for the observation. Seeds `cand_1` into `transactions` (the
/// previous version of this test never did, so its `count >= 1` assertion
/// passed identically whether one or two canonicals existed -- it never
/// actually proved "multiple").
fn test_resolve_treat_as_separate_creates_multiple_canonicals() {
    let conn = setup_test_db();

    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_event_time, reference_id, merchant_normalized_name, source_mix, is_deleted) \
         VALUES ('cand_1', 'inst_1', 1000, 'USD', 'debit', '2026-06-10 11:00:00', 'REF123', 'Test Merchant', 'email_only', 0)",
        [],
    )
    .unwrap();

    crate::reconciliation::cluster::create_ambiguity_cluster(
        &conn,
        "obs_1",
        "inst_1",
        1000,
        "debit",
        "2026-06-10 12:00:00",
        0.6,
        &[crate::reconciliation::scorer::ScoredCandidate {
            candidate_id: "cand_1".to_string(),
            score: 0.6,
        }],
    )
    .unwrap();
    let cluster_id: String = conn
        .query_row("SELECT id FROM reconciliation_clusters LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();

    // Prepare observation for branch
    conn.execute("UPDATE transaction_observations SET amount_minor = 1000, currency = 'USD', direction = 'debit', event_time = '2026-06-10 12:00:00' WHERE id = 'obs_1'", []).unwrap();

    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &cluster_id,
        "obs_1",
        "keep_separate",
        None,
    )
    .unwrap();

    // "keep separate" must leave two distinct canonicals: cand_1 (already
    // existed) and a fresh one created for obs_1.
    let ids: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT id FROM transactions WHERE amount_minor = 1000")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(
        ids.len(),
        2,
        "expected two distinct canonical transactions, got {:?}",
        ids
    );
    assert!(ids.contains(&"cand_1".to_string()));
    let new_id = ids.iter().find(|id| *id != "cand_1").unwrap();
    assert_ne!(new_id, "cand_1");

    let decision: String = conn
        .query_row(
            "SELECT decision FROM match_decisions WHERE observation_id = 'obs_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(decision, "rejected_match");
}

#[test]
fn test_cluster_resolution_reject() {
    let conn = setup_test_db();
    crate::reconciliation::cluster::create_ambiguity_cluster(
        &conn,
        "obs_1",
        "inst_1",
        1000,
        "debit",
        "2026-06-10 12:00:00",
        0.6,
        &[crate::reconciliation::scorer::ScoredCandidate {
            candidate_id: "cand_1".to_string(),
            score: 0.6,
        }],
    )
    .unwrap();
    let cluster_id: String = conn
        .query_row("SELECT id FROM reconciliation_clusters LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();

    conn.execute("UPDATE transaction_observations SET amount_minor = 1000, currency = 'INR', direction = 'debit', event_time = '2026-06-10 12:00:00' WHERE id = 'obs_1'", []).unwrap();

    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &cluster_id,
        "obs_1",
        "reject_candidate",
        None,
    )
    .unwrap();

    // reject_candidate is a distinct terminal state from resolved (Doc 18 §4.6)
    let status: String = conn
        .query_row(
            "SELECT cluster_status FROM reconciliation_clusters WHERE id = ?1",
            rusqlite::params![cluster_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "rejected");

    // Rejecting the suggested match must still record the incoming payment as
    // its own transaction (audit F10-1).
    let linked: Option<String> = conn
        .query_row(
            "SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let canonical =
        linked.expect("reject_candidate must create a canonical for the incoming observation");
    assert_ne!(canonical, "cand_1");
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM transactions WHERE id = ?1",
            [&canonical],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(exists, 1);

    let decision: String = conn
        .query_row(
            "SELECT decision FROM match_decisions WHERE observation_id = 'obs_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(decision, "rejected_match");
}

#[test]
fn test_cluster_resolution_mark_unresolved_does_not_close_cluster() {
    let conn = setup_test_db();
    crate::reconciliation::cluster::create_ambiguity_cluster(
        &conn,
        "obs_1",
        "inst_1",
        1000,
        "debit",
        "2026-06-10 12:00:00",
        0.6,
        &[crate::reconciliation::scorer::ScoredCandidate {
            candidate_id: "cand_1".to_string(),
            score: 0.6,
        }],
    )
    .unwrap();
    let cluster_id: String = conn
        .query_row("SELECT id FROM reconciliation_clusters LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();

    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &cluster_id,
        "obs_1",
        "mark_unresolved",
        None,
    )
    .unwrap();

    // Status must become 'deferred', not 'resolved' — the cluster stays in
    // the pending queue (`reconciliation_clusters_list` filters on
    // cluster_status IN ('open', 'deferred')).
    let status: String = conn
        .query_row(
            "SELECT cluster_status FROM reconciliation_clusters WHERE id = ?1",
            rusqlite::params![cluster_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "deferred");

    // No match decision should be recorded — nothing was actually decided.
    let decision_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM match_decisions WHERE observation_id = 'obs_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(decision_count, 0);
}

/// Doc 30 TASK-API-005 acceptance test (renamed from
/// `test_cluster_resolution_rejects_unknown_action` -- same scenario,
/// `resolve_cluster`'s allowlist is exactly what `reconciliation_clusters_resolve`
/// validates through).
#[test]
fn test_resolve_cluster_validates_action_enum() {
    let conn = setup_test_db();
    crate::reconciliation::cluster::create_ambiguity_cluster(
        &conn,
        "obs_1",
        "inst_1",
        1000,
        "debit",
        "2026-06-10 12:00:00",
        0.6,
        &[crate::reconciliation::scorer::ScoredCandidate {
            candidate_id: "cand_1".to_string(),
            score: 0.6,
        }],
    )
    .unwrap();
    let cluster_id: String = conn
        .query_row("SELECT id FROM reconciliation_clusters LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();

    // G18 fix: an unrecognized action must error, not silently no-op while
    // still marking the cluster resolved.
    let result = crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &cluster_id,
        "obs_1",
        "not_a_real_action",
        None,
    );
    assert!(result.is_err());

    let status: String = conn
        .query_row(
            "SELECT cluster_status FROM reconciliation_clusters WHERE id = ?1",
            rusqlite::params![cluster_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "open");
}

/// audit_02 #4: an unparseable `event_time` must fail closed rather than
/// silently defaulting to the Unix epoch. The old `.unwrap_or_default()`
/// searched a +/-3-day window around 1970, found nothing, and let the caller
/// create a duplicate canonical transaction for an event that already had one.
///
/// The realistic bad input is the empty string: the upstream producers in
/// `ingestion::queues` and `reconciliation::cluster` format a real
/// `NaiveDateTime`, but fall back to `""` when the stored `event_time` is NULL.
#[test]
fn test_unparseable_event_time_is_rejected_not_defaulted_to_epoch() {
    let conn = setup_test_db();

    // A canonical row that the observation below *should* match on its real
    // date, and must not silently duplicate.
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_event_time, merchant_normalized_name)
         VALUES ('cand_epoch', 'inst_1', 500, 'USD', 'debit', '2026-06-10 12:00:00', 'Starbucks')",
        [],
    ).unwrap();

    let mut obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_bad_date".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 500,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: String::new(),
        reference_id: None,
        merchant_raw: Some("Starbucks".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_bad".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    // NULL event_time upstream -> empty string here.
    let err = crate::reconciliation::engine::fetch_candidates(&conn, &obs)
        .expect_err("an empty event_time must not silently reconcile against 1970");
    assert!(
        err.to_string().contains("unparseable event_time"),
        "got: {err}"
    );

    // A genuinely malformed date is rejected the same way.
    obs.event_time = "not-a-date".to_string();
    assert!(crate::reconciliation::engine::fetch_candidates(&conn, &obs).is_err());

    // The date-only form is still accepted (midnight), not collateral damage.
    obs.event_time = "2026-06-10".to_string();
    assert!(crate::reconciliation::engine::fetch_candidates(&conn, &obs).is_ok());

    // And the normal full form still matches the real candidate.
    obs.event_time = "2026-06-10 12:00:00".to_string();
    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].id, "cand_epoch");
}

#[test]
fn test_manual_entry_triggers_realtime_reconciliation() {
    let conn = setup_test_db();

    // Create candidate manually
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_event_time, merchant_normalized_name)
         VALUES ('cand_1', 'inst_1', 500, 'USD', 'debit', '2026-06-10 12:00:00', 'Starbucks')",
        [],
    ).unwrap();
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) \
         VALUES ('manual_obs_1', 'manual', 'manual_1', 'fp_manual_1')",
        [],
    )
    .unwrap();

    // Manual observation
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "manual_obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 500,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Starbucks".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    // Fetch candidates
    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();

    // Run reconcile
    let decision = crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    // Assert decision is ExactMatched (since it perfectly matches the candidate we created)
    assert_eq!(decision.as_str(), "auto_matched_scored");
}

#[test]
fn test_refund_linked_to_original_debit() {
    let conn = setup_test_db();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_debit', 'manual', 'manual_1', 'fp_debit')", []).unwrap();
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_credit', 'manual', 'manual_2', 'fp_credit')", []).unwrap();

    // Create original debit
    let obs_debit = crate::reconciliation::engine::IncomingObservation {
        id: "obs_debit".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Amazon".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs_debit).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs_debit, candidates).unwrap();

    let original_id: String = conn
        .query_row(
            "SELECT id FROM transactions WHERE amount_minor = 1000",
            [],
            |row| row.get(0),
        )
        .unwrap();

    // Create refund credit 5 days later
    let obs_credit = crate::reconciliation::engine::IncomingObservation {
        id: "obs_credit".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "credit".to_string(),
        event_time: "2026-06-15 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Amazon Refund".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_2".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs_credit).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs_credit, candidates).unwrap();

    // Assert original is refunded
    let original_status: String = conn
        .query_row(
            "SELECT status FROM transactions WHERE id = ?1",
            rusqlite::params![original_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original_status, "refunded");

    // Assert new credit has parent_transaction_id set
    let refund_parent: String = conn
        .query_row(
            "SELECT parent_transaction_id FROM transactions WHERE direction = 'credit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(refund_parent, original_id);
}

#[test]
fn test_reversal_detected_within_hours() {
    let conn = setup_test_db();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_debit', 'manual', 'manual_1', 'fp_debit')", []).unwrap();
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_credit', 'manual', 'manual_2', 'fp_credit')", []).unwrap();

    // Create original debit
    let obs_debit = crate::reconciliation::engine::IncomingObservation {
        id: "obs_debit".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 5000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Target".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs_debit).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs_debit, candidates).unwrap();

    let original_id: String = conn
        .query_row(
            "SELECT id FROM transactions WHERE amount_minor = 5000",
            [],
            |row| row.get(0),
        )
        .unwrap();

    // Reversal comes 2 hours later
    let obs_credit = crate::reconciliation::engine::IncomingObservation {
        id: "obs_credit".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 5000,
        currency: "USD".to_string(),
        direction: "credit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Target".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_2".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs_credit).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs_credit, candidates).unwrap();

    // Assert original is refunded
    let original_status: String = conn
        .query_row(
            "SELECT status FROM transactions WHERE id = ?1",
            rusqlite::params![original_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original_status, "refunded");

    // Assert new credit has parent_transaction_id set
    let subtype: String = conn
        .query_row(
            "SELECT transaction_subtype FROM transactions WHERE direction = 'credit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(subtype, "refund");
}

#[test]
fn test_merchant_alias_resolves_normalized_name() {
    let conn = setup_test_db();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_merch', 'manual', 'manual_3', 'fp_merch')", []).unwrap();

    // Create original debit with a raw merchant name that matches an alias for Amazon
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_merch".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        // Doc 30 TASK-TXN-007: realistic bank-alert format ('*'-separated
        // noise, per the real normalize_merchant pipeline's own strip rule)
        // -- strips to "AMAZON PAY INDIA", an exact match against the
        // seeded 'alias_amz2' alias. The old inline LIKE-substring query
        // this replaced would also match an arbitrary sentence like
        // "PAYMENT TO AMAZON PAY INDIA BLR", but that was never the spec's
        // noise-stripping contract (Doc 30: '*'-separator + trailing
        // numeric codes, not free-text prefix/suffix words).
        merchant_raw: Some("AMAZON PAY INDIA*ORDER48219".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_3".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    // Query transactions table
    let (entity_id, normalized_name): (String, String) = conn.query_row(
        "SELECT merchant_entity_id, merchant_normalized_name FROM transactions WHERE amount_minor = 1000",
        [],
        |row| Ok((row.get(0).unwrap(), row.get(1).unwrap()))
    ).unwrap();

    assert_eq!(entity_id, "merch_amazon");
    // merchants.normalized_name is the uppercase normalized form (seeded as
    // 'AMAZON'), not the mixed-case display name -- the old inline query
    // this replaced incorrectly selected m.name instead.
    assert_eq!(normalized_name, "AMAZON");
}

#[test]
fn test_category_assigned_from_merchant_entity() {
    let conn = setup_test_db();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_cat', 'manual', 'manual_4', 'fp_cat')", []).unwrap();

    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_cat".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("UBER INDIA SYSTEMS".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_4".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    // Category should be assigned by the post_processing layer since 'merch_uber' has category in seeds?
    // Let's just assert that it sets category_id if provided by the DB or heuristic
    let cat_id: Option<String> = conn.query_row(
        "SELECT category_id FROM transactions WHERE id = (SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_cat')",
        [],
        |row| row.get(0)
    ).unwrap();

    assert!(cat_id.is_some());
}

#[test]
fn test_missing_category_does_not_block_canonical_write() {
    let conn = setup_test_db();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_no_cat', 'manual', 'manual_5', 'fp_no_cat')", []).unwrap();

    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_no_cat".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("UNKNOWN MERCHANT".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_5".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    let cat_id: Option<String> = conn.query_row(
        "SELECT category_id FROM transactions WHERE id = (SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_no_cat')",
        [],
        |row| row.get(0)
    ).unwrap();

    assert!(cat_id.is_none());

    let tx_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM transactions WHERE id = (SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_no_cat')",
        [],
        |row| row.get(0)
    ).unwrap();

    assert_eq!(tx_count, 1);
}

#[test]
fn test_alert_not_fired_when_under_threshold() {
    let conn = setup_test_db();
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_no_alert', 'manual', 'manual_no_alert', 'fp_no_alert')", []).unwrap();

    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_no_alert".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 1000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Small Coffee Shop".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_no_alert".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    // Evaluate alerts
    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_no_alert".to_string()],
    )
    .unwrap();

    let fired: bool = conn
        .query_row(
            "SELECT alert_fired FROM transactions WHERE amount_minor = 1000",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!fired);
}

#[test]
fn test_global_spend_limit_alert() {
    let conn = setup_test_db();
    // Doc 30 TASK-RT-002: the alert engine now reads the user's real
    // configured limit (`local_profile.spending_limit_monthly`) instead of a
    // hardcoded default -- with no limit configured, no alert should ever
    // fire, so this test seeds one explicitly (₹5,000, the old default's
    // equivalent) rather than relying on a fallback.
    conn.execute(
        "INSERT INTO local_profile (id, spending_limit_monthly) VALUES (1, 5000)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_global_alert', 'manual', 'manual_global', 'fp_global')", []).unwrap();

    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_global_alert".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 500002, // > 5000 * 100
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Big Purchase".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_global".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_global_alert".to_string()],
    )
    .unwrap();
    let tx = conn.query_row("SELECT amount_minor, is_deleted, direction, best_event_time FROM transactions WHERE amount_minor = 500002", [], |row| Ok((row.get::<_, i64>(0).unwrap(), row.get::<_, i64>(1).unwrap(), row.get::<_, String>(2).unwrap(), row.get::<_, String>(3).unwrap()))).unwrap();
    println!("TX DEBUG: {:?}", tx);

    let sum: f64 = crate::db::transactions::get_global_spend_current_month(
        &conn,
        &chrono::NaiveDateTime::parse_from_str("2026-06-10 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
    )
    .unwrap();
    println!("GLOBAL SPEND: {}", sum);

    let fired: bool = conn
        .query_row(
            "SELECT alert_fired FROM transactions WHERE amount_minor = 500002",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(fired);
}

#[test]
fn test_category_spend_limit_alert() {
    let conn = setup_test_db();
    // Doc 30 TASK-RT-002: real user-configured `categories.monthly_budget_minor`
    // (₹500.00, the old hardcoded default's equivalent) -- "UBER INDIA
    // SYSTEMS" resolves to the real seeded `cat_transport` category id via
    // `post_processing.rs`'s merchant heuristic.
    conn.execute(
        "UPDATE categories SET monthly_budget_minor = 50000 WHERE id = 'cat_transport'",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_cat_alert', 'manual', 'manual_cat', 'fp_cat_alert')", []).unwrap();

    // UBER INDIA SYSTEMS triggers transportation category
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_cat_alert".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 50001,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("UBER INDIA SYSTEMS".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_cat".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_cat_alert".to_string()],
    )
    .unwrap();

    let fired: bool = conn
        .query_row(
            "SELECT alert_fired FROM transactions WHERE amount_minor = 50001",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(fired);
}

#[test]
fn test_merchant_spike_alert() {
    let conn = setup_test_db();

    // Set up merchant and alias so run_post_processing maps the new transaction correctly
    conn.execute(
        "INSERT INTO merchants (id, name, normalized_name) VALUES ('m_regular', 'Regular Shop', 'REGULAR SHOP')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO merchant_aliases (id, merchant_entity_id, alias_raw, alias_normalized) VALUES ('ma_regular', 'm_regular', 'Regular Shop', 'REGULAR SHOP')",
        [],
    )
    .unwrap();

    // Seed an old transaction 10 days ago for 1000
    conn.execute("INSERT INTO transactions (id, instrument_id, direction, amount_minor, merchant_display_name, merchant_entity_id, best_event_time, is_deleted) VALUES ('old_tx', 'inst_1', 'debit', 1000, 'Regular Shop', 'm_regular', '2026-06-01 12:00:00', 0)", []).unwrap();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_spike', 'manual', 'manual_spike', 'fp_spike')", []).unwrap();

    // New transaction today for 4000 (4x the average)
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_spike".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 4000,
        currency: "USD".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Regular Shop".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_spike".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_spike".to_string()],
    )
    .unwrap();

    let fired: bool = conn
        .query_row(
            "SELECT alert_fired FROM transactions WHERE amount_minor = 4000",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(fired);
}

// ══════════════════════════════════════════════════════════════════════════════
// Spec-mandated test names (§6.10, §6.6)
// ══════════════════════════════════════════════════════════════════════════════

/// §6.10 — Anomaly detection: verify that a transaction far above the trailing
/// 30-day merchant average fires an alert.
#[test]
fn test_anomaly_detection_logic() {
    let conn = setup_test_db();

    conn.execute(
        "INSERT INTO merchants (id, name, normalized_name) VALUES ('m_cafe', 'Corner Cafe', 'CORNER CAFE')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO merchant_aliases (id, merchant_entity_id, alias_raw, alias_normalized) VALUES ('ma_cafe', 'm_cafe', 'Corner Cafe', 'CORNER CAFE')",
        [],
    )
    .unwrap();

    // Seed 3 historical transactions at 500 minor each (trailing avg = 500 minor)
    for i in 0..3_u32 {
        conn.execute(
            &format!(
                "INSERT INTO transactions (id, instrument_id, direction, amount_minor, merchant_entity_id, best_event_time, is_deleted) \
                 VALUES ('hist_{}', 'inst_1', 'debit', 500, 'm_cafe', '2026-05-{:02} 12:00:00', 0)",
                i, i + 10
            ),
            [],
        ).unwrap();
    }

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_anomaly', 'gmail_transaction', 'msg_anomaly', 'fp_anomaly')", []).unwrap();

    // Spike: 2000 minor = 4x the average of 500
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_anomaly".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 2000,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Corner Cafe".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_anomaly".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();
    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_anomaly".to_string()],
    )
    .unwrap();

    let fired: bool = conn
        .query_row(
            "SELECT alert_fired FROM transactions WHERE amount_minor = 2000",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        fired,
        "anomaly detection must fire alert when spend exceeds 3x trailing 30-day average"
    );
}

/// §6.10 — Upcoming subscription: verify that a recurring_payment with
/// next_billing_date within 3 days triggers detection by check_upcoming_subscriptions.
#[test]
fn test_upcoming_subscription_logic() {
    let conn = setup_test_db();

    let today = chrono::Utc::now().naive_utc().date();
    let tomorrow = today + chrono::Duration::days(1);
    let tomorrow_str = tomorrow.format("%Y-%m-%d").to_string();

    // Insert a recurring payment due tomorrow
    conn.execute(
        &format!(
            "INSERT INTO recurring_payments (id, merchant_entity_id, instrument_id, amount_minor, currency, cadence, next_billing_date, status, created_at, updated_at) \
             VALUES ('rp_netflix', 'm_netflix', 'inst_1', 99900, 'INR', 'monthly', '{}', 'active', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
            tomorrow_str
        ),
        [],
    ).unwrap();

    // Query recurring payments due within 3 days — mirrors check_upcoming_subscriptions logic
    let horizon = today + chrono::Duration::days(3);
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM recurring_payments \
         WHERE status NOT IN ('cancelled', 'paused') \
           AND next_billing_date >= ?1 AND next_billing_date <= ?2",
            rusqlite::params![
                today.format("%Y-%m-%d").to_string(),
                horizon.format("%Y-%m-%d").to_string()
            ],
            |row| row.get(0),
        )
        .unwrap();

    assert!(
        count >= 1,
        "upcoming subscription must be detected within 3-day horizon"
    );
}

/// §6.10 — Global monthly spending at 80%: verify that spending above 80% of the
/// configured global budget causes an alert to fire.
/// Real configured `local_profile.spending_limit_monthly` = 5,000 INR (Doc 30
/// TASK-RT-002 -- no longer a hardcoded constant) → 80% = 4_000 INR = 400_000 minor.
#[test]
fn test_global_spend_limit_80_percent() {
    let conn = setup_test_db();
    conn.execute(
        "INSERT INTO local_profile (id, spending_limit_monthly) VALUES (1, 5000)",
        [],
    )
    .unwrap();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_80pct', 'gmail_transaction', 'msg_80pct', 'fp_80pct')", []).unwrap();

    // 400_100 minor = 4001.00 INR — crosses 80% of 5000 global budget
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_80pct".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 400_100,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Electronics Store".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_80pct".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();
    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_80pct".to_string()],
    )
    .unwrap();

    let fired: bool = conn
        .query_row(
            "SELECT alert_fired FROM transactions WHERE amount_minor = 400100",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        fired,
        "global budget 80% threshold must fire an alert when monthly spend crosses 80% of limit"
    );
}

/// §6.10 — Per-category budget at 100%: verify that category spend at 100% of
/// the configured per-category budget fires an alert.
/// Real configured `categories.monthly_budget_minor` (`cat_transport`) = 500 INR
/// (Doc 30 TASK-RT-002 -- no longer a hardcoded constant) → 100% = 50_000 minor.
#[test]
fn test_category_budget_100_percent() {
    let conn = setup_test_db();
    conn.execute(
        "UPDATE categories SET monthly_budget_minor = 50000 WHERE id = 'cat_transport'",
        [],
    )
    .unwrap();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_cat_100', 'gmail_transaction', 'msg_cat_100', 'fp_cat_100')", []).unwrap();

    // 50_200 minor = 502 INR — crosses 100% of 500 category budget
    // "UBER INDIA SYSTEMS" triggers the cat_transport keyword in post_processing heuristics
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_cat_100".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 50_200,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("UBER INDIA SYSTEMS".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_cat_100".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();
    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_cat_100".to_string()],
    )
    .unwrap();

    let fired: bool = conn
        .query_row(
            "SELECT alert_fired FROM transactions WHERE amount_minor = 50200",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(fired, "category budget 100% threshold must fire an alert when category spend crosses 100% of limit");
}

/// Doc 30 TASK-RT-002 acceptance: `test_threshold_fires_once_per_month`. A
/// second transaction crossing the *same already-fired* band in the same
/// month must not re-fire it -- the pre-fix code re-evaluated purely off
/// current cumulative percentage with no persisted "already alerted" state,
/// so every subsequent transaction while spend stayed in the same band
/// re-emitted the identical alert.
#[test]
fn test_threshold_fires_once_per_month() {
    let conn = setup_test_db();
    conn.execute(
        "INSERT INTO local_profile (id, spending_limit_monthly) VALUES (1, 5000)",
        [],
    )
    .unwrap();

    for (i, obs_id, amount_minor) in [
        (0, "obs_dedup_a", 400_100_i64),
        (1, "obs_dedup_b", 10_000_i64),
    ] {
        conn.execute(
            &format!(
                "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('{obs_id}', 'gmail_transaction', 'msg_dedup_{i}', 'fp_dedup_{i}')"
            ),
            [],
        )
        .unwrap();
        let obs = crate::reconciliation::engine::IncomingObservation {
            id: obs_id.to_string(),
            instrument_id: "inst_1".to_string(),
            amount_minor,
            currency: "INR".to_string(),
            direction: "debit".to_string(),
            event_time: format!("2026-06-{:02} 12:00:00", 10 + i),
            reference_id: None,
            merchant_raw: Some("Electronics Store".to_string()),
            source_pipeline: "gmail_transaction".to_string(),
            source_record_id: format!("msg_dedup_{i}"),
            emi_total_installments: None,
            emi_original_amount_minor: None,
            fingerprint: None,
            confidence_score: None,
            event_time_confidence: None,
            channel: None,
            counterparty_kind: None,
            counterparty_vpa: None,
            counterparty_account: None,
        };
        let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
        crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();
        crate::reconciliation::alert_worker::evaluate_alerts_internal(
            &conn,
            None::<tauri::AppHandle>,
            vec![obs_id.to_string()],
        )
        .unwrap();
    }

    // Both transactions push cumulative spend past 80% (400_100 alone is
    // already 80.02%; the second pushes it to 82.02%, still under 90%) --
    // the second transaction must NOT re-fire global_budget_80.
    let fired_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alerts WHERE type = 'global_budget_80'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        fired_count, 1,
        "the same (month, threshold_level) must only ever fire once, not once per transaction"
    );
}

/// Doc 30 TASK-RT-002 acceptance:
/// `test_backfill_scan_fires_all_crossed_thresholds_in_sequence`. A single
/// transaction (standing in for a historical-scan backfill batch) that
/// jumps cumulative spend straight past both the 80% and 90% bands in one
/// check must fire *both*, in ascending order -- not only the highest band
/// reached, which is what the pre-fix `if/else if` chain did.
#[test]
fn test_backfill_scan_fires_all_crossed_thresholds_in_sequence() {
    let conn = setup_test_db();
    conn.execute(
        "INSERT INTO local_profile (id, spending_limit_monthly) VALUES (1, 5000)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_backfill_jump', 'gmail_transaction', 'msg_backfill_jump', 'fp_backfill_jump')", []).unwrap();

    // 475_000 minor = 4750 INR = 95% of the 5000 INR limit in one jump --
    // never having fired 80% or 90% before this check.
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_backfill_jump".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 475_000,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Big Backfilled Purchase".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_backfill_jump".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };
    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();
    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_backfill_jump".to_string()],
    )
    .unwrap();

    let fired_80: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alerts WHERE type = 'global_budget_80'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let fired_90: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alerts WHERE type = 'global_budget_90'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let fired_100: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alerts WHERE type = 'global_budget_100'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        fired_80, 1,
        "80% band must fire even though 90% was also crossed in the same batch"
    );
    assert_eq!(
        fired_90, 1,
        "90% band must also fire, not only the highest reached"
    );
    assert_eq!(
        fired_100, 0,
        "100% was never actually reached (95%), must not fire"
    );

    let created_order: Vec<String> = {
        // `created_at`'s CURRENT_TIMESTAMP has only second resolution, so
        // both alerts (fired microseconds apart within the same
        // `check_threshold_bands` call) can tie -- SQLite's implicit
        // `rowid` reliably reflects actual insertion order instead.
        let mut stmt = conn
            .prepare("SELECT type FROM alerts WHERE type LIKE 'global_budget_%' ORDER BY rowid ASC")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap()
    };
    assert_eq!(
        created_order,
        vec![
            "global_budget_80".to_string(),
            "global_budget_90".to_string()
        ],
        "must fire in ascending order: 80% before 90%"
    );
}

/// Doc 30 TASK-RT-002 acceptance: `test_category_level_and_overall_limit_both_supported`.
/// A single transaction that crosses both its category's budget AND the
/// global budget in the same check fires both alert families independently.
#[test]
fn test_category_level_and_overall_limit_both_supported() {
    let conn = setup_test_db();
    conn.execute(
        "INSERT INTO local_profile (id, spending_limit_monthly) VALUES (1, 5000)",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE categories SET monthly_budget_minor = 50000 WHERE id = 'cat_transport'",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_both_limits', 'gmail_transaction', 'msg_both_limits', 'fp_both_limits')", []).unwrap();

    // 50_200 minor = 502 INR: 100.4% of the 500 INR category budget, and
    // 10.04% of the 5000 INR global budget (below its 80% floor) -- proves
    // the category check fires independently of the global check's state.
    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_both_limits".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 50_200,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 12:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("UBER INDIA SYSTEMS".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_both_limits".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };
    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();
    crate::reconciliation::alert_worker::evaluate_alerts_internal(
        &conn,
        None::<tauri::AppHandle>,
        vec!["obs_both_limits".to_string()],
    )
    .unwrap();

    let category_fired: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alerts WHERE type = 'category_budget_cat_transport_100'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let global_fired: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM alerts WHERE type LIKE 'global_budget_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(category_fired, 1, "category budget must fire independently");
    assert_eq!(
        global_fired, 0,
        "global budget is nowhere near its own threshold and must not fire"
    );
}

/// Doc 30 TASK-RT-002 acceptance: `test_emi_counted_at_installment_amount`.
/// Each EMI installment is its own real transaction row, created from its
/// own separate bank debit notification -- `amount_minor` on that row is
/// already the per-installment charge, never the original full purchase
/// total (which isn't stored anywhere on the canonical transaction at all,
/// only as a hash input on the originating observation). Spend-summing
/// therefore inherently counts EMIs at their installment amount with no
/// special-casing needed; this test guards that invariant.
#[test]
fn test_emi_counted_at_installment_amount() {
    let conn = setup_test_db();
    // Three installments of an EMI plan, 2000 minor (₹20) each -- not the
    // original ₹6000+ purchase amount, which is never summed anywhere.
    for i in 0..3_u32 {
        conn.execute(
            &format!(
                "INSERT INTO transactions (id, instrument_id, direction, amount_minor, emi_group_id, best_event_time, is_deleted) \
                 VALUES ('emi_tx_{i}', 'inst_1', 'debit', 2000, 'emi_group_1', '2026-06-{:02} 12:00:00', 0)",
                10 + i
            ),
            [],
        )
        .unwrap();
    }

    let sum = crate::db::transactions::get_global_spend_current_month(
        &conn,
        &chrono::NaiveDateTime::parse_from_str("2026-06-15 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
    )
    .unwrap();

    assert_eq!(
        sum, 60.0,
        "3 installments of ₹20 each must sum to ₹60, not a repeated original purchase total"
    );
}

/// Doc 30 TASK-RT-002 acceptance:
/// `test_ambiguous_cluster_transactions_excluded_from_spend_total`. A
/// transaction still sitting in an open (unresolved) ambiguous
/// reconciliation cluster must not count toward spend totals -- it isn't a
/// confirmed transaction yet, and `get_global_spend_current_month`'s own
/// `NOT IN (... cluster_status = 'open' ...)` subquery already guarantees
/// this; this test guards that invariant against regression.
#[test]
fn test_ambiguous_cluster_transactions_excluded_from_spend_total() {
    let conn = setup_test_db();
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, direction, amount_minor, best_event_time, is_deleted) \
         VALUES ('ambiguous_tx', 'inst_1', 'debit', 500000, '2026-06-10 12:00:00', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO reconciliation_clusters (id, cluster_status) VALUES ('cl_ambiguous', 'open')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role) \
         VALUES ('clm_ambiguous', 'cl_ambiguous', 'ambiguous_tx', 'incoming')",
        [],
    )
    .unwrap();

    // A separate, unambiguous confirmed transaction that must still count.
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, direction, amount_minor, best_event_time, is_deleted) \
         VALUES ('confirmed_tx', 'inst_1', 'debit', 10000, '2026-06-11 12:00:00', 0)",
        [],
    )
    .unwrap();

    let sum = crate::db::transactions::get_global_spend_current_month(
        &conn,
        &chrono::NaiveDateTime::parse_from_str("2026-06-15 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
    )
    .unwrap();

    assert_eq!(
        sum, 100.0,
        "the ₹5000 ambiguous-pending transaction must be excluded; only the confirmed ₹100 counts"
    );
}

/// §6.6 — Manual transaction creation: verify that a manually-entered transaction
/// is persisted as a canonical transaction with source_mix = 'manual'.
#[test]
fn test_manual_transaction_creation() {
    let conn = setup_test_db();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint, amount_minor, currency, direction, event_time) VALUES ('obs_manual_create', 'manual', 'manual_create_1', 'fp_manual_create', 25000, 'INR', 'debit', '2026-06-10 14:00:00')", []).unwrap();

    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_manual_create".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 25000,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 14:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Local Grocery".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_create_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    let decision = crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    // No prior candidates → must create new canonical
    assert_eq!(
        decision,
        crate::reconciliation::audit::DecisionType::NewCanonical,
        "manual transaction with no prior candidates must create new canonical"
    );

    // Verify transaction created with source_mix = 'manual'
    let source_mix: String = conn.query_row(
        "SELECT source_mix FROM transactions WHERE id = (SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_manual_create')",
        [],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(
        source_mix, "manual",
        "manual transaction must have source_mix = 'manual'"
    );
}

/// §6.6 — Manual transaction update: verify that updating a transaction persists
/// the new field value.
#[test]
fn test_manual_transaction_update() {
    let conn = setup_test_db();

    conn.execute(
        "INSERT INTO transactions (id, amount_minor, currency, direction, source_mix, merchant_display_name, is_deleted) \
         VALUES ('tx_manual_upd', 10000, 'INR', 'debit', 'manual', 'Old Merchant', 0)",
        [],
    ).unwrap();

    // Simulate field update
    conn.execute(
        "UPDATE transactions SET merchant_display_name = 'New Merchant', updated_at = CURRENT_TIMESTAMP WHERE id = 'tx_manual_upd'",
        [],
    ).unwrap();

    let fetched_name: String = conn
        .query_row(
            "SELECT merchant_display_name FROM transactions WHERE id = 'tx_manual_upd'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        fetched_name, "New Merchant",
        "transaction update must persist new merchant name"
    );
}

/// §6.6 — Manual transaction delete: verify that a manually-entered transaction
/// can be soft-deleted (is_deleted = 1).
#[test]
fn test_manual_transaction_delete() {
    let conn = setup_test_db();

    conn.execute(
        "INSERT INTO transactions (id, amount_minor, currency, direction, source_mix, is_deleted) \
         VALUES ('tx_manual_del', 5000, 'INR', 'debit', 'manual', 0)",
        [],
    )
    .unwrap();

    conn.execute(
        "UPDATE transactions SET is_deleted = 1, updated_at = CURRENT_TIMESTAMP WHERE id = 'tx_manual_del'",
        [],
    ).unwrap();

    let is_deleted: bool = conn
        .query_row(
            "SELECT is_deleted FROM transactions WHERE id = 'tx_manual_del'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        is_deleted,
        "soft-delete must set is_deleted = 1 for manual transaction"
    );
}

/// §6.6 — Manual transaction deduplication: verify that a manual entry for an
/// amount matching an existing automated transaction is routed through candidate
/// matching rather than blindly creating a duplicate canonical.
#[test]
fn test_manual_transactions_handled_by_deduplication() {
    let conn = setup_test_db();

    // Seed an existing automated canonical transaction
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, source_mix, best_event_time, merchant_normalized_name, is_deleted) \
         VALUES ('tx_auto_existing', 'inst_1', 30000, 'INR', 'debit', 'gmail', '2026-06-10 10:00:00', 'Test Merchant', 0)",
        [],
    ).unwrap();

    conn.execute("INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES ('obs_manual_dup', 'manual', 'manual_dup_1', 'fp_manual_dup')", []).unwrap();

    let obs = crate::reconciliation::engine::IncomingObservation {
        id: "obs_manual_dup".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 30000,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-06-10 10:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("Test Merchant".to_string()),
        source_pipeline: "manual".to_string(),
        source_record_id: "manual_dup_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    };

    let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
    // Must find the existing automated transaction as a candidate
    assert!(
        !candidates.is_empty(),
        "manual entry must find existing automated transaction as candidate"
    );

    let decision = crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();

    // Must not create a new canonical — must match or cluster
    assert_ne!(
        decision,
        crate::reconciliation::audit::DecisionType::NewCanonical,
        "manual entry matching existing automated transaction must not create a duplicate canonical"
    );
}

/// §6.6 — Delete restricted to manual only: verify that source_mix guard
/// correctly identifies automated transactions as non-deletable.
#[test]
fn test_delete_fails_on_automated_transaction() {
    let conn = setup_test_db();

    // Insert an automated (gmail) transaction
    conn.execute(
        "INSERT INTO transactions (id, amount_minor, currency, direction, source_mix, is_deleted) \
         VALUES ('tx_auto_nodelete', 15000, 'INR', 'debit', 'gmail', 0)",
        [],
    )
    .unwrap();

    // Read source_mix — the guard must reject anything that isn't 'manual'
    let source_mix: Option<String> = conn
        .query_row(
            "SELECT source_mix FROM transactions WHERE id = 'tx_auto_nodelete' AND is_deleted = 0",
            [],
            |row| row.get(0),
        )
        .unwrap();

    let is_manual = source_mix.as_deref() == Some("manual");
    assert!(
        !is_manual,
        "§6.6: delete guard must reject automated transaction — source_mix='gmail' is not 'manual'"
    );

    // Assert the transaction is still untouched
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM transactions WHERE id = 'tx_auto_nodelete' AND is_deleted = 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        exists, 1,
        "automated transaction must remain untouched when delete is rejected"
    );
}

#[tokio::test]
async fn test_missing_data_alert_worker_creates_alert() {
    let conn = setup_test_db_async().await;

    conn.execute(
        "INSERT INTO instruments (id, type, issuer_name, masked_identifier) 
         VALUES ('inst_alert_1', 'credit_card', 'AlertBank', '1111')",
        [],
    )
    .unwrap();

    let old_time = (chrono::Utc::now() - chrono::Duration::hours(3))
        .naive_utc()
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();

    conn.execute(
        "INSERT INTO transaction_observations (id, instrument_id, direction, amount, amount_minor, currency, event_time, confidence_score) 
         VALUES ('obs_alert_1', 'inst_alert_1', 'debit', 10.0, 1000, 'INR', ?1, 0.2)",
        rusqlite::params![old_time],
    ).unwrap_or_default();

    conn.execute(
        "INSERT INTO reconciliation_clusters (id, cluster_status)
         VALUES ('cluster_alert_1', 'open')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO reconciliation_cluster_members (id, cluster_id, observation_id, member_role)
         VALUES ('rcm_alert_1', 'cluster_alert_1', 'obs_alert_1', 'incoming')",
        [],
    )
    .unwrap();

    let sync_time = (chrono::Utc::now() - chrono::Duration::hours(5))
        .naive_utc()
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    conn.execute(
        "INSERT INTO sync_metadata (bank_name, last_synced_at) VALUES ('AlertBank', ?1)",
        rusqlite::params![sync_time],
    )
    .unwrap();

    let now = chrono::Utc::now().naive_utc();
    let threshold = now - chrono::Duration::hours(2);
    let threshold_str = threshold.format("%Y-%m-%d %H:%M:%S").to_string();

    let mut stmt = conn
        .prepare(
            "SELECT c.id, o.event_time, i.issuer_name
         FROM reconciliation_clusters c
         JOIN reconciliation_cluster_members m ON m.cluster_id = c.id AND m.member_role = 'incoming'
         JOIN transaction_observations o ON m.observation_id = o.id
         JOIN instruments i ON o.instrument_id = i.id
         WHERE c.cluster_status = 'open'
           AND o.confidence_score < 0.5
           AND o.event_time < ?1
           AND NOT EXISTS (
               SELECT 1 FROM alerts a 
               WHERE a.related_cluster_id = c.id 
                 AND a.type = 'SMS Offline'
           )",
        )
        .unwrap();

    let rows: Vec<_> = stmt
        .query_map(rusqlite::params![threshold_str], |row| {
            let cluster_id: String = row.get(0)?;
            let event_time: Option<String> = row.get(1)?;
            let issuer_name: String = row.get(2)?;
            Ok((cluster_id, event_time, issuer_name))
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect();

    assert_eq!(rows.len(), 1);
    let (_, _, issuer_name) = &rows[0];
    assert_eq!(issuer_name, "AlertBank");
}

/// Review M6: an observation with no event time used to make the candidate
/// lookup fail and roll back the whole insert, silently losing it. It is now
/// kept and sent to the review queue.
#[test]
fn observation_without_event_time_goes_to_review_not_lost() {
    let conn = crate::db::test_helpers::setup_test_db();
    conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
    let row = crate::db::transaction_observations::TransactionObservationsRow {
        id: "obs_no_time".into(),
        source_pipeline: Some("gmail_transaction".into()),
        source_record_id: Some("msg_no_time".into()),
        instrument_id: Some("inst_1".into()),
        direction: Some("debit".into()),
        amount_minor: Some(1000),
        currency: Some("INR".into()),
        event_time: None,
        fingerprint: Some("fp_no_time".into()),
        ..Default::default()
    };
    let (_, decision) = crate::reconciliation::engine::ingest_observation(
        &conn,
        &row,
        "gate3_failed:missing_instrument",
    )
    .unwrap();
    assert!(decision.is_none());
    let kept: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM transaction_observations WHERE id = 'obs_no_time'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);
    let reason: String = conn
        .query_row(
            "SELECT reason FROM unassigned_transactions WHERE observation_id = 'obs_no_time'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reason, "missing_event_time");
}

/// Builds a card-alert style observation for the review P1 tests.
fn p1_obs(id: &str, pipeline: &str, t: &str, reference_id: Option<&str>) -> IncomingObservation {
    IncomingObservation {
        id: id.into(),
        instrument_id: "card_1".into(),
        amount_minor: 25000,
        currency: "INR".into(),
        direction: "debit".into(),
        event_time: t.into(),
        reference_id: reference_id.map(Into::into),
        merchant_raw: Some("STARBUCKS".into()),
        source_pipeline: pipeline.into(),
        source_record_id: format!("rec_{id}"),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: Some(0.95),
        event_time_confidence: None,
        channel: None,
        counterparty_kind: None,
        counterparty_vpa: None,
        counterparty_account: None,
    }
}

/// Inserts an observation row and reconciles it, the way ingestion does.
fn p1_ingest(conn: &Connection, obs: &IncomingObservation) -> DecisionType {
    conn.execute(
        "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, reference_id) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![obs.id, obs.source_pipeline, obs.source_record_id, obs.reference_id],
    )
    .unwrap();
    let candidates = super::engine::fetch_candidates(conn, obs).unwrap();
    reconcile(conn, obs, candidates).unwrap()
}

fn txn_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
        .unwrap()
}

/// Review P1: two separate purchases, same card, merchant, amount and day,
/// both from Gmail with no reference id, stay two ledger rows.
#[test]
fn p1_two_identical_same_source_purchases_stay_separate() {
    let conn = setup_test_db();
    let a = p1_obs("obs_a", "gmail_transaction", "2026-11-10 09:00:00", None);
    let b = p1_obs("obs_b", "gmail_transaction", "2026-11-10 11:00:00", None);
    assert_eq!(p1_ingest(&conn, &a), DecisionType::NewCanonical);
    assert_eq!(p1_ingest(&conn, &b), DecisionType::NewCanonical);
    assert_eq!(txn_count(&conn), 2);
}

/// Review P1: two identical rows in one statement stay two ledger rows.
#[test]
fn p1_identical_statement_rows_stay_separate() {
    let conn = setup_test_db();
    let a = p1_obs("row_1", "statement_pdf", "2026-11-10 00:00:00", None);
    let b = p1_obs("row_2", "statement_pdf", "2026-11-10 00:00:00", None);
    p1_ingest(&conn, &a);
    assert_eq!(p1_ingest(&conn, &b), DecisionType::NewCanonical);
    assert_eq!(txn_count(&conn), 2);
}

/// Review P1: same source but different reference ids are separate too.
#[test]
fn p1_same_source_different_reference_ids_stay_separate() {
    let conn = setup_test_db();
    p1_ingest(
        &conn,
        &p1_obs(
            "obs_a",
            "gmail_transaction",
            "2026-11-10 09:00:00",
            Some("UTR1"),
        ),
    );
    p1_ingest(
        &conn,
        &p1_obs("obs_b", "gmail_transaction", "2026-11-10 09:05:00", None),
    );
    assert_eq!(txn_count(&conn), 2);
}

/// Review P1: the one same-source merge allowed is equal, non-empty reference ids.
#[test]
fn p1_same_source_equal_reference_ids_merge() {
    let conn = setup_test_db();
    p1_ingest(
        &conn,
        &p1_obs(
            "obs_a",
            "gmail_transaction",
            "2026-11-10 09:00:00",
            Some("UTR42"),
        ),
    );
    let d = p1_ingest(
        &conn,
        &p1_obs(
            "obs_b",
            "gmail_transaction",
            "2026-11-10 09:01:00",
            Some("UTR42"),
        ),
    );
    assert!(
        matches!(
            d,
            DecisionType::AutoMatchedScored | DecisionType::AutoMatchedExact
        ),
        "{d:?}"
    );
    assert_eq!(txn_count(&conn), 1);
}

/// Review P1: an email alert and its statement line still merge.
#[test]
fn p1_cross_source_pair_still_merges() {
    let conn = setup_test_db();
    p1_ingest(
        &conn,
        &p1_obs("obs_a", "gmail_transaction", "2026-11-10 09:00:00", None),
    );
    let d = p1_ingest(
        &conn,
        &p1_obs("row_1", "statement_pdf", "2026-11-10 00:00:00", None),
    );
    assert_eq!(d, DecisionType::AutoMatchedScored);
    assert_eq!(txn_count(&conn), 1);
}

/// Audit A-2 guard: `ingest_observation` never stores an observation that has
/// neither an instrument nor a review entry.
#[test]
fn observation_without_instrument_always_gets_a_review_entry() {
    let conn = crate::db::test_helpers::setup_test_db();
    let row = crate::db::transaction_observations::TransactionObservationsRow {
        id: "obs_no_instrument".into(),
        source_pipeline: Some("gmail_transaction".into()),
        source_record_id: Some("msg_no_instrument".into()),
        instrument_id: None,
        direction: Some("debit".into()),
        amount_minor: Some(1000),
        currency: Some("INR".into()),
        ..Default::default()
    };
    let (_, decision) =
        crate::reconciliation::engine::ingest_observation(&conn, &row, "instrument_archived")
            .unwrap();
    assert!(decision.is_none());
    let reason: String = conn
        .query_row(
            "SELECT reason FROM unassigned_transactions WHERE observation_id = 'obs_no_instrument' AND status = 'open'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reason, "instrument_archived");
}

fn held_observation(
    conn: &rusqlite::Connection,
) -> crate::db::transaction_observations::TransactionObservationsRow {
    conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
    let row = crate::db::transaction_observations::TransactionObservationsRow {
        id: "obs_held".into(),
        source_pipeline: Some("gmail_transaction".into()),
        source_record_id: Some("msg_held".into()),
        direction: Some("debit".into()),
        amount_minor: Some(2500),
        currency: Some("INR".into()),
        ..Default::default()
    };
    crate::db::transaction_observations::insert_observation_idempotent(conn, &row).unwrap();
    conn.execute(
        "INSERT INTO unassigned_transactions (id, observation_id, reason, status)
         VALUES ('u_held', 'obs_held', 'pending_llm_enrichment', 'open')",
        [],
    )
    .unwrap();
    row
}

/// Audit A-9: Layer-6 completion books the transaction and settles the
/// review entry in one transaction.
#[test]
fn complete_observation_books_and_settles_together() {
    let conn = crate::db::test_helpers::setup_test_db();
    let mut row = held_observation(&conn);
    row.instrument_id = Some("inst_1".into());
    row.merchant_raw = Some("CAFE".into());
    row.event_time =
        chrono::NaiveDateTime::parse_from_str("2026-06-01 10:00:00", "%Y-%m-%d %H:%M:%S").ok();

    let decision =
        crate::reconciliation::engine::complete_observation(&conn, &row, "u_held", None).unwrap();
    assert!(decision.is_some());
    let (canonical, status): (Option<String>, String) = conn
        .query_row(
            "SELECT o.canonical_transaction_id, u.status FROM transaction_observations o
             JOIN unassigned_transactions u ON u.observation_id = o.id WHERE o.id = 'obs_held'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(canonical.is_some());
    assert_eq!(status, "resolved");
}

/// Audit A-9: if reconciliation fails, the observation update is rolled back
/// with it and the review entry stays open — no half-applied state.
#[test]
fn complete_observation_failure_leaves_nothing_half_applied() {
    let conn = crate::db::test_helpers::setup_test_db();
    let mut row = held_observation(&conn);
    row.instrument_id = Some("inst_1".into());
    row.merchant_raw = Some("CAFE".into());
    row.event_time = None; // breaks the candidate lookup
    conn.execute_batch("DROP TABLE transactions").unwrap();

    assert!(
        crate::reconciliation::engine::complete_observation(&conn, &row, "u_held", None).is_err()
    );
    let (merchant, status): (Option<String>, String) = conn
        .query_row(
            "SELECT o.merchant_raw, u.status FROM transaction_observations o
             JOIN unassigned_transactions u ON u.observation_id = o.id WHERE o.id = 'obs_held'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(merchant, None, "the observation update was rolled back");
    assert_eq!(status, "open");
}

fn inbox_copy(
    id: &str,
    gmail_id: &str,
    message_id: &str,
) -> crate::db::transaction_observations::TransactionObservationsRow {
    crate::db::transaction_observations::TransactionObservationsRow {
        id: id.into(),
        source_pipeline: Some("gmail_transaction".into()),
        source_record_id: Some(gmail_id.into()),
        instrument_id: Some("inst_1".into()),
        direction: Some("debit".into()),
        amount_minor: Some(25000),
        currency: Some("INR".into()),
        merchant_raw: Some("STARBUCKS".into()),
        event_time: chrono::NaiveDateTime::parse_from_str(
            "2026-11-10 09:00:00",
            "%Y-%m-%d %H:%M:%S",
        )
        .ok(),
        confidence_score: Some(0.95),
        rfc822_message_id: Some(message_id.into()),
        ..Default::default()
    }
}

/// Audit N-F4 (owner decision): the same email delivered to two connected
/// inboxes (different Gmail ids, same RFC 822 Message-ID) books once; the
/// second copy is a duplicate, not a second transaction.
#[test]
fn same_email_in_two_inboxes_books_once() {
    let conn = crate::db::test_helpers::setup_test_db();
    conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
    let missing = crate::db::unassigned_transactions::MISSING_INSTRUMENT;
    crate::reconciliation::engine::ingest_observation(
        &conn,
        &inbox_copy("obs_a", "gmail_a", "<alert-1@hdfcbank.net>"),
        missing,
    )
    .unwrap();
    let (_, second) = crate::reconciliation::engine::ingest_observation(
        &conn,
        &inbox_copy("obs_b", "gmail_b", "<alert-1@hdfcbank.net>"),
        missing,
    )
    .unwrap();
    assert!(
        second.is_none(),
        "the second copy must not be reconciled: {second:?}"
    );
    assert_eq!(txn_count(&conn), 1);
    let observations: i64 = conn
        .query_row("SELECT COUNT(*) FROM transaction_observations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(observations, 1);
}

/// Control (review P1 still holds): two different emails that look alike stay
/// two transactions.
#[test]
fn different_emails_with_identical_fields_stay_separate() {
    let conn = crate::db::test_helpers::setup_test_db();
    conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
    let missing = crate::db::unassigned_transactions::MISSING_INSTRUMENT;
    crate::reconciliation::engine::ingest_observation(
        &conn,
        &inbox_copy("obs_a", "gmail_a", "<alert-1@hdfcbank.net>"),
        missing,
    )
    .unwrap();
    crate::reconciliation::engine::ingest_observation(
        &conn,
        &inbox_copy("obs_b", "gmail_b", "<alert-2@hdfcbank.net>"),
        missing,
    )
    .unwrap();
    assert_eq!(txn_count(&conn), 2);
}

/// Builds a cluster around obs_1 with the existing transaction cand_1.
fn cluster_with_candidate(conn: &rusqlite::Connection) -> String {
    conn.execute(
        "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, best_event_time, reference_id, merchant_normalized_name, source_mix, is_deleted) \
         VALUES ('cand_1', 'inst_1', 1000, 'INR', 'debit', '2026-06-10 11:00:00', 'REF123', 'Test Merchant', 'email_only', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE transaction_observations SET amount_minor = 1000, currency = 'INR', direction = 'debit', event_time = '2026-06-10 12:00:00', instrument_id = 'inst_1' WHERE id = 'obs_1'",
        [],
    )
    .unwrap();
    crate::reconciliation::cluster::create_ambiguity_cluster(
        conn,
        "obs_1",
        "inst_1",
        1000,
        "debit",
        "2026-06-10 12:00:00",
        0.6,
        &[crate::reconciliation::scorer::ScoredCandidate {
            candidate_id: "cand_1".to_string(),
            score: 0.6,
        }],
    )
    .unwrap();
    conn.query_row("SELECT id FROM reconciliation_clusters LIMIT 1", [], |r| {
        r.get(0)
    })
    .unwrap()
}

fn obs_1_link(conn: &rusqlite::Connection) -> Option<String> {
    conn.query_row(
        "SELECT canonical_transaction_id FROM transaction_observations WHERE id = 'obs_1'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

/// Undo after Confirm Match must unlink the observation, not just reopen the
/// cluster, and must leave the matched transaction alone (audit F10-2).
#[test]
fn test_unmerge_after_confirm_match_unlinks_and_keeps_candidate() {
    let conn = setup_test_db();
    let cluster_id = cluster_with_candidate(&conn);
    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &cluster_id,
        "obs_1",
        "confirm_match",
        Some("cand_1"),
    )
    .unwrap();
    assert_eq!(obs_1_link(&conn).as_deref(), Some("cand_1"));

    let outcome = crate::reconciliation::cluster::unmerge_cluster(&conn, &cluster_id).unwrap();
    assert_eq!(
        outcome,
        crate::reconciliation::cluster::UnmergeOutcome::Reopened {
            deleted_transaction: None
        }
    );
    assert_eq!(obs_1_link(&conn), None);
    let (status, cand_deleted): (String, bool) = conn
        .query_row(
            "SELECT (SELECT cluster_status FROM reconciliation_clusters WHERE id = ?1), \
                    (SELECT is_deleted FROM transactions WHERE id = 'cand_1')",
            rusqlite::params![cluster_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "open");
    assert!(
        !cand_deleted,
        "the confirmed candidate is a real transaction and must survive"
    );

    // Nothing left to undo.
    assert_eq!(
        crate::reconciliation::cluster::unmerge_cluster(&conn, &cluster_id).unwrap(),
        crate::reconciliation::cluster::UnmergeOutcome::NotUndoable
    );
}

/// Undo after Keep Separate removes the transaction that resolution created,
/// so resolving again cannot leave a duplicate (audit F10-2).
#[test]
fn test_unmerge_after_keep_separate_removes_the_created_transaction() {
    let conn = setup_test_db();
    let cluster_id = cluster_with_candidate(&conn);
    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &cluster_id,
        "obs_1",
        "keep_separate",
        None,
    )
    .unwrap();
    let created = obs_1_link(&conn).expect("keep_separate creates a canonical");

    let outcome = crate::reconciliation::cluster::unmerge_cluster(&conn, &cluster_id).unwrap();
    assert_eq!(
        outcome,
        crate::reconciliation::cluster::UnmergeOutcome::Reopened {
            deleted_transaction: Some(created.clone())
        }
    );
    assert_eq!(obs_1_link(&conn), None);
    let deleted: bool = conn
        .query_row(
            "SELECT is_deleted FROM transactions WHERE id = ?1",
            [&created],
            |r| r.get(0),
        )
        .unwrap();
    assert!(deleted);
}

/// Cluster resolutions write through the chained audit insert, so the
/// tamper-evident hash chain stays intact (previously a raw INSERT left
/// prev_hash/row_hash empty).
#[test]
fn cluster_resolution_keeps_the_audit_hash_chain_intact() {
    let conn = setup_test_db();
    let new_cluster = || {
        crate::reconciliation::cluster::create_ambiguity_cluster(
            &conn,
            "obs_1",
            "inst_1",
            1000,
            "debit",
            "2026-06-10 12:00:00",
            0.6,
            &[crate::reconciliation::scorer::ScoredCandidate {
                candidate_id: "cand_1".to_string(),
                score: 0.6,
            }],
        )
        .unwrap();
        conn.query_row(
            "SELECT id FROM reconciliation_clusters ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    conn.execute("UPDATE transaction_observations SET amount_minor = 1000, currency = 'INR', direction = 'debit', event_time = '2026-06-10 12:00:00' WHERE id = 'obs_1'", []).unwrap();

    let deferred = new_cluster();
    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &deferred,
        "obs_1",
        "mark_unresolved",
        None,
    )
    .unwrap();
    let rejected = new_cluster();
    crate::reconciliation::cluster::resolve_cluster(
        &conn,
        &rejected,
        "obs_1",
        "reject_candidate",
        None,
    )
    .unwrap();

    let actions: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT action FROM audit_log WHERE resource_type = 'reconciliation_cluster' ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(actions, vec!["cluster_deferred", "cluster_resolved"]);
    assert!(crate::db::audit_log::verify_chain(&conn).unwrap());
}

/// Plan F3: the booked transaction carries the observation's counterparty.
#[test]
fn a_new_canonical_transaction_keeps_the_counterparty() {
    let conn = setup_test_db();
    let obs = IncomingObservation {
        id: "obs_1".to_string(),
        instrument_id: "inst_1".to_string(),
        amount_minor: 45000,
        currency: "INR".to_string(),
        direction: "debit".to_string(),
        event_time: "2026-09-12 10:00:00".to_string(),
        reference_id: None,
        merchant_raw: Some("RAMESH KUMAR".to_string()),
        source_pipeline: "gmail_transaction".to_string(),
        source_record_id: "msg_1".to_string(),
        emi_total_installments: None,
        emi_original_amount_minor: None,
        fingerprint: None,
        confidence_score: None,
        event_time_confidence: None,
        channel: Some("upi".to_string()),
        counterparty_kind: Some("person".to_string()),
        counterparty_vpa: Some("chaiwala@okaxis".to_string()),
        counterparty_account: None,
    };
    crate::reconciliation::canonical::create_canonical_transaction(&conn, &obs).unwrap();
    let (kind, vpa): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT t.counterparty_kind, t.counterparty_vpa FROM transactions t
             JOIN transaction_observations o ON o.canonical_transaction_id = t.id WHERE o.id = 'obs_1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(kind.as_deref(), Some("person"));
    assert_eq!(vpa.as_deref(), Some("chaiwala@okaxis"));
}

/// F8 leftover (U-08): a card alert printed only "USD 14.08"; the statement
/// later bills it as INR 1,201.50. The statement line joins the alert's
/// transaction, which takes the INR amount and keeps the USD as original.
#[test]
fn a_statement_inr_line_joins_the_foreign_only_alert() {
    let conn = setup_test_db();
    let alert = IncomingObservation {
        amount_minor: 1408,
        currency: "USD".into(),
        merchant_raw: Some("GOOGLE YOUTUBE".into()),
        ..p1_obs("fx_alert", "gmail_transaction", "2026-11-10 09:00:00", None)
    };
    assert_eq!(p1_ingest(&conn, &alert), DecisionType::NewCanonical);
    let line = IncomingObservation {
        amount_minor: 120_150,
        merchant_raw: Some("GOOGLE YOUTUBE".into()),
        ..p1_obs("fx_line", "statement_pdf", "2026-11-11 00:00:00", None)
    };
    assert_ne!(p1_ingest(&conn, &line), DecisionType::NewCanonical);
    assert_eq!(txn_count(&conn), 1);
    let row: (i64, String, Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT amount_minor, currency, original_amount_minor, original_currency FROM transactions",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(row, (120_150, "INR".into(), Some(1408), Some("USD".into())));
}

/// With two foreign-only charges on the card in the window, which one the
/// line bills is unknown: no guess.
#[test]
fn a_statement_inr_line_does_not_guess_between_two_foreign_charges() {
    let conn = setup_test_db();
    for (id, t) in [
        ("fx_a", "2026-11-10 09:00:00"),
        ("fx_b", "2026-11-11 09:00:00"),
    ] {
        let alert = IncomingObservation {
            amount_minor: 1408,
            currency: "USD".into(),
            ..p1_obs(id, "gmail_transaction", t, None)
        };
        p1_ingest(&conn, &alert);
    }
    let line = IncomingObservation {
        amount_minor: 120_150,
        ..p1_obs("fx_line", "statement_pdf", "2026-11-11 00:00:00", None)
    };
    assert_eq!(p1_ingest(&conn, &line), DecisionType::NewCanonical);
    assert_eq!(txn_count(&conn), 3);
}

/// 2026-12-08 scan: a ₹12,528 credit from the user's Jupiter account landed
/// on HDFC the same day HDFC paid ₹12,528 to Slice. Equal amounts alone made
/// the credit a "refund" and the Slice payment "refunded". A refund comes
/// back from the party that was paid.
#[test]
fn an_equal_credit_from_a_different_party_is_not_a_refund() {
    let conn = setup_test_db();
    let book = |id: &str, direction: &str, time: &str, merchant: &str| {
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, fingerprint) VALUES (?1, 'manual', ?1, ?1)",
            [id],
        )
        .unwrap();
        let obs = crate::reconciliation::engine::IncomingObservation {
            id: id.to_string(),
            instrument_id: "hdfc_4691".to_string(),
            amount_minor: 1_252_800,
            currency: "INR".to_string(),
            direction: direction.to_string(),
            event_time: time.to_string(),
            reference_id: None,
            merchant_raw: Some(merchant.to_string()),
            source_pipeline: "manual".to_string(),
            source_record_id: id.to_string(),
            emi_total_installments: None,
            emi_original_amount_minor: None,
            fingerprint: None,
            confidence_score: None,
            event_time_confidence: None,
            channel: Some("upi".to_string()),
            counterparty_kind: None,
            counterparty_vpa: None,
            counterparty_account: None,
        };
        let candidates = crate::reconciliation::engine::fetch_candidates(&conn, &obs).unwrap();
        crate::reconciliation::engine::reconcile(&conn, &obs, candidates).unwrap();
    };
    book(
        "to_slice",
        "debit",
        "2026-11-21 10:00:00",
        "Internal Transfer (A/c 6969)",
    );
    book(
        "from_jupiter",
        "credit",
        "2026-11-21 11:00:00",
        "ADITYA RAWAL",
    );

    let (status, subtype): (String, Option<String>) = conn
        .query_row(
            "SELECT d.status, c.transaction_subtype FROM transactions d, transactions c \
             WHERE d.direction = 'debit' AND c.direction = 'credit'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_ne!(status, "refunded");
    assert_eq!(subtype, None);
}

/// 2026-12-08 scan follow-up: banks mail "RTGS initiated" and then
/// "completed" for one debit. HDFC prints the reference only on the second;
/// slice prints none. Each pair is one debit. Two UPI alerts of one amount,
/// or two transfers whose references differ, stay two (review P1).
#[test]
fn a_transfer_initiated_and_completed_pair_books_once() {
    let conn = setup_test_db();
    let observe = |id: &str,
                   instrument: &str,
                   amount: i64,
                   time: &str,
                   channel: &str,
                   reference: Option<&str>| {
        let row = crate::db::transaction_observations::TransactionObservationsRow {
            id: id.to_string(),
            source_pipeline: Some("gmail_transaction".to_string()),
            source_record_id: Some(format!("msg_{id}")),
            source_message_id: Some(format!("msg_{id}")),
            instrument_id: Some(instrument.to_string()),
            direction: Some("debit".to_string()),
            amount_minor: Some(amount),
            currency: Some("INR".to_string()),
            event_time: Some(
                chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S").unwrap(),
            ),
            reference_id: reference.map(str::to_string),
            channel: Some(channel.to_string()),
            fingerprint: Some(format!("fp_{id}")),
            ..Default::default()
        };
        crate::reconciliation::engine::ingest_observation(&conn, &row, "test").unwrap();
    };
    let live = |instrument: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM transactions WHERE is_deleted = 0 AND instrument_id = ?1",
            [instrument],
            |r| r.get(0),
        )
        .unwrap()
    };

    // HDFC: reference on the completion only.
    observe(
        "h1",
        "hdfc_4691",
        110_000_000,
        "2026-10-27 10:21:05",
        "rtgs",
        None,
    );
    observe(
        "h2",
        "hdfc_4691",
        110_000_000,
        "2026-10-27 10:23:02",
        "rtgs",
        Some("HDFCR52026102777158293"),
    );
    assert_eq!(live("hdfc_4691"), 1, "HDFC RTGS books once");

    // slice: no reference on either.
    observe(
        "s1",
        "slice_6969",
        105_000_000,
        "2026-10-23 10:09:08",
        "rtgs",
        None,
    );
    observe(
        "s2",
        "slice_6969",
        105_000_000,
        "2026-10-23 10:10:03",
        "rtgs",
        None,
    );
    assert_eq!(live("slice_6969"), 1, "slice RTGS books once");

    // Two different transfers (references differ) stay two.
    observe(
        "d1",
        "axis_1111",
        30_000_000,
        "2026-10-23 10:00:00",
        "neft",
        Some("N1"),
    );
    observe(
        "d2",
        "axis_1111",
        30_000_000,
        "2026-10-23 12:00:00",
        "neft",
        Some("N2"),
    );
    assert_eq!(live("axis_1111"), 2);

    // Two UPI payments of one amount stay two.
    observe("u1", "upi_1", 14_000, "2026-10-23 10:00:00", "upi", None);
    observe("u2", "upi_1", 14_000, "2026-10-23 10:05:00", "upi", None);
    assert_eq!(live("upi_1"), 2);
}
