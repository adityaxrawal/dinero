//! Transfers between the user's own accounts (plan F4, U-06).
//!
//! A transfer arrives as a debit on one of the user's instruments and a credit
//! on another, usually from two different senders. Each leg is booked on its
//! own first; [`link`] then runs on the booked transaction, recognises it as
//! the user's own money moving, and links the two legs with a shared
//! `transfer_group_id`, so neither counts as spending or income.
//!
//! Evidence, strongest first:
//! 1. the other party's printed account or VPA is one of the user's own
//!    instruments: the leg is `own_account` even before its pair arrives;
//! 2. the two legs share a payment reference: linked;
//! 3. same amount and currency, opposite direction, inside the rail's
//!    settlement window, and some own-funds evidence on either leg: linked,
//!    but only when exactly one candidate fits. Two or more are left alone,
//!    never guessed between.
//!
//! The account-holder name (owner decision D1) marks a credit as own funds
//! ("Sender: ADITYA RAWAL"). On a debit it only supports a pairing: it never
//! hides a payment on its own.
use anyhow::Result;
use chrono::NaiveDateTime;
use rusqlite::{params, Connection, OptionalExtension};

/// Kinds that are positively someone else: never paired as a self-transfer.
const NOT_OWN: &[&str] = &["merchant", "employer", "bank", "government"];

#[derive(Debug)]
struct Leg {
    id: String,
    instrument_id: String,
    amount_minor: i64,
    currency: String,
    direction: String,
    time: NaiveDateTime,
    reference_id: Option<String>,
    channel: Option<String>,
    kind: Option<String>,
    account: Option<String>,
    vpa: Option<String>,
    name: Option<String>,
    group: Option<String>,
}

const LEG_COLUMNS: &str = "id, instrument_id, amount_minor, COALESCE(currency, 'INR'), direction, \
     best_event_time, reference_id, channel, counterparty_kind, counterparty_account, \
     counterparty_vpa, merchant_display_name, transfer_group_id";

fn leg_from_row(r: &rusqlite::Row) -> rusqlite::Result<Leg> {
    Ok(Leg {
        id: r.get(0)?,
        instrument_id: r.get(1)?,
        amount_minor: r.get(2)?,
        currency: r.get(3)?,
        direction: r.get(4)?,
        time: r.get(5)?,
        reference_id: r.get(6)?,
        channel: r.get(7)?,
        kind: r.get(8)?,
        account: r.get(9)?,
        vpa: r.get(10)?,
        name: r.get(11)?,
        group: r.get(12)?,
    })
}

/// Runs [`link`] in its own savepoint. Recognising a transfer is an
/// improvement on a booking that already stands, so a failure here is logged
/// and undone, never allowed to undo the booking.
pub fn link_quietly(conn: &Connection, transaction_id: &str) {
    if conn.execute_batch("SAVEPOINT transfer_link").is_err() {
        return;
    }
    match link(conn, transaction_id) {
        Ok(()) => {
            let _ = conn.execute_batch("RELEASE transfer_link");
        }
        Err(e) => {
            tracing::warn!("Self-transfer check failed for '{transaction_id}': {e:#}");
            let _ = conn.execute_batch("ROLLBACK TO transfer_link; RELEASE transfer_link");
        }
    }
}

