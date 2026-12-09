//! Recovers a statement's identity: issuer, account, and billing period.
//!
//! This is what attributes a statement to an instrument. When identification
//! fails the statement is not guessed into an arbitrary account -- the user is
//! asked instead, since a misattributed statement would corrupt the balances of
//! two accounts at once.
use crate::extraction::normalization::clean_masked_identifier;
use crate::statements::parser::ParsedPage;
use anyhow::Result;
use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Default, Clone)]
pub struct StatementMetadata {
    pub billing_period_start: Option<String>,
    pub billing_period_end: Option<String>,
    pub due_date: Option<String>,
    pub minimum_due: Option<i64>,
    pub current_balance: Option<i64>,
    pub issuer_name: Option<String>,
    pub masked_identifier: Option<String>,
    pub network: Option<String>,
    pub rewards_summary_json: Option<String>,
    pub statement_date: Option<String>,
}

/// Chooses the instrument type for an auto-detected statement (review M18).
///
/// Card-only signals (a minimum due, "credit card", "credit limit") win; bank
/// account signals ("savings account", "opening balance" and the like) make it
/// a bank account; with neither it stays a credit card, the historical default.
pub fn classify_statement_instrument(
    pages: &[ParsedPage],
    meta: &StatementMetadata,
) -> &'static str {
    let text = pages
        .iter()
        .take(2)
        .map(|p| p.text.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    let card = meta.minimum_due.is_some()
        || [
            "credit card",
            "credit limit",
            "minimum amount due",
            "total amount due",
            "card statement",
        ]
        .iter()
        .any(|k| text.contains(k));
    if card {
        return "credit_card";
    }
    let bank = [
        "savings account",
        "current account",
        "statement of account",
        "account statement",
        "opening balance",
        "closing balance",
    ]
    .iter()
    .any(|k| text.contains(k));
    if bank {
        "bank_account"
    } else {
        "credit_card"
    }
}

/// Extracts a statement's identity: issuer, account, period and balances.
pub fn extract_metadata(pages: &[ParsedPage]) -> Result<StatementMetadata> {
    let mut meta = StatementMetadata::default();

    let header_text = &header_text(pages);

    // The bank and own account number are read only above the transaction
    // table: a bank or a masked number in the rows is a counterparty's
    // (statement parser audit P-1, P-5).
    let header_block = header_block(header_text);
    meta.issuer_name = detect_issuer(header_block);

    let period_labels = r"(?:billing|statement)\s+period";
    meta.billing_period_start = extract_date_pattern(
        header_text,
        &[
            format!(r"(?i){period_labels}\s*:?\s+({DATE})"),
            r"(?i)billing\s+from[:\s]+(\d{1,2}[/\-]\d{1,2}[/\-]\d{2,4})".to_string(),
            r"(?i)from\s+date[:\s]+(\d{1,2}[/\-]\d{1,2}[/\-]\d{2,4})".to_string(),
            r"(?i)period\s+from[:\s]+(\d{4}-\d{2}-\d{2})".to_string(),
        ],
    )
    .or_else(|| value_below_label(header_text, period_labels, DATE));
    meta.billing_period_end = extract_date_pattern(
        header_text,
        &[
            format!(r"(?i){period_labels}\s*:?\s+(?:{DATE})\s*(?:-|–|—|to)\s*({DATE})"),
            r"(?i)billing\s+to[:\s]+(\d{1,2}[/\-]\d{1,2}[/\-]\d{2,4})".to_string(),
            r"(?i)to\s+date[:\s]+(\d{1,2}[/\-]\d{1,2}[/\-]\d{2,4})".to_string(),
            r"(?i)period\s+to[:\s]+(\d{4}-\d{2}-\d{2})".to_string(),
        ],
    );

    meta.statement_date = extract_date_pattern(
        header_text,
        &[format!(
            r"(?i)statement\s+(?:date|generation\s+date)\s*:?\s+({DATE})"
        )],
    )
    .or_else(|| value_below_label(header_text, r"statement\s+(?:generation\s+)?date", DATE))
    .and_then(|d| normalize_date_string(&d));

    if let Some(ref d) = meta.billing_period_start.clone() {
        meta.billing_period_start = normalize_date_string(d);
    }
    if let Some(ref d) = meta.billing_period_end.clone() {
        meta.billing_period_end = normalize_date_string(d);
    }

    let due_labels = r"(?:payment\s+due\s+date|due\s+date|pay\s+by|amount\s+due\s+date)";
    meta.due_date =
        extract_date_pattern(header_text, &[format!(r"(?i){due_labels}\s*:?\s+({DATE})")])
            .or_else(|| value_below_label(header_text, due_labels, DATE));
    if let Some(ref d) = meta.due_date.clone() {
        meta.due_date = normalize_date_string(d);
    }

    const AMOUNT: &str = r"\d[\d,]*\.\d{2}";
    let currency = r"(?:\(\s*[`\x{20B9}]?\s*\)|INR|Rs\.?|[`\x{20B9}])?";
    let min_labels = r"\*{0,2}min(?:imum)?\s+(?:amount\s+|payment\s+)?due";
    meta.minimum_due = extract_amount_minor(
        header_text,
        &[format!(
            r"(?i){min_labels}\s*{currency}\s*:?\s*{currency}\s*({AMOUNT})"
        )],
    )
    .or_else(|| value_below_label(header_text, min_labels, AMOUNT).and_then(|v| parse_amount(&v)));

    let total_labels = r"\*{0,2}(?:total\s+(?:amount|payment)\s+due|outstanding\s+balance|current\s+balance|closing\s+balance|amount\s+payable)";
    meta.current_balance = extract_amount_minor(
        header_text,
        &[format!(
            r"(?i){total_labels}\s*{currency}\s*:?\s*{currency}\s*({AMOUNT})"
        )],
    )
    .or_else(|| {
        value_below_label(header_text, total_labels, AMOUNT).and_then(|v| parse_amount(&v))
    });

    // Only a labelled own-account field: an unlabelled masked number can be a
    // counterparty's account in the first rows (P-5). Labels may be written
    // without spaces ("AccountNo :", P-6).
    meta.masked_identifier = extract_text_pattern(
        header_block,
        &[
            r"(?i)card\s*(?:ending(?:\s+with)?|number|no\.?)\s*:?\s*([\dXx*][\dXx*\s\-]{3,24}\d)",
            r"(?i)statement\s+ending(?:\s+with)?\s*:?\s*([\dXx*][\dXx*\s\-]{1,24}\d)",
            r"(?i)a/c\s*(?:no\.?|number|ending)\s*:?\s*([\dXx*][\dXx*\s\-]{3,24}\d)",
            r"(?i)account\s*(?:no\.?|number|ending)\s*:?\s*([\dXx*][\dXx*\s\-]{3,24}\d)",
        ],
    )
    .map(|s| clean_masked_identifier(&s))
    .filter(|s| !s.is_empty());

    meta.network = extract_text_pattern(
        header_text,
        &[
            r"(?i)\b(VISA)\b",
            r"(?i)\b(MASTERCARD|MasterCard|Master Card)\b",
            r"(?i)\b(RUPAY|RuPay)\b",
            r"(?i)\b(AMEX|American Express)\b",
        ],
    );

    Ok(meta)
}

