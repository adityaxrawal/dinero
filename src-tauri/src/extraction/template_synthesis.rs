//! Whole-email template synthesis from labelled examples (plan F5.3, F5.4).
//!
//! The examples of one cluster are cut into tokens (`template_mining`) and
//! aligned position by position. A literal every example shares stays
//! literal; a slot whose text is a labelled value in every example becomes
//! that field's capture group; anything else is matched loosely. The result
//! is an ordinary template pattern, run by the same code as the bundled ones,
//! and it is kept only if it reproduces every example's labels.
use crate::db::templates::{Example, Labels};
use crate::extraction::ladder::{apply_pattern, compile_pattern, BankPatternTemplate};
use crate::extraction::template_mining::{self as tm, Slot, Token};
use std::collections::HashSet;

/// Examples needed before a template is synthesised.
pub const MIN_EXAMPLES: usize = 3;
/// Literal tokens kept on either side of the first and last capture group,
/// so a changing footer or greeting does not stop the template matching.
const CONTEXT: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Field {
    Amount,
    Merchant,
    Date,
    Last4,
    Reference,
    Balance,
}

fn slot_pattern(slot: Slot) -> String {
    match slot {
        Slot::Amount => r"[\d,]+(?:\.\d+)?".to_string(),
        Slot::Name => ".+?".to_string(),
        other => tm::slot_patterns()
            .into_iter()
            .find(|(s, _)| *s == other)
            .map(|(_, r)| r.as_str().to_string())
            .unwrap_or_else(|| r"\S+".to_string()),
    }
}

fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

/// The field a slot carries, when its text is that field's label in this
/// example.
fn field_of(t: &Token, l: &Labels) -> Option<Field> {
    let slot = t.slot?;
    let amount = crate::extraction::money::parse_amount_minor(&t.raw);
    match slot {
        Slot::Amount if amount.is_some() && amount == l.amount_minor => Some(Field::Amount),
        Slot::Amount if amount.is_some() && amount == l.balance_after => Some(Field::Balance),
        Slot::Name if l.merchant.as_deref() == Some(t.raw.trim()) => Some(Field::Merchant),
        Slot::Date => Some(Field::Date),
        Slot::Account | Slot::Number
            if l.masked_identifier
                .as_deref()
                .is_some_and(|m| !digits(m).is_empty() && digits(&t.raw).ends_with(&digits(m))) =>
        {
            Some(Field::Last4)
        }
        Slot::Reference | Slot::Number if l.reference_id.as_deref() == Some(t.raw.as_str()) => {
            Some(Field::Reference)
        }
        _ => None,
    }
}

fn txn_type(instrument_type: Option<&str>) -> Option<String> {
    Some(
        match instrument_type? {
            "credit_card" => "credit_card",
            "debit_card" => "debit_card",
            "bank_account" => "upi",
            "wallet" => "wallet",
            _ => return None,
        }
        .to_string(),
    )
}

fn all_same<T: PartialEq + Clone>(mut it: impl Iterator<Item = T>) -> Option<T> {
    let first = it.next()?;
    it.all(|x| x == first).then_some(first)
}

