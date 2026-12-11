//! Pulls transaction rows out of a reconstructed statement page.
//!
//! Bank-specific parsers handle the layouts that differ enough to need them,
//! with a generic path for the rest. Rows are then mapped to statement entries,
//! the form the reconciliation pipeline consumes.
use crate::statements::parser::ParsedPage;
use anyhow::Result;
use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StatementRow {
    pub transaction_date: String,
    pub merchant_raw: String,
    pub amount_minor: i64,
    pub currency: String,
    pub direction: String,
    pub reference_id: Option<String>,
    pub row_index: usize,
    pub llm_extracted: bool,
    /// The running balance printed after this row, in minor units, when the
    /// balance chain proved this row.
    #[serde(default)]
    pub balance_after_minor: Option<i64>,
    /// What proved the row's amount and direction (statement parser audit
    /// P-12/P-14). Rows saved before this field read back as unproven.
    #[serde(default)]
    pub proof: RowProof,
}

/// What proved a statement row's amount and direction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowProof {
    /// Nothing on the statement decided the direction. It is booked as a debit
    /// until someone checks it, and the review shows it as unproven.
    #[default]
    Unproven,
    /// A Dr/Cr marker or a '+' on the row's line.
    Marker,
    /// The running balance moved from the previous row's by exactly this
    /// amount, in this direction.
    Balance,
    /// Set by the user, in review or by a correction they taught earlier.
    User,
}

/// Extracts transaction rows from a parsed statement.
pub fn extract_rows(pages: &[ParsedPage]) -> Result<Vec<StatementRow>> {
    // One deterministic parser for every bank. The bank-specific parsers it
    // replaced matched none of the owner's real statements (audit F-2).
    let merged_pages: Vec<ParsedPage> = pages
        .iter()
        .map(|p| ParsedPage {
            page_number: p.page_number,
            text: merge_broken_line_boundaries(&p.text),
            ocr_used: p.ocr_used,
        })
        .collect();
    let rows = parse_universal(&merged_pages);
    tracing::info!("Extracted {} statement rows", rows.len());
    Ok(rows)
}

/// Whether a row should be excluded as non-transactional.
///
/// Filters carried-forward balances, totals and interest summaries. These sit in
/// the same table as real transactions and would otherwise be ingested as
/// spending that never happened.
pub(crate) fn is_excluded_row(description: &str) -> bool {
    let d: String = description
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let d = d.as_str();
    d.is_empty()
        || d.contains("opening balance")
        || d.contains("closing balance")
        || d.contains("previous balance")
        || d.contains("brought forward")
        || d.contains("carried forward")
        || d.contains("total transactions")
        || d.contains("grand total")
        || d.contains("sub total")
        || d.contains("subtotal")
        || d.contains("total amount")
        || d.contains("reward point")
        || d.contains("loyalty point")
        || d.contains("payment received")
        || d.contains("payment thank")
        || d.contains("cr limit")
        || d.contains("credit limit")
        || d == "date"
        || d == "description"
        || d == "amount"
        || d == "dr"
        || d == "cr"
        || d.trim().is_empty()
}

/// Parses a statement date in whichever format the bank used.
pub(crate) fn parse_date(s: &str) -> Option<String> {
    use chrono::NaiveDate;
    let s = s.trim();
    let formats = [
        "%d/%m/%y",
        "%d-%m-%y",
        "%d.%m.%y",
        "%d %b %y",
        "%d-%b-%y",
        "%d/%b/%y",
        "%d %b, %y",
        "%d/%m/%Y",
        "%d-%m-%Y",
        "%d.%m.%Y",
        "%d %b %Y",
        "%d-%b-%Y",
        "%d/%b/%Y",
        "%Y-%m-%d",
        "%d %b, %Y",
    ];
    for fmt in &formats {
        if let Ok(d) = NaiveDate::parse_from_str(s, fmt) {
            return Some(d.format("%Y-%m-%d").to_string());
        }
    }
    let upper = s.to_uppercase();
    if let Ok(d) = NaiveDate::parse_from_str(&upper, "%d-%b-%Y") {
        return Some(d.format("%Y-%m-%d").to_string());
    }
    None
}

/// Parses an amount into integer minor units.
pub(crate) fn parse_amount_minor(s: &str) -> Option<i64> {
    let cleaned = s
        .replace("INR", "")
        .replace("Rs.", "")
        .replace("Rs", "")
        .replace(['₹', ','], "")
        .trim()
        .to_string();
    cleaned
        .parse::<f64>()
        .ok()
        .map(|v| (v * 100.0).round() as i64)
}

/// Rejoins a transaction split across two lines by the PDF's layout.
///
/// A date alone on one line with its description on the next is a line-wrapping
/// artefact, not two transactions. The following line is only merged when it does
/// not itself begin with a date, which is what prevents two genuine consecutive
/// transactions being collapsed into one.
fn merge_broken_line_boundaries(text: &str) -> String {
    static DATE_ONLY: OnceLock<Regex> = OnceLock::new();
    static STARTS_WITH_DATE: OnceLock<Regex> = OnceLock::new();
    let date_only_re = DATE_ONLY.get_or_init(|| {
        Regex::new(r"^\s*(?:\d{2}[/\-]\d{2}[/\-]\d{4}|\d{2}-[A-Za-z]{3}-\d{4})\s*$")
            .expect("static regex must compile")
    });
    let starts_with_date_re = STARTS_WITH_DATE.get_or_init(|| {
        Regex::new(r"^\s*(?:\d{2}[/\-]\d{2}[/\-]\d{4}|\d{2}-[A-Za-z]{3}-\d{4})")
            .expect("static regex must compile")
    });

    let lines: Vec<&str> = text.lines().collect();
    let mut merged_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if date_only_re.is_match(line) && i + 1 < lines.len() {
            let next = lines[i + 1];
            if !next.trim().is_empty() && !starts_with_date_re.is_match(next) {
                merged_lines.push(format!("{} {}", line.trim(), next.trim()));
                i += 2;
                continue;
            }
        }
        merged_lines.push(line.to_string());
        i += 1;
    }
    merged_lines.join("\n")
}