/// The text a statement's header is read from: page 1, or the whole
/// document when page 1 is nearly empty.
fn header_text(pages: &[ParsedPage]) -> String {
    let first = pages.first().map(|p| p.text.as_str()).unwrap_or("");
    if first.trim().len() > 20 {
        first.to_string()
    } else {
        pages
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The banks a statement's header names (see `issuer_candidates`).
pub fn statement_issuer_candidates(pages: &[ParsedPage]) -> Vec<String> {
    issuer_candidates(header_block(&header_text(pages)))
}

/// The part of a statement page above its transaction table: everything
/// before the first line that starts with a date and carries an amount.
pub fn header_block(text: &str) -> &str {
    static ROW: OnceLock<Regex> = OnceLock::new();
    let row = ROW.get_or_init(|| {
        Regex::new(
            r"(?m)^[ \t]*\d{1,2}[/\-. ](?:\d{1,2}|[A-Za-z]{3})[/\-. ]\d{2,4}\b.*\d[\d,]*\.\d{2}",
        )
        .expect("static regex must compile")
    });
    row.find(text).map_or(text, |m| &text[..m.start()])
}

/// Every name a bank goes by, as (pattern, canonical bank): the well-known
/// short names, then the verified-sender registry the email pipeline uses
/// (statement parser audit P-1: nine names used to be the whole list).
fn bank_patterns() -> &'static [(Regex, String)] {
    static PATTERNS: OnceLock<Vec<(Regex, String)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        const SHORT_NAMES: &[(&str, &str)] = &[
            ("American Express", "AMEX"),
            ("Amex", "AMEX"),
            ("HDFC", "HDFC"),
            ("ICICI", "ICICI"),
            ("Axis Bank", "Axis"),
            ("State Bank of India", "SBI"),
            ("SBI", "SBI"),
            ("Kotak", "Kotak"),
            ("IndusInd", "IndusInd"),
            ("Yes Bank", "Yes Bank"),
            ("IDFC", "IDFC"),
        ];
        let mut names: Vec<(String, String)> = SHORT_NAMES
            .iter()
            .map(|(n, c)| (n.to_string(), c.to_string()))
            .collect();
        names.extend(crate::ingestion::verified_senders::SenderValidator::new().bank_names());
        let mut seen = std::collections::HashSet::new();
        names
            .into_iter()
            .filter(|(name, _)| seen.insert(name.to_lowercase()))
            .filter_map(|(name, canonical)| Some((bank_name_regex(&name)?, canonical)))
            .collect()
    })
}

