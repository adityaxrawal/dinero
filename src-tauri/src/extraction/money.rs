//! One grammar for amounts in bank mail (plan F1).
//!
//! Extraction, the ensemble cross-check, foreign-currency detection and LLM
//! grounding used to read numbers with three separate parsers that drifted
//! apart: "Rs.89.00" parsed in one and failed in another (U-03), and grounding
//! could reject an amount extraction had read correctly. Everything that turns
//! text into minor units now goes through this module, so they cannot disagree.
use regex::Regex;
use std::sync::OnceLock;

/// A ceiling on parsed amounts. A long reference number misread as an amount
/// would otherwise be booked as an absurd figure instead of being rejected.
const MAX_PLAUSIBLE_AMOUNT_MINOR: i64 = 1_000_000_000_000_000;

/// A currency-marked amount found in text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmountSpan {
    pub minor: i64,
    /// ISO-4217 code.
    pub currency: &'static str,
    /// Whether the currency came before the figure ("Rs 500") rather than after
    /// it ("500 INR"). Banks put the transaction amount in prefix form far more
    /// often, so callers prefer it.
    pub prefixed: bool,
    /// Byte range of the figure (without the currency marker).
    pub start: usize,
    pub end: usize,
}

/// Parses a captured amount string into minor units, exactly (no floats).
///
/// Accepts digit grouping with commas or spaces, an optional decimal part and
/// surrounding currency text. A dot straight after a letter belongs to the
/// currency ("Rs.2500.00"), and a trailing full stop ("for Rs 706.00.") is
/// prose; neither is a decimal point. A third or later decimal digit rounds
/// half-up. Returns None, never zero, when no amount can be read.
pub fn parse_amount_minor(s: &str) -> Option<i64> {
    let mut digits_and_dots = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    for c in s.chars() {
        if c.is_ascii_digit() || (c == '.' && !prev.is_some_and(char::is_alphabetic)) {
            digits_and_dots.push(c);
        }
        prev = Some(c);
    }
    let figure = digits_and_dots.trim_end_matches('.');
    let (whole, frac) = figure.split_once('.').unwrap_or((figure, ""));
    if frac.contains('.') || (whole.is_empty() && frac.is_empty()) {
        return None;
    }
    let mut minor: i64 = 0;
    for d in whole.bytes() {
        minor = minor.checked_mul(10)?.checked_add(i64::from(d - b'0'))?;
    }
    let frac = frac.as_bytes();
    let digit = |i: usize| frac.get(i).map_or(0, |d| i64::from(d - b'0'));
    minor = minor
        .checked_mul(100)?
        .checked_add(digit(0) * 10 + digit(1) + i64::from(digit(2) >= 5))?;
    (minor <= MAX_PLAUSIBLE_AMOUNT_MINOR).then_some(minor)
}

/// Currency markers and their ISO code. Longer spellings first so "Rs." wins
/// over "Rs".
const CURRENCIES: &[(&str, &str)] = &[
    ("rs", "INR"),
    ("inr", "INR"),
    ("₹", "INR"),
    ("usd", "USD"),
    ("$", "USD"),
    ("eur", "EUR"),
    ("€", "EUR"),
    ("gbp", "GBP"),
    ("£", "GBP"),
    ("jpy", "JPY"),
    ("¥", "JPY"),
    ("aed", "AED"),
    ("sgd", "SGD"),
    ("aud", "AUD"),
    ("cad", "CAD"),
    ("chf", "CHF"),
    ("hkd", "HKD"),
    ("thb", "THB"),
    ("myr", "MYR"),
    ("nzd", "NZD"),
];

/// ISO code for a currency marker ("Rs.", "₹", "usd" ...).
pub fn currency_code(marker: &str) -> Option<&'static str> {
    let m = marker.trim().trim_end_matches('.').to_lowercase();
    CURRENCIES
        .iter()
        .find(|(k, _)| *k == m)
        .map(|(_, iso)| *iso)
}

/// A figure: comma-grouped, or space-grouped only in a valid Indian or
/// Western pattern ("1 00 000", "100 000") so "Rs 500 12 Dec" stays 500.
const FIGURE: &str = r"(?:\d{1,2}(?:[ \u{a0}]\d{2})*[ \u{a0}]\d{3}(?:\.\d+)?|\d{1,3}(?:[ \u{a0}]\d{3})+(?:\.\d+)?|\d[\d,]*(?:\.\d+)?|\.\d+)";

fn amount_regexes() -> (&'static Regex, &'static Regex) {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    static SUFFIX: OnceLock<Regex> = OnceLock::new();
    let words = r"rs\.?|inr|usd|eur|gbp|jpy|aed|sgd|aud|cad|chf|hkd|thb|myr|nzd";
    let prefix = PREFIX.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)(?:\b(?:{words})|[₹$€£¥])\s*(?:[:-]\s*)?(?P<fig>{FIGURE})"
        ))
        .unwrap()
    });
    let suffix = SUFFIX.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)(?P<fig>{FIGURE})\s*(?:/-\s*)?(?P<cur>(?:{words})\b|[₹$€£¥])"
        ))
        .unwrap()
    });
    (prefix, suffix)
}

