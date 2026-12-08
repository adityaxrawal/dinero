//! Who the money went to, and over which rail (plan F3, U-05, U-08).
//!
//! Runs after every extraction layer, the AI included. It only reads spans the
//! email prints: the other party's VPA and account, the kind of counterparty,
//! and a rail from the reference number's shape when the wording names none.
//! Anything it cannot establish stays `unknown` / `None`.
use crate::extraction::ladder::ExtractionResult;
use regex::Regex;
use std::sync::OnceLock;

pub const KINDS: &[&str] = &[
    "merchant",
    "person",
    "own_account",
    "bank",
    "government",
    "employer",
    "unknown",
];

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

/// Fills `counterparty_vpa`, `counterparty_account`, `counterparty_kind` and,
/// when still empty, `channel` from the reference shape.
pub fn annotate(obs: &mut ExtractionResult, body: &str) {
    billed_in_inr(obs, body);
    if obs.counterparty_vpa.is_none() {
        obs.counterparty_vpa = counterparty_vpa(body);
    }
    if obs.counterparty_account.is_none() {
        obs.counterparty_account = counterparty_account(body, obs.direction.as_deref());
    }
    if obs.channel.is_none() {
        obs.channel = obs
            .reference_id
            .as_deref()
            .and_then(rail_from_reference)
            .map(str::to_string);
    }
    if obs.merchant_raw.is_none() {
        obs.merchant_raw = named_payee(body);
    }
    if obs.counterparty_kind.is_none() {
        obs.counterparty_kind = Some(kind(obs, body).to_string());
    }
    // Jupiter's Edge CSB RuPay credit card prints no card number: the
    // product is the card's identity (owner, 2026-12-08), kept apart from
    // the Jupiter savings account and its Pots.
    if obs.masked_identifier.is_none() && edge_csb_card(body) {
        obs.instrument_type = Some("credit_card".to_string());
        obs.issuer_name = Some("Jupiter".to_string());
        obs.masked_identifier = Some("Edge CSB".to_string());
    }
    // Owner decision D9 (U-16): a Jupiter Pot move names no card or account;
    // it is booked on a "Jupiter Pots" sub-account, from the pot's side.
    if obs.masked_identifier.is_none() {
        if let Some(added) = crate::extraction::ladder::pot_move(body) {
            obs.instrument_type = Some("wallet".to_string());
            obs.issuer_name = Some("Jupiter Pots".to_string());
            obs.masked_identifier = Some("Pots".to_string());
            obs.direction = Some(if added { "credit" } else { "debit" }.to_string());
        }
    }
}

/// The payee a transfer names ("for a transfer to payee Aditya Rawal Slice
/// using ..."), exactly as printed.
fn named_payee(body: &str) -> Option<String> {
    static PAYEE: OnceLock<Regex> = OnceLock::new();
    re(
        &PAYEE,
        r"(?i)\bto\s+payee\s+([A-Za-z][A-Za-z .&'-]{1,60}?)\s+(?:using|via|through|from|on|with)\b",
    )
    .captures(body)
    .map(|c| c[1].trim().to_string())
    .filter(|p| p.chars().filter(|c| c.is_alphabetic()).count() >= 3)
}

/// A Jupiter Edge (or Edge+) CSB Bank credit-card alert.
fn edge_csb_card(body: &str) -> bool {
    static EDGE: OnceLock<Regex> = OnceLock::new();
    static PAYMENT: OnceLock<Regex> = OnceLock::new();
    re(&EDGE, r"(?i)\bedge\+?\s*csb\s+bank\s+credit\s+card\b").is_match(body)
        && re(&PAYMENT, r"(?i)\bcredit\s+card\s+payment\b").is_match(body)
}

/// What to show for a counterparty the email names only by account or VPA:
/// "To A/c *5544", "From friend@okaxis". The account wins, being the more
/// specific; with neither there is nothing to show.
pub fn fallback_label(
    direction: Option<&str>,
    account: Option<&str>,
    vpa: Option<&str>,
) -> Option<String> {
    let side = if direction == Some("credit") {
        "From"
    } else {
        "To"
    };
    account.map(|a| format!("{side} A/c {a}")).or_else(|| {
        vpa.map(|v| {
            if v.starts_with('*') {
                format!("{side} VPA {v}")
            } else {
                format!("{side} {v}")
            }
        })
    })
}