/// Synthesises a template from a cluster's examples, or None when they do not
/// align, disagree on direction, currency or instrument type, or the result
/// fails validation.
pub(crate) fn synthesise(bank: &str, examples: &[Example]) -> Option<BankPatternTemplate> {
    if examples.len() < MIN_EXAMPLES {
        return None;
    }
    let toks: Vec<Vec<Token>> = examples
        .iter()
        .map(|e| {
            let names: Vec<&str> = e.labels.merchant.as_deref().into_iter().collect();
            tm::tokenize(&e.body, &names)
        })
        .collect();
    let len = toks[0].len();
    if toks.iter().any(|t| t.len() != len) {
        return None;
    }
    let direction = all_same(examples.iter().map(|e| e.labels.direction.clone()))??;
    let currency = all_same(examples.iter().map(|e| e.labels.currency.clone()))?
        .unwrap_or_else(|| "INR".to_string());
    let instrument = all_same(examples.iter().map(|e| e.labels.instrument_type.clone()))?;

    // F5.4 merchant-slot check (U-13): a counterparty that never varied is
    // boilerplate, not a merchant.
    let merchants: HashSet<&str> = examples
        .iter()
        .filter_map(|e| e.labels.merchant.as_deref())
        .collect();
    let has_merchant = examples.iter().any(|e| e.labels.merchant.is_some());
    if has_merchant && merchants.len() < 2 {
        return None;
    }

    // Each position: a literal, a field group, or a loose match.
    enum Part {
        Lit(String),
        Group(Field, String),
        Loose(String),
    }
    let mut parts: Vec<(Part, Option<bool>)> = Vec::with_capacity(len);
    let mut used: Vec<Field> = Vec::new();
    for j in 0..len {
        let col: Vec<&Token> = toks.iter().map(|t| &t[j]).collect();
        let space = all_same(col.iter().map(|t| t.space_before));
        let part = if let Some(text) = all_same(col.iter().map(|t| (t.slot, t.text.clone())))
            .filter(|(slot, _)| slot.is_none())
            .map(|(_, text)| text)
        {
            Part::Lit(text)
        } else if let Some(Some(slot)) = all_same(col.iter().map(|t| t.slot)) {
            let field = all_same(
                col.iter()
                    .zip(examples)
                    .map(|(t, e)| field_of(t, &e.labels)),
            )
            .flatten()
            .filter(|f| !used.contains(f));
            match field {
                Some(f) => {
                    used.push(f);
                    Part::Group(f, slot_pattern(slot))
                }
                None => Part::Loose(slot_pattern(slot)),
            }
        } else {
            Part::Loose(r"\S+".to_string())
        };
        parts.push((part, space));
    }
    if !used.contains(&Field::Amount) || (has_merchant && !used.contains(&Field::Merchant)) {
        return None;
    }

    // Trim to the groups plus some literal context on each side.
    let groups: Vec<usize> = (0..len)
        .filter(|&j| matches!(parts[j].0, Part::Group(..)))
        .collect();
    let mut start = groups[0];
    let mut lits = 0;
    while start > 0 && lits < CONTEXT {
        start -= 1;
        if matches!(parts[start].0, Part::Lit(_)) {
            lits += 1;
        }
    }
    let mut end = *groups.last().unwrap();
    lits = 0;
    while end + 1 < len && lits < CONTEXT {
        end += 1;
        if matches!(parts[end].0, Part::Lit(_)) {
            lits += 1;
        }
    }

    let mut regex = String::from("(?s)");
    let mut index = 0usize;
    let mut groups_at = std::collections::HashMap::new();
    for (j, (part, space)) in parts.iter().enumerate().take(end + 1).skip(start) {
        if j > start {
            regex.push_str(match space {
                Some(true) => r"\s+",
                Some(false) => "",
                None => r"\s*",
            });
        }
        match part {
            Part::Lit(t) => regex.push_str(&regex::escape(t)),
            Part::Loose(p) => {
                regex.push_str("(?:");
                regex.push_str(p);
                regex.push(')');
            }
            Part::Group(f, p) => {
                index += 1;
                groups_at.insert(*f as u8, index);
                regex.push('(');
                regex.push_str(p);
                regex.push(')');
            }
        }
    }
    let group = |f: Field| groups_at.get(&(f as u8)).copied();
    let pattern = BankPatternTemplate {
        name: format!("learned_{}", bank.to_lowercase().replace(' ', "_")),
        regex,
        amount_group: group(Field::Amount)?,
        merchant_group: group(Field::Merchant),
        date_group: group(Field::Date),
        date_fallback_epoch: None,
        direction,
        txn_type: txn_type(instrument.as_deref()),
        balance_group: group(Field::Balance),
        reference_group: group(Field::Reference),
        last4_group: group(Field::Last4),
        upi_vpa_group: None,
        cadence_group: None,
        currency,
    };
    validate(&pattern, examples).then_some(pattern)
}

/// F5.4 self-check: the pattern reproduces every example's labels.
fn validate(pattern: &BankPatternTemplate, examples: &[Example]) -> bool {
    let Ok(compiled) = compile_pattern(pattern.clone()) else {
        return false;
    };
    examples
        .iter()
        .all(|e| apply_pattern(&compiled, &e.body).is_some_and(|r| agrees(&r, &e.labels)))
}