/// Every currency-marked amount in `text`, in text order.
pub fn find_amounts(text: &str) -> Vec<AmountSpan> {
    let (prefix, suffix) = amount_regexes();
    let mut spans: Vec<AmountSpan> = Vec::new();
    for caps in prefix.captures_iter(text) {
        let whole = caps.get(0).unwrap();
        let fig = caps.name("fig").unwrap();
        let marker = text[whole.start()..fig.start()]
            .trim_end_matches(|c: char| c.is_whitespace() || c == ':' || c == '-' || c == '\u{a0}');
        if let (Some(minor), Some(currency)) = (
            parse_amount_minor(figure_text(fig.as_str())),
            currency_code(marker),
        ) {
            spans.push(AmountSpan {
                minor,
                currency,
                prefixed: true,
                start: fig.start(),
                end: fig.end(),
            });
        }
    }
    for caps in suffix.captures_iter(text) {
        let fig = caps.name("fig").unwrap();
        if spans
            .iter()
            .any(|s| s.start < fig.end() && fig.start() < s.end)
        {
            continue;
        }
        if let (Some(minor), Some(currency)) = (
            parse_amount_minor(figure_text(fig.as_str())),
            currency_code(caps.name("cur").unwrap().as_str()),
        ) {
            spans.push(AmountSpan {
                minor,
                currency,
                prefixed: false,
                start: fig.start(),
                end: fig.end(),
            });
        }
    }
    spans.sort_by_key(|s| s.start);
    spans
}

/// A foreign-currency charge and the INR amount billed for it, when the alert
/// prints the two side by side ("USD 14.08 (INR 1,201.50)", "Rs 1,201.50 for
/// USD 14.08"). Only an adjacent INR figure counts: one further away is a
/// balance or a limit, and a rate is never invented (plan F8).
pub fn billed_pair(text: &str) -> Option<(AmountSpan, AmountSpan)> {
    let spans = find_amounts(text);
    let foreign = spans.iter().find(|s| s.currency != "INR")?;
    let inr = spans.iter().filter(|s| s.currency == "INR").find(|inr| {
        let (a, b) = if inr.start < foreign.start {
            (inr.end, foreign.start)
        } else {
            (foreign.end, inr.start)
        };
        let gap = text[a..b].to_lowercase();
        gap.len() <= 30
            && !gap.contains(". ")
            && !gap.contains(';')
            && !gap.contains('\n')
            && !["bal", "limit", "avl", "available"]
                .iter()
                .any(|w| gap.contains(w))
    })?;
    Some((foreign.clone(), inr.clone()))
}

/// The amount a single-amount reader should take: the first prefix-form
/// amount, else the first suffix-form one.
pub fn primary_amount(text: &str) -> Option<AmountSpan> {
    let spans = find_amounts(text);
    spans.iter().find(|s| s.prefixed).or(spans.first()).cloned()
}

/// Drops a trailing grouping comma ("Rs 500, on ...").
fn figure_text(fig: &str) -> &str {
    fig.trim_end_matches(',')
}

/// Whether `minor` appears in `text` as a whole figure, with or without a
/// currency marker. "1,200.00", "1200", "1 200.00" and "Rs.1200" all hold
/// 120000; "1.50" and "2100" do not hold 50 or 100 (audit A-14).
pub fn contains_amount(text: &str, minor: i64) -> bool {
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    let number = NUMBER.get_or_init(|| Regex::new(r"\d[\d,]*(?:\.\d+)?").unwrap());
    let bytes = text.as_bytes();
    number.find_iter(text).any(|m| {
        // A figure right after "<digit>." is the fraction of another number.
        let in_fraction =
            m.start() >= 2 && bytes[m.start() - 1] == b'.' && bytes[m.start() - 2].is_ascii_digit();
        !in_fraction && exact_minor(figure_text(m.as_str())) == Some(minor)
    }) || find_amounts(text).iter().any(|s| s.minor == minor)
}