/// A foreign charge the alert also prints in INR is booked in INR, with the
/// foreign amount kept as the original (plan F8). With no INR amount printed
/// it stays in its own currency: totals leave it out until the statement.
fn billed_in_inr(obs: &mut ExtractionResult, body: &str) {
    if obs.currency.as_deref().is_none_or(|c| c == "INR") || obs.original_amount_minor.is_some() {
        return;
    }
    if let Some((foreign, inr)) = crate::extraction::money::billed_pair(body) {
        if obs.amount_minor == Some(foreign.minor)
            && obs.currency.as_deref() == Some(foreign.currency)
        {
            obs.original_amount_minor = Some(foreign.minor);
            obs.original_currency = Some(foreign.currency.to_string());
            obs.amount_minor = Some(inr.minor);
            obs.currency = Some("INR".to_string());
        }
    }
}

/// The payee's / payer's VPA: "to VPA x@y", "from VPA x@y", "VPA: x@y".
/// A fully masked handle ("to VPA ********20") is kept exactly as printed
/// (owner decision D7, U-11): it is the only counterparty such alerts carry.
fn counterparty_vpa(body: &str) -> Option<String> {
    static VPA: OnceLock<Regex> = OnceLock::new();
    static MASKED: OnceLock<Regex> = OnceLock::new();
    re(
        &VPA,
        r"(?i)\b(?:to|from|by)\s+(?:the\s+)?vpa[:\s]+([\w.\-]+@[a-z][\w.\-]*)",
    )
    .captures(body)
    .map(|c| c[1].to_lowercase())
    .or_else(|| {
        re(
            &MASKED,
            r"(?i)\b(?:to|from|by)\s+(?:the\s+)?vpa[:\s]+(\*{3,}[\w]{1,4})\b",
        )
        .captures(body)
        .map(|c| c[1].to_string())
    })
}

/// The other party's account: "to account *6969", "beneficiary A/c ending
/// XX5544", and on a credit "from ... account XX7788".
fn counterparty_account(body: &str, direction: Option<&str>) -> Option<String> {
    static TO: OnceLock<Regex> = OnceLock::new();
    static FROM: OnceLock<Regex> = OnceLock::new();
    let acct = r"(?:a/c|acc|acct|account)(?:\s+(?:no\.?|number|ending(?:\s+in)?|ending\s+with))?[\s:]*([Xx*]*\d{3,})";
    let to = re(
        &TO,
        &format!(r"(?i)(?:\bto\s+(?:the\s+)?|beneficiary\s+(?:\w+\s+){{0,2}}?){acct}"),
    );
    if let Some(c) = to.captures(body) {
        return Some(c[1].to_string());
    }
    if direction == Some("credit") {
        let from = re(
            &FROM,
            &format!(r"(?i)\bfrom\s+(?:[A-Za-z]+\s+){{0,3}}?{acct}"),
        );
        return from.captures(body).map(|c| c[1].to_string());
    }
    None
}

/// Rail from a reference number's shape. A 12-digit RRN is shared by UPI and
/// IMPS, so it decides nothing.
pub fn rail_from_reference(reference: &str) -> Option<&'static str> {
    let r = reference.trim().as_bytes();
    let ifsc = |r: &[u8]| r.len() > 5 && r[..4].iter().all(u8::is_ascii_uppercase);
    match r.len() {
        16 if ifsc(r) && r[4] == b'N' => Some("neft"),
        22 if ifsc(r) && r[4] == b'R' => Some("rtgs"),
        _ => None,
    }
}

const BUSINESS_MARKERS: &[&str] = &[
    "pvt",
    "private",
    "ltd",
    "limited",
    "llp",
    "inc",
    "technologies",
    "technology",
    "retail",
    "india",
    "services",
    "enterprises",
    "solutions",
    "stores",
    "store",
    "stall",
    "shop",
    "mart",
    "cafe",
    "restaurant",
    "hotel",
    "traders",
    "trading",
    "medical",
    "pharma",
    "pharmacy",
    "foods",
    "agency",
    "agencies",
    "centre",
    "center",
    "bazaar",
    "corporation",
    "co",
    "company",
    "industries",
    "motors",
    "fuels",
    "petroleum",
    "hospital",
    "clinic",
    "school",
    "college",
    "university",
    "marketplace",
    "internet",
    "online",
    "digital",
    "networks",
    "telecom",
    "insurance",
    "finance",
    "securities",
    "capital",
    "subscr",
    "subscription",
    "club",
];

