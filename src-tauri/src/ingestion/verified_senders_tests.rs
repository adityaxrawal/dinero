use crate::ingestion::verified_senders::{SenderValidator, SenderVerificationResult};

#[test]
fn test_hdfc_sender_verified() {
    let validator = SenderValidator::new();

    // Normal case
    let result = validator.verify_sender("alerts@hdfcbank.net", Some("HDFC Bank"));
    assert_eq!(
        result,
        SenderVerificationResult::VerifiedTransactionCandidate("HDFC Bank".to_string())
    );

    // Without display name
    let result2 = validator.verify_sender("statements@hdfcbank.com", None);
    assert_eq!(
        result2,
        SenderVerificationResult::VerifiedStatementCandidate("HDFC Bank".to_string())
    );
}

/// gmail false-negative remediation, Cluster A: SBI Card, IDFC FIRST Bank's
/// `idfcfirst.bank.in` subdomain, and Slice's `slice.bank.in` subdomain were
/// missing from the registry entirely -- the domains weren't spoofing
/// anything, they were simply never registered, so Gate 1's display-name
/// substring check (or the final unverified-sender fallback) correctly
/// rejected them as unrecognized. Registered, they now resolve on exact
/// match before any spoof heuristic runs at all.
#[test]
fn test_sbi_card_sender_verified() {
    let validator = SenderValidator::new();
    let result = validator.verify_sender(
        "onlinesbicard@sbicard.com",
        Some("SBI Card Transaction Alert"),
    );
    assert_eq!(
        result,
        SenderVerificationResult::VerifiedTransactionCandidate("SBI Card".to_string())
    );
}

#[test]
fn test_idfc_first_bank_rotated_statement_subdomain_verified() {
    let validator = SenderValidator::new();
    let result = validator.verify_sender("statement@idfcfirst.bank.in", Some("IDFC FIRST Bank"));
    assert_eq!(
        result,
        SenderVerificationResult::VerifiedStatementCandidate("IDFC FIRST Bank".to_string())
    );
}

#[test]
fn test_slice_rotated_statement_subdomain_verified() {
    let validator = SenderValidator::new();
    let result = validator.verify_sender("noreply@slice.bank.in", None);
    assert_eq!(
        result,
        SenderVerificationResult::VerifiedStatementCandidate(
            "Slice (North East Small Finance Bank)".to_string()
        )
    );
}

#[test]
fn test_spoofed_hdfc_sender_rejected() {
    let validator = SenderValidator::new();

    // 1. Subdomain nesting spoofing
    let result = validator.verify_sender("alerts@hdfcbank.net.scammer.com", None);
    match result {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Suspicious domain containing"));
        }
        _ => panic!("Expected SpoofReject"),
    }

    // 2. Display name mismatch
    let result2 = validator.verify_sender(
        "scammer@randomdomain.com",
        Some("HDFC Bank Customer Service"),
    );
    match result2 {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Mismatched display name"));
        }
        _ => panic!("Expected SpoofReject"),
    }
}

#[test]
fn test_typo_squatted_domain_rejected() {
    let validator = SenderValidator::new();

    // Levenshtein distance <= 2 from a registered domain.
    let result = validator.verify_sender("alerts@hdfcbnk.net", None);
    match result {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Typo-squatted domain"));
        }
        _ => panic!("Expected SpoofReject"),
    }
}

#[test]
fn test_homoglyph_domain_rejected() {
    let validator = SenderValidator::new();

    // Cyrillic "а" (U+0430) standing in for Latin "a" in "hdfcbank.net" —
    // renders identically in most fonts but is a different domain entirely.
    let result = validator.verify_sender("alerts@hdfcb\u{0430}nk.net", None);
    match result {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Homoglyph"));
        }
        _ => panic!("Expected SpoofReject, got {:?}", result),
    }
}

#[test]
fn test_punycode_domain_rejected() {
    let validator = SenderValidator::new();

    let result = validator.verify_sender("alerts@xn--hdfcbnk-abc.net", None);
    match result {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Punycode"));
        }
        _ => panic!("Expected SpoofReject, got {:?}", result),
    }
}

#[test]
fn test_unknown_sender_rejected() {
    let validator = SenderValidator::new();

    let result = validator.verify_sender("hello@example.com", None);
    match result {
        SenderVerificationResult::UnverifiedReject(reason) => {
            assert!(reason.contains("Unknown sender domain"));
        }
        _ => panic!("Expected UnverifiedReject"),
    }
}

