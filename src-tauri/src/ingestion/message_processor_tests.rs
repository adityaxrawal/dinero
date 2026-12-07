use super::message_processor::*;
use crate::ingestion::gmail_client::{GmailClient, Message, MessagePart, MessagePartHeader};
use crate::ingestion::verified_senders::SenderVerificationResult;

fn create_metadata_message(headers: Vec<(&str, &str)>) -> Message {
    let header_parts = headers
        .into_iter()
        .map(|(k, v)| MessagePartHeader {
            name: k.to_string(),
            value: v.to_string(),
        })
        .collect();

    Message {
        id: "msg123".to_string(),
        thread_id: "thread123".to_string(),
        history_id: None,
        payload: Some(MessagePart {
            part_id: None,
            mime_type: "multipart/mixed".to_string(),
            filename: None,
            headers: Some(header_parts),
            body: None,
            parts: None,
        }),
        internal_date: None,
        snippet: None,
    }
}

#[test]
fn test_metadata_gate_passes() {
    let msg = create_metadata_message(vec![
        ("From", "\"HDFC Bank\" <alerts@hdfcbank.net>"),
        ("Subject", "Your Transaction"),
        ("Date", "Mon, 1 Jan 2026 12:00:00 +0000"),
    ]);

    assert_eq!(
        MessageProcessor::evaluate_metadata_gate(&msg, &[], &[]),
        SenderVerificationResult::VerifiedTransactionCandidate("HDFC Bank".to_string())
    );
}

#[test]
fn test_metadata_gate_fails_no_sender() {
    let msg = create_metadata_message(vec![("Subject", "Your Amazon.com order")]);

    match MessageProcessor::evaluate_metadata_gate(&msg, &[], &[]) {
        SenderVerificationResult::UnverifiedReject(_) => {}
        _ => panic!("Expected UnverifiedReject"),
    }
}

#[test]
fn test_metadata_gate_fails_empty_sender() {
    let msg = create_metadata_message(vec![("From", "   "), ("Subject", "Receipt")]);

    match MessageProcessor::evaluate_metadata_gate(&msg, &[], &[]) {
        SenderVerificationResult::UnverifiedReject(_) => {}
        _ => panic!("Expected UnverifiedReject"),
    }
}

#[test]
fn test_metadata_gate_spoof_detection() {
    let msg = create_metadata_message(vec![
        ("From", "\"HDFC Bank\" <alerts@hdfcbnk.net>"),
        ("Subject", "Urgent Action Required"),
    ]);

    match MessageProcessor::evaluate_metadata_gate(&msg, &[], &[]) {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Typo-squatted"));
        }
        _ => panic!("Expected SpoofReject"),
    }
}

/// The subject-based "Unknown Bank" auto-promotion has been removed
/// entirely (2026-07-30 gate hardening, following the
/// notification_jiofibre@jio.com false-positive): an unregistered domain
/// must be rejected by Gate 1 no matter how transaction-shaped its subject
/// looks or how many times it's been seen before. Only the pending-senders
/// manual-approval path (`test_metadata_gate_approved_pending_sender_verified`)
/// can promote it.
#[test]
fn test_metadata_gate_never_auto_promotes_unregistered_domain_by_subject() {
    let msg = create_metadata_message(vec![
        ("From", "notification_jiofibre@jio.com"),
        ("Subject", "Payment received for your Jio Fiber bill"),
    ]);

    match MessageProcessor::evaluate_metadata_gate(&msg, &[], &[]) {
        SenderVerificationResult::UnverifiedReject(_) => {}
        other => panic!(
            "Expected UnverifiedReject for an unregistered domain regardless of subject wording, got {:?}",
            other
        ),
    }
}

/// A user-approved pending sender must resolve as verified even though its
/// domain would otherwise fail every string-based heuristic.
#[test]
fn test_metadata_gate_approved_pending_sender_verified() {
    let msg = create_metadata_message(vec![
        ("From", "alerts@newfintech.example"),
        ("Subject", "Transaction Alert"),
    ]);

    let approved = vec![crate::db::sender_reputation::PendingSenderRow {
        id: "id1".to_string(),
        domain: "newfintech.example".to_string(),
        bank_name: "New Fintech".to_string(),
        classification: "transaction_candidate".to_string(),
        status: "approved".to_string(),
        reject_count: 3,
    }];

    assert_eq!(
        MessageProcessor::evaluate_metadata_gate(&msg, &approved, &[]),
        SenderVerificationResult::VerifiedTransactionCandidate("New Fintech".to_string())
    );
}

/// A second `@` makes the trailing label not the sending domain. Reading it as
/// one would let `victim@evil.example@hdfcbank.net` match an approved domain and
/// collect a verified verdict, so it must be rejected instead.
#[test]
fn test_metadata_gate_rejects_address_with_two_at_signs() {
    let msg = create_metadata_message(vec![
        ("From", "<victim@evil.example@newfintech.example>"),
        ("Subject", "Transaction Alert"),
    ]);

    let approved = vec![crate::db::sender_reputation::PendingSenderRow {
        id: "id1".to_string(),
        domain: "newfintech.example".to_string(),
        bank_name: "New Fintech".to_string(),
        classification: "transaction_candidate".to_string(),
        status: "approved".to_string(),
        reject_count: 0,
    }];

    match MessageProcessor::evaluate_metadata_gate(&msg, &approved, &[]) {
        SenderVerificationResult::UnverifiedReject(_)
        | SenderVerificationResult::SpoofReject(_) => {}
        other => panic!("a two-`@` address must never verify, got {:?}", other),
    }
    assert_eq!(MessageProcessor::extract_sender_domain(&msg), None);
}