/// Recognises a booked transaction as one leg of a self-transfer and links it
/// to the other leg when that one is already booked.
pub fn link(conn: &Connection, transaction_id: &str) -> Result<()> {
    let Some(leg) = load(conn, transaction_id)? else {
        return Ok(());
    };
    if leg.group.is_some() || is_not_own(&leg) {
        return Ok(());
    }
    let names = holder_names(conn)?;
    let own = own_evidence(conn, &leg, &names)?;
    if own && leg.kind.as_deref() != Some("own_account") {
        mark_own(conn, &leg.id)?;
    }

    let candidates = opposite_legs(conn, &leg)?;
    let by_reference: Vec<&Leg> = candidates
        .iter()
        .filter(|c| {
            !is_not_own(c) && same_reference(leg.reference_id.as_deref(), c.reference_id.as_deref())
        })
        .collect();
    let other = if by_reference.len() == 1 {
        Some(by_reference[0])
    } else if by_reference.len() > 1 {
        None
    } else {
        let window = window_seconds(leg.channel.as_deref());
        let in_window: Vec<&Leg> = candidates
            .iter()
            .filter(|c| {
                let w = window.max(window_seconds(c.channel.as_deref()));
                (c.time - leg.time).num_seconds().abs() <= w && !is_not_own(c)
            })
            .collect();
        if in_window.len() == 1 {
            let c = in_window[0];
            let supported = own
                || c.kind.as_deref() == Some("own_account")
                || own_evidence(conn, c, &names)?
                || is_holder(leg.name.as_deref(), &names)
                || is_holder(c.name.as_deref(), &names);
            supported.then_some(c)
        } else {
            if in_window.len() > 1 {
                tracing::debug!(
                    transaction_id = leg.id,
                    candidates = in_window.len(),
                    "Several possible other legs for a transfer; not guessing"
                );
            }
            None
        }
    };
    if let Some(other) = other {
        link_pair(conn, &leg.id, &other.id)?;
    }
    Ok(())
}

/// The other leg of a linked self-transfer, for the inspector.
#[derive(Debug, serde::Serialize, PartialEq)]
pub struct OtherLeg {
    pub transaction_id: String,
    /// "Slice 5544": the account the money went to or came from.
    pub instrument_label: String,
}

/// The other leg linked to a transaction, if any.
pub fn other_leg(conn: &Connection, transaction_id: &str) -> Result<Option<OtherLeg>> {
    Ok(conn
        .query_row(
            "SELECT o.id, TRIM(COALESCE(i.issuer_name, '') || ' ' || COALESCE(i.masked_identifier, ''))
             FROM transactions t
             JOIN transactions o ON o.transfer_group_id = t.transfer_group_id AND o.id != t.id
             LEFT JOIN instruments i ON i.id = o.instrument_id
             WHERE t.id = ?1 AND t.transfer_group_id IS NOT NULL AND o.is_deleted = 0",
            [transaction_id],
            |r| {
                Ok(OtherLeg {
                    transaction_id: r.get(0)?,
                    instrument_label: r.get(1)?,
                })
            },
        )
        .optional()?)
}

fn load(conn: &Connection, id: &str) -> Result<Option<Leg>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {LEG_COLUMNS} FROM transactions
                 WHERE id = ?1 AND is_deleted = 0 AND instrument_id IS NOT NULL
                   AND amount_minor IS NOT NULL AND direction IN ('debit', 'credit')
                   AND best_event_time IS NOT NULL"
            ),
            [id],
            leg_from_row,
        )
        .optional()?)
}