/// The deterministic row parser for every bank (audit F-2).
///
/// Deliberately conservative: it is better to extract fewer rows the user can add
/// to than to invent transactions from a layout it does not really understand.
/// The one pattern a statement transaction row must match (shared by the
/// parser and `missed_lines`, so "missed" always means "not a row").
fn row_regex() -> &'static Regex {
    static ROW: OnceLock<Regex> = OnceLock::new();
    ROW.get_or_init(|| {
        Regex::new(
            r"(?x)
        ^(?P<date>
            \d{1,2}[/\-.]\d{1,2}[/\-.]\d{2,4}          # 27/06/2026, 4-3-26
          | \d{1,2}[\s\-/][A-Za-z]{3}[\s\-/]?,?\s?\d{2,4} # 12 Jun 26, 13-May-2026, 21/Oct/2025
         )
        (?:\s*\|\s*\d{1,2}:\d{2}(?::\d{2})?)?          # HDFC's '| 00:00' time
        \s+
        (?P<desc>\S.*?)??                               # description (+ any category column);
                                                        # optional — HDFC and IDFC wrap it onto
                                                        # the neighbouring lines, leaving none
                                                        # here (see `wrapped_description`)
        \s*
        (?P<sign>[+\-])?\s*                             # HDFC marks credits with '+'
        (?:[C`\x{20B9}]|Rs\.?|INR)?\s*                  # currency glyph; HDFC's decodes as 'C'
        (?P<amount>\d[\d,]*\.\d{2})
        (?:\s+(?P<dir>Dr|Cr|DR|CR|D|C))?                # Axis/IDFC 'Dr', SBI 'D'
        (?:\s+\S{1,2})?                                 # HDFC's trailing bullet glyph
        \s*$
        ",
        )
        .expect("static regex must compile")
    })
}

/// A line that looks like a transaction (a date and an amount) but did not
/// become a row, shown in draft review so the user can add it (current-
/// issues #4). The date and amount are parsed from the line itself.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MissedLine {
    pub page: usize,
    pub text: String,
    pub date: Option<String>,
    pub amount_minor: Option<i64>,
}

/// Lines with a date and an amount that the parser did not turn into a row.
/// Totals, balances and other lines the parser excludes on purpose are not
/// reported. Capped so a table the parser can't read at all stays usable.
pub fn missed_lines(pages: &[ParsedPage]) -> Vec<MissedLine> {
    static DATE: OnceLock<Regex> = OnceLock::new();
    static AMOUNT: OnceLock<Regex> = OnceLock::new();
    let date_re = DATE.get_or_init(|| {
        Regex::new(r"\b(\d{1,2}[/\-.]\d{1,2}[/\-.]\d{2,4}|\d{1,2}[\s\-/][A-Za-z]{3}[\s\-/]?,?\s?\d{2,4})\b")
            .expect("static regex must compile")
    });
    let amount_re =
        AMOUNT.get_or_init(|| Regex::new(r"\d[\d,]*\.\d{2}\b").expect("static regex must compile"));
    let rows = parse_universal(
        &pages
            .iter()
            .map(|p| ParsedPage {
                page_number: p.page_number,
                text: merge_broken_line_boundaries(&p.text),
                ocr_used: p.ocr_used,
            })
            .collect::<Vec<_>>(),
    );
    let mut missed = Vec::new();
    for page in pages {
        for line in merge_broken_line_boundaries(&page.text)
            .lines()
            .map(str::trim)
        {
            let Some(date) = date_re.find(line) else {
                continue;
            };
            // A standalone amount: not part of a date ("11.02.1985") and not
            // glued to one.
            let dates: Vec<_> = date_re.find_iter(line).map(|d| d.range()).collect();
            let standalone = |m: &regex::Match| {
                let before = line[..m.start()].chars().last();
                let after = line[m.end()..].chars().next();
                !dates.iter().any(|d| m.start() < d.end && d.start < m.end())
                    && !matches!(before, Some('.' | '/' | '-'))
                    && !matches!(after, Some('.' | '/' | '-'))
                    && !before.is_some_and(|c| c.is_ascii_digit())
            };
            let Some(amount) = amount_re.find_iter(line).filter(standalone).last() else {
                continue;
            };
            if is_excluded_row(line) || !has_description_word(line, date_re, amount_re) {
                continue;
            }
            let parsed_date = parse_date(date.as_str());
            let parsed_amount = parse_amount_minor(amount.as_str());
            // Already a row: same date and amount on a row that came from it.
            let became_row = row_regex().is_match(line)
                && rows.iter().any(|r| {
                    Some(&r.transaction_date) == parsed_date.as_ref()
                        && Some(r.amount_minor) == parsed_amount
                });
            if became_row {
                continue;
            }
            missed.push(MissedLine {
                page: page.page_number,
                text: line.to_string(),
                date: parsed_date,
                amount_minor: parsed_amount,
            });
            if missed.len() == 50 {
                return missed;
            }
        }
    }
    missed
}

fn parse_universal(pages: &[ParsedPage]) -> Vec<StatementRow> {
    let re_row = row_regex();

    let mut rows = Vec::new();
    // Every money figure on each row's line, in order: the input to the
    // balance-chain pass below.
    let mut figures: Vec<Vec<i64>> = Vec::new();

    for page in pages {
        let lines: Vec<&str> = page.text.lines().map(|l| l.trim()).collect();
        let is_row: Vec<bool> = lines.iter().map(|l| re_row.is_match(l)).collect();

        for (index, line) in lines.iter().enumerate() {
            let Some(caps) = re_row.captures(line) else {
                continue;
            };
            let inline = caps.name("desc").map(|m| m.as_str().trim()).unwrap_or("");
            let desc = if inline.is_empty() {
                wrapped_description(&lines, &is_row, index)
            } else {
                inline.to_string()
            };
            if is_excluded_row(&desc) || !has_enough_letters(&desc) {
                continue;
            }
            let (Some(transaction_date), Some(amount_minor)) = (
                caps.name("date").and_then(|m| parse_date(m.as_str())),
                caps.name("amount")
                    .and_then(|m| parse_amount_minor(m.as_str())),
            ) else {
                continue;
            };

            let (direction, proof) = resolve_direction(
                caps.name("dir").map(|m| m.as_str()),
                caps.name("sign").map(|m| m.as_str()),
            );
            rows.push(StatementRow {
                transaction_date,
                merchant_raw: merchant_column(&desc),
                amount_minor,
                currency: "INR".to_string(),
                direction: direction.to_string(),
                reference_id: extract_reference_id(&desc),
                row_index: rows.len(),
                llm_extracted: false,
                balance_after_minor: None,
                proof,
            });
            let date_end = caps.name("date").map_or(0, |m| m.end());
            figures.push(money_figures(&line[date_end..]));
        }
    }
    // A statement that marks credits and never debits leaves its debits
    // unmarked, so there an unmarked row is a debit by the statement's own
    // convention, not a guess.
    let marks_credits = rows
        .iter()
        .any(|r| r.proof == RowProof::Marker && r.direction == "credit");
    let marks_debits = rows
        .iter()
        .any(|r| r.proof == RowProof::Marker && r.direction == "debit");
    if marks_credits && !marks_debits {
        for row in rows.iter_mut().filter(|r| r.proof == RowProof::Unproven) {
            row.proof = RowProof::Marker;
        }
    }
    apply_balance_chain(&mut rows, &figures, opening_balance(pages));
    rows
}

/// Every money figure ("1,234.56") on a line, as minor units, in order.
fn money_figures(line: &str) -> Vec<i64> {
    static FIGURE: OnceLock<Regex> = OnceLock::new();
    FIGURE
        .get_or_init(|| {
            Regex::new(r"(?:^|[\s(])(\d[\d,]*\.\d{2})\b").expect("static regex must compile")
        })
        .captures_iter(line)
        .filter_map(|c| parse_amount_minor(c.get(1)?.as_str()))
        .collect()
}

/// The statement's opening balance, when it prints one: the first figure on
/// the "Opening Balance" line (a card's "Previous Balance"), or on the line
/// after it when that line is a row of column headings (HDFC's statement
/// summary).
pub fn opening_balance(pages: &[ParsedPage]) -> Option<i64> {
    let lines: Vec<&str> = pages.iter().flat_map(|p| p.text.lines()).collect();
    let at = lines.iter().position(|l| {
        let l = l.to_ascii_lowercase();
        l.contains("opening balance") || l.contains("previous balance")
    })?;
    money_figures(lines[at]).first().copied().or_else(|| {
        lines
            .get(at + 1)
            .and_then(|next| money_figures(next).first().copied())
    })
}

/// Reads a balance column, when the statement has one.
///
/// On a bank-account statement each row ends with its amount and then the
/// running balance, and consecutive balances differ by exactly that amount.
/// Where that chain holds for most rows (in either listing order), the amount
/// is the second-to-last figure and the direction is whichever way the balance
/// moved, row by row. Statements without a balance column,
/// or whose two figures mean something else (a card's foreign amount), fail
/// the check and keep the per-line reading.
fn apply_balance_chain(rows: &mut [StatementRow], figures: &[Vec<i64>], opening: Option<i64>) {
    let pairs: Vec<Option<(i64, i64)>> = figures
        .iter()
        .map(|f| (f.len() >= 2).then(|| (f[f.len() - 2], f[f.len() - 1])))
        .collect();
    let moved = |before: i64, after: i64, amount: i64| -> Option<&'static str> {
        if after - before == amount {
            Some("credit")
        } else if before - after == amount {
            Some("debit")
        } else {
            None
        }
    };
    // The balance before row i: the previous row's when listed oldest first,
    // the next row's when listed newest first.
    let before = |i: usize, oldest_first: bool| -> Option<i64> {
        let j = if oldest_first {
            i.checked_sub(1)?
        } else {
            i + 1
        };
        pairs.get(j).copied().flatten().map(|(_, bal)| bal)
    };
    let verified = |oldest_first: bool| -> usize {
        (0..pairs.len())
            .filter(|&i| {
                let (Some((amount, bal)), Some(prev)) = (pairs[i], before(i, oldest_first)) else {
                    return false;
                };
                moved(prev, bal, amount).is_some()
            })
            .count()
    };
    let (up, down) = (verified(true), verified(false));
    let oldest_first = up >= down;
    let best = up.max(down);
    let candidates = pairs.iter().filter(|p| p.is_some()).count();
    if best < 2 || best * 10 < candidates.saturating_sub(1) * 6 {
        return;
    }

    let first = if oldest_first {
        0
    } else {
        pairs.len().saturating_sub(1)
    };
    // Proved row by row (P-14). Every row takes the statement's amount column
    // (the second-to-last figure), but only a row whose balance follows from
    // the previous one gets that balance and the direction it moved; the rest
    // keep the direction their line gave, and no balance.
    for (i, row) in rows.iter_mut().enumerate() {
        let Some((amount, bal)) = pairs[i] else {
            continue;
        };
        row.amount_minor = amount;
        row.merchant_raw = merchant_column(&strip_trailing_figures(&row.merchant_raw));
        let prev = before(i, oldest_first).or(if i == first { opening } else { None });
        if let Some(direction) = prev.and_then(|p| moved(p, bal, amount)) {
            row.direction = direction.to_string();
            row.balance_after_minor = Some(bal);
            row.proof = RowProof::Balance;
        }
    }
}

/// How far a statement is from adding up (P-21): its closing figure minus
/// what the opening figure and the rows make it. Zero means it reconciles.
///
/// A bank account's balance rises with credits: opening + credits − debits =
/// closing. A card's amount due rises with debits: previous balance + debits −
/// credits = total due. None when either figure is missing.
pub fn reconcile(
    instrument_type: &str,
    rows: &[StatementRow],
    opening: Option<i64>,
    closing: Option<i64>,
) -> Option<i64> {
    let credits_raise = instrument_type != "credit_card";
    let moved: i64 = rows
        .iter()
        .map(|r| {
            if (r.direction == "credit") == credits_raise {
                r.amount_minor
            } else {
                -r.amount_minor
            }
        })
        .sum();
    Some(closing? - (opening? + moved))
}

/// Drops the amount, value-date and reference columns a description swallowed
/// when the balance (not the amount) ended the line.
fn strip_trailing_figures(description: &str) -> String {
    static TRAILING: OnceLock<Regex> = OnceLock::new();
    TRAILING
        .get_or_init(|| {
            Regex::new(r"(?:\s+(?:\d[\d,]*\.\d{2}|\d{1,2}[/\-.]\d{1,2}[/\-.]\d{2,4}|\d{10,}))+\s*$")
                .expect("static regex must compile")
        })
        .replace(description, "")
        .trim()
        .to_string()
}

/// The closing balance: the newest row's running balance, when the balance
/// chain proved that row. An older row's balance is never used: it would miss
/// whatever came after it (P-14).
pub fn closing_balance(rows: &[StatementRow]) -> Option<i64> {
    // The rows read from the table, in listing order; the local AI's are
    // appended after them.
    let read: Vec<&StatementRow> = rows.iter().filter(|r| !r.llm_extracted).collect();
    let (first, last) = (read.first()?, read.last()?);
    // Newest first when the dates run backwards.
    let newest = if first.transaction_date > last.transaction_date {
        first
    } else {
        last
    };
    newest.balance_after_minor
}

/// Recovers a description wrapped onto the neighbouring line.
///
/// Looks at the lines either side, skipping ones that are themselves transactions
/// or that look like totals. The letter-count requirement rejects stray numeric
/// fragments that are not description text.
fn wrapped_description(lines: &[&str], is_row: &[bool], index: usize) -> String {
    let usable = |i: usize| -> Option<&str> {
        let candidate = lines.get(i)?;
        if *is_row.get(i)? || candidate.contains(char::is_numeric) && looks_like_a_total(candidate)
        {
            return None;
        }
        (candidate.chars().filter(|c| c.is_alphabetic()).count() >= 2).then_some(*candidate)
    };

    [index.checked_sub(1).and_then(usable), usable(index + 1)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a line looks like a total rather than a transaction.
fn looks_like_a_total(line: &str) -> bool {
    // Runs per line: compiled once (audit D-2).
    static AMOUNT: OnceLock<Regex> = OnceLock::new();
    AMOUNT
        .get_or_init(|| Regex::new(r"\d[\d,]*\.\d{2}").expect("static regex must compile"))
        .is_match(line)
}

/// Resolves debit or credit from an explicit marker or a sign.
///
/// The CR/DR marker is authoritative where present. Without one the row is a
/// debit, marked unproven so the review shows it needs checking (P-12):
/// over-counting spending is more visible, and so more correctable, than
/// silently recording a charge as income.
fn resolve_direction(marker: Option<&str>, sign: Option<&str>) -> (&'static str, RowProof) {
    match marker.map(|m| m.to_ascii_uppercase()).as_deref() {
        Some("CR") | Some("C") => return ("credit", RowProof::Marker),
        Some("DR") | Some("D") => return ("debit", RowProof::Marker),
        _ => {}
    }
    match sign {
        Some("+") => ("credit", RowProof::Marker),
        _ => ("debit", RowProof::Unproven),
    }
}

/// Extracts the merchant portion from a description column.
///
/// Splits on the wide gap that separates columns in a reconstructed layout, and
/// falls back to the whole description when the first segment holds too little
/// text to be a name.
fn merchant_column(description: &str) -> String {
    let first = description
        .split("   ")
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or(description)
        .trim();
    if has_enough_letters(first) {
        first.to_string()
    } else {
        description.trim().to_string()
    }
}

/// Whether a string has enough letters to be a description rather than a code.
/// Whether a line still has a word of three or more letters (a merchant or
/// description) once dates, amounts and Dr/Cr markers are removed. Summary
/// rows ("4,215.69 Dr  663 Dr  01/01/2026") have none.
fn has_description_word(line: &str, date_re: &Regex, amount_re: &Regex) -> bool {
    let without_dates = date_re.replace_all(line, " ");
    let rest = amount_re.replace_all(&without_dates, " ");
    rest.split(|c: char| !c.is_alphabetic())
        .any(|w| w.chars().count() >= 3 && !matches!(w.to_ascii_uppercase().as_str(), "DR" | "CR"))
}

fn has_enough_letters(description: &str) -> bool {
    description.chars().filter(|c| c.is_alphabetic()).count() >= 3
}

/// Extracts a twelve-digit reference id from a description.
pub(crate) fn extract_reference_id(description: &str) -> Option<String> {
    // Runs per row: compiled once (audit D-2).
    static REFERENCE: OnceLock<Regex> = OnceLock::new();
    REFERENCE
        .get_or_init(|| Regex::new(r"\b(\d{12})\b").expect("static regex must compile"))
        .captures(description)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Inserts statement entries on a caller-supplied connection, failing on the
/// first row that cannot be saved (used inside the statement commit, where a
/// lost row must fail the whole commit — review H7). Entry ids are derived
/// from (statement, row) so re-running is idempotent.
pub fn insert_statement_entries_sync(
    c: &rusqlite::Connection,
    statement_id: &str,
    rows: &[StatementRow],
) -> rusqlite::Result<Vec<String>> {
    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        let entry_id = statement_entry_id(statement_id, row.row_index);
        c.execute(
            "INSERT INTO statement_entries \
             (id, statement_id, row_index, transaction_date, description_raw, \
              merchant_raw, amount, amount_minor, currency, direction, reference_id, \
              raw_row_json, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '{}', datetime('now')) \
             ON CONFLICT(id) DO NOTHING",
            rusqlite::params![
                entry_id,
                statement_id,
                row.row_index as i64,
                row.transaction_date,
                row.merchant_raw,
                row.merchant_raw,
                row.amount_minor as f64 / 100.0,
                row.amount_minor,
                row.currency,
                row.direction,
                row.reference_id,
            ],
        )?;
        ids.push(entry_id);
    }
    Ok(ids)
}

/// Deterministic statement entry id for (statement, row index).
pub fn statement_entry_id(statement_id: &str, row_index: usize) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("statement_entry:{}:{}", statement_id, row_index).as_bytes(),
    )
    .to_string()
}

/// Maps extracted rows onto statement entries for reconciliation.
pub async fn map_rows_to_statement_entries(
    statement_id: &str,
    rows: &[StatementRow],
    pool: &deadpool_sqlite::Pool,
) -> Vec<String> {
    let conn = match pool.get().await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to get DB connection for statement_entries: {}", e);
            return vec![];
        }
    };

    let stmt_id = statement_id.to_string();
    let rows_owned = rows.to_vec();

    let ids = conn
        .interact(move |c| {
            let mut ids: Vec<String> = Vec::new();
            for row in &rows_owned {
                // Derived from (statement, row) so re-committing the same
                // statement rewrites the same entry instead of adding another,
                // and observations keyed on the entry id dedupe (review H7).
                let entry_id = statement_entry_id(&stmt_id, row.row_index);
                let ref_id = row.reference_id.clone();
                let result = c.execute(
                    "INSERT INTO statement_entries \
                     (id, statement_id, row_index, transaction_date, description_raw, \
                      merchant_raw, amount, amount_minor, currency, direction, reference_id, \
                      raw_row_json, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '{}', datetime('now')) \
                     ON CONFLICT(id) DO NOTHING",
                    rusqlite::params![
                        entry_id,
                        stmt_id,
                        row.row_index as i64,
                        row.transaction_date,
                        row.merchant_raw,
                        row.merchant_raw,
                        row.amount_minor as f64 / 100.0,
                        row.amount_minor,
                        row.currency,
                        row.direction,
                        ref_id,
                    ],
                );
                match result {
                    Ok(_) => ids.push(entry_id),
                    Err(e) => {
                        tracing::warn!(
                            "Failed to insert statement_entry for row_index={}: {}",
                            row.row_index,
                            e
                        );
                    }
                }
            }
            Ok::<_, rusqlite::Error>(ids)
        })
        .await;

    match ids {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::error!("statement_entries batch error: {}", e);
            vec![]
        }
        Err(e) => {
            tracing::error!("DB interact error for statement_entries: {}", e);
            vec![]
        }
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

    /// current-issues #4: a transaction-looking line in a layout the parser
    /// doesn't read is reported; read rows and excluded lines are not.
    #[test]
    fn missed_lines_skips_summary_rows_and_dates_read_as_amounts() {
        let pages = vec![make_page(
            "4215.69 Dr                       663 Dr                       01/01/2026\n\
             20/Nov/2025             6,283.37                0.000              05/Dec/2025\n\
             A.B. Name       11.02.1985             ABNA1102\n",
        )];
        assert!(
            missed_lines(&pages).is_empty(),
            "got {:?}",
            missed_lines(&pages)
        );
    }

    #[test]
    fn missed_lines_reports_only_unread_transaction_lines() {
        let pages = vec![make_page(
            "04/07/2026    AIRTEL PAYMENTS BANK L,GURGAON      UTILITIES     588.82 Dr\n\
             Ref 99 on 06/07/2026 paid SWIGGY BANGALORE 450.00 debit noted\n\
             01/07/2026    Opening Balance                     12,000.00\n",
        )];
        let missed = missed_lines(&pages);
        assert_eq!(missed.len(), 1, "got {missed:?}");
        assert!(missed[0].text.contains("SWIGGY"));
        assert_eq!(missed[0].date.as_deref(), Some("2026-07-06"));
        assert_eq!(missed[0].amount_minor, Some(45000));
    }

    #[test]
    fn real_axis_row_shape_is_parsed() {
        let pages = vec![make_page(
            "04/07/2026    AIRTEL PAYMENTS BANK L,GURGAON      UTILITIES     588.82 Dr\n\
             05/07/2026    AMAZON REFUND MUMBAI                RETAIL      1,200.00 Cr\n\
             01/07/2026    BBPS PAYMENT RECEIVED - PU016182HK9XJLQE9713    15,636.26 Cr\n",
        )];
        let rows = parse_universal(&pages);
        assert_eq!(rows.len(), 2, "got {rows:?}");
        assert_eq!(rows[0].transaction_date, "2026-07-04");
        assert_eq!(rows[0].amount_minor, 58_882);
        assert_eq!(rows[0].direction, "debit");
        assert_eq!(rows[0].merchant_raw, "AIRTEL PAYMENTS BANK L,GURGAON");
        assert_eq!(rows[1].direction, "credit");
        assert_eq!(rows[1].amount_minor, 120_000);
    }

    #[test]
    fn real_sbi_row_shape_is_parsed() {
        let pages = vec![make_page(
            "12 Jun 26   ASSPL         Bangalore   IN            304.00  D\n\
             09 Jun 26   CARD CASHBACK CREDIT                    250.00  C\n",
        )];
        let rows = parse_universal(&pages);
        assert_eq!(rows.len(), 2, "got {rows:?}");
        assert_eq!(rows[0].transaction_date, "2026-06-12");
        assert_eq!(rows[0].direction, "debit");
        assert_eq!(rows[1].direction, "credit");
    }

    #[test]
    fn real_hdfc_row_shape_is_parsed() {
        let pages = vec![make_page(
            "14/04/2026| 00:00    10% Swiggy Cashback_Reversal        C 21.50   l\n\
             14/04/2026| 00:00    10% Swiggy Cashback              +  C 30.30   l\n",
        )];
        let rows = parse_universal(&pages);
        assert_eq!(rows.len(), 2, "got {rows:?}");
        assert_eq!(rows[0].transaction_date, "2026-04-14");
        assert_eq!(rows[0].amount_minor, 2_150);
        assert_eq!(rows[0].direction, "debit");
        assert_eq!(rows[1].amount_minor, 3_030);
        assert_eq!(rows[1].direction, "credit", "a leading '+' means credit");
    }

    #[test]
    fn a_description_wrapped_around_the_row_is_recovered() {
        let pages = vec![make_page(
            "Purchases, EMIs & Other Debits\n\
             PAI INTERNATIONAL - Interest Amount\n\
             25 Oct 25                        82.48 DR\n\
             Amortization - <3/3>\n",
        )];
        let rows = parse_universal(&pages);
        assert_eq!(rows.len(), 1, "got {rows:?}");
        assert_eq!(
            rows[0].merchant_raw,
            "PAI INTERNATIONAL - Interest Amount Amortization - <3/3>"
        );
        assert_eq!(rows[0].amount_minor, 8_248);
    }

    #[test]
    fn a_billing_period_line_is_not_a_transaction() {
        let pages = vec![make_page(
            "15/06/2026 To 14/07/2026                        Rs. 1,08,000.00\n",
        )];
        assert!(parse_universal(&pages).is_empty());
    }

    #[test]
    fn real_date_formats_all_parse() {
        for (input, want) in [
            ("27/06/2026", "2026-06-27"),
            ("12 Jun 26", "2026-06-12"),
            ("25 Oct 25", "2025-10-25"),
            ("13 May, 2026", "2026-05-13"),
            ("21/Oct/2025", "2025-10-21"),
            ("13-05-2026", "2026-05-13"),
        ] {
            assert_eq!(parse_date(input).as_deref(), Some(want), "for {input}");
        }
    }

    /// A bank-account statement ends each row with the amount and the running
    /// balance. The amount is the second-to-last figure, and the direction is
    /// whatever makes the balance chain add up (gap F12: the parser used to
    /// book the balance as a debit). Figures from the owner's HDFC ••4691
    /// statement truth file.
    #[test]
    fn bank_statement_amount_and_direction_come_from_the_balance_chain() {
        let text = "Statement of account\n\
            Date Narration Chq./Ref.No. Value Dt Withdrawal Amt. Deposit Amt. Closing Balance\n\
            01/09/26 UPI-ISHITA RAWAL-ishurawal98-1@okaxis 0000624424652698 01/09/26 2,192.00 12,17,268.44\n\
            01/09/26 RTGS Dr-NESF0000333-RAWAL ADITYA HDFCR52026090153372380 01/09/26 11,71,488.00 45,780.44\n\
            01/09/26 UPI-ADITYA RAWAL-8127696200@jupiteraxis 0000549167962446 01/09/26 14,000.00 31,780.44\n\
            01/09/26 UPI-CRED Club-cred.club@axisb 0000661009361746 01/09/26 10,750.00 21,030.44\n\
            30/09/26 A2AINT01-THEMATHCOMPANY PRIVATE LIMITED 0000000000000000 30/09/26 1,18,855.00 1,39,885.44\n\
            STATEMENT SUMMARY\n\
            Opening Balance Dr Count Cr Count Debits Credits Closing Bal\n\
            12,15,076.44 3 2 11,96,238.00 1,21,047.00 1,39,885.44\n";
        let rows = extract_rows(&[make_page(text)]).unwrap();
        let got: Vec<(i64, &str, Option<i64>)> = rows
            .iter()
            .map(|r| (r.amount_minor, r.direction.as_str(), r.balance_after_minor))
            .collect();
        assert_eq!(
            got,
            vec![
                (219_200, "credit", Some(121_726_844)),
                (117_148_800, "debit", Some(4_578_044)),
                (1_400_000, "debit", Some(3_178_044)),
                (1_075_000, "debit", Some(2_103_044)),
                (11_885_500, "credit", Some(13_988_544)),
            ]
        );
        assert_eq!(closing_balance(&rows), Some(13_988_544));
        assert!(
            !rows[0].merchant_raw.contains("2,192.00"),
            "the amount column is not part of the merchant: {}",
            rows[0].merchant_raw
        );
    }

    /// Newest-first statements chain the other way round.
    #[test]
    fn bank_statement_listed_newest_first_still_chains() {
        let text = "05/09/26 UPI-BMTC 320.00 9,701.14\n\
            02/09/26 UPI-BROKENTUSK PAYOUT 0.01 10,021.14\n\
            01/09/26 FT CCIL CLEARING 1.00 10,021.13\n\
            01/09/26 UPI-CRED CLUB 11,010.31 10,020.13\n";
        let rows = extract_rows(&[make_page(text)]).unwrap();
        let dirs: Vec<&str> = rows.iter().map(|r| r.direction.as_str()).collect();
        assert_eq!(&dirs[..3], &["debit", "credit", "credit"]);
        assert_eq!(rows[0].amount_minor, 32_000);
        assert_eq!(
            closing_balance(&rows),
            Some(970_114),
            "newest row's balance"
        );
    }

    /// Two figures that do not form a balance chain (a card statement's
    /// foreign amount and INR amount) keep the old reading: last figure.
    #[test]
    fn two_figures_without_a_balance_chain_keep_the_last_figure() {
        let text = "12/06/26 NETFLIX USD 12.00 1,020.00 Dr\n\
            14/06/26 SPOTIFY USD 3.00 255.00 Dr\n\
            20/06/26 GITHUB USD 4.00 340.00 Dr\n";
        let rows = extract_rows(&[make_page(text)]).unwrap();
        let amounts: Vec<i64> = rows.iter().map(|r| r.amount_minor).collect();
        assert_eq!(amounts, vec![102_000, 25_500, 34_000]);
        assert!(rows.iter().all(|r| r.balance_after_minor.is_none()));
    }

    /// P-14: the balance chain proves rows one by one. A row that doesn't
    /// chain gets no balance (so it can't become the closing balance) and is
    /// left unproven, while its neighbours stay proved.
    #[test]
    fn a_row_the_chain_does_not_prove_gets_no_balance() {
        let text = "Opening Balance 10,000.00\n\
            01/09/26 UPI-SWIGGY 500.00 9,500.00\n\
            02/09/26 UPI-ZOMATO 300.00 9,200.00\n\
            03/09/26 SALARY CREDIT 1,000.00 10,200.00\n\
            04/09/26 UPI-MISREAD 250.00 77,777.00\n";
        let rows = extract_rows(&[make_page(text)]).unwrap();
        let got: Vec<(i64, &str, Option<i64>, RowProof)> = rows
            .iter()
            .map(|r| {
                (
                    r.amount_minor,
                    r.direction.as_str(),
                    r.balance_after_minor,
                    r.proof,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (50_000, "debit", Some(950_000), RowProof::Balance),
                (30_000, "debit", Some(920_000), RowProof::Balance),
                (100_000, "credit", Some(1_020_000), RowProof::Balance),
                (25_000, "debit", None, RowProof::Unproven),
            ]
        );
        assert_eq!(
            closing_balance(&rows),
            None,
            "the newest row is unproven, so there is no proved closing balance"
        );
    }

    /// P-12: a row's direction is proved by a Dr/Cr marker or a '+', and is
    /// unproven (still booked as a debit until checked) without one.
    #[test]
    fn a_row_without_a_marker_is_unproven_not_silently_a_debit() {
        let text = "04/07/2026    AIRTEL PAYMENTS BANK L,GURGAON      588.82 Dr\n\
             05/07/2026    AMAZON REFUND MUMBAI              + 1,200.00\n\
             06/07/2026    SWIGGY BANGALORE                    450.00\n";
        let rows = extract_rows(&[make_page(text)]).unwrap();
        let got: Vec<(&str, RowProof)> = rows
            .iter()
            .map(|r| (r.direction.as_str(), r.proof))
            .collect();
        assert_eq!(
            got,
            vec![
                ("debit", RowProof::Marker),
                ("credit", RowProof::Marker),
                ("debit", RowProof::Unproven),
            ]
        );
    }

    /// A statement that marks only its credits ('+' on HDFC cards, "Cr" on
    /// many others) and never its debits leaves debits unmarked: there the
    /// absence of a marker is the statement saying "debit".
    #[test]
    fn unmarked_rows_are_debits_where_the_statement_marks_only_credits() {
        for text in [
            "14/04/2026| 00:00    SWIGGY BANGALORE                  C 450.00   l\n\
             14/04/2026| 00:00    10% Swiggy Cashback            +  C 30.30   l\n",
            "12/06/2026    SWIGGY BANGALORE      450.00\n\
             13/06/2026    AMAZON REFUND         1,200.00 Cr\n",
        ] {
            let rows = extract_rows(&[make_page(text)]).unwrap();
            let got: Vec<(&str, RowProof)> = rows
                .iter()
                .map(|r| (r.direction.as_str(), r.proof))
                .collect();
            assert_eq!(
                got,
                vec![("debit", RowProof::Marker), ("credit", RowProof::Marker)],
                "for {text}"
            );
        }
    }

    /// Drafts staged before rows carried a proof read back as unproven.
    #[test]
    fn a_row_saved_without_a_proof_reads_back_unproven() {
        let json = r#"{"transaction_date":"2026-06-10","merchant_raw":"X","amount_minor":1,
            "currency":"INR","direction":"debit","reference_id":null,"row_index":0,
            "llm_extracted":false}"#;
        let row: StatementRow = serde_json::from_str(json).unwrap();
        assert_eq!(row.proof, RowProof::Unproven);
    }

    fn row(amount_minor: i64, direction: &str) -> StatementRow {
        StatementRow {
            transaction_date: "2026-09-01".to_string(),
            merchant_raw: "X".to_string(),
            amount_minor,
            currency: "INR".to_string(),
            direction: direction.to_string(),
            reference_id: None,
            row_index: 0,
            llm_extracted: false,
            balance_after_minor: None,
            proof: RowProof::Unproven,
        }
    }

    /// P-21: a bank statement adds up when opening + credits − debits equals
    /// the closing balance; the gap is closing minus that.
    #[test]
    fn a_bank_statement_reconciles_against_its_closing_balance() {
        let rows = vec![row(50_000, "debit"), row(100_000, "credit")];
        assert_eq!(
            reconcile("bank_account", &rows, Some(1_000_000), Some(1_050_000)),
            Some(0)
        );
        assert_eq!(
            reconcile("bank_account", &rows, Some(1_000_000), Some(1_060_000)),
            Some(10_000),
            "₹100 more on the statement than the rows explain"
        );
        assert_eq!(
            reconcile("bank_account", &rows, None, Some(1_050_000)),
            None
        );
        assert_eq!(
            reconcile("bank_account", &rows, Some(1_000_000), None),
            None
        );
    }

    /// A card's total due is the previous balance + debits − credits.
    #[test]
    fn a_card_statement_reconciles_against_its_total_due() {
        let rows = vec![row(50_000, "debit"), row(20_000, "credit")];
        assert_eq!(
            reconcile("credit_card", &rows, Some(100_000), Some(130_000)),
            Some(0)
        );
        assert_eq!(
            reconcile("credit_card", &rows, Some(100_000), Some(120_000)),
            Some(-10_000)
        );
    }

    /// Card statements print the opening figure as "Previous Balance".
    #[test]
    fn a_card_previous_balance_is_its_opening_balance() {
        let pages = [make_page(
            "Previous Balance  Payments/Credits  Purchases/Debits  Total Due\n\
             12,000.00  5,000.00  3,000.00  10,000.00\n",
        )];
        assert_eq!(opening_balance(&pages), Some(1_200_000));
    }

    #[test]
    fn test_statement_row_json_round_trip() {
        let row = StatementRow {
            transaction_date: "2026-06-10".to_string(),
            merchant_raw: "AMAZON PAY".to_string(),
            amount_minor: 150000,
            currency: "INR".to_string(),
            direction: "debit".to_string(),
            reference_id: Some("REF123".to_string()),
            row_index: 0,
            llm_extracted: false,
            balance_after_minor: None,
            proof: RowProof::Marker,
        };
        let json = serde_json::to_string(&row).unwrap();
        let back: StatementRow = serde_json::from_str(&json).unwrap();
        assert_eq!(row, back);
    }

    #[test]
    fn test_broken_ocr_row_boundary_merged() {
        let text = "HDFC Bank Credit Card Statement\n\
                    01/12/2023\n\
                    SWIGGY ORDER BANGALORE                    1,250.00  DR\n\
                    15/12/2023  BIGBASKET BANGALORE                       2,000.00  DR\n";
        let pages = vec![make_page(text)];
        let rows = extract_rows(&pages).unwrap();

        assert_eq!(
            rows.len(),
            2,
            "the broken-boundary row must be recovered, not silently dropped"
        );
        assert_eq!(rows[0].transaction_date, "2023-12-01");
        assert_eq!(rows[0].merchant_raw, "SWIGGY ORDER BANGALORE");
        assert_eq!(rows[0].amount_minor, 125_000);
        assert_eq!(rows[0].direction, "debit");
    }

    #[test]
    fn test_balance_rows_excluded() {
        let excluded_descs = [
            "Opening Balance",
            "Closing Balance",
            "Previous Balance",
            "Brought Forward",
            "Carried Forward",
            "Grand Total",
            "Sub Total",
            "Total Amount",
            "Reward Points Redeemed",
            "PAYMENT - THANK YOU",
            "PAYMENT RECEIVED - THANK YOU",
            "Sub-total",
            "Opening  Balance",
        ];
        for desc in &excluded_descs {
            assert!(
                is_excluded_row(desc),
                "Row with description '{}' must be excluded",
                desc
            );
        }
        let valid_descs = [
            "AMAZON INDIA NEW DELHI",
            "SWIGGY ORDER",
            "UPI/PHONEPE/TXN123456",
        ];
        for desc in &valid_descs {
            assert!(
                !is_excluded_row(desc),
                "Row with description '{}' must NOT be excluded",
                desc
            );
        }
    }

    #[test]
    fn test_reference_id_extracted_from_description() {
        let desc = "UPI/GOOGLE PAY/123456789012/RECEIVER";
        let ref_id = extract_reference_id(desc);
        assert_eq!(ref_id, Some("123456789012".to_string()));
    }

    #[test]
    fn test_reference_id_absent_when_no_12_digits() {
        let desc = "AMAZON INDIA NEW DELHI";
        let ref_id = extract_reference_id(desc);
        assert_eq!(ref_id, None);
    }
}
