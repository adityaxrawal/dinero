//! Detects foreign-currency fields on a transaction.
//!
//! A foreign charge carries both the original amount and the settled home-currency
//! amount, and conflating the two would misstate spending. This recovers the
//! original amount, its currency and the exchange rate so both are recorded.
use regex::Regex;
use std::sync::OnceLock;

static EXCHANGE_RATE_RE: OnceLock<Regex> = OnceLock::new();

#[derive(Debug, Default, Clone, PartialEq)]
pub struct FxFields {
    pub original_amount_minor: Option<i64>,
    pub original_currency: Option<String>,
    pub exchange_rate: Option<f64>,
}

/// Detects the original currency, amount and rate on a foreign transaction.
///
/// A foreign charge carries two amounts: what was billed abroad and what was
/// settled at home. Conflating them would misstate spending, so both are
/// recovered and the settled currency is passed in to distinguish which is which.
pub fn detect_fx_fields(body: &str, settled_currency: &str) -> FxFields {
    let mut fields = FxFields::default();

    // Prefix form only ("USD 100.00 spent"): a suffix form is most often the
    // "1 USD" of a quoted rate, which is not a foreign spend.
    let settled = settled_currency.to_uppercase();
    if let Some(span) = crate::extraction::money::find_amounts(body)
        .into_iter()
        .find(|a| a.prefixed && a.currency != settled)
    {
        fields.original_currency = Some(span.currency.to_string());
        fields.original_amount_minor = Some(span.minor);
    }

    if fields.original_currency.is_some() {
        let rate_re = EXCHANGE_RATE_RE.get_or_init(|| {
            Regex::new(r"(?i)(?:exchange\s*rate|conversion\s*rate|rate\s*of)\s*(?:is|:)?\s*(?:1\s*[a-z]{3}\s*=\s*)?(?:rs\.?|inr|₹)?\s*([\d]+(?:\.\d+)?)")
                .unwrap()
        });
        if let Some(caps) = rate_re.captures(body) {
            fields.exchange_rate = caps.get(1).unwrap().as_str().parse::<f64>().ok();
        }
    }

    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_foreign_currency_fields_extracted_when_present() {
        let body = "You spent USD 100.00 on your HDFC Bank credit card. Exchange rate: 1 USD = 83.25 INR. Amount charged: Rs 8,325.00.";
        let fields = detect_fx_fields(body, "INR");
        assert_eq!(fields.original_currency, Some("USD".to_string()));
        assert_eq!(fields.original_amount_minor, Some(10000));
        assert_eq!(fields.exchange_rate, Some(83.25));
    }

    #[test]
    fn test_foreign_currency_fields_null_when_absent() {
        let body = "Rs 1,500.00 spent on your HDFC Bank credit card at Amazon on 25-May-23.";
        let fields = detect_fx_fields(body, "INR");
        assert_eq!(fields.original_currency, None);
        assert_eq!(fields.original_amount_minor, None);
        assert_eq!(fields.exchange_rate, None);
    }

    #[test]
    fn test_settled_inr_amount_always_populated() {
        let body = "INR 1,500.00 debited from your account.";
        let fields = detect_fx_fields(body, "INR");
        assert_eq!(
            fields.original_currency, None,
            "the settled currency itself must never be treated as a foreign currency"
        );

        let fx_body = "USD 50.00 spent. Rs 4,150.00 charged to your card.";
        let fields = detect_fx_fields(fx_body, "INR");
        assert_eq!(fields.original_currency, Some("USD".to_string()));
    }

    #[test]
    fn test_no_exchange_rate_stated_leaves_it_null() {
        let body = "You spent USD 100.00 on your card. Rs 8,325.00 will be charged.";
        let fields = detect_fx_fields(body, "INR");
        assert_eq!(fields.original_currency, Some("USD".to_string()));
        assert_eq!(
            fields.exchange_rate, None,
            "no rate was stated in the source text -- must not be guessed or backfilled"
        );
    }

    #[test]
    fn foreign_amounts_use_the_shared_grammar() {
        let fields = detect_fx_fields("$14.08 spent on your card. Rs.1,190.00 billed.", "INR");
        assert_eq!(fields.original_currency.as_deref(), Some("USD"));
        assert_eq!(fields.original_amount_minor, Some(1408));

        let fields = detect_fx_fields("EUR 1,234.5 spent abroad", "INR");
        assert_eq!(fields.original_amount_minor, Some(123_450));
    }

    #[test]
    fn the_spent_amount_wins_over_a_rate_quoted_first() {
        let body = "Rate 1 USD = 83.25 INR. You spent USD 100.00 at Hotel X.";
        let fields = detect_fx_fields(body, "INR");
        assert_eq!(fields.original_amount_minor, Some(10_000));
        assert_eq!(
            fields.exchange_rate, None,
            "\"Rate 1 USD\" is not \"rate of\" / \"exchange rate\""
        );
    }

    #[test]
    fn a_quoted_rate_alone_is_not_a_foreign_spend() {
        let fields = detect_fx_fields("Rs 500 spent. Today 1 USD = 83.25 INR.", "INR");
        assert_eq!(fields, FxFields::default());
    }
}