/// Minor units of a bare figure, only when it has at most two significant
/// decimals: "1.005" is not 101 for grounding purposes.
fn exact_minor(fig: &str) -> Option<i64> {
    match fig.split_once('.') {
        Some((_, frac)) if frac.len() > 2 && frac[2..].bytes().any(|b| b != b'0') => None,
        _ => parse_amount_minor(fig),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_figure_style() {
        let cases: &[(&str, Option<i64>)] = &[
            ("1500", Some(150_000)),
            ("1500.00", Some(150_000)),
            ("1,500.5", Some(150_050)),
            ("1,00,000", Some(10_000_000)),
            ("100,000.00", Some(10_000_000)),
            ("1 00 000", Some(10_000_000)),
            ("Rs.2500.00", Some(250_000)),
            ("Rs. 89.00", Some(8_900)),
            ("INR 706.00.", Some(70_600)),
            ("₹10,50,000", Some(105_000_000)),
            (".50", Some(50)),
            ("1.005", Some(101)),
            ("1.004", Some(100)),
            ("0", Some(0)),
            ("", None),
            ("Rs.", None),
            ("1.2.3", None),
            ("99999999999999999999", None),
            ("123456789012345678", None),
        ];
        for (input, want) in cases {
            assert_eq!(parse_amount_minor(input), *want, "{input:?}");
        }
    }

    #[test]
    fn finds_amounts_in_every_currency_style() {
        let cases: &[(&str, i64, &str, bool)] = &[
            ("Rs 1500.00 spent", 150_000, "INR", true),
            ("Rs.89.00 debited", 8_900, "INR", true),
            ("INR 1,00,000 credited", 10_000_000, "INR", true),
            ("₹10,50,000 sent", 105_000_000, "INR", true),
            ("₹ 1 00 000 sent", 10_000_000, "INR", true),
            ("Rs 500/- paid", 50_000, "INR", true),
            ("amount: Rs: 250", 25_000, "INR", true),
            ("1,234.50 INR debited", 123_450, "INR", false),
            ("500 Rs. paid", 50_000, "INR", false),
            ("2,500/- INR", 250_000, "INR", false),
            ("USD 14.08 spent", 1_408, "USD", true),
            ("$14.08 spent", 1_408, "USD", true),
            ("€9.99 charged", 999, "EUR", true),
            ("£12 charged", 1_200, "GBP", true),
            ("¥1500 charged", 150_000, "JPY", true),
            ("AED 250.00", 25_000, "AED", true),
            ("sgd 3.5", 350, "SGD", true),
            ("Amount\nINR\n500.00", 50_000, "INR", true),
        ];
        for (text, minor, currency, prefixed) in cases {
            let span = primary_amount(text).unwrap_or_else(|| panic!("no amount in {text:?}"));
            assert_eq!(
                (span.minor, span.currency, span.prefixed),
                (*minor, *currency, *prefixed),
                "{text:?}"
            );
        }
    }

    #[test]
    fn space_grouping_does_not_swallow_the_next_number() {
        let span = primary_amount("Rs 500 12 Dec").unwrap();
        assert_eq!(span.minor, 50_000);
    }

    #[test]
    fn words_merely_containing_a_currency_code_are_not_markers() {
        assert!(find_amounts("Cars 2024 and Paused 300").is_empty());
        assert!(find_amounts("Cards 1234 and Rewards 500 are active").is_empty());
    }

    #[test]
    fn prefix_amount_is_preferred_over_an_earlier_suffix_amount() {
        let span = primary_amount("Limit 5,000 INR. Rs 120 spent").unwrap();
        assert_eq!((span.minor, span.prefixed), (12_000, true));
        assert_eq!(find_amounts("Limit 5,000 INR. Rs 120 spent").len(), 2);
    }

    #[test]
    fn contains_amount_matches_whole_figures_only() {
        let yes: &[(&str, i64)] = &[
            ("Rs.89.00 debited", 8_900),
            ("Rs 1,200.00 spent", 120_000),
            ("amount 1200 spent", 120_000),
            ("paid 89.5 to X", 8_950),
            ("₹10,50,000 sent", 105_000_000),
            ("₹ 1 00 000 sent", 10_000_000),
            ("for Rs 706.00.", 70_600),
            ("total 1.500 due", 150),
        ];
        for (text, minor) in yes {
            assert!(
                contains_amount(text, *minor),
                "{text:?} should hold {minor}"
            );
        }
        let no: &[(&str, i64)] = &[
            ("Rs 1.50 spent", 5_000),
            ("Rs 2100 spent", 10_000),
            ("Rs 1000 spent", 10_000),
            ("Rs 100.50 spent", 10_000),
            ("total 1.005 due", 101),
            ("Rs 10 and 50", 1_050_000),
        ];
        for (text, minor) in no {
            assert!(
                !contains_amount(text, *minor),
                "{text:?} should not hold {minor}"
            );
        }
    }

    #[test]
    fn currency_codes_normalise() {
        assert_eq!(currency_code("Rs."), Some("INR"));
        assert_eq!(currency_code("₹"), Some("INR"));
        assert_eq!(currency_code("usd"), Some("USD"));
        assert_eq!(currency_code("xyz"), None);
    }

    #[test]
    fn a_foreign_charge_pairs_only_with_an_adjacent_inr_amount() {
        let (f, i) = billed_pair("USD 14.08 (INR 1,201.50) spent on your card XX1122").unwrap();
        assert_eq!((f.minor, f.currency, i.minor), (1408, "USD", 120_150));
        let (f, i) = billed_pair("Rs.1,201.50 spent for USD 14.08 at OPENAI").unwrap();
        assert_eq!((f.minor, i.minor), (1408, 120_150));
        assert!(billed_pair("USD 14.08 spent at OPENAI. Avl limit: INR 1,50,000").is_none());
        assert!(billed_pair("USD 14.08 spent on your card ending 1122 at OPENAI").is_none());
        assert!(billed_pair("Rs 500 debited from a/c 1234").is_none());
    }
}
