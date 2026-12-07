//! Template fingerprints by structure (plan F5.1, U-09 cause 3).
//!
//! The old `compute_template_hash` masked only digits, so two alerts from one
//! bank template with different merchants hashed differently and nothing
//! learned for one applied to the other. Here an email is cut into tokens and
//! every variable span becomes a typed slot (`{AMT}`, `{DATE}`, `{NAME}` ...),
//! so emails that differ only in their values share a skeleton.
//!
//! Skeletons are grouped per bank with the core of Drain (He et al., ICWS
//! 2017): same token count, same leading token, positional similarity of at
//! least [`SIMILARITY`]. Positions that differ inside a group become `<*>`.
//! Nothing here touches the database.
use regex::Regex;
use std::sync::OnceLock;

/// Positional similarity at or above which a skeleton joins a cluster.
pub const SIMILARITY: f64 = 0.7;
/// A position that varied inside a cluster.
pub const WILDCARD: &str = "<*>";

/// A variable span's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Amount,
    Date,
    Time,
    Account,
    Vpa,
    Email,
    Reference,
    Number,
    /// A counterparty or greeting name.
    Name,
}

impl Slot {
    pub fn marker(self) -> &'static str {
        match self {
            Slot::Amount => "{AMT}",
            Slot::Date => "{DATE}",
            Slot::Time => "{TIME}",
            Slot::Account => "{ACCT}",
            Slot::Vpa => "{VPA}",
            Slot::Email => "{EMAIL}",
            Slot::Reference => "{REF}",
            Slot::Number => "{NUM}",
            Slot::Name => "{NAME}",
        }
    }
}

/// One token of an email: a literal word, or a slot with the text it covered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The literal word, or the slot's marker.
    pub text: String,
    pub slot: Option<Slot>,
    /// The original text (the word itself for a literal).
    pub raw: String,
    /// Whether whitespace preceded it in the email.
    pub space_before: bool,
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