/// Two From headers must not verify against one domain while reputation is
/// recorded against the other -- both readers take the first.
#[test]
fn test_metadata_gate_and_sighting_agree_on_first_from_header() {
    let msg = create_metadata_message(vec![
        ("From", "\"HDFC Bank\" <alerts@hdfcbank.net>"),
        ("From", "<attacker@evil.example>"),
        ("Subject", "Your Transaction"),
    ]);

    assert_eq!(
        MessageProcessor::extract_sender_domain(&msg),
        Some("hdfcbank.net".to_string())
    );
    assert_eq!(
        MessageProcessor::evaluate_metadata_gate(&msg, &[], &[]),
        SenderVerificationResult::SpoofReject(
            "Multiple From headers detected (RFC 5322 violation, possible header smuggling)".into()
        )
    );
}

/// An override domain is whatever the user typed, so it must be normalised on
/// both sides or it silently never applies.
#[test]
fn test_bank_override_matches_despite_case_and_whitespace() {
    let overrides = vec![crate::db::sender_bank_overrides::SenderBankOverride {
        id: "o1".to_string(),
        domain: "  HDFCBank.NET ".to_string(),
        bank_name: "HDFC Bank Ltd".to_string(),
        display_name: None,
        status: "active".to_string(),
        created_at: None,
    }];

    assert_eq!(
        MessageProcessor::apply_bank_override(
            SenderVerificationResult::VerifiedTransactionCandidate("HDFC Bank".to_string()),
            "hdfcbank.net",
            &overrides,
        ),
        SenderVerificationResult::VerifiedTransactionCandidate("HDFC Bank Ltd".to_string())
    );
}

/// A comma inside a quoted display name must not be mistaken for an address
/// separator, and a multi-recipient header must yield its first address.
#[test]
fn test_extract_email_and_domain_handles_commas_and_multiple_addresses() {
    assert_eq!(
        MessageProcessor::extract_email_and_domain("\"Doe, John\" <j@d.example>"),
        (
            Some("j@d.example".to_string()),
            Some("d.example".to_string())
        )
    );
    assert_eq!(
        MessageProcessor::extract_email_and_domain("<a@x.example>, <b@y.example>"),
        (
            Some("a@x.example".to_string()),
            Some("x.example".to_string())
        )
    );
    // Malformed: an address, but no domain that can be trusted for matching.
    assert_eq!(
        MessageProcessor::extract_email_and_domain("a@b.example@c.example"),
        (Some("a@b.example@c.example".to_string()), None)
    );
}

/// Audit N-E1: a `<address>` inside a quoted display name is not the sender.
/// This header is from evil.example, so Gate 1 must not verify it as HDFC.
#[test]
fn test_metadata_gate_ignores_address_inside_quoted_display_name() {
    let spoof = "\"HDFC <alerts@hdfcbank.net>\" <x@evil.example>";
    assert_eq!(
        MessageProcessor::extract_sender_domain(&create_metadata_message(vec![("From", spoof)])),
        Some("evil.example".to_string())
    );
    assert!(!matches!(
        MessageProcessor::evaluate_metadata_gate(
            &create_metadata_message(vec![("From", spoof), ("Subject", "Debit alert")]),
            &[],
            &[]
        ),
        SenderVerificationResult::VerifiedTransactionCandidate(_)
            | SenderVerificationResult::VerifiedStatementCandidate(_)
    ));
    // A comment holding an angle address is skipped the same way.
    assert_eq!(
        MessageProcessor::extract_email_and_domain("(<alerts@hdfcbank.net>) <x@evil.example>").1,
        Some("evil.example".to_string())
    );
}

/// Audit N-E1: with Gmail's DMARC result naming another domain, a registry
/// From address is downgraded to SpoofReject at Gate 1.
#[test]
fn test_metadata_gate_rejects_dmarc_header_from_mismatch() {
    let msg = create_metadata_message(vec![
        ("From", "\"HDFC Bank\" <alerts@hdfcbank.net>"),
        ("Subject", "Your Transaction"),
        (
            "Authentication-Results",
            "mx.google.com; spf=pass; dkim=pass; dmarc=pass header.from=evil.example",
        ),
    ]);
    assert!(matches!(
        MessageProcessor::evaluate_metadata_gate(&msg, &[], &[]),
        SenderVerificationResult::SpoofReject(_)
    ));
}

use crate::extraction::ladder::ExtractionResult;

#[test]
fn test_gate3_passes_with_amount_merchant_and_instrument() {
    let obs = ExtractionResult {
        amount_minor: Some(1000),
        merchant_raw: Some("Amazon".to_string()),
        instrument_type: Some("credit_card".to_string()),
        issuer_name: Some("HDFC Bank".to_string()),
        masked_identifier: Some("1234".to_string()),
        event_time: Some(1710000000),
        extraction_method: "test".to_string(),
        ..Default::default()
    };
    assert!(obs.passes_gate3());
}