/// Audit E-3 (owner decision): a subdomain is trusted only when the registry
/// lists it for the bank. An unlisted subdomain of a verified apex may be a
/// third-party mailer, so it is no longer verified; a listed one is, and the
/// look-alike checks also run on UTS #39 skeletons.
#[test]
fn test_only_listed_subdomains_are_verified() {
    let validator = SenderValidator::new();
    assert!(matches!(
        validator.verify_sender("noreply@notifications.hdfcbank.net", None),
        SenderVerificationResult::SpoofReject(_)
    ));
    assert_eq!(
        validator.verify_sender("alerts@mailers.hdfcbank.net", None),
        SenderVerificationResult::VerifiedTransactionCandidate("HDFC Bank".to_string())
    );
    // Mixed-script look-alike that also drops a letter: Cyrillic "а" for
    // "a" plus a missing "k" ("hdfcbаnk.net" -> "hdfcbаn.net").
    assert!(matches!(
        validator.verify_sender("alerts@hdfcb\u{0430}n.net", None),
        SenderVerificationResult::SpoofReject(_)
    ));
}

/// True nesting attacks (the verified domain as a substring, NOT at the
/// suffix position) must still be rejected after the suffix-anchor fix --
/// covered already by `test_spoofed_hdfc_sender_rejected`'s
/// "hdfcbank.net.scammer.com" case; this adds a second shape (verified
/// domain in the middle of a longer random-looking host) for extra
/// confidence the suffix/substring split didn't weaken detection.
#[test]
fn test_nested_verified_domain_not_at_suffix_still_rejected() {
    let validator = SenderValidator::new();
    let result = validator.verify_sender("alerts@hdfcbank.net-secure-login.ru", None);
    match result {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Suspicious domain containing"));
        }
        other => panic!("Expected SpoofReject, got {:?}", other),
    }
}

/// Length-normalized Damerau-Levenshtein catches a 3-edit typo on a long
/// domain ("unionbankofindia.bank.in", 24 chars) that the old flat
/// `dist <= 2` threshold would have missed entirely (distance here is 3),
/// even though the two domains are 87.5% similar -- an obvious typosquat at
/// this length.
#[test]
fn test_long_domain_typosquat_missed_by_old_flat_threshold_now_caught() {
    let validator = SenderValidator::new();
    let result = validator.verify_sender("alerts@xnionbanqofindiaebank.in", None);
    match result {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Typo-squatted domain"));
        }
        other => panic!("Expected SpoofReject, got {:?}", other),
    }
}

/// UTS39 skeleton-based homoglyph detection covers confusables outside the
/// old 11-character hand list (Cyrillic + one Roman numeral only) -- Greek
/// small letter omicron (U+03BF) standing in for Latin "o" in "onlinesbi.com"
/// is a classic confusable the old hand-rolled map never included.
#[test]
fn test_greek_homoglyph_domain_rejected() {
    let validator = SenderValidator::new();
    let result = validator.verify_sender("alerts@\u{03bf}nlinesbi.com", None);
    match result {
        SenderVerificationResult::SpoofReject(reason) => {
            assert!(reason.contains("Homoglyph"));
        }
        other => panic!("Expected SpoofReject, got {:?}", other),
    }
}

#[test]
fn test_invalid_email_format() {
    let validator = SenderValidator::new();

    let result = validator.verify_sender("not_an_email", None);
    match result {
        SenderVerificationResult::UnverifiedReject(reason) => {
            assert!(reason.contains("Invalid email format"));
        }
        _ => panic!("Expected UnverifiedReject"),
    }
}

// ── sender_bank_overrides: Gate 1's relabel layer ────────────────────────────
//
// The security property under test is that an override can only ever change the
// *name* on an acceptance, never turn a rejection into one. A "wrong bank"
// report answers "which bank is this?"; treating it as an answer to "is this
// sender safe?" would turn a one-tap naming fix into a domain whitelist.

use crate::db::sender_bank_overrides::SenderBankOverride;
use crate::ingestion::message_processor::MessageProcessor;

fn override_for(domain: &str, bank: &str) -> SenderBankOverride {
    SenderBankOverride {
        id: "o1".to_string(),
        domain: domain.to_string(),
        bank_name: bank.to_string(),
        display_name: None,
        status: "active".to_string(),
        created_at: None,
    }
}