/// Whether a template's result agrees with a trusted result's labels on every
/// field the template produced.
pub fn agrees(r: &crate::extraction::ladder::ExtractionResult, l: &Labels) -> bool {
    let same = |a: &Option<String>, b: &Option<String>| a.is_none() || a == b;
    r.amount_minor.is_some()
        && r.amount_minor == l.amount_minor
        && r.direction == l.direction
        && same(&r.merchant_raw, &l.merchant)
        && same(&r.reference_id, &l.reference_id)
        && (r.masked_identifier.is_none()
            || l.masked_identifier.as_deref().map(digits)
                == r.masked_identifier.as_deref().map(digits))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(body: &str, amount: i64, merchant: &str, last4: &str) -> Example {
        Example {
            body: body.to_string(),
            labels: Labels {
                amount_minor: Some(amount),
                currency: Some("INR".into()),
                direction: Some("debit".into()),
                merchant: Some(merchant.into()),
                masked_identifier: Some(last4.into()),
                instrument_type: Some("bank_account".into()),
                ..Default::default()
            },
            source: "llm".into(),
        }
    }

    /// The November 2026 HDFC wording no bundled template followed (U-11).
    fn hdfc() -> Vec<Example> {
        vec![
            ex("Dear Customer, Rs.450.00 has been debited from your HDFC Bank account ending in 4691 to RAMESH KUMAR on 03-11-26. UPI Ref 630112233445. Not you? Call 18002586161.", 45_000, "RAMESH KUMAR", "4691"),
            ex("Dear Customer, Rs.1,299.00 has been debited from your HDFC Bank account ending in 4691 to BIGBASKET on 05-11-26. UPI Ref 630198765432. Not you? Call 18002586161.", 129_900, "BIGBASKET", "4691"),
            ex("Dear Customer, Rs.80.00 has been debited from your HDFC Bank account ending in 4691 to T JYOSHNA on 09-11-26. UPI Ref 631300011122. Not you? Call 18002586161.", 8_000, "T JYOSHNA", "4691"),
        ]
    }

    #[test]
    fn three_examples_make_a_template_that_reads_a_fourth() {
        let p = synthesise("HDFC", &hdfc()).expect("examples align");
        assert_eq!(p.direction, "debit");
        assert_eq!(p.txn_type.as_deref(), Some("upi"));
        let compiled = compile_pattern(p).unwrap();
        let r = apply_pattern(
            &compiled,
            "Dear Customer, Rs.25,000.00 has been debited from your HDFC Bank account ending in 4691 to SWIGGY INSTAMART on 21-11-26. UPI Ref 632500000001. Not you? Call 18002586161.",
        )
        .expect("a new email of the same template matches");
        assert_eq!(r.amount_minor, Some(2_500_000));
        assert_eq!(r.merchant_raw.as_deref(), Some("SWIGGY INSTAMART"));
        assert_eq!(r.masked_identifier.as_deref(), Some("4691"));
        assert!(r.event_time.is_some());
    }

    #[test]
    fn fewer_than_three_examples_or_a_constant_merchant_teach_nothing() {
        assert!(synthesise("HDFC", &hdfc()[..2]).is_none());
        let mut same = hdfc();
        for e in &mut same {
            e.body = e
                .body
                .replace(e.labels.merchant.as_deref().unwrap(), "beneficiary");
            e.labels.merchant = Some("beneficiary".into());
        }
        assert!(
            synthesise("HDFC", &same).is_none(),
            "U-13: boilerplate is not a merchant"
        );
    }

    #[test]
    fn examples_that_disagree_on_direction_teach_nothing() {
        let mut mixed = hdfc();
        mixed[1].labels.direction = Some("credit".into());
        assert!(synthesise("HDFC", &mixed).is_none());
    }

    #[test]
    fn a_template_is_kept_only_if_it_reproduces_every_label() {
        let p = synthesise("HDFC", &hdfc()).unwrap();
        let mut wrong = hdfc();
        wrong[0].labels.amount_minor = Some(1);
        assert!(!validate(&p, &wrong));
    }
}