#[test]
fn test_gate3_fails_without_instrument_signals() {
    let obs = ExtractionResult {
        amount_minor: Some(1000),
        merchant_raw: Some("Amazon".to_string()),
        instrument_type: None,
        issuer_name: None,
        masked_identifier: None,
        event_time: Some(1710000000),
        extraction_method: "test".to_string(),
        ..Default::default()
    };
    assert!(!obs.passes_gate3());
    assert_eq!(
        MessageProcessor::gate3_failure_reason(&obs),
        "gate3_failed:missing_instrument"
    );
}

#[test]
fn test_gate3_balance_alone_no_longer_passes() {
    // A balance is not a transaction: balance-only mail updates the account
    // balance and never reaches the ledger (owner decision Q-3, FRS 6.2).
    let obs = ExtractionResult {
        balance_after: Some(677300),
        event_time: Some(1710000000),
        extraction_method: "test".to_string(),
        ..Default::default()
    };
    assert!(!obs.passes_gate3());
}

#[test]
fn test_gate3_fails_amount_only() {
    let obs = ExtractionResult {
        amount_minor: Some(1000),
        merchant_raw: None,
        event_time: Some(1710000000),
        extraction_method: "test".to_string(),
        ..Default::default()
    };
    assert!(!obs.passes_gate3());
    assert_eq!(
        MessageProcessor::gate3_failure_reason(&obs),
        "gate3_failed:missing_counterparty"
    );
}

/// Plan F4 / U-06: a transfer to "account *5544" names no person or
/// merchant, and needs none: the printed account is the other side.
#[test]
fn test_gate3_counts_a_printed_account_or_vpa_as_the_counterparty() {
    let base = ExtractionResult {
        amount_minor: Some(2_500_000),
        direction: Some("debit".to_string()),
        instrument_type: Some("bank_account".to_string()),
        issuer_name: Some("HDFC Bank".to_string()),
        masked_identifier: Some("7788".to_string()),
        event_time: Some(1710000000),
        extraction_method: "test".to_string(),
        ..Default::default()
    };
    let to_account = ExtractionResult {
        counterparty_account: Some("*5544".to_string()),
        ..base.clone()
    };
    assert!(to_account.passes_gate3());
    let to_vpa = ExtractionResult {
        counterparty_vpa: Some("friend@okaxis".to_string()),
        ..base.clone()
    };
    assert!(to_vpa.passes_gate3());
    // A card-bill payment or a Pot move: the other side is the user's own.
    let own = ExtractionResult {
        counterparty_kind: Some("own_account".to_string()),
        ..base.clone()
    };
    assert!(own.passes_gate3());
    // A kind alone, other than own_account, still names nobody.
    let unknown = ExtractionResult {
        counterparty_kind: Some("unknown".to_string()),
        ..base
    };
    assert!(!unknown.passes_gate3());
    assert_eq!(
        MessageProcessor::gate3_failure_reason(&unknown),
        "gate3_failed:missing_counterparty"
    );
}

#[test]
fn test_gate3_fails_merchant_only() {
    let obs = ExtractionResult {
        event_time: Some(chrono::Utc::now().timestamp()),
        amount_minor: None,
        merchant_raw: Some("Amazon".to_string()),
        extraction_method: "test".to_string(),
        ..Default::default()
    };
    assert!(!obs.passes_gate3());
    assert_eq!(
        MessageProcessor::gate3_failure_reason(&obs),
        "gate3_failed:missing_amount"
    );
}

/// Audit A-6: a merchant that is not an exact span of the message is dropped;
/// a real span is kept; Layer 5 (merchant from the statement) is exempt.
#[test]
fn merchant_raw_must_be_a_span_of_the_message() {
    let body = "Rs 500 spent at AMAZON PAY on your card";
    let mut kept = ExtractionResult {
        merchant_raw: Some("AMAZON PAY".into()),
        extraction_method: "nlp".into(),
        ..Default::default()
    };
    MessageProcessor::drop_merchant_not_in_source(&mut kept, body);
    assert_eq!(kept.merchant_raw.as_deref(), Some("AMAZON PAY"));

    let mut invented = ExtractionResult {
        merchant_raw: Some("Amazon".into()),
        extraction_method: "nlp".into(),
        ..Default::default()
    };
    MessageProcessor::drop_merchant_not_in_source(&mut invented, body);
    assert_eq!(invented.merchant_raw, None);

    let mut crossref = ExtractionResult {
        merchant_raw: Some("AMAZON SELLER SERVICES".into()),
        extraction_method: "layer5_statement_crossref".into(),
        ..Default::default()
    };
    MessageProcessor::drop_merchant_not_in_source(&mut crossref, body);
    assert!(crossref.merchant_raw.is_some());
}