#[test]
fn an_override_relabels_a_verified_transaction_sender() {
    let result = MessageProcessor::apply_bank_override(
        SenderVerificationResult::VerifiedTransactionCandidate("HDFC Bank".to_string()),
        "alerts.example.net",
        &[override_for("alerts.example.net", "Kotak Bank")],
    );
    assert_eq!(
        result,
        SenderVerificationResult::VerifiedTransactionCandidate("Kotak Bank".to_string())
    );
}

#[test]
fn an_override_relabels_a_verified_statement_sender_too() {
    let result = MessageProcessor::apply_bank_override(
        SenderVerificationResult::VerifiedStatementCandidate("HDFC Bank".to_string()),
        "stmt.example.net",
        &[override_for("stmt.example.net", "Axis Bank")],
    );
    assert_eq!(
        result,
        SenderVerificationResult::VerifiedStatementCandidate("Axis Bank".to_string())
    );
}

/// The security boundary.
#[test]
fn an_override_never_turns_a_rejection_into_an_acceptance() {
    let spoof = MessageProcessor::apply_bank_override(
        SenderVerificationResult::SpoofReject("lookalike".to_string()),
        "hdfcbank.net.evil.com",
        &[override_for("hdfcbank.net.evil.com", "HDFC Bank")],
    );
    assert!(matches!(spoof, SenderVerificationResult::SpoofReject(_)));

    let unverified = MessageProcessor::apply_bank_override(
        SenderVerificationResult::UnverifiedReject("unknown".to_string()),
        "random.com",
        &[override_for("random.com", "HDFC Bank")],
    );
    assert!(matches!(
        unverified,
        SenderVerificationResult::UnverifiedReject(_)
    ));
}

#[test]
fn an_override_never_promotes_noise_to_a_transaction_candidate() {
    let result = MessageProcessor::apply_bank_override(
        SenderVerificationResult::VerifiedNoise,
        "news.example.net",
        &[override_for("news.example.net", "HDFC Bank")],
    );
    assert_eq!(result, SenderVerificationResult::VerifiedNoise);
}

#[test]
fn a_domain_with_no_override_is_untouched() {
    let original = SenderVerificationResult::VerifiedTransactionCandidate("HDFC Bank".to_string());
    let result = MessageProcessor::apply_bank_override(
        original.clone(),
        "alerts.hdfcbank.net",
        &[override_for("other.example.net", "Kotak Bank")],
    );
    assert_eq!(result, original);
}

/// The gate lowercases the domain before matching; the table stores lowercase.
#[test]
fn override_matching_is_case_insensitive() {
    let result = MessageProcessor::apply_bank_override(
        SenderVerificationResult::VerifiedTransactionCandidate("HDFC Bank".to_string()),
        "Alerts.Example.NET",
        &[override_for("alerts.example.net", "Kotak Bank")],
    );
    assert_eq!(
        result,
        SenderVerificationResult::VerifiedTransactionCandidate("Kotak Bank".to_string())
    );
}

/// An unlisted subdomain of a listed bank is still rejected, but labelled as
/// such rather than as a lookalike (audit P3-M): the 2026-11-26 scan rejected
/// mail.hsbc.bank.in and emailers.idfcfirst.bank.in as "Suspicious domain".
#[test]
fn test_unlisted_bank_subdomain_is_rejected_with_its_own_reason() {
    let validator = SenderValidator::new();
    match validator.verify_sender("alerts@mail.hsbc.bank.in", None) {
        SenderVerificationResult::SpoofReject(reason) => {
            assert_eq!(reason, "Unlisted subdomain of hsbc.bank.in");
        }
        other => panic!("Expected SpoofReject, got {:?}", other),
    }
}

/// Marketing subdomains seen reaching extraction in the 2026-11-26 scan are
/// skipped at Gate 1 as noise (audit P3-E); the same banks' alert senders
/// are still accepted.
#[test]
fn marketing_subdomains_are_noise_and_alert_senders_still_pass() {
    let v = SenderValidator::new();
    for marketing in ["offers@offers.sbicard.com", "news@updates.indmoney.com"] {
        assert_eq!(
            v.verify_sender(marketing, None),
            SenderVerificationResult::VerifiedNoise,
            "{marketing}"
        );
    }
    assert!(matches!(
        v.verify_sender("alerts@emailer.sbicard.com", None),
        SenderVerificationResult::VerifiedTransactionCandidate(_)
    ));
    assert!(matches!(
        v.verify_sender("x@transactions.indmoney.com", None),
        SenderVerificationResult::VerifiedTransactionCandidate(_)
    ));
}
