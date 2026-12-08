//! Parses the Authentication-Results header (SPF, DKIM, DMARC).
//!
//! Turns the header into a verdict on whether the sending domain is authentic.
//! This is what makes sender verification more than a name check: a spoofed
//! From address fails these, whereas the domain's own mail passes.
use crate::ingestion::gmail_client::MessagePartHeader;
use crate::ingestion::verified_senders::SenderVerificationResult;
use regex::Regex;
use std::sync::OnceLock;

/// Pattern matching an authentication verdict, compiled once.
fn verdict_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(spf|dkim|dmarc)=(\w+)").unwrap())
}

/// Pattern extracting the DKIM signing domain.
fn dkim_domain_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)header\.[id]=@?([\w.-]+)").unwrap())
}

/// Pattern extracting the DMARC-evaluated From domain.
fn dmarc_from_domain_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)header\.from=([\w.-]+)").unwrap())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthResults {
    pub spf: Option<String>,
    pub dkim: Option<String>,
    pub dmarc: Option<String>,
    pub dkim_domain: Option<String>,
    pub dmarc_from_domain: Option<String>,
}

impl AuthResults {
    /// Whether the message failed sender authentication.
    ///
    /// DMARC failing is decisive on its own, since it evaluates alignment with the
    /// visible From domain. SPF and DKIM must both fail to count, because either one
    /// legitimately fails on forwarded mail while the other still passes.
    pub fn authentication_failed(&self) -> bool {
        self.dmarc.as_deref() == Some("fail")
            || (self.spf.as_deref() == Some("fail") && self.dkim.as_deref() == Some("fail"))
    }
}

/// Parses SPF, DKIM and DMARC verdicts from the Authentication-Results header.
///
/// This header is added by the receiving provider, not the sender, which is
/// precisely why it can be trusted: a spoofed From address fails these checks,
/// whereas a bank's own mail passes them.
pub fn parse_authentication_results(headers: &[MessagePartHeader]) -> Option<AuthResults> {
    let trusted = headers.iter().find(|h| {
        h.name.eq_ignore_ascii_case("authentication-results")
            && h.value
                .split(';')
                .next()
                .map(|authserv| authserv.to_lowercase().contains("google.com"))
                .unwrap_or(false)
    })?;

    let value = &trusted.value;
    let mut result = AuthResults::default();
    for caps in verdict_re().captures_iter(value) {
        let verdict = caps[2].to_lowercase();
        match caps[1].to_lowercase().as_str() {
            "spf" => result.spf.get_or_insert(verdict),
            "dkim" => result.dkim.get_or_insert(verdict),
            "dmarc" => result.dmarc.get_or_insert(verdict),
            _ => continue,
        };
    }
    result.dkim_domain = dkim_domain_re()
        .captures(value)
        .map(|c| c[1].to_lowercase());
    result.dmarc_from_domain = dmarc_from_domain_re()
        .captures(value)
        .map(|c| c[1].to_lowercase());

    Some(result)
}

/// Applies the parsed verdicts to a sender verification decision.
///
/// Authentication alone is not sufficient -- an authenticated domain can still be
/// a lookalike -- so this adjusts the verdict rather than deciding it.
///
/// `from_domain` is the domain Gate 1 verified. Gmail evaluates DMARC against
/// the real From address, so a `header.from` naming another domain means Gate 1
/// read a different address than Gmail did (a crafted display name, say): the
/// message is downgraded too (audit N-E1).
pub fn apply_auth_results_check(
    result: SenderVerificationResult,
    headers: &[MessagePartHeader],
    from_domain: &str,
) -> SenderVerificationResult {
    let bank_name = match &result {
        SenderVerificationResult::VerifiedTransactionCandidate(b)
        | SenderVerificationResult::VerifiedStatementCandidate(b) => b.clone(),
        _ => return result,
    };

    let Some(auth) = parse_authentication_results(headers) else {
        return result;
    };

    if auth.authentication_failed() {
        return SenderVerificationResult::SpoofReject(format!(
            "SPF/DKIM/DMARC authentication failed for domain claiming to be {} (spf={:?}, dkim={:?}, dmarc={:?})",
            bank_name, auth.spf, auth.dkim, auth.dmarc
        ));
    }

    if let Some(dmarc_from) = auth.dmarc_from_domain.as_deref() {
        if normalize(dmarc_from) != normalize(from_domain) {
            return SenderVerificationResult::SpoofReject(format!(
                "From domain {from_domain:?} claiming to be {bank_name} does not match the domain Gmail authenticated ({dmarc_from:?})"
            ));
        }
    }

    result
}

/// Whether Gmail's own verdict cannot confirm `from_domain`: no trusted
/// Authentication-Results header, or one without a DMARC `header.from`.
///
/// Such mail is still read, but what it yields goes to review rather than the
/// ledger (owner decision, audit N-E1): an unverifiable sender is not trusted.
///
/// With no DMARC clause, a passing DKIM signature by the From domain itself
/// (or its organisational parent: DMARC's relaxed alignment) still ties the
/// mail to the sender; a third-party mailer's signature does not (2026-12-08
/// scan: Jupiter mail without a DMARC clause).
pub fn sender_unverifiable(headers: &[MessagePartHeader], from_domain: &str) -> bool {
    match parse_authentication_results(headers).and_then(|a| a.dmarc_from_domain) {
        Some(dmarc_from) => normalize(&dmarc_from) != normalize(from_domain),
        None => !aligned_dkim_pass(headers, from_domain),
    }
}

/// Whether a `dkim=pass` clause in Gmail's own header was signed by
/// `from_domain` or a domain it is a subdomain of.
fn aligned_dkim_pass(headers: &[MessagePartHeader], from_domain: &str) -> bool {
    let Some(trusted) = headers.iter().find(|h| {
        h.name.eq_ignore_ascii_case("authentication-results")
            && h.value
                .split(';')
                .next()
                .is_some_and(|authserv| authserv.to_lowercase().contains("google.com"))
    }) else {
        return false;
    };
    let from = normalize(from_domain);
    trusted.value.split(';').skip(1).any(|clause| {
        let clause = clause.trim().to_lowercase();
        clause.starts_with("dkim=pass")
            && dkim_domain_re().captures(&clause).is_some_and(|c| {
                let d = normalize(&c[1]);
                !d.is_empty() && (d == from || from.ends_with(&format!(".{d}")))
            })
    })
}

/// Whether Gmail authenticated `from_domain` as mail of the bank at `parent`:
/// DMARC passed for exactly this From domain, and the DKIM signature that
/// passed belongs to the bank's own domain, not a third-party mailer (D2).
pub fn authenticated_within(
    headers: &[MessagePartHeader],
    from_domain: &str,
    parent: &str,
) -> bool {
    let Some(a) = parse_authentication_results(headers) else {
        return false;
    };
    let parent = normalize(parent);
    a.dmarc.as_deref() == Some("pass")
        && a.dkim.as_deref() == Some("pass")
        && a.dmarc_from_domain
            .is_some_and(|d| normalize(&d) == normalize(from_domain))
        && a.dkim_domain.is_some_and(|d| {
            let d = normalize(&d);
            d == parent || d.ends_with(&format!(".{parent}"))
        })
}

fn normalize(domain: &str) -> String {
    crate::ingestion::message_processor::MessageProcessor::normalize_domain(domain)
}