/// Audit L4: a message costs exactly one Gmail request. Gate 1 rejects from the
/// headers of the single `format=full` response, and `metadata_mock.assert`
/// (one hit) fails if a second request is made.
#[tokio::test]
async fn test_one_fetch_per_message_when_gate1_rejects() {
    let mut server = mockito::Server::new_async().await;

    let metadata_mock = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded("format".into(), "full".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": "msg1",
                "threadId": "t1",
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        {"name": "From", "value": "\"Newsletter\" <someone@example.com>"},
                        {"name": "Subject", "value": "Weekly Newsletter"}
                    ]
                }
            })
            .to_string(),
        )
        .create_async()
        .await;

    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

    let client =
        GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);

    let result = MessageProcessor::process_message(&pool, &client, "msg1", None, None, None)
        .await
        .unwrap();
    assert!(
        result.is_none(),
        "unverified sender must be rejected at Gate 1"
    );

    metadata_mock.assert_async().await;

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Gate 2a classifies off the Subject and snippet before the body is read. A
/// verified sender ("HDFC Bank") sending an unambiguous non-transactional
/// subject is rejected after the single fetch, with no second request.
#[tokio::test]
async fn test_gate2a_rejects_marketing_subject_without_full_fetch() {
    let mut server = mockito::Server::new_async().await;

    let metadata_mock = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded("format".into(), "full".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": "msg1",
                "threadId": "t1",
                "snippet": "Shop on Flipkart this festive season and save more with your card.",
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
                        {"name": "Subject", "value": "Exclusive cashback offer for you"}
                    ]
                }
            })
            .to_string(),
        )
        .create_async()
        .await;

    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

    let client =
        GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);

    let result = MessageProcessor::process_message(&pool, &client, "msg1", None, None, None)
        .await
        .unwrap();
    assert!(
        result.is_none(),
        "an unambiguous non-transactional subject must be rejected at Gate 2a"
    );

    metadata_mock.assert_async().await;

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Spec optimization #5: a Gate 2a `Noise`/`Unknown` verdict (ambiguous, not
/// a confident rejection like Marketing/OTP/KYC/Reminder) must land in the
/// recoverable `ignored_messages` table, not just the audit log.
#[tokio::test]
async fn test_gate2a_noise_routes_to_ignored_table() {
    let mut server = mockito::Server::new_async().await;

    let _metadata_mock = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded("format".into(), "full".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": "msg1",
                "threadId": "t1",
                "snippet": "Please review the attached notice.",
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
                        {"name": "Subject", "value": "Important notice regarding your account"}
                    ]
                }
            })
            .to_string(),
        )
        .create_async()
        .await;

    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

    let client =
        GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);

    let result = MessageProcessor::process_message(&pool, &client, "msg1", None, None, None)
        .await
        .unwrap();
    assert!(result.is_none());

    let conn = pool.get().await.unwrap();
    let ignored = conn
        .interact(|c| crate::db::ignored_messages::select_recent(c, 10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ignored.len(),
        1,
        "a Gate 2a Noise/Unknown verdict must be recorded in ignored_messages, not just discarded"
    );
    assert_eq!(ignored[0].message_id, "msg1");
    assert!(ignored[0].reason.starts_with("gate2a_reject_"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Spec optimization #2's Gate 2b test: a metadata Subject that plausibly
/// looks transactional must still trigger the full-body fetch (Gate 2a must
/// not falsely reject real transaction candidates just to save bandwidth).
#[tokio::test]
async fn test_gate2a_proceeds_to_full_fetch_for_transactional_subject() {
    let mut server = mockito::Server::new_async().await;

    let _metadata_mock = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded(
            "format".into(),
            "metadata".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": "msg1",
                "threadId": "t1",
                "snippet": "Rs 500.00 debited from your account.",
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
                        {"name": "Subject", "value": "Rs 500 debited from your account"}
                    ]
                }
            })
            .to_string(),
        )
        .create_async()
        .await;

    let full_mock = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded("format".into(), "full".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": "msg1",
                "threadId": "t1",
                "snippet": "Rs 500.00 debited from your account.",
                "payload": {
                    "mimeType": "text/plain",
                    "headers": [
                        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
                        {"name": "Subject", "value": "Rs 500 debited from your account"}
                    ],
                    "body": {"data": ""}
                }
            })
            .to_string(),
        )
        .create_async()
        .await;

    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

    let client =
        GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);

    let result = MessageProcessor::process_message(&pool, &client, "msg1", None, None, None).await;
    assert!(result.is_ok(), "must not error: {:?}", result.err());

    full_mock.assert_async().await;

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Doc 2026-07-26 mail scan performance: Layers 1-5 all fail on an empty
/// body, this machine is LLM-eligible, so a Layer6Job must be enqueued for
/// background processing instead of awaiting Layer 6 inline.
#[tokio::test]
async fn transaction_needing_layer6_enqueues_job_instead_of_blocking() {
    let mut server = mockito::Server::new_async().await;

    let _metadata_mock = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded(
            "format".into(),
            "metadata".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": "msg1",
                "threadId": "t1",
                "snippet": "Rs 500.00 debited from your account.",
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
                        {"name": "Subject", "value": "Rs 500 debited from your account"},
                        {"name": "Authentication-Results", "value": "mx.google.com; dkim=pass header.i=@hdfcbank.net; spf=pass; dmarc=pass header.from=hdfcbank.net"}
                    ]
                }
            })
            .to_string(),
        )
        .create_async()
        .await;

    let _full_mock = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded("format".into(), "full".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": "msg1",
                "threadId": "t1",
                "snippet": "Rs 500.00 debited from your account.",
                "payload": {
                    "mimeType": "text/plain",
                    "headers": [
                        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
                        {"name": "Subject", "value": "Rs 500 debited from your account"},
                        {"name": "Authentication-Results", "value": "mx.google.com; dkim=pass header.i=@hdfcbank.net; spf=pass; dmarc=pass header.from=hdfcbank.net"}
                    ],
                    "body": {"data": ""}
                }
            })
            .to_string(),
        )
        .create_async()
        .await;

    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
    let client =
        GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);

    let (layer6_tx, mut layer6_rx) = tokio::sync::mpsc::channel(4);

    // Must not wait on the LLM inline. No llama-server exists here, so an
    // inline LLM call would sit in the sidecar's "starting" wait for up to 15
    // minutes; a 30s ceiling catches that. (It was a 2s wall-clock assert, but
    // this call takes ~1.5s in a debug build anyway, so it failed whenever
    // the machine was busy.)
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        MessageProcessor::process_message(
            &pool,
            &client,
            "msg1",
            Some(temp_dir.clone()),
            Some(layer6_tx),
            None,
        ),
    )
    .await
    .expect("process_message must not wait on the LLM inline")
    .unwrap();
    assert!(matches!(result, Some(ProcessResult::EnqueuedForEnrichment)));

    let job = layer6_rx
        .try_recv()
        .expect("a Layer6Job must have been enqueued");
    assert_eq!(job.bank_name, "HDFC Bank");
    assert!(!job.observation_id.is_empty());
    assert!(!job.unassigned_id.is_empty());

    // The job is durable with the entry (owner decision 2026-11-25). The
    // entry is listed, marked waiting for the AI, and stays editable (owner
    // decision Q-2, 2026-11-26; it used to be hidden until the verdict).
    let conn = pool.get().await.unwrap();
    let (jobs, listed) = conn
        .interact(|c| {
            Ok::<_, anyhow::Error>((
                crate::db::layer6_jobs::select_all(c)?.len(),
                crate::db::unassigned_transactions::select_open_with_context(c)?,
            ))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(jobs, 1, "the job row is written with the review row");
    assert_eq!(
        listed.len(),
        1,
        "listed in the Review Inbox while the AI works"
    );
    assert!(listed[0].waiting_for_ai, "marked as waiting for the AI");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Audit E-3 / N-E1: mail whose sender cannot be authenticated is never
/// booked, so it is not sent to the LLM (whose result could book it); it
/// goes straight to review, visible, with no job.
#[tokio::test]
async fn unverifiable_sender_goes_to_review_without_an_llm_job() {
    let mut server = mockito::Server::new_async().await;
    let headers = serde_json::json!([
        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
        {"name": "Subject", "value": "Rs 500 debited from your account"}
    ]);
    let _meta = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded(
            "format".into(),
            "metadata".into(),
        ))
        .with_status(200)
        .with_body(
            serde_json::json!({"id": "msg1", "threadId": "t1",
                "snippet": "Rs 500.00 debited from your account.",
                "payload": {"mimeType": "multipart/mixed", "headers": headers}})
            .to_string(),
        )
        .create_async()
        .await;
    let _full = server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::UrlEncoded("format".into(), "full".into()))
        .with_status(200)
        .with_body(
            serde_json::json!({"id": "msg1", "threadId": "t1",
                "snippet": "Rs 500.00 debited from your account.",
                "payload": {"mimeType": "text/plain", "headers": headers, "body": {"data": ""}}})
            .to_string(),
        )
        .create_async()
        .await;

    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
    let client =
        GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);
    let (layer6_tx, mut layer6_rx) = tokio::sync::mpsc::channel(4);

    let result = MessageProcessor::process_message(
        &pool,
        &client,
        "msg1",
        Some(temp_dir.clone()),
        Some(layer6_tx),
        None,
    )
    .await
    .unwrap();

    assert!(
        matches!(result, Some(ProcessResult::SentToReview)),
        "{result:?}"
    );
    assert!(
        layer6_rx.try_recv().is_err(),
        "no LLM job for a review-only sender"
    );
    let conn = pool.get().await.unwrap();
    let (jobs, visible) = conn
        .interact(|c| {
            Ok::<_, anyhow::Error>((
                crate::db::layer6_jobs::select_all(c)?.len(),
                crate::db::unassigned_transactions::select_open_with_context(c)?.len(),
            ))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!((jobs, visible), (0, 1));
    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Spec optimization #1: a Gate 3 mandatory-field-gate failure (partial
/// extraction -- merchant found, amount missing) must still land in
/// `unassigned_transactions` with the specific failure reason, and the
/// linked `transaction_observations` row must keep the fields that *were*
/// extracted, not just a raw-body stub.
#[tokio::test]
async fn test_gate3_partial_extraction_salvaged_to_unassigned_queue() {
    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

    let partial_obs = ExtractionResult {
        merchant_raw: Some("Amazon".to_string()),
        currency: Some("INR".to_string()),
        direction: Some("debit".to_string()),
        event_time: Some(1704067200),
        extraction_method: "test_layer".to_string(),
        // amount_minor deliberately left None -- this is the missing field.
        ..Default::default()
    };
    assert!(!partial_obs.passes_gate3());
    let reason = MessageProcessor::gate3_failure_reason(&partial_obs);
    assert_eq!(reason, "gate3_failed:missing_amount");

    MessageProcessor::record_unassigned_transaction(
        &pool,
        "msg_partial",
        partial_obs,
        "You spent at Amazon.",
        None,
        reason,
        None,
        crate::ingestion::message_processor::ReviewRoute::Review,
    )
    .await
    .unwrap();

    let conn = pool.get().await.unwrap();
    let (obs_reason, obs_id): (String, String) = conn
        .interact(|c| {
            c.query_row(
                "SELECT reason, observation_id FROM unassigned_transactions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(obs_reason, "gate3_failed:missing_amount");

    let merchant_raw: Option<String> = conn
        .interact(move |c| {
            c.query_row(
                "SELECT merchant_raw FROM transaction_observations WHERE id = ?1",
                [obs_id],
                |r| r.get(0),
            )
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        merchant_raw,
        Some("Amazon".to_string()),
        "partial extraction fields must survive into the salvaged observation row"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn record_unassigned_transaction_returns_ids_on_fresh_insert() {
    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db"))
        .await
        .expect("DB init failed");

    let obs = crate::extraction::ladder::ExtractionResult::default();
    let result = MessageProcessor::record_unassigned_transaction(
        &pool,
        "msg_fresh",
        obs,
        "body text",
        None,
        "pending_llm_enrichment",
        None,
        crate::ingestion::message_processor::ReviewRoute::Review,
    )
    .await
    .unwrap();

    assert!(
        result.is_some(),
        "a fresh insert must return Some((observation_id, unassigned_id))"
    );
    let (observation_id, unassigned_id) = result.unwrap();
    assert!(!observation_id.is_empty());
    assert!(!unassigned_id.is_empty());

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn record_unassigned_transaction_returns_none_on_duplicate() {
    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db"))
        .await
        .expect("DB init failed");

    let obs = crate::extraction::ladder::ExtractionResult::default();
    MessageProcessor::record_unassigned_transaction(
        &pool,
        "msg_dup",
        obs.clone(),
        "body text",
        None,
        "pending_llm_enrichment",
        None,
        crate::ingestion::message_processor::ReviewRoute::Review,
    )
    .await
    .unwrap();

    // Same message_id + same default obs => same fingerprint => duplicate.
    let second = MessageProcessor::record_unassigned_transaction(
        &pool,
        "msg_dup",
        obs,
        "body text",
        None,
        "pending_llm_enrichment",
        None,
        crate::ingestion::message_processor::ReviewRoute::Review,
    )
    .await
    .unwrap();

    assert!(
        second.is_none(),
        "a duplicate insert must return None, not a fresh id pair"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Review M2: messages with only an audit-row rejection, and mandate events,
/// count as processed so rescans skip them.
#[test]
fn rejected_and_mandate_messages_count_as_processed() {
    let conn = crate::db::test_helpers::setup_test_db();
    assert!(!message_already_processed(&conn, "m1").unwrap());
    crate::db::processed_messages::record(&conn, "m1", "rejected:gate2_not_financial").unwrap();
    crate::db::processed_messages::record(&conn, "m2", "mandate_event").unwrap();
    assert!(message_already_processed(&conn, "m1").unwrap());
    assert!(message_already_processed(&conn, "m2").unwrap());
    assert!(!message_already_processed(&conn, "m3").unwrap());
}

/// Audit E-3: a sender the user approved, but the registry does not verify,
/// is review-only; a registry-verified bank is not, even if also approved.
#[test]
fn approved_but_unverified_senders_are_review_only() {
    let approved = |domain: &str| crate::db::sender_reputation::PendingSenderRow {
        id: "p".into(),
        domain: domain.into(),
        bank_name: "Some Bank".into(),
        classification: "transaction_candidate".into(),
        status: "approved".into(),
        reject_count: 0,
    };
    assert!(MessageProcessor::is_review_only_sender(
        "newbank-alerts.in",
        &[approved("newbank-alerts.in")]
    ));
    assert!(!MessageProcessor::is_review_only_sender(
        "hdfcbank.net",
        &[approved("hdfcbank.net")]
    ));
    assert!(!MessageProcessor::is_review_only_sender(
        "newbank-alerts.in",
        &[]
    ));
}

/// Audit N-A1: when filing the review row fails, the message must not be
/// recorded as rejected -- a recorded rejection makes every later pass
/// (including "Retry failed") skip it, and the transaction would be lost.
#[tokio::test]
async fn failed_review_filing_leaves_message_retryable() {
    let mut server = mockito::Server::new_async().await;
    let headers = serde_json::json!([
        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
        {"name": "Subject", "value": "Rs 500 debited from your account"},
        {"name": "Authentication-Results", "value": "mx.google.com; dkim=pass header.i=@hdfcbank.net; spf=pass; dmarc=pass header.from=hdfcbank.net"}
    ]);
    for (format, mime, body) in [
        ("metadata", "multipart/mixed", serde_json::Value::Null),
        ("full", "text/plain", serde_json::json!({"data": ""})),
    ] {
        server
            .mock("GET", "/gmail/v1/users/me/messages/msg1")
            .match_query(mockito::Matcher::UrlEncoded("format".into(), format.into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "id": "msg1",
                    "threadId": "t1",
                    "snippet": "Rs 500.00 debited from your account.",
                    "payload": {"mimeType": mime, "headers": headers, "body": body}
                })
                .to_string(),
            )
            .create_async()
            .await;
    }

    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
    let client =
        GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);
    let exec = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            pool.get()
                .await
                .unwrap()
                .interact(move |c| c.execute_batch(sql))
                .await
                .unwrap()
                .unwrap();
        }
    };
    let count = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            pool.get()
                .await
                .unwrap()
                .interact(move |c| c.query_row(sql, [], |r| r.get::<_, i64>(0)))
                .await
                .unwrap()
                .unwrap()
        }
    };

    exec(
        "CREATE TRIGGER fail_review BEFORE INSERT ON unassigned_transactions \
          BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .await;
    let first = MessageProcessor::process_message(&pool, &client, "msg1", None, None, None).await;
    assert!(
        first.is_err(),
        "the failed filing must surface, got {:?}",
        first.ok()
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM processed_messages WHERE message_id = 'msg1'").await,
        0,
        "no rejection may be recorded without its review row"
    );

    exec("DROP TRIGGER fail_review;").await;
    let retry = MessageProcessor::process_message(&pool, &client, "msg1", None, None, None).await;
    assert!(
        matches!(retry, Ok(Some(ProcessResult::SentToReview))),
        "the retry must file the message for review, got {:?}",
        retry
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM unassigned_transactions u JOIN transaction_observations o \
             ON o.id = u.observation_id WHERE o.source_record_id = 'msg1' AND u.status = 'open'"
        )
        .await,
        1
    );
    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Audit N-D2 (owner decision): filing a review row survives a write lock held
/// past SQLite's 5 s busy_timeout (as a long statement commit can) by retrying.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_filing_retries_while_the_write_lock_is_held() {
    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

    // Two pooled connections exist before the lock is taken: opening a new
    // connection under a held write lock is a separate issue (see N-D3).
    let holder = pool.get().await.unwrap();
    drop(pool.get().await.unwrap());
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let hold = tokio::spawn(async move {
        holder
            .interact(move |c| {
                c.execute_batch("BEGIN IMMEDIATE").unwrap();
                locked_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(5600));
                c.execute_batch("COMMIT").unwrap();
            })
            .await
            .unwrap();
    });
    locked_rx.await.unwrap();

    let filed = MessageProcessor::record_unassigned_transaction(
        &pool,
        "msg_busy",
        crate::extraction::ladder::ExtractionResult::default(),
        "body",
        None,
        "extraction_failed",
        Some("HDFC Bank"),
        crate::ingestion::message_processor::ReviewRoute::Review,
    )
    .await;
    hold.await.unwrap();
    assert!(
        matches!(filed, Ok(Some(_))),
        "expected a filed review row, got {:?}",
        filed
    );
    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Audit N-F4: the RFC 822 Message-ID header is carried with the alert, so
/// a copy of the same email from another inbox can be recognised.
#[tokio::test]
async fn transaction_alert_carries_the_rfc822_message_id() {
    let mut server = mockito::Server::new_async().await;
    let headers = serde_json::json!([
        {"name": "From", "value": "\"HDFC Bank\" <alerts@hdfcbank.net>"},
        {"name": "Subject", "value": "Payment Notification"},
        {"name": "Message-Id", "value": " <alert-77@hdfcbank.net> "},
        {"name": "Authentication-Results", "value": "mx.google.com; dkim=pass header.i=@hdfcbank.net; spf=pass; dmarc=pass header.from=hdfcbank.net"}
    ]);
    server
        .mock("GET", "/gmail/v1/users/me/messages/msg1")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": "msg1",
                "threadId": "t1",
                "internalDate": "1750000000000",
                "snippet": "Rs 450.00 spent",
                "payload": {"mimeType": "text/plain", "headers": headers,
                    "body": {"data": "UnMgNDUwLjAwIHNwZW50IG9uIHlvdXIgSERGQyBCYW5rIENSRURJVCBDYXJkIGVuZGluZyAxMjM0IGF0IE1lcmNoYW50NyBvbiAwNS1KdW4tMjYu"}}
            })
            .to_string(),
        )
        .create_async()
        .await;
    let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
    let client =
        GmailClient::new_with_base_url("fake_token".into(), pool.clone(), server.url(), None);
    let result = MessageProcessor::process_message(&pool, &client, "msg1", None, None, None).await;
    match result {
        Ok(Some(ProcessResult::TransactionAlert(_, _, meta))) => {
            assert_eq!(
                meta.rfc822_message_id.as_deref(),
                Some("<alert-77@hdfcbank.net>")
            );
        }
        other => panic!("expected a transaction alert, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Emails waiting for the local AI are neither selected nor rejected; they
/// used to be written to the rejected log (audit P3-N).
#[test]
fn test_scan_log_path_separates_pending_from_rejected() {
    let dir = std::path::Path::new("/tmp/app");
    assert!(scan_log_path(Some(dir), "SELECTED").ends_with("email_scan_selected.log"));
    assert!(scan_log_path(Some(dir), "PENDING").ends_with("email_scan_pending.log"));
    assert!(scan_log_path(Some(dir), "REJECTED").ends_with("email_scan_rejected.log"));
}

/// Balance-only mail updates the matching account's balance and nothing else;
/// an unidentified account is left alone (owner decision Q-3: never booked,
/// never guessed).
#[tokio::test]
async fn test_balance_update_records_balance_on_the_matching_account_only() {
    let dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = crate::db::init_db(dir.join("t.db")).await.unwrap();
    pool.get()
        .await
        .unwrap()
        .interact(|c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES ('acct', 'bank_account', 'HDFC', '4691')",
                [],
            )
        })
        .await
        .unwrap()
        .unwrap();

    let obs = ExtractionResult {
        balance_after: Some(1_234_500),
        instrument_type: Some("bank_account".to_string()),
        issuer_name: Some("HDFC Bank".to_string()),
        masked_identifier: Some("4691".to_string()),
        ..Default::default()
    };
    MessageProcessor::record_balance_update(&pool, Some(&obs)).await;

    let (balance, txns): (i64, i64) = pool
        .get()
        .await
        .unwrap()
        .interact(|c| {
            c.query_row(
                "SELECT (SELECT current_balance FROM instruments WHERE id = 'acct'), \
                        (SELECT COUNT(*) FROM transactions)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(balance, 1_234_500);
    assert_eq!(txns, 0, "a balance update must never create a transaction");
    let _ = std::fs::remove_dir_all(&dir);
}

// Scan verification 2026-12-01: the fast check only sees subject + a cut-off
// snippet. Unknown there means "cannot tell yet", so the full body is read;
// only a positive non-transaction class is rejected without it.
#[test]
fn gate2a_reads_the_body_of_unknown_and_rejects_only_known_noise() {
    use crate::ingestion::content_classifier::ContentClass;
    assert!(MessageProcessor::gate2a_needs_full_body(
        &ContentClass::Unknown
    ));
    assert!(MessageProcessor::gate2a_needs_full_body(
        &ContentClass::TransactionAlert
    ));
    for class in [
        ContentClass::Otp,
        ContentClass::Marketing,
        ContentClass::Kyc,
        ContentClass::Reminder,
        ContentClass::Noise,
    ] {
        assert!(
            !MessageProcessor::gate2a_needs_full_body(&class),
            "{class:?}"
        );
    }
}

/// Owner decision D2 (U-18): an unlisted subdomain of a registry bank is read
/// as that bank when Gmail's DMARC passed for it and DKIM is signed within
/// the bank's domain; anything less stays rejected.
#[test]
fn an_authenticated_subdomain_of_a_listed_bank_passes_gate_one() {
    let gate = |auth: &str| {
        MessageProcessor::evaluate_metadata_gate(
            &create_metadata_message(vec![
                ("From", "\"HSBC India\" <alerts@custcomm.hsbc.bank.in>"),
                ("Subject", "Debit alert"),
                ("Authentication-Results", auth),
            ]),
            &[],
            &[],
        )
    };
    assert_eq!(
        gate("mx.google.com; dkim=pass header.i=@custcomm.hsbc.bank.in; spf=pass; dmarc=pass (p=REJECT) header.from=custcomm.hsbc.bank.in"),
        SenderVerificationResult::VerifiedTransactionCandidate("HSBC India".to_string())
    );
    // DKIM signed by a third-party mailer, not the bank.
    assert!(matches!(
        gate("mx.google.com; dkim=pass header.i=@sendgrid.net; spf=pass; dmarc=pass header.from=custcomm.hsbc.bank.in"),
        SenderVerificationResult::SpoofReject(_)
    ));
    // No DMARC pass.
    assert!(matches!(
        gate("mx.google.com; dkim=pass header.i=@custcomm.hsbc.bank.in; spf=pass; dmarc=none header.from=custcomm.hsbc.bank.in"),
        SenderVerificationResult::SpoofReject(_)
    ));
    // No Authentication-Results at all.
    assert!(matches!(
        MessageProcessor::evaluate_metadata_gate(
            &create_metadata_message(vec![("From", "<alerts@custcomm.hsbc.bank.in>")]),
            &[],
            &[]
        ),
        SenderVerificationResult::SpoofReject(_)
    ));
}

/// D2: such a subdomain is review-only until the user trusts it (by
/// confirming its first transaction, or from Skipped emails); then it books.
#[test]
fn a_bank_subdomain_is_review_only_until_trusted() {
    assert!(MessageProcessor::is_review_only_sender(
        "custcomm.hsbc.bank.in",
        &[]
    ));
    let approved = vec![crate::db::sender_reputation::PendingSenderRow {
        id: "p".into(),
        domain: "custcomm.hsbc.bank.in".into(),
        bank_name: "custcomm.hsbc.bank.in".into(),
        classification: "transaction_candidate".into(),
        status: "approved".into(),
        reject_count: 0,
    }];
    assert!(!MessageProcessor::is_review_only_sender(
        "custcomm.hsbc.bank.in",
        &approved
    ));
    // A listed domain is never review-only; an unrelated approved one still is.
    assert!(!MessageProcessor::is_review_only_sender(
        "hsbc.bank.in",
        &[]
    ));
    let other = vec![crate::db::sender_reputation::PendingSenderRow {
        domain: "dhan.co".into(),
        ..approved[0].clone()
    }];
    assert!(MessageProcessor::is_review_only_sender("dhan.co", &other));
}

/// F6.4: a service notice read from the snippet alone still gets its full
/// body read, since the money signal that rules it out may come later.
#[test]
fn a_snippet_service_notice_still_reads_the_full_body() {
    use crate::ingestion::content_classifier::ContentClass;
    assert!(MessageProcessor::gate2a_needs_full_body(
        &ContentClass::ServiceNotice
    ));
    assert!(!MessageProcessor::gate2a_needs_full_body(
        &ContentClass::Otp
    ));
}