/// Payment-aggregator merchant names ("PYU*SWIGGY", "RAZ*ZOMATO").
fn aggregator_prefix(name: &str) -> bool {
    static P: OnceLock<Regex> = OnceLock::new();
    re(&P, r"(?i)^(?:pyu|raz|rsp|cas|paytm|bpcl|ccavenue)\s*[*_\-]").is_match(name)
}

/// A VPA that belongs to a business: a payment-gateway handle or a merchant
/// QR code.
fn merchant_vpa(vpa: &str) -> bool {
    let v = vpa.to_lowercase();
    [
        "rzp",
        "razorpay",
        "payu",
        "paytmqr",
        "bharatpe",
        "cashfree",
        "billdesk",
        "ccavenue",
        "phonepe.merchant",
        "pinelabs",
        "juspay",
    ]
    .iter()
    .any(|m| v.contains(m))
}

fn phone_vpa(vpa: &str) -> bool {
    static P: OnceLock<Regex> = OnceLock::new();
    re(&P, r"^(?:\+?91)?[6-9]\d{9}@").is_match(vpa)
}

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// 2-4 alphabetic words (initials allowed) with no business marker:
/// "M R Manoj", "PRIYA SHARMA".
fn looks_like_personal_name(name: &str) -> bool {
    let w = words(name);
    (2..=4).contains(&w.len())
        && name
            .chars()
            .all(|c| c.is_alphabetic() || c == ' ' || c == '.')
        && !w.iter().any(|x| BUSINESS_MARKERS.contains(&x.as_str()))
}

/// The sentences that carry the transaction's amount (any amount when it is
/// not known yet). With none, the opening of the message, where alerts state
/// the transaction.
fn transaction_sentences(body: &str, amount_minor: Option<i64>) -> String {
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    let sentences: Vec<&str> = re(&SPLIT, r"[.!?](?:\s+|$)|\n").split(body).collect();
    let holds = |s: &str| match amount_minor {
        Some(minor) => crate::extraction::money::contains_amount(s, minor),
        None => !crate::extraction::money::find_amounts(s).is_empty(),
    };
    let picked: Vec<&str> = sentences.into_iter().filter(|s| holds(s)).collect();
    if picked.is_empty() {
        body.chars().take(300).collect()
    } else {
        picked.join(". ")
    }
}