/// Spans for each slot type except names and amounts, in priority order.
pub(crate) fn slot_patterns() -> [(Slot, &'static Regex); 7] {
    static EMAIL: OnceLock<Regex> = OnceLock::new();
    static VPA: OnceLock<Regex> = OnceLock::new();
    static DATE: OnceLock<Regex> = OnceLock::new();
    static TIME: OnceLock<Regex> = OnceLock::new();
    static ACCT: OnceLock<Regex> = OnceLock::new();
    static REF: OnceLock<Regex> = OnceLock::new();
    static NUM: OnceLock<Regex> = OnceLock::new();
    [
        (
            Slot::Email,
            re(&EMAIL, r"[\w.+\-]+@[A-Za-z0-9\-]+\.[A-Za-z0-9.\-]+[A-Za-z]"),
        ),
        (Slot::Vpa, re(&VPA, r"[\w.\-]+@[A-Za-z][\w\-]*")),
        (
            Slot::Date,
            re(
                &DATE,
                r"(?i)(?:(?:mon|tue|wed|thu|fri|sat|sun)[a-z]*,?\s+)?(?:\d{4}-\d{2}-\d{2}|\d{1,2}[-/.]\d{1,2}[-/.]\d{2,4}|\d{1,2}[-/\s][a-z]{3,9}[-/,\s]\s*\d{2,4}|[a-z]{3,9}\s+\d{1,2},\s*\d{4})",
            ),
        ),
        (
            Slot::Time,
            re(&TIME, r"(?i)\b\d{1,2}:\d{2}(?::\d{2})?(?:\s*[ap]\.?m\.?)?"),
        ),
        (Slot::Account, re(&ACCT, r"[Xx*]{2,}[\-\s]?\d{2,}")),
        (Slot::Reference, re(&REF, r"\b[A-Za-z0-9]{10,}\b")),
        (Slot::Number, re(&NUM, r"\d+")),
    ]
}

/// Greeting names: "Dear Asha,", "Hey Aditya". Generic salutations stay.
fn greeting_names(body: &str) -> Vec<(usize, usize)> {
    static G: OnceLock<Regex> = OnceLock::new();
    const GENERIC: &[&str] = &[
        "customer",
        "card",
        "cardmember",
        "member",
        "sir",
        "madam",
        "user",
        "valued",
    ];
    re(
        &G,
        r"\b(?:Dear|Hi|Hey|Hello)\s+(?:(?:Mr|Ms|Mrs|Dr)\.?\s+)?([A-Z][A-Za-z.]*(?:\s+[A-Z][A-Z.]*\b){0,3})",
    )
    .captures_iter(body)
    .filter_map(|c| c.get(1))
    .filter(|m| {
        let first = m.as_str().split_whitespace().next().unwrap_or("");
        !GENERIC.contains(&first.to_lowercase().as_str())
    })
    .map(|m| (m.start(), m.end()))
    .collect()
}

/// Cuts an email into tokens, with `names` (counterparty spans the extraction
/// found) and greeting names slotted as `{NAME}`.
pub fn tokenize(body: &str, names: &[&str]) -> Vec<Token> {
    let mut spans: Vec<(usize, usize, Slot)> = Vec::new();
    let take = |spans: &mut Vec<(usize, usize, Slot)>, s: usize, e: usize, slot: Slot| {
        if s < e && !spans.iter().any(|&(a, b, _)| s < b && a < e) {
            spans.push((s, e, slot));
        }
    };
    for (s, e) in crate::extraction::money::find_amounts(body)
        .iter()
        .map(|a| (a.start, a.end))
    {
        take(&mut spans, s, e, Slot::Amount);
    }
    for name in names.iter().map(|n| n.trim()).filter(|n| n.len() >= 2) {
        for (s, _) in body.match_indices(name) {
            take(&mut spans, s, s + name.len(), Slot::Name);
        }
    }
    for (s, e) in greeting_names(body) {
        take(&mut spans, s, e, Slot::Name);
    }
    for (slot, pattern) in slot_patterns() {
        for m in pattern.find_iter(body) {
            if slot == Slot::Reference && !m.as_str().bytes().any(|b| b.is_ascii_digit()) {
                continue;
            }
            take(&mut spans, m.start(), m.end(), slot);
        }
    }
    spans.sort_by_key(|&(s, _, _)| s);

    let mut tokens = Vec::new();
    let mut pos = 0;
    let push_literal = |tokens: &mut Vec<Token>, text: &str| {
        let mut space = text.starts_with(char::is_whitespace);
        let mut word_start: Option<usize> = None;
        for (i, c) in text
            .char_indices()
            .chain(std::iter::once((text.len(), ' ')))
        {
            if c.is_whitespace() {
                if let Some(ws) = word_start.take() {
                    let w = &text[ws..i];
                    tokens.push(Token {
                        text: w.to_string(),
                        slot: None,
                        raw: w.to_string(),
                        space_before: space,
                    });
                }
                space = true;
            } else if word_start.is_none() {
                word_start = Some(i);
            }
        }
    };
    let space_pending = |tokens: &[Token], body: &str, at: usize| -> bool {
        at == 0 && tokens.is_empty() || body[..at].ends_with(char::is_whitespace)
    };
    for (s, e, slot) in spans {
        push_literal(&mut tokens, &body[pos..s]);
        let space_before = space_pending(&tokens, body, s);
        tokens.push(Token {
            text: slot.marker().to_string(),
            slot: Some(slot),
            raw: body[s..e].to_string(),
            space_before,
        });
        pos = e;
    }
    push_literal(&mut tokens, &body[pos..]);
    tokens
}

/// The skeleton's token texts.
pub fn texts(tokens: &[Token]) -> Vec<String> {
    tokens.iter().map(|t| t.text.clone()).collect()
}

/// Positional similarity of two equally long token sequences; a wildcard in
/// the cluster template matches anything. Different lengths score 0.
pub fn similarity(template: &[String], tokens: &[String]) -> f64 {
    if template.is_empty() || template.len() != tokens.len() {
        return 0.0;
    }
    let same = template
        .iter()
        .zip(tokens)
        .filter(|(a, b)| a == b || a.as_str() == WILDCARD)
        .count();
    same as f64 / template.len() as f64
}

/// The cluster template after `tokens` joins it: differing positions become
/// wildcards.
pub fn merge(template: &[String], tokens: &[String]) -> Vec<String> {
    template
        .iter()
        .zip(tokens)
        .map(|(a, b)| {
            if a == b {
                a.clone()
            } else {
                WILDCARD.to_string()
            }
        })
        .collect()
}

/// The best cluster for `tokens` among `(id, template)` candidates: same
/// length, same leading token, similarity at least [`SIMILARITY`].
pub fn best_cluster<'a, I>(candidates: I, tokens: &[String]) -> Option<&'a str>
where
    I: IntoIterator<Item = (&'a str, &'a [String])>,
{
    candidates
        .into_iter()
        .filter(|(_, t)| t.first() == tokens.first())
        .map(|(id, t)| (id, similarity(t, tokens)))
        .filter(|&(_, s)| s >= SIMILARITY)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(id, _)| id)
}