/// Unlinked transactions on another instrument with the same amount and
/// currency, the opposite direction and within the widest window (3 days).
fn opposite_legs(conn: &Connection, leg: &Leg) -> Result<Vec<Leg>> {
    let opposite = if leg.direction == "debit" {
        "credit"
    } else {
        "debit"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {LEG_COLUMNS} FROM transactions
         WHERE is_deleted = 0 AND transfer_group_id IS NULL AND id != ?1
           AND instrument_id IS NOT NULL AND instrument_id != ?2
           AND direction = ?3 AND amount_minor = ?4 AND COALESCE(currency, 'INR') = ?5
           AND best_event_time IS NOT NULL
           AND ABS(strftime('%s', best_event_time) - strftime('%s', ?6)) <= 259200"
    ))?;
    let rows = stmt.query_map(
        params![
            leg.id,
            leg.instrument_id,
            opposite,
            leg.amount_minor,
            leg.currency,
            leg.time.format("%Y-%m-%d %H:%M:%S").to_string()
        ],
        leg_from_row,
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn is_not_own(leg: &Leg) -> bool {
    leg.kind.as_deref().is_some_and(|k| NOT_OWN.contains(&k))
}

/// Own-funds evidence that stands alone: the leg's kind, its counterparty
/// being one of the user's instruments, or a credit from the account holder.
fn own_evidence(conn: &Connection, leg: &Leg, names: &[String]) -> Result<bool> {
    Ok(leg.kind.as_deref() == Some("own_account")
        || is_own_instrument(conn, leg)?
        || (leg.direction == "credit" && is_holder(leg.name.as_deref(), names)))
}

/// Whether the other party's printed account or VPA is one of the user's
/// instruments, other than the one this leg is booked on.
fn is_own_instrument(conn: &Connection, leg: &Leg) -> Result<bool> {
    if leg.account.is_none() && leg.vpa.is_none() {
        return Ok(false);
    }
    let mut stmt = conn.prepare(
        "SELECT masked_identifier, upi_vpa FROM instruments
         WHERE is_deleted = 0 AND status != 'closed' AND id != ?1",
    )?;
    let rows = stmt.query_map([&leg.instrument_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    for row in rows {
        let (masked, vpa) = row?;
        if leg
            .account
            .as_deref()
            .is_some_and(|a| digits_match(a, &masked))
        {
            return Ok(true);
        }
        if let (Some(a), Some(b)) = (leg.vpa.as_deref(), vpa.as_deref()) {
            if a.eq_ignore_ascii_case(b.trim()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Two masked identifiers name the same account when their last digits agree
/// (up to four, at least three): "*6969" and "XX6969", "XXXXXX5544" and "5544".
pub fn digits_match(a: &str, b: &str) -> bool {
    let da: Vec<char> = a.chars().filter(char::is_ascii_digit).collect();
    let db: Vec<char> = b.chars().filter(char::is_ascii_digit).collect();
    let n = da.len().min(db.len()).min(4);
    n >= 3 && da[da.len() - n..] == db[db.len() - n..]
}

fn same_reference(a: Option<&str>, b: Option<&str>) -> bool {
    match (a.map(str::trim), b.map(str::trim)) {
        (Some(a), Some(b)) => a.len() >= 6 && a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

/// How far apart the two legs may be: instant rails settle the same day (a
/// day either way covers midnight), NEFT within a working day (three calendar
/// days cover a weekend), anything else two days.
fn window_seconds(channel: Option<&str>) -> i64 {
    const DAY: i64 = 86_400;
    match channel {
        Some("upi" | "upi_credit_card" | "imps" | "rtgs") => DAY,
        Some("neft") => 3 * DAY,
        _ => 2 * DAY,
    }
}

/// The holder names from Settings, as banks print them, comma-separated.
pub fn holder_names(conn: &Connection) -> Result<Vec<String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT holder_names FROM local_profile WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(raw
        .unwrap_or_default()
        .split(',')
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect())
}

fn words(s: &str) -> Vec<String> {
    const TITLES: &[&str] = &["mr", "mrs", "ms", "miss", "dr", "shri", "smt"];
    s.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| !w.is_empty() && !TITLES.contains(&w.as_str()))
        .collect()
}

/// Whether a printed name is one of the holder's: every word of a holder name
/// of at least two words appears in it, in any order ("RAWAL ADITYA",
/// "Mr ADITYA RAWAL"). A one-word name would match strangers, so it never does.
pub fn is_holder(printed: Option<&str>, names: &[String]) -> bool {
    let Some(printed) = printed else {
        return false;
    };
    let printed = words(printed);
    names.iter().any(|n| {
        let n = words(n);
        n.len() >= 2 && n.iter().all(|w| printed.contains(w))
    })
}

fn mark_own(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE transactions SET counterparty_kind = 'own_account',
                category_id = COALESCE(category_id, 'cat_transfers'),
                updated_at = CURRENT_TIMESTAMP
         WHERE id = ?1",
        [id],
    )?;
    audit(conn, id, "self_transfer_recognised", None)
}

fn link_pair(conn: &Connection, a: &str, b: &str) -> Result<()> {
    let group = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "UPDATE transactions SET transfer_group_id = ?1, counterparty_kind = 'own_account',
                category_id = COALESCE(category_id, 'cat_transfers'),
                updated_at = CURRENT_TIMESTAMP
         WHERE id IN (?2, ?3)",
        params![group, a, b],
    )?;
    audit(conn, a, "self_transfer_linked", Some(b))
}

fn audit(conn: &Connection, id: &str, action: &str, other: Option<&str>) -> Result<()> {
    crate::db::audit_log::insert(
        conn,
        &crate::db::audit_log::AuditLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            actor_type: Some("system".to_string()),
            actor_id: Some("reconciliation_engine".to_string()),
            action: Some(action.to_string()),
            resource_type: Some("transaction".to_string()),
            resource_id: Some(id.to_string()),
            before_json: None,
            after_json: other.map(|o| serde_json::json!({ "other_leg": o })),
            created_at: chrono::Utc::now(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        for (id, masked, vpa) in [
            ("hdfc", "XX7788", None),
            ("slice", "5544", Some("me@slc")),
            ("card", "4321", None),
        ] {
            conn.execute(
                "INSERT INTO instruments (id, type, issuer_name, masked_identifier, upi_vpa)
                 VALUES (?1, 'bank_account', ?1, ?2, ?3)",
                params![id, masked, vpa],
            )
            .unwrap();
        }
        conn
    }

    #[derive(Default)]
    struct T<'a> {
        id: &'a str,
        instrument: &'a str,
        direction: &'a str,
        time: &'a str,
        reference: Option<&'a str>,
        channel: Option<&'a str>,
        kind: Option<&'a str>,
        account: Option<&'a str>,
        vpa: Option<&'a str>,
        name: Option<&'a str>,
    }

    fn book(conn: &Connection, t: T) {
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction,
                best_event_time, reference_id, channel, counterparty_kind, counterparty_account,
                counterparty_vpa, merchant_display_name, is_deleted)
             VALUES (?1, ?2, 2500000, 'INR', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)",
            params![
                t.id,
                t.instrument,
                t.direction,
                if t.time.is_empty() {
                    "2026-11-03 10:00:00"
                } else {
                    t.time
                },
                t.reference,
                t.channel,
                t.kind,
                t.account,
                t.vpa,
                t.name
            ],
        )
        .unwrap();
        link(conn, t.id).unwrap();
    }

    fn state(conn: &Connection, id: &str) -> (Option<String>, Option<String>) {
        conn.query_row(
            "SELECT counterparty_kind, transfer_group_id FROM transactions WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    fn linked(conn: &Connection, a: &str, b: &str) -> bool {
        let (ka, ga) = state(conn, a);
        let (kb, gb) = state(conn, b);
        ga.is_some()
            && ga == gb
            && ka.as_deref() == Some("own_account")
            && kb.as_deref() == Some("own_account")
    }

    #[test]
    fn masked_identifiers_compare_by_their_last_digits() {
        assert!(digits_match("*6969", "XX6969"));
        assert!(digits_match("XXXXXX5544", "5544"));
        assert!(digits_match("xxxx7788", "XX7788"));
        assert!(!digits_match("*6969", "6996"));
        assert!(
            !digits_match("69", "XX69"),
            "two digits are too few to tell"
        );
    }

    /// F4.2: "to account *5544" with Slice 5544 known is own funds before the
    /// Slice credit arrives.
    #[test]
    fn a_counterparty_that_is_one_of_the_users_accounts_is_own_account() {
        let conn = db();
        book(
            &conn,
            T {
                id: "d",
                instrument: "hdfc",
                direction: "debit",
                account: Some("*5544"),
                kind: Some("unknown"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "d"), (Some("own_account".into()), None));
        // A VPA works too.
        book(
            &conn,
            T {
                id: "v",
                instrument: "hdfc",
                direction: "debit",
                time: "2026-11-20 10:00:00",
                vpa: Some("ME@slc"),
                kind: Some("person"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "v").0.as_deref(), Some("own_account"));
        // An account the user does not hold stays as it was.
        book(
            &conn,
            T {
                id: "x",
                instrument: "hdfc",
                direction: "debit",
                time: "2026-11-25 10:00:00",
                account: Some("XX9999"),
                kind: Some("person"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "x"), (Some("person".into()), None));
    }

    /// F4.1: IMPS 633463791997 in both the HDFC debit and the Slice credit.
    #[test]
    fn legs_sharing_a_reference_are_linked() {
        let conn = db();
        book(
            &conn,
            T {
                id: "d",
                instrument: "hdfc",
                direction: "debit",
                reference: Some("633463791997"),
                channel: Some("imps"),
                kind: Some("person"),
                name: Some("ADITYA RAWAL"),
                ..Default::default()
            },
        );
        book(
            &conn,
            T {
                id: "c",
                instrument: "slice",
                direction: "credit",
                time: "2026-11-03 10:02:00",
                reference: Some("633463791997"),
                channel: Some("imps"),
                ..Default::default()
            },
        );
        assert!(linked(&conn, "d", "c"));
    }

    /// F4.3: no shared reference, but one leg is known own funds and only one
    /// candidate fits.
    #[test]
    fn amount_and_time_pair_needs_own_funds_evidence_and_a_single_candidate() {
        let conn = db();
        book(
            &conn,
            T {
                id: "d",
                instrument: "hdfc",
                direction: "debit",
                channel: Some("imps"),
                account: Some("*5544"),
                ..Default::default()
            },
        );
        book(
            &conn,
            T {
                id: "c",
                instrument: "slice",
                direction: "credit",
                time: "2026-11-03 18:00:00",
                channel: Some("imps"),
                ..Default::default()
            },
        );
        assert!(linked(&conn, "d", "c"));
    }

    #[test]
    fn equal_amounts_without_evidence_are_not_paired() {
        let conn = db();
        book(
            &conn,
            T {
                id: "d",
                instrument: "hdfc",
                direction: "debit",
                channel: Some("upi"),
                kind: Some("person"),
                name: Some("RAMESH KUMAR"),
                ..Default::default()
            },
        );
        book(
            &conn,
            T {
                id: "c",
                instrument: "slice",
                direction: "credit",
                channel: Some("upi"),
                kind: Some("person"),
                name: Some("PRIYA SHARMA"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "d").1, None);
        assert_eq!(state(&conn, "c").1, None);
    }

    #[test]
    fn two_possible_other_legs_are_never_guessed_between() {
        let conn = db();
        for (id, inst) in [("c1", "slice"), ("c2", "card")] {
            book(
                &conn,
                T {
                    id,
                    instrument: inst,
                    direction: "credit",
                    channel: Some("imps"),
                    ..Default::default()
                },
            );
        }
        book(
            &conn,
            T {
                id: "d",
                instrument: "hdfc",
                direction: "debit",
                channel: Some("imps"),
                kind: Some("own_account"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "d"), (Some("own_account".into()), None));
        assert_eq!(state(&conn, "c1").1, None);
        assert_eq!(state(&conn, "c2").1, None);
    }

    #[test]
    fn a_merchant_leg_or_a_leg_outside_the_window_is_never_paired() {
        let conn = db();
        book(
            &conn,
            T {
                id: "m",
                instrument: "slice",
                direction: "credit",
                kind: Some("merchant"),
                ..Default::default()
            },
        );
        book(
            &conn,
            T {
                id: "late",
                instrument: "card",
                direction: "credit",
                time: "2026-11-05 10:00:00",
                channel: Some("imps"),
                ..Default::default()
            },
        );
        book(
            &conn,
            T {
                id: "d",
                instrument: "hdfc",
                direction: "debit",
                channel: Some("imps"),
                kind: Some("own_account"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "d").1, None);
    }

    #[test]
    fn the_same_instrument_is_never_both_legs() {
        let conn = db();
        book(
            &conn,
            T {
                id: "d",
                instrument: "hdfc",
                direction: "debit",
                reference: Some("633463791997"),
                ..Default::default()
            },
        );
        book(
            &conn,
            T {
                id: "c",
                instrument: "hdfc",
                direction: "credit",
                reference: Some("633463791997"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "c").1, None);
    }

    /// D1: the holder name marks a credit as own funds, but never a debit on
    /// its own; with a matching credit on another account it pairs.
    #[test]
    fn the_holder_name_marks_a_credit_but_only_supports_a_debit() {
        let conn = db();
        conn.execute("INSERT OR IGNORE INTO local_profile (id) VALUES (1)", [])
            .unwrap();
        conn.execute(
            "UPDATE local_profile SET holder_names = 'Aditya Rawal, A Rawal' WHERE id = 1",
            [],
        )
        .unwrap();
        book(
            &conn,
            T {
                id: "in",
                instrument: "hdfc",
                direction: "credit",
                kind: Some("person"),
                name: Some("Sender: RAWAL ADITYA"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "in").0.as_deref(), Some("own_account"));

        book(
            &conn,
            T {
                id: "out",
                instrument: "hdfc",
                direction: "debit",
                time: "2026-11-10 10:00:00",
                channel: Some("imps"),
                kind: Some("person"),
                name: Some("Mr ADITYA RAWAL"),
                ..Default::default()
            },
        );
        assert_eq!(state(&conn, "out"), (Some("person".into()), None));
        book(
            &conn,
            T {
                id: "back",
                instrument: "slice",
                direction: "credit",
                time: "2026-11-10 10:05:00",
                channel: Some("imps"),
                ..Default::default()
            },
        );
        assert!(linked(&conn, "out", "back"));
    }

    #[test]
    fn a_one_word_holder_name_matches_nobody() {
        assert!(!is_holder(Some("ADITYA KUMAR"), &["Aditya".to_string()]));
        assert!(is_holder(
            Some("ADITYA RAWAL"),
            &["aditya rawal".to_string()]
        ));
    }

    fn observe(conn: &Connection, id: &str, instrument: &str, direction: &str, time: &str) {
        let row = crate::db::transaction_observations::TransactionObservationsRow {
            id: id.to_string(),
            source_pipeline: Some("gmail_transaction".to_string()),
            source_record_id: Some(format!("msg_{id}")),
            source_message_id: Some(format!("msg_{id}")),
            instrument_id: Some(instrument.to_string()),
            direction: Some(direction.to_string()),
            amount_minor: Some(20_000_000),
            currency: Some("INR".to_string()),
            event_time: Some(NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S").unwrap()),
            reference_id: Some("HDFCR52026110300000123".to_string()),
            channel: Some("rtgs".to_string()),
            counterparty_account: (direction == "debit").then(|| "XX5544".to_string()),
            fingerprint: Some(format!("fp_{id}")),
            ..Default::default()
        };
        crate::reconciliation::engine::ingest_observation(conn, &row, "test").unwrap();
    }

    fn canonical_of(conn: &Connection, obs: &str) -> String {
        conn.query_row(
            "SELECT canonical_transaction_id FROM transaction_observations WHERE id = ?1",
            [obs],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// U-07 and F4 end to end: HDFC "initiated" and "completed" for one RTGS
    /// are one debit; the Slice "received" credit is its other leg.
    #[test]
    fn initiated_and_completed_merge_and_the_credit_links_as_the_other_leg() {
        let conn = db();
        observe(&conn, "initiated", "hdfc", "debit", "2026-11-03 10:00:00");
        observe(&conn, "completed", "hdfc", "debit", "2026-11-03 10:20:00");
        observe(&conn, "received", "slice", "credit", "2026-11-03 10:25:00");

        let debit = canonical_of(&conn, "initiated");
        assert_eq!(
            debit,
            canonical_of(&conn, "completed"),
            "one transfer, one debit"
        );
        let credit = canonical_of(&conn, "received");
        assert!(linked(&conn, &debit, &credit));
        assert_eq!(
            other_leg(&conn, &debit).unwrap(),
            Some(OtherLeg {
                transaction_id: credit.clone(),
                instrument_label: "slice 5544".to_string()
            })
        );
        let live: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM transactions WHERE is_deleted = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, 2);
    }
}