/// First matching rule wins; each rule has a test below.
fn kind(obs: &ExtractionResult, body: &str) -> &'static str {
    static BANK: OnceLock<Regex> = OnceLock::new();
    static GOVT: OnceLock<Regex> = OnceLock::new();
    static SALARY: OnceLock<Regex> = OnceLock::new();
    let name = obs.merchant_raw.as_deref().unwrap_or("");
    // Rules 2 and 3 read only the transaction's own sentences: a footer's
    // "Service charges and Fees" or a promo's "Processing Fee waiver" says
    // nothing about who was paid (2026-12-08 scan).
    let lower_body = transaction_sentences(body, obs.amount_minor).to_lowercase();

    // 1. Own funds: a transfer between the user's accounts, a Pot move, a
    //    card-bill payment, or a payment to the payer's own VPA.
    if crate::extraction::ladder::is_own_funds_move(body) {
        return "own_account";
    }
    // 2. Bank charges and interest; tax.
    let bank = re(
        &BANK,
        r"(?i)\b(?:interest\s+(?:credited|paid|charged)|annual\s+(?:card\s+)?fee|joining\s+fee|renewal\s+fee|late\s+payment\s+(?:fee|charges?)|finance\s+charges?|service\s+charges?|sms\s+charges?|atm\s+(?:fee|charges?)|processing\s+fee|gst\s+on\s+(?:fee|charges?|interest))\b",
    );
    if bank.is_match(name) || bank.is_match(&lower_body) {
        return "bank";
    }
    let govt = re(
        &GOVT,
        r"(?i)\b(?:tds|income\s+tax|advance\s+tax|gst\s+(?:challan|payment)|cbdt|tin[-\s]?nsdl|e-?pay\s+tax)\b",
    );
    if govt.is_match(name) || govt.is_match(&lower_body) {
        return "government";
    }
    // 3. Salary credits.
    let salary = re(&SALARY, r"(?i)\b(?:salary|sal)\b");
    if obs.direction.as_deref() == Some("credit")
        && (salary.is_match(name) || salary.is_match(&lower_body))
    {
        return "employer";
    }
    // 4. Business markers, aggregators, merchant VPAs, card purchases.
    let vpa = obs.counterparty_vpa.as_deref().unwrap_or("");
    if words(name)
        .iter()
        .any(|w| BUSINESS_MARKERS.contains(&w.as_str()))
        || aggregator_prefix(name)
        || merchant_vpa(vpa)
        || merchant_vpa(name)
    {
        return "merchant";
    }
    let card = matches!(
        obs.instrument_type.as_deref(),
        Some("credit_card" | "debit_card")
    );
    let card_rail = matches!(obs.channel.as_deref(), None | Some("pos" | "emi"));
    if card && card_rail && !name.is_empty() {
        return "merchant";
    }
    // 5. A phone-number VPA, or a personal name on a person-to-person rail.
    let p2p = matches!(
        obs.channel.as_deref(),
        Some("upi" | "imps" | "neft" | "rtgs")
    );
    if phone_vpa(vpa) || (p2p && looks_like_personal_name(name)) {
        return "person";
    }
    // 6. Not established.
    "unknown"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(
        merchant: &str,
        direction: &str,
        instrument: Option<&str>,
        channel: Option<&str>,
    ) -> ExtractionResult {
        ExtractionResult {
            merchant_raw: (!merchant.is_empty()).then(|| merchant.to_string()),
            direction: Some(direction.to_string()),
            instrument_type: instrument.map(str::to_string),
            channel: channel.map(str::to_string),
            ..Default::default()
        }
    }

    fn kind_of(o: ExtractionResult, body: &str) -> String {
        let mut o = o;
        annotate(&mut o, body);
        o.counterparty_kind.unwrap()
    }

    #[test]
    fn a_nameless_counterparty_is_labelled_by_its_account_or_vpa() {
        assert_eq!(
            fallback_label(Some("debit"), Some("*5544"), None).as_deref(),
            Some("To A/c *5544")
        );
        assert_eq!(
            fallback_label(Some("credit"), Some("XX7788"), Some("me@okhdfc")).as_deref(),
            Some("From A/c XX7788")
        );
        assert_eq!(
            fallback_label(Some("debit"), None, Some("friend@okaxis")).as_deref(),
            Some("To friend@okaxis")
        );
        assert_eq!(fallback_label(Some("debit"), None, None), None);
    }

    /// U-17: a card repayment worded as "received your repayment".
    #[test]
    fn a_card_repayment_is_own_account() {
        let body =
            "We've received your repayment of ₹1,098.25 for the slice credit card. Thank you!";
        assert!(crate::extraction::ladder::is_card_bill_payment(body));
        assert_eq!(
            kind_of(obs("", "credit", Some("credit_card"), None), body),
            "own_account"
        );
        // A refund is not a repayment.
        let refund = "We've received your refund request of ₹1,098.25 for the slice credit card.";
        assert!(!crate::extraction::ladder::is_card_bill_payment(refund));
    }

    /// D9 (U-16): a Pot move books on the "Jupiter Pots" sub-account, seen
    /// from the pot: money added is a credit to it, money taken out a debit.
    #[test]
    fn a_pot_move_is_booked_on_the_pots_sub_account() {
        for (body, direction) in [
            ("Hey Aditya You've added money to your Pot. Pot Name Home trip cost Amount Added 3000.0", "credit"),
            ("Hey Aditya You've taken money out of your Pot. Pot Name Donation Amount withdrawn 1403.0", "debit"),
        ] {
            let mut o = obs("Home trip cost", "debit", Some("wallet"), None);
            annotate(&mut o, body);
            assert_eq!(o.counterparty_kind.as_deref(), Some("own_account"));
            assert_eq!(o.issuer_name.as_deref(), Some("Jupiter Pots"));
            assert_eq!(o.instrument_type.as_deref(), Some("wallet"));
            assert!(o.masked_identifier.is_some());
            assert_eq!(o.direction.as_deref(), Some(direction), "{body}");
        }
        // Any other payment keeps the instrument it was read with.
        let mut o = obs("SWIGGY", "debit", None, None);
        annotate(&mut o, "You paid Rs 249 to SWIGGY");
        assert_eq!(o.issuer_name, None);
    }

    #[test]
    fn own_funds_moves_are_own_account() {
        let body = "Payment of Rs 6,283.00 was received on your HDFC Bank Credit Card ending 4321.";
        assert_eq!(
            kind_of(obs("", "credit", Some("credit_card"), None), body),
            "own_account"
        );
        let body = "Rs.25000.00 has been credited to the account ending xxxx5544 via IMPS.";
        assert_eq!(
            kind_of(obs("", "debit", None, Some("imps")), body),
            "own_account"
        );
    }

    /// 2026-12-08 scan: HDFC's "initiated a RTGS transaction ... for a
    /// transfer to payee Aditya Rawal Slice" names the payee only that way;
    /// the ₹11,00,000 debit went to review as missing counterparty.
    #[test]
    fn a_named_payee_is_the_counterparty() {
        let mut o = obs("", "debit", Some("bank_account"), Some("rtgs"));
        o.amount_minor = Some(110_000_000);
        annotate(
            &mut o,
            "You have successfully initiated a RTGS transaction of Rs. 11,00,000.00 from your \
             HDFC Bank A/c XX4691 for a transfer to payee Aditya Rawal Slice using HDFC Bank \
             Online Banking.",
        );
        assert_eq!(o.merchant_raw.as_deref(), Some("Aditya Rawal Slice"));
        assert!(o.has_counterparty());
    }

    /// 2026-12-08 scan (owner): Jupiter's Edge CSB RuPay credit card alerts
    /// never print a card number. The card is its own credit-card instrument,
    /// apart from the Jupiter (Federal Bank) savings account and its Pots.
    #[test]
    fn a_jupiter_edge_csb_card_alert_names_its_own_card() {
        let mut o = obs(
            "SwiggyLtd Bangalore kaIN",
            "debit",
            Some("credit_card"),
            Some("upi_credit_card"),
        );
        o.issuer_name = Some("Jupiter".into());
        o.amount_minor = Some(69900);
        annotate(
            &mut o,
            "Hey, Aditya Your RuPay Credit Card\n          payment was successful You paid ₹699.00 Paid to \
             SwiggyLtd Bangalore kaIN Disclaimer: The Edge CSB Bank credit card is issued by \
             CSB Bank- a scheduled commercial bank",
        );
        assert_eq!(o.instrument_type.as_deref(), Some("credit_card"));
        assert_eq!(o.issuer_name.as_deref(), Some("Jupiter"));
        assert_eq!(o.masked_identifier.as_deref(), Some("Edge CSB"));

        // A Jupiter savings-account payment is untouched.
        let mut upi = obs("T  Jyoshna", "debit", Some("bank_account"), Some("upi"));
        upi.issuer_name = Some("Jupiter".into());
        upi.masked_identifier = Some("8127696200@jupiteraxis".into());
        annotate(&mut upi, "Your UPI payment was successful. You paid ₹14000. The savings account is issued by Federal Bank");
        assert_eq!(
            upi.masked_identifier.as_deref(),
            Some("8127696200@jupiteraxis")
        );
    }

    /// 2026-12-08 scan: 128 purchases and UPI payments were kind "bank"
    /// because the footer or a promo mentioned "Service charges" or a
    /// "Processing Fee" waiver, which also kept every HDFC leg out of
    /// self-transfer pairing. Only the transaction's own sentence counts.
    #[test]
    fn a_fee_mentioned_in_a_footer_or_promo_does_not_make_the_payee_a_bank() {
        let mut hdfc = obs("RAVIKIRAN  K", "debit", Some("bank_account"), Some("upi"));
        hdfc.amount_minor = Some(8000);
        let body = "Dear Customer, Rs.80.00 has been debited from your account ending 4691 \
            to VPA q123@ybl RAVIKIRAN  K on 19-11-26. Your UPI transaction reference number \
            is 532312345678. Warm Regards, HDFC Bank (This is a system-generated email.Please \
            do not reply) For more details on Service charges and Fees, click here.";
        assert_eq!(kind_of(hdfc, body), "person");

        let mut sbi = obs("ZOMATO", "debit", Some("credit_card"), None);
        sbi.amount_minor = Some(17483);
        let body = "Dear Cardholder, Rs.174.83 spent on your SBI Credit Card ending 7603 at \
            ZOMATO on 10/09/26. Convert your purchases of Rs.200 and above into Flexipay EMIs. \
            Minimum Booking Amount: Rs.2,500. To know more about your exclusive offer on \
            'Interest rate and Processing Fee waiver', click here.";
        assert_eq!(kind_of(sbi, body), "merchant");

        // A fee that is the transaction is still the bank's.
        let mut fee = obs("", "debit", Some("credit_card"), None);
        fee.amount_minor = Some(59000);
        let body = "Rs.590.00 has been debited towards Annual Card Fee on your card XX7603. \
            For more details on Service charges, click here.";
        assert_eq!(kind_of(fee, body), "bank");

        // "CRED Club" is a business, not two personal-name words.
        let mut cred = obs("CRED Club", "debit", Some("bank_account"), Some("upi"));
        cred.amount_minor = Some(26200);
        assert_eq!(
            kind_of(cred, "Rs.262 debited from your slice account to CRED Club"),
            "merchant"
        );
    }

    #[test]
    fn charges_interest_and_tax() {
        assert_eq!(
            kind_of(
                obs("Annual Card Fee", "debit", Some("credit_card"), None),
                "Rs 100 debited towards Annual Card Fee"
            ),
            "bank"
        );
        assert_eq!(
            kind_of(
                obs("", "credit", None, None),
                "Interest credited Rs 312.00 to a/c XX7788"
            ),
            "bank"
        );
        assert_eq!(
            kind_of(
                obs("CBDT TAX PAYMENT", "debit", None, Some("neft")),
                "Rs 5000 paid to CBDT for Advance Tax"
            ),
            "government"
        );
    }

    #[test]
    fn salary_credit_is_employer_but_a_salary_debit_is_not() {
        assert_eq!(
            kind_of(
                obs("ACME SAL NOV", "credit", None, Some("neft")),
                "Rs 90,000 credited by NEFT ACME SAL NOV"
            ),
            "employer"
        );
        assert_ne!(
            kind_of(
                obs("ACME SAL NOV", "debit", None, Some("neft")),
                "Rs 90,000 debited ACME SAL NOV"
            ),
            "employer"
        );
    }

    #[test]
    fn merchants_by_marker_aggregator_vpa_or_card_purchase() {
        assert_eq!(
            kind_of(obs("SWIGGY PVT LTD", "debit", None, Some("upi")), ""),
            "merchant"
        );
        assert_eq!(
            kind_of(obs("PYU*SWIGGY", "debit", Some("credit_card"), None), ""),
            "merchant"
        );
        assert_eq!(
            kind_of(
                obs("ZEPTO", "debit", None, Some("upi")),
                "Rs 91 to VPA zepto.payu@hdfcbank ZEPTO"
            ),
            "merchant"
        );
        assert_eq!(
            kind_of(
                obs("AMAZON", "debit", Some("credit_card"), None),
                "Rs 1,250 spent at AMAZON"
            ),
            "merchant"
        );
    }

    #[test]
    fn people_by_phone_vpa_or_personal_name_on_a_p2p_rail() {
        assert_eq!(
            kind_of(obs("M R Manoj", "debit", None, Some("upi")), ""),
            "person"
        );
        assert_eq!(
            kind_of(obs("PRIYA SHARMA", "credit", None, Some("upi")), ""),
            "person"
        );
        assert_eq!(
            kind_of(
                obs("CHAI", "debit", None, Some("upi")),
                "Rs 20 to VPA 9876543210@ybl"
            ),
            "person"
        );
    }

    #[test]
    fn otherwise_unknown_never_guessed() {
        // One word on UPI could be a shop or a person.
        assert_eq!(
            kind_of(obs("BIGBASKET", "debit", None, Some("upi")), ""),
            "unknown"
        );
        // A shop name with a business word is not a person.
        assert_eq!(
            kind_of(obs("SURESH TEA STALL", "debit", None, Some("upi")), ""),
            "merchant"
        );
        assert_eq!(
            kind_of(obs("", "debit", None, None), "Rs 120 debited"),
            "unknown"
        );
    }

    #[test]
    fn counterparty_spans_are_read_from_the_email() {
        let mut o = obs("", "debit", None, Some("upi"));
        annotate(
            &mut o,
            "Rs.25000.00 has been debited from account 7788 to account *5544 on 03-11-26.",
        );
        assert_eq!(o.counterparty_account.as_deref(), Some("*5544"));

        let mut o = obs("", "debit", None, Some("rtgs"));
        annotate(
            &mut o,
            "RTGS of Rs.2,00,000.00. Credited to beneficiary A/c ending XX5544 with NESF.",
        );
        assert_eq!(o.counterparty_account.as_deref(), Some("XX5544"));

        let mut o = obs("", "credit", None, Some("imps"));
        annotate(
            &mut o,
            "₹98,775.27 credited to your slice account via IMPS from HDFC BANK account XX7788.",
        );
        assert_eq!(o.counterparty_account.as_deref(), Some("XX7788"));

        let mut o = obs("RAMESH KUMAR", "debit", None, Some("upi"));
        annotate(
            &mut o,
            "Rs.450.00 has been debited from account 7788 to VPA chaiwala@okaxis RAMESH KUMAR",
        );
        assert_eq!(o.counterparty_vpa.as_deref(), Some("chaiwala@okaxis"));

        let mut o = obs("", "debit", None, Some("upi"));
        annotate(
            &mut o,
            "debited from your account ending in 7788 to VPA ********20 on 18-11-26",
        );
        // D7 (U-11): a fully masked handle is the only counterparty printed;
        // it is kept as printed, and names nobody, so the kind stays unknown.
        assert_eq!(o.counterparty_vpa.as_deref(), Some("********20"));
        assert_eq!(o.counterparty_kind.as_deref(), Some("unknown"));
        assert_eq!(
            fallback_label(Some("debit"), None, o.counterparty_vpa.as_deref()).as_deref(),
            Some("To VPA ********20")
        );
    }

    #[test]
    fn the_users_own_account_is_never_the_counterparty() {
        let mut o = obs("", "debit", None, Some("upi"));
        annotate(
            &mut o,
            "Rs.450.00 has been debited from account 7788 to VPA shop@okaxis SHOP",
        );
        assert_eq!(o.counterparty_account, None);
    }

    #[test]
    fn rail_from_reference_shape() {
        assert_eq!(rail_from_reference("HDFCR52026102777158293"), Some("rtgs"));
        assert_eq!(rail_from_reference("NESFR22026102300000144"), Some("rtgs"));
        assert_eq!(
            rail_from_reference("SBIN226274000123"),
            None,
            "SBIN2... has no N at position 5"
        );
        assert_eq!(
            rail_from_reference("HDFCN52026102712345"),
            None,
            "wrong length"
        );
        assert_eq!(rail_from_reference("UTIBN52026102712"), Some("neft"));
        assert_eq!(
            rail_from_reference("633463791997"),
            None,
            "12-digit RRN is UPI or IMPS"
        );
    }

    /// Plan F8: the billed INR amount is booked, the foreign one kept.
    #[test]
    fn a_foreign_charge_with_its_inr_amount_books_in_inr() {
        let mut o = obs("OPENAI", "debit", None, None);
        o.amount_minor = Some(1408);
        o.currency = Some("USD".into());
        annotate(
            &mut o,
            "USD 14.08 (INR 1,201.50) spent on your card XX1122 at OPENAI",
        );
        assert_eq!(
            (o.amount_minor, o.currency.as_deref()),
            (Some(120_150), Some("INR"))
        );
        assert_eq!(
            (o.original_amount_minor, o.original_currency.as_deref()),
            (Some(1408), Some("USD"))
        );

        let mut o = obs("OPENAI", "debit", None, None);
        o.amount_minor = Some(1408);
        o.currency = Some("USD".into());
        annotate(&mut o, "USD 14.08 spent on your card XX1122 at OPENAI");
        assert_eq!(
            (
                o.amount_minor,
                o.currency.as_deref(),
                o.original_amount_minor
            ),
            (Some(1408), Some("USD"), None)
        );
    }
}