/// Stored form of a skeleton.
/// Text with every variable value replaced by its slot marker, plus names the
/// skeleton keeps (ALL-CAPS words that are not bank or rail terms) and any
/// digit left over: for a bug report the user copies themselves (plan F2).
pub fn redact(text: &str) -> String {
    const KEEP: &[&str] = &[
        "INR", "UPI", "NEFT", "IMPS", "RTGS", "ATM", "POS", "EMI", "OTP", "VPA", "IFSC", "NACH",
        "IST", "HDFC", "ICICI", "SBI", "IDFC", "HSBC", "AXIS", "RBL", "YES", "CSB", "BANK",
    ];
    texts(&tokenize(text, &[]))
        .into_iter()
        .map(|t| {
            let letters = t.trim_matches(|c: char| !c.is_alphanumeric());
            if letters.len() >= 2
                && letters.chars().all(|c| c.is_ascii_uppercase())
                && !KEEP.contains(&letters)
            {
                Slot::Name.marker().to_string()
            } else if t.starts_with('{') {
                t
            } else {
                t.chars()
                    .map(|c| if c.is_ascii_digit() { '#' } else { c })
                    .collect()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn join(tokens: &[String]) -> String {
    tokens.join(" ")
}

/// Inverse of [`join`].
pub fn split(skeleton: &str) -> Vec<String> {
    skeleton.split(' ').map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skel(body: &str, names: &[&str]) -> String {
        join(&texts(&tokenize(body, names)))
    }

    const HDFC: &str = "Dear Card Member, Thank you for using your HDFC Bank Credit Card ending 4321 for Rs 1,250.00 at AMAZON PAY INDIA on 14-09-2026 10:15:32. Authorization code:- 012345.";

    #[test]
    fn variable_spans_become_typed_slots() {
        assert_eq!(
            skel(HDFC, &["AMAZON PAY INDIA"]),
            "Dear Card Member, Thank you for using your HDFC Bank Credit Card ending {NUM} for Rs {AMT} at {NAME} on {DATE} {TIME} . Authorization code:- {NUM} ."
        );
        assert_eq!(
            skel(
                "Rs.450.00 debited from account XX7788 to VPA chai@okaxis RAMESH KUMAR. Ref 601234567890.",
                &["RAMESH KUMAR"]
            ),
            "Rs. {AMT} debited from account {ACCT} to VPA {VPA} {NAME} . Ref {REF} ."
        );
    }

    #[test]
    fn a_greeting_name_is_slotted_but_a_generic_salutation_is_not() {
        assert!(skel("Hey Aditya You've added money", &[]).starts_with("Hey {NAME} You've"));
        assert!(skel("Dear Customer, Rs 5 debited", &[]).starts_with("Dear Customer,"));
    }

    #[test]
    fn slots_remember_their_text_and_spacing() {
        let t = tokenize("Rs.450.00 to x@ok", &[]);
        assert_eq!(t[0].text, "Rs.");
        assert_eq!(t[1].slot, Some(Slot::Amount));
        assert_eq!(t[1].raw, "450.00");
        assert!(!t[1].space_before);
        assert_eq!(t[3].raw, "x@ok");
        assert!(t[3].space_before);
    }

    /// Same template, other values: one skeleton (the F5.1 property).
    #[test]
    fn emails_differing_only_in_values_share_a_skeleton() {
        let other = "Dear Card Member, Thank you for using your HDFC Bank Credit Card ending 9876 for Rs 99.00 at SWIGGY on 02-10-2026 21:01:09. Authorization code:- 998877.";
        assert_eq!(skel(HDFC, &["AMAZON PAY INDIA"]), skel(other, &["SWIGGY"]));
    }

    #[test]
    fn drain_groups_similar_skeletons_and_wildcards_the_difference() {
        let a = split("Rs {AMT} debited from a/c {ACCT} at {NAME} on {DATE}");
        let b = split("Rs {AMT} debited from a/c {ACCT} to {NAME} on {DATE}");
        assert!(similarity(&a, &b) >= SIMILARITY);
        let m = merge(&a, &b);
        assert_eq!(
            join(&m),
            "Rs {AMT} debited from a/c {ACCT} <*> {NAME} on {DATE}"
        );
        assert_eq!(similarity(&m, &b), 1.0);

        let other_template = split("Your OTP is {NUM} do not share it with anyone ever");
        let candidates = [("t1", m.as_slice()), ("t2", other_template.as_slice())];
        assert_eq!(best_cluster(candidates, &a), Some("t1"));
        let unrelated = split("Rs {AMT} credited to a/c {ACCT} by {NAME} via {REF}");
        assert_eq!(best_cluster(candidates, &unrelated), None);
    }

    #[test]
    fn a_different_length_or_leading_token_never_joins() {
        let a = split("A b c d");
        assert_eq!(similarity(&a, &split("A b c")), 0.0);
        assert_eq!(best_cluster([("t", a.as_slice())], &split("Z b c d")), None);
    }
}