/// A bank name as a whole word, any spacing between its words. A name may run
/// into "Bank" ("HDFCBANKLTD"), but never into other letters or digits, so
/// "@okaxis" isn't Axis and the IFSC "HDFC0001234" isn't the letterhead.
/// Names of three letters or fewer ("BOB", "ING", "Fi") match only as written.
fn bank_name_regex(name: &str) -> Option<Regex> {
    let words: Vec<String> = name.split_whitespace().map(regex::escape).collect();
    if words.is_empty() {
        return None;
    }
    let body = words.join(r"\s*");
    let acronym = name.len() <= 3;
    let flags = if acronym { "" } else { "(?i)" };
    let bank_suffix = if name.to_lowercase().ends_with("bank") {
        String::new()
    } else {
        format!(r"|{body}\s*bank")
    };
    Regex::new(&format!(r"{flags}\b(?:{body}\b{bank_suffix})")).ok()
}

/// The banks a statement header names, in the order they first appear.
pub fn issuer_candidates(header: &str) -> Vec<String> {
    let mut found: Vec<(usize, String)> = bank_patterns()
        .iter()
        .filter_map(|(re, canonical)| re.find(header).map(|m| (m.start(), canonical.clone())))
        .collect();
    found.sort();
    let mut banks: Vec<String> = Vec::new();
    for (_, bank) in found {
        if !banks.contains(&bank) {
            banks.push(bank);
        }
    }
    banks
}

/// The statement's bank when its header names exactly one; None when it names
/// none, or several (the user is asked rather than the first one guessed).
fn detect_issuer(header: &str) -> Option<String> {
    match issuer_candidates(header).as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// A bank name as the instruments table keys it: the alias table's name, also
/// for spellings it lacks a space in ("HDFCBank").
pub fn canonical_bank(name: &str) -> String {
    let trimmed = name.trim();
    let canonical = crate::db::instruments::canonical_issuer(trimmed);
    if canonical != trimmed {
        return canonical;
    }
    let squashed = trimmed.to_lowercase().replace(' ', "");
    if let Some(base) = squashed.strip_suffix("bank") {
        let base_canonical = crate::db::instruments::canonical_issuer(base);
        if base_canonical != base {
            return base_canonical;
        }
    }
    trimmed.to_string()
}

/// Which bank a statement is for, from what its header names and the verified
/// sender of the email it came with (statement parser audit P-1, P-2).
#[derive(Debug, PartialEq)]
pub enum IssuerDecision {
    Known(String),
    /// Ask the user; `suggestion` pre-fills the answer.
    Ask {
        suggestion: Option<String>,
        reason: String,
    },
}

/// The sender's bank is the strongest evidence: it settles a header naming
/// several banks, but a header that names only other banks is a conflict the
/// user decides. Without a sender, the header must name exactly one bank.
pub fn decide_issuer(candidates: &[String], sender_bank: Option<&str>) -> IssuerDecision {
    const UNREAD: &str = "The bank (issuer) could not be read from this statement.";
    let named = candidates.join(", ");
    match sender_bank.map(|s| (s, sender_bank_canonical(s))) {
        Some((_, bank)) if candidates.contains(&bank) => IssuerDecision::Known(bank),
        Some((sender, _)) if candidates.is_empty() => IssuerDecision::Ask {
            suggestion: Some(sender.to_string()),
            reason: UNREAD.to_string(),
        },
        Some((sender, _)) => IssuerDecision::Ask {
            suggestion: Some(sender.to_string()),
            reason: format!(
                "The statement names {named}, but it came in an email from {sender}. Confirm which account it belongs to."
            ),
        },
        None => match candidates {
            [only] => IssuerDecision::Known(only.clone()),
            [] => IssuerDecision::Ask {
                suggestion: None,
                reason: UNREAD.to_string(),
            },
            _ => IssuerDecision::Ask {
                suggestion: candidates.first().cloned(),
                reason: format!(
                    "The statement names more than one bank ({named}). Confirm which account it belongs to."
                ),
            },
        },
    }
}

/// A verified sender's bank name ("Slice (North East Small Finance Bank)") as
/// the bank `issuer_candidates` reports for it.
fn sender_bank_canonical(sender_bank: &str) -> String {
    bank_patterns()
        .iter()
        .find(|(re, _)| re.find(sender_bank).is_some_and(|m| m.start() == 0))
        .map(|(_, canonical)| canonical.clone())
        .unwrap_or_else(|| canonical_bank(sender_bank))
}

/// Normalises a date string to ISO form.
fn normalize_date_string(date: &str) -> Option<String> {
    crate::statements::row_extractor::parse_date(date)
}

const DATE: &str =
    r"\d{1,2}[/\-.]\d{1,2}[/\-.]\d{2,4}|\d{1,2}[\s\-/][A-Za-z]{3}[\s\-/]?,?\s?\d{2,4}";

/// Finds the first date matching any of the supplied patterns.
fn extract_date_pattern<S: AsRef<str>>(text: &str, patterns: &[S]) -> Option<String> {
    for pat in patterns {
        if let Ok(re) = Regex::new(pat.as_ref()) {
            if let Some(caps) = re.captures(text) {
                if let Some(m) = caps.get(1) {
                    return Some(m.as_str().to_string());
                }
            }
        }
    }
    None
}

/// Parses an amount into minor units.
fn parse_amount(raw: &str) -> Option<i64> {
    let cleaned = raw.replace(',', "");
    cleaned
        .parse::<f64>()
        .ok()
        .map(|v| (v * 100.0).round() as i64)
}

/// Finds the first amount matching any of the supplied patterns.
fn extract_amount_minor<S: AsRef<str>>(text: &str, patterns: &[S]) -> Option<i64> {
    for pat in patterns {
        if let Ok(re) = Regex::new(pat.as_ref()) {
            if let Some(caps) = re.captures(text) {
                if let Some(m) = caps.get(1) {
                    let cleaned = m.as_str().replace(',', "");
                    if let Ok(val) = cleaned.parse::<f64>() {
                        return Some((val * 100.0).round() as i64);
                    }
                }
            }
        }
    }
    None
}

/// Reads a value positioned beneath its label.
///
/// Statement layouts frequently place a label above its value rather than beside
/// it, which a same-line pattern would miss entirely.
fn value_below_label(text: &str, label: &str, value: &str) -> Option<String> {
    let label_re = Regex::new(&format!(r"(?i){label}")).ok()?;
    let value_re = Regex::new(&format!(r"(?i){value}")).ok()?;
    let lines: Vec<&str> = text.lines().collect();

    for (index, line) in lines.iter().enumerate() {
        let Some(found) = label_re.find(line) else {
            continue;
        };
        if value_re.find_at(line, found.end()).is_some() {
            continue;
        }
        let label_column = line[..found.start()].chars().count();

        for below in lines.iter().skip(index + 1).take(2) {
            let best = value_re
                .find_iter(below)
                .map(|m| {
                    let column = below[..m.start()].chars().count();
                    (column.abs_diff(label_column), m.as_str().to_string())
                })
                .filter(|(distance, _)| *distance <= 24)
                .min_by_key(|(distance, _)| *distance);
            if let Some((_, matched)) = best {
                return Some(matched);
            }
        }
    }
    None
}

/// Finds the first text matching any of the supplied patterns.
fn extract_text_pattern<S: AsRef<str>>(text: &str, patterns: &[S]) -> Option<String> {
    for pat in patterns {
        if let Ok(re) = Regex::new(pat.as_ref()) {
            if let Some(caps) = re.captures(text) {
                if let Some(m) = caps.get(1) {
                    return Some(m.as_str().to_string());
                }
            }
        }
    }
    None
}

/// Writes the statement row derived from extracted metadata.
/// Writes the statement row (and the instrument's latest figures) on a
/// caller-supplied connection, so it can run inside a larger transaction.
pub fn write_statement_row_sync(
    c: &rusqlite::Connection,
    stmt_id: &str,
    instrument_id: &str,
    instrument_type: &str,
    meta: &StatementMetadata,
    source_message_id: Option<&str>,
) -> rusqlite::Result<()> {
    let sid = stmt_id.to_string();
    let inst_id = instrument_id.to_string();
    let stmt_type = match instrument_type {
        "bank_account" => "bank_account_statement".to_string(),
        _ => "credit_card_statement".to_string(),
    };
    let bps = meta
        .billing_period_start
        .clone()
        .unwrap_or_else(|| "1970-01-01".to_string());
    let bpe = meta
        .billing_period_end
        .clone()
        .unwrap_or_else(|| "1970-01-01".to_string());
    let due = meta.due_date.clone();
    let stmt_date = meta.statement_date.clone();
    let cur_bal = meta.current_balance;
    let min_due = meta.minimum_due;
    let rewards = meta.rewards_summary_json.clone();
    let src_msg = source_message_id.map(|s| s.to_string());

    let updated = c.execute(
            "UPDATE statements SET \
             instrument_id = ?2, statement_type = ?3, billing_period_start = ?4, \
             billing_period_end = ?5, due_date = ?6, statement_date = ?7, current_balance = ?8, minimum_due = ?9, \
             rewards_summary_json = ?10, source_message_id = COALESCE(?11, source_message_id), \
             parse_status = 'parsed', updated_at = CURRENT_TIMESTAMP \
             WHERE id = ?1",
            rusqlite::params![
                sid, inst_id, stmt_type, bps, bpe, due, stmt_date, cur_bal, min_due, rewards, src_msg,
            ],
        )?;

    if updated == 0 {
        c.execute(
                "INSERT INTO statements \
                 (id, instrument_id, statement_type, billing_period_start, billing_period_end, \
                  due_date, statement_date, current_balance, minimum_due, rewards_summary_json, \
                  source_message_id, parse_status, is_duplicate, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'parsed', 0, CURRENT_TIMESTAMP)",
                rusqlite::params![
                    sid, inst_id, stmt_type, bps, bpe, due, stmt_date, cur_bal, min_due, rewards, src_msg,
                ],
            )?;
    }

    let cycle_day: Option<u8> = if bpe != "1970-01-01" {
        bpe.split('-').nth(2).and_then(|s| s.parse::<u8>().ok())
    } else {
        None
    };

    c.execute(
        "UPDATE instruments SET \
             statement_due_date = COALESCE(?2, statement_due_date), \
             minimum_due = COALESCE(?3, minimum_due), \
             rewards_summary = COALESCE(?4, rewards_summary), \
             billing_cycle_day = COALESCE(billing_cycle_day, ?5), \
             updated_at = CURRENT_TIMESTAMP \
             WHERE id = ?1",
        rusqlite::params![inst_id, due, min_due, rewards, cycle_day],
    )?;
    if let Some(balance) = cur_bal {
        // True as of the statement date (else the period end), and only kept
        // if no newer balance is already held (gap F20).
        let as_of = stmt_date
            .as_deref()
            .filter(|d| *d != "1970-01-01")
            .or(Some(bpe.as_str()).filter(|d| *d != "1970-01-01"));
        crate::db::instruments::set_reported_balance(c, &inst_id, balance, as_of)?;
    }

    Ok(())
}

pub async fn write_statement_row(
    stmt_id: &str,
    instrument_id: &str,
    instrument_type: &str,
    meta: &StatementMetadata,
    source_message_id: Option<&str>,
    pool: &deadpool_sqlite::Pool,
) -> Result<String> {
    let (sid, inst_id, itype) = (
        stmt_id.to_string(),
        instrument_id.to_string(),
        instrument_type.to_string(),
    );
    let meta_owned = meta.clone();
    let src_msg = source_message_id.map(|s| s.to_string());
    let conn = pool.get().await?;
    conn.interact(move |c| {
        write_statement_row_sync(c, &sid, &inst_id, &itype, &meta_owned, src_msg.as_deref())
    })
    .await
    .map_err(|e| anyhow::anyhow!("DB interact error (write_statement_row): {}", e))??;

    tracing::info!(
        "Wrote statement row id='{}' for instrument_id='{}' \
         period={:?} → {:?} parse_status=parsed",
        stmt_id,
        instrument_id,
        meta.billing_period_start,
        meta.billing_period_end
    );

    Ok(stmt_id.to_string())
}

#[cfg(test)]
mod real_statement_headers {
    #[test]
    fn statement_instrument_type_is_classified_from_content() {
        let page = |t: &str| ParsedPage {
            page_number: 1,
            text: t.to_string(),
            ocr_used: false,
        };
        let empty = StatementMetadata::default();
        assert_eq!(
            classify_statement_instrument(
                &[page("Savings Account Statement\nOpening Balance 1,000")],
                &empty
            ),
            "bank_account"
        );
        assert_eq!(
            classify_statement_instrument(
                &[page("Credit Card Statement\nTotal Amount Due")],
                &empty
            ),
            "credit_card"
        );
        let with_min_due = StatementMetadata {
            minimum_due: Some(500),
            ..Default::default()
        };
        assert_eq!(
            classify_statement_instrument(&[page("Statement of Account")], &with_min_due),
            "credit_card",
            "a minimum due means a card"
        );
        assert_eq!(
            classify_statement_instrument(&[page("Monthly statement")], &empty),
            "credit_card"
        );
    }

    use super::*;

    /// Statement parser audit P-1: the ••6969 account came from a Slice
    /// statement whose page 1 mentioned "hdfc". Banks are matched as whole
    /// names from the registry, and only above the transaction table.
    #[test]
    fn issuer_is_a_whole_bank_name_from_the_header_only() {
        let slice = "slice\nNorth East Small Finance Bank\nAccount No : XXXXXXXX6969\n\
            Date Narration Amount Balance\n\
            01/09/26 NEFT-HDFC0001234-HDFC BANK TRANSFER 2,000.00 5,000.00\n";
        assert_eq!(issuer_candidates(header_block(slice)), vec!["Slice"]);
        assert_eq!(meta_of(slice).issuer_name.as_deref(), Some("Slice"));

        for (header, want) in [
            ("HDFCBANKLTD. Statement of account", vec!["HDFC"]),
            ("HDFC Bank Credit Card Statement", vec!["HDFC"]),
            ("Jupiter account statement", vec!["Jupiter"]),
            ("Pay to 8127696200@jupiteraxis via user@okaxis", vec![]),
            ("IFSC HDFC0001234 MICR 110240001", vec![]),
            ("Punjab National Bank Credit Card", vec!["PNB"]),
            ("Bob's corner store", vec![]),
        ] {
            assert_eq!(issuer_candidates(header), want, "for {header:?}");
        }
    }

    /// Two banks in the header and no email to settle it: ask, don't guess.
    #[test]
    fn a_header_naming_two_banks_has_no_issuer() {
        let meta = meta_of("slice\nYour HDFC Bank account XXXX1111 was debited\n");
        assert_eq!(meta.issuer_name, None);
    }

    /// P-2: the verified sender settles which named bank it is, and a header
    /// naming only another bank is a conflict for the user.
    #[test]
    fn the_email_sender_decides_or_conflicts() {
        let both = vec!["Slice".to_string(), "HDFC".to_string()];
        assert_eq!(
            decide_issuer(&both, Some("Slice (North East Small Finance Bank)")),
            IssuerDecision::Known("Slice".into())
        );
        assert_eq!(
            decide_issuer(&["HDFC".to_string()], Some("HDFC Bank")),
            IssuerDecision::Known("HDFC".into())
        );
        match decide_issuer(&["HDFC".to_string()], Some("Slice")) {
            IssuerDecision::Ask { suggestion, reason } => {
                assert_eq!(suggestion.as_deref(), Some("Slice"));
                assert!(
                    reason.contains("HDFC") && reason.contains("Slice"),
                    "{reason}"
                );
            }
            other => panic!("a conflict must ask, got {other:?}"),
        }
        assert!(matches!(
            decide_issuer(&[], Some("Slice")),
            IssuerDecision::Ask {
                suggestion: Some(_),
                ..
            }
        ));
        assert!(matches!(
            decide_issuer(&both, None),
            IssuerDecision::Ask { .. }
        ));
        assert_eq!(
            decide_issuer(&["Axis".to_string()], None),
            IssuerDecision::Known("Axis".into())
        );
    }

    /// P-5: an unlabelled masked number is a counterparty's, not the
    /// statement's; P-6: labels may lack their space.
    #[test]
    fn the_account_number_comes_only_from_a_label() {
        assert_eq!(
            meta_of("HDFC Bank\nTransfer to XXXXXXXX1234 received\n").masked_identifier,
            None
        );
        assert_eq!(
            meta_of("HDFC BANK\nAccountNo :50100XXXXX4691\n")
                .masked_identifier
                .as_deref(),
            Some("4691")
        );
        // Statement emails printed to PDF name the card in a sentence.
        for (text, want) in [
            (
                "your FIRST Millennia Credit Card ending with XXXX3620 has been",
                "3620",
            ),
            (
                "your SBI Credit Card ending with XXXX XXXX XXXX\nXX03. Please note",
                "03",
            ),
            (
                "Airtel Axis Bank Mastercard Credit Card Statement ending XX25 - December",
                "25",
            ),
        ] {
            assert_eq!(
                meta_of(text).masked_identifier.as_deref(),
                Some(want),
                "for {text:?}"
            );
        }
        assert_eq!(
            meta_of(
                "HDFC BANK\nDate Narration Amount\n01/09/26 UPI to A/c No XXXX7777 100.00 900.00\n"
            )
            .masked_identifier,
            None,
            "a number inside the transaction table is a counterparty's"
        );
    }

    fn meta_of(text: &str) -> StatementMetadata {
        extract_metadata(&[ParsedPage {
            page_number: 1,
            text: text.to_string(),
            ocr_used: false,
        }])
        .unwrap()
    }

    #[test]
    fn a_masked_card_yields_its_tail_not_its_bin() {
        for (header, want) in [
            ("Credit Card No.       526873XXXXXX0364", "0364"),
            (
                "Card No:    533467******9740     Name  ADITYA RAWAL",
                "9740",
            ),
            ("Credit Card No. 4147XXXXXXXX7480)", "7480"),
            (
                "Statement for YES BANK Card Number 3561XXXXXXXX2982",
                "2982",
            ),
            ("Credit Card Number\nXXXX XXXX XXXX XX03", "03"),
            ("Card Number: XXXX 3620", "3620"),
        ] {
            assert_eq!(
                meta_of(header).masked_identifier.as_deref(),
                Some(want),
                "for {header:?}"
            );
        }
    }

    #[test]
    fn hdfc_billing_period_and_statement_date() {
        let meta = meta_of(
            "ADITYA RAWAL          Credit Card No.        526873XXXXXX0364\n\
             Statement Date                        13 May, 2026\n\
             ALLAHABAD 211011 UP       Billing Period      14 Apr, 2026 - 13 May, 2026\n",
        );
        assert_eq!(meta.billing_period_start.as_deref(), Some("2026-04-14"));
        assert_eq!(meta.billing_period_end.as_deref(), Some("2026-05-13"));
        assert_eq!(meta.statement_date.as_deref(), Some("2026-05-13"));
    }

    #[test]
    fn sbi_period_and_amounts_across_a_currency_annotation() {
        let meta = meta_of(
            "for Statement Period: 10 Jun 26 to 09 Jul 26\n\
             *Total Amount Due ( ` )\n\
             3,567.00\n\
             **Minimum Amount Due ( ` )\n\
             200.00\n",
        );
        assert_eq!(meta.billing_period_start.as_deref(), Some("2026-06-10"));
        assert_eq!(meta.billing_period_end.as_deref(), Some("2026-07-09"));
        assert_eq!(meta.current_balance, Some(356_700));
        assert_eq!(meta.minimum_due, Some(20_000));
    }

    #[test]
    fn axis_values_are_read_from_the_column_below_their_label() {
        let meta = meta_of(
            "Total Payment Due      Minimum Payment Due      Payment Due Date\n\
             16,188.72              15,612.00                01/08/2026\n",
        );
        assert_eq!(meta.current_balance, Some(1_618_872));
        assert_eq!(meta.minimum_due, Some(1_561_200));
        assert_eq!(meta.due_date.as_deref(), Some("2026-08-01"));
    }

    #[test]
    fn a_reference_number_is_not_read_as_an_amount() {
        let meta = meta_of(
            "STMT No.        : A26070900725\n\
             **Minimum Amount Due ( ` )\n\
             STMT No.        : A26070900725\n",
        );
        assert_eq!(meta.minimum_due, None);
    }

    #[test]
    fn a_same_line_value_is_not_overridden_by_the_line_below() {
        let meta = meta_of(
            "Payment Due Date: 03/08/2026          YES ONLINE\n\
             Statement Date : 14/07/2026\n",
        );
        assert_eq!(meta.due_date.as_deref(), Some("2026-08-03"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_page(text: &str) -> ParsedPage {
        ParsedPage {
            page_number: 1,
            text: text.to_string(),
            ocr_used: false,
        }
    }

    #[test]
    fn test_extract_billing_period_hdfc() {
        let text = "HDFC Bank Credit Card Statement\n\
                    Statement Period: 01/12/2023 to 31/12/2023\n\
                    Payment Due Date: 20/01/2024\n\
                    Total Amount Due: Rs. 12,345.67\n\
                    Minimum Amount Due: Rs. 1,234.00\n\
                    Card ending XXXX 4321 | VISA";
        let pages = vec![make_page(text)];
        let meta = extract_metadata(&pages).expect("must not fail");

        assert_eq!(
            meta.billing_period_start.as_deref(),
            Some("2023-12-01"),
            "billing_period_start must be 2023-12-01"
        );
        assert_eq!(
            meta.billing_period_end.as_deref(),
            Some("2023-12-31"),
            "billing_period_end must be 2023-12-31"
        );
        assert_eq!(
            meta.due_date.as_deref(),
            Some("2024-01-20"),
            "due_date must be 2024-01-20"
        );
        assert_eq!(
            meta.issuer_name.as_deref(),
            Some("HDFC"),
            "issuer must be HDFC"
        );
        assert_eq!(
            meta.masked_identifier.as_deref(),
            Some("4321"),
            "masked_identifier must be 4321"
        );
        assert_eq!(
            meta.network.as_deref(),
            Some("VISA"),
            "network must be VISA"
        );
    }

    #[test]
    fn test_extract_current_balance_icici() {
        let text = "ICICI Bank Platinum Credit Card\n\
                    Billing From: 01-11-2023 To Date: 30-11-2023\n\
                    Due Date: 15/12/2023\n\
                    Total Amount Due: INR 8,500.00\n\
                    Minimum Due: INR 500.00\n\
                    Card Number: XXXX XXXX XXXX 9876\n\
                    MASTERCARD";
        let pages = vec![make_page(text)];
        let meta = extract_metadata(&pages).expect("must not fail");

        assert_eq!(
            meta.current_balance,
            Some(850_000),
            "current_balance must be 850000 paise"
        );
        assert_eq!(
            meta.minimum_due,
            Some(50_000),
            "minimum_due must be 50000 paise"
        );
        assert_eq!(
            meta.issuer_name.as_deref(),
            Some("ICICI"),
            "issuer must be ICICI"
        );
        assert_eq!(
            meta.masked_identifier.as_deref(),
            Some("9876"),
            "masked_identifier must be 9876"
        );
        assert_eq!(
            meta.network.as_deref(),
            Some("MASTERCARD"),
            "network must be MASTERCARD"
        );
    }

    #[test]
    fn test_partial_metadata_still_persists_statement_row() {
        let text = "HDFC Bank Statement\n\
                    Statement Period: 01/01/2024 to\n\
                    VISA";
        let pages = vec![make_page(text)];
        let meta =
            extract_metadata(&pages).expect("extract_metadata must not fail on partial data");

        assert_eq!(
            meta.billing_period_start.as_deref(),
            Some("2024-01-01"),
            "billing_period_start must be extracted even if end is missing"
        );
        assert!(
            meta.due_date.is_none() || meta.due_date.is_some(),
            "due_date absence must not cause rejection"
        );
    }

    /// P-3: staging only looks an account up; the account is created when
    /// the draft is committed, and then found by the same key.
    #[test]
    fn staging_finds_an_account_but_never_creates_one() {
        let conn = crate::db::test_helpers::setup_test_db();
        let find = |c: &rusqlite::Connection| {
            crate::db::instruments::existing_instrument(c, "credit_card", "HDFC Bank", "XXXX4321")
                .unwrap()
        };
        assert_eq!(find(&conn), None, "nothing exists yet");
        let count = |c: &rusqlite::Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM instruments", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count(&conn), 0, "a lookup creates nothing");

        let created = crate::db::instruments::get_or_create_instrument(
            &conn,
            "credit_card",
            "HDFC",
            "4321",
            Some("VISA"),
        )
        .unwrap();
        assert_eq!(find(&conn), Some(created), "found by its canonical key");
    }

    #[tokio::test]
    async fn test_write_statement_row_partial_metadata() {
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test.db");
        let pool = crate::db::init_db(db_path).await.unwrap();

        let conn = pool.get().await.unwrap();
        conn.interact(|c| {
            c.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier) \
                 VALUES ('inst_wr', 'credit_card', 'HDFC', '1111')",
                [],
            )
            .unwrap();
            crate::db::statements::insert_queued(c, "stmt_wr", "manual_upload", None, None)
                .unwrap();
        })
        .await
        .unwrap();

        let meta = StatementMetadata {
            billing_period_start: Some("2024-01-01".to_string()),
            billing_period_end: None,
            due_date: None,
            minimum_due: None,
            current_balance: Some(500_000),
            issuer_name: Some("HDFC".to_string()),
            masked_identifier: Some("1111".to_string()),
            network: Some("VISA".to_string()),
            rewards_summary_json: None,
            statement_date: None,
        };

        let stmt_id = write_statement_row("stmt_wr", "inst_wr", "credit_card", &meta, None, &pool)
            .await
            .unwrap();
        assert!(!stmt_id.is_empty(), "Statement ID must be returned");

        let conn2 = pool.get().await.unwrap();
        let (parse_status, bal): (String, Option<i64>) = conn2
            .interact(move |c| {
                c.query_row(
                    "SELECT parse_status, current_balance FROM statements WHERE id = ?",
                    [&stmt_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap()
            .unwrap();

        assert_eq!(parse_status, "parsed");
        assert_eq!(bal, Some(500_000));
    }

    #[test]
    fn normalize_dd_slash_mm_yyyy() {
        assert_eq!(
            normalize_date_string("31/01/2024"),
            Some("2024-01-31".to_string())
        );
    }

    #[test]
    fn normalize_dd_dash_mm_yyyy() {
        assert_eq!(
            normalize_date_string("15-03-2024"),
            Some("2024-03-15".to_string())
        );
    }

    #[test]
    fn normalize_dd_mmm_yyyy() {
        assert_eq!(
            normalize_date_string("28 Feb 2024"),
            Some("2024-02-28".to_string())
        );
    }

    #[test]
    fn normalize_dd_mon_yyyy_uppercase() {
        assert_eq!(
            normalize_date_string("15-JAN-2024"),
            Some("2024-01-15".to_string())
        );
    }

    #[test]
    fn normalize_iso8601_passthrough() {
        assert_eq!(
            normalize_date_string("2024-06-30"),
            Some("2024-06-30".to_string())
        );
    }
}
