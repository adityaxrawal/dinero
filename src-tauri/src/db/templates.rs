//! Storage for self-learning templates (plan F5): clusters of one bank's
//! emails by skeleton, the trusted examples each cluster has seen, and the
//! templates learned from them.
use crate::extraction::template_mining as tm;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// Examples kept per cluster: enough to synthesise and re-check a template.
pub const MAX_EXAMPLES: i64 = 10;

/// The values a trusted result gave for one email.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Labels {
    pub amount_minor: Option<i64>,
    pub currency: Option<String>,
    pub direction: Option<String>,
    pub merchant: Option<String>,
    pub masked_identifier: Option<String>,
    pub instrument_type: Option<String>,
    pub reference_id: Option<String>,
    pub counterparty_account: Option<String>,
    pub counterparty_vpa: Option<String>,
    pub balance_after: Option<i64>,
    pub event_time: Option<i64>,
}

impl Labels {
    pub fn from_result(r: &crate::extraction::ladder::ExtractionResult) -> Self {
        Self {
            amount_minor: r.amount_minor,
            currency: r.currency.clone(),
            direction: r.direction.clone(),
            merchant: r.merchant_raw.clone(),
            masked_identifier: r.masked_identifier.clone(),
            instrument_type: r.instrument_type.clone(),
            reference_id: r.reference_id.clone(),
            counterparty_account: r.counterparty_account.clone(),
            counterparty_vpa: r.counterparty_vpa.clone(),
            balance_after: r.balance_after,
            event_time: r.event_time,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Example {
    pub body: String,
    pub labels: Labels,
    pub source: String,
}

/// The cluster `body` belongs to for this bank, created if none is similar
/// enough; the cluster's skeleton absorbs the new member.
pub fn assign_cluster(conn: &Connection, bank: &str, body: &str, names: &[&str]) -> Result<String> {
    let tokens = tm::texts(&tm::tokenize(body, names));
    let mut stmt = conn.prepare(
        "SELECT id, skeleton FROM template_clusters WHERE bank_name = ?1 AND token_count = ?2",
    )?;
    let clusters: Vec<(String, Vec<String>)> = stmt
        .query_map(params![bank, tokens.len() as i64], |r| {
            Ok((r.get::<_, String>(0)?, tm::split(&r.get::<_, String>(1)?)))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let found = tm::best_cluster(
        clusters.iter().map(|(id, t)| (id.as_str(), t.as_slice())),
        &tokens,
    )
    .map(str::to_string);
    if let Some(id) = found {
        let template = &clusters.iter().find(|(c, _)| *c == id).unwrap().1;
        conn.execute(
            "UPDATE template_clusters SET skeleton = ?2, member_count = member_count + 1,
                    last_seen = CURRENT_TIMESTAMP WHERE id = ?1",
            params![id, tm::join(&tm::merge(template, &tokens))],
        )?;
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO template_clusters (id, bank_name, skeleton, token_count, member_count)
         VALUES (?1, ?2, ?3, ?4, 1)",
        params![id, bank, tm::join(&tokens), tokens.len() as i64],
    )?;
    Ok(id)
}

/// Records a trusted example for a cluster, keeping the newest
/// [`MAX_EXAMPLES`]. Returns how many the cluster now holds.
pub fn add_example(
    conn: &Connection,
    cluster_id: &str,
    observation_id: Option<&str>,
    source: &str,
    body: &str,
    labels: &Labels,
) -> Result<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO template_examples
            (id, cluster_id, observation_id, source, body, labels_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            uuid::Uuid::new_v4().to_string(),
            cluster_id,
            observation_id,
            source,
            body,
            serde_json::to_string(labels)?
        ],
    )?;
    conn.execute(
        "DELETE FROM template_examples WHERE cluster_id = ?1 AND id NOT IN (
            SELECT id FROM template_examples WHERE cluster_id = ?1
            ORDER BY created_at DESC, rowid DESC LIMIT ?2)",
        params![cluster_id, MAX_EXAMPLES],
    )?;
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM template_examples WHERE cluster_id = ?1",
        [cluster_id],
        |r| r.get(0),
    )?)
}

/// A cluster's examples, oldest first.
pub fn examples(conn: &Connection, cluster_id: &str) -> Result<Vec<Example>> {
    let mut stmt = conn.prepare(
        "SELECT body, labels_json, source FROM template_examples WHERE cluster_id = ?1
         ORDER BY created_at, rowid",
    )?;
    let rows = stmt.query_map([cluster_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (body, labels, source) = row?;
        out.push(Example {
            body,
            labels: serde_json::from_str(&labels)?,
            source,
        });
    }
    Ok(out)
}

/// A learned or seed template.
#[derive(Debug, Clone, PartialEq)]
pub struct LearnedTemplate {
    pub id: String,
    pub cluster_id: Option<String>,
    pub bank_name: String,
    pub pattern_json: String,
    pub origin: String,
    pub status: String,
    pub agreements: i64,
    pub disagreements: i64,
}

fn map_template(r: &rusqlite::Row) -> rusqlite::Result<LearnedTemplate> {
    Ok(LearnedTemplate {
        id: r.get(0)?,
        cluster_id: r.get(1)?,
        bank_name: r.get(2)?,
        pattern_json: r.get(3)?,
        origin: r.get(4)?,
        status: r.get(5)?,
        agreements: r.get(6)?,
        disagreements: r.get(7)?,
    })
}

const TEMPLATE_COLUMNS: &str =
    "id, cluster_id, bank_name, pattern_json, origin, status, agreements, disagreements";

/// The cluster's learned template that is not retired, if any.
pub fn template_for_cluster(
    conn: &Connection,
    cluster_id: &str,
) -> Result<Option<LearnedTemplate>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {TEMPLATE_COLUMNS} FROM learned_templates
                 WHERE cluster_id = ?1 AND status != 'retired' ORDER BY created_at DESC LIMIT 1"
            ),
            [cluster_id],
            map_template,
        )
        .optional()?)
}

/// A bank's templates that run on new mail (every status but retired).
pub fn live_templates(conn: &Connection, bank: &str) -> Result<Vec<LearnedTemplate>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {TEMPLATE_COLUMNS} FROM learned_templates
         WHERE bank_name = ?1 AND origin = 'learned' AND status != 'retired' ORDER BY created_at"
    ))?;
    let rows = stmt.query_map([bank], map_template)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The evidence row of a bundled ("seed") template pattern, created on its
/// first evidence. Seeds start active: they booked before learning existed
/// and keep booking until something disagrees with them (owner, 2026-12-05).
pub fn seed(conn: &Connection, bank: &str, pattern_name: &str) -> Result<LearnedTemplate> {
    let key = serde_json::json!({ "seed": pattern_name }).to_string();
    let find = |conn: &Connection| {
        conn.query_row(
            &format!(
                "SELECT {TEMPLATE_COLUMNS} FROM learned_templates
                 WHERE origin = 'seed' AND bank_name = ?1 AND pattern_json = ?2"
            ),
            params![bank, key],
            map_template,
        )
        .optional()
    };
    if let Some(t) = find(conn)? {
        return Ok(t);
    }
    conn.execute(
        "INSERT INTO learned_templates (id, bank_name, pattern_json, origin, status)
         VALUES (?1, ?2, ?3, 'seed', 'active')",
        params![uuid::Uuid::new_v4().to_string(), bank, key],
    )?;
    Ok(find(conn)?.expect("seed row just inserted"))
}

/// Bundled pattern names of a bank that evidence has stopped (flagged) or the
/// user retired: the bank-template layer skips them.
pub fn stopped_seed_names(conn: &Connection, bank: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT pattern_json FROM learned_templates
         WHERE origin = 'seed' AND bank_name = ?1 AND status IN ('flagged', 'retired')",
    )?;
    let rows = stmt.query_map([bank], |r| r.get::<_, String>(0))?;
    let mut names = Vec::new();
    for raw in rows {
        if let Some(name) = serde_json::from_str::<serde_json::Value>(&raw?)?["seed"].as_str() {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// Stores a newly synthesised template in shadow. Returns its id.
pub fn insert_learned(
    conn: &Connection,
    cluster_id: &str,
    bank: &str,
    pattern_json: &str,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO learned_templates (id, cluster_id, bank_name, pattern_json, origin, status)
         VALUES (?1, ?2, ?3, ?4, 'learned', 'shadow')",
        params![id, cluster_id, bank, pattern_json],
    )?;
    change_log(conn, &id, "template_learned", None, Some("shadow"))?;
    Ok(id)
}

/// A learned template as Settings lists it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TemplateSummary {
    pub id: String,
    pub bank_name: String,
    pub status: String,
    pub origin: String,
    pub agreements: i64,
    pub disagreements: i64,
    pub examples: i64,
    pub last_matched_at: Option<String>,
    pub created_at: String,
}

/// Every learned template, newest first, retired ones included.
pub fn list_all(conn: &Connection) -> Result<Vec<TemplateSummary>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.bank_name, t.status, t.origin, t.agreements, t.disagreements,
                (SELECT COUNT(*) FROM template_examples e WHERE e.cluster_id = t.cluster_id),
                t.last_matched_at, t.created_at
         FROM learned_templates t ORDER BY t.created_at DESC, t.rowid DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TemplateSummary {
            id: r.get(0)?,
            bank_name: r.get(1)?,
            status: r.get(2)?,
            origin: r.get(3)?,
            agreements: r.get(4)?,
            disagreements: r.get(5)?,
            examples: r.get(6)?,
            last_matched_at: r.get(7)?,
            created_at: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Retires a template from Settings: it never runs again, and its cluster
/// may learn a fresh one from new examples.
pub fn retire(conn: &Connection, id: &str) -> Result<()> {
    let before: Option<String> = conn
        .query_row(
            "SELECT status FROM learned_templates WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(before) = before else {
        return Ok(());
    };
    conn.execute(
        "UPDATE learned_templates SET status = 'retired', updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
        [id],
    )?;
    change_log(
        conn,
        id,
        "template_retired_by_user",
        Some(&before),
        Some("retired"),
    )
}

fn change_log(
    conn: &Connection,
    id: &str,
    action: &str,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<()> {
    crate::db::audit_log::insert(
        conn,
        &crate::db::audit_log::AuditLogRow {
            id: uuid::Uuid::new_v4().to_string(),
            actor_type: Some("system".to_string()),
            actor_id: Some("template_learning".to_string()),
            action: Some(action.to_string()),
            resource_type: Some("learned_template".to_string()),
            resource_id: Some(id.to_string()),
            before_json: before.map(|b| serde_json::json!({ "status": b })),
            after_json: after.map(|a| serde_json::json!({ "status": a })),
            created_at: chrono::Utc::now(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        crate::db::test_helpers::setup_test_db()
    }

    const A: &str = "Rs 1,250.00 spent on HDFC Card ending 4321 at AMAZON on 14-09-2026.";
    const B: &str = "Rs 99.00 spent on HDFC Card ending 9876 at SWIGGY on 02-10-2026.";
    const OTHER: &str = "Your OTP for login is 123456. Do not share it.";

    #[test]
    fn emails_of_one_template_share_a_cluster_and_others_do_not() {
        let conn = db();
        let a = assign_cluster(&conn, "HDFC", A, &["AMAZON"]).unwrap();
        let b = assign_cluster(&conn, "HDFC", B, &["SWIGGY"]).unwrap();
        assert_eq!(a, b);
        assert_ne!(assign_cluster(&conn, "HDFC", OTHER, &[]).unwrap(), a);
        assert_ne!(
            assign_cluster(&conn, "ICICI", A, &["AMAZON"]).unwrap(),
            a,
            "clusters are per bank"
        );
        let members: i64 = conn
            .query_row(
                "SELECT member_count FROM template_clusters WHERE id = ?1",
                [&a],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(members, 2);
    }

    #[test]
    fn examples_are_capped_and_deduplicated_by_observation() {
        let conn = db();
        let c = assign_cluster(&conn, "HDFC", A, &["AMAZON"]).unwrap();
        let labels = Labels {
            amount_minor: Some(125_000),
            merchant: Some("AMAZON".into()),
            ..Default::default()
        };
        assert_eq!(
            add_example(&conn, &c, Some("o1"), "template", A, &labels).unwrap(),
            1
        );
        assert_eq!(
            add_example(&conn, &c, Some("o1"), "template", A, &labels).unwrap(),
            1
        );
        for i in 0..15 {
            add_example(&conn, &c, Some(&format!("n{i}")), "llm", A, &labels).unwrap();
        }
        let ex = examples(&conn, &c).unwrap();
        assert_eq!(ex.len() as i64, MAX_EXAMPLES);
        assert_eq!(ex[0].labels, labels);
    }

    #[test]
    fn a_learned_template_starts_in_shadow() {
        let conn = db();
        let c = assign_cluster(&conn, "HDFC", A, &["AMAZON"]).unwrap();
        let id = insert_learned(&conn, &c, "HDFC", "{}").unwrap();
        let t = template_for_cluster(&conn, &c).unwrap().unwrap();
        assert_eq!(
            (t.id.as_str(), t.status.as_str(), t.origin.as_str()),
            (id.as_str(), "shadow", "learned")
        );
        assert_eq!(live_templates(&conn, "HDFC").unwrap().len(), 1);

        let listed = list_all(&conn).unwrap();
        assert_eq!((listed.len(), listed[0].status.as_str()), (1, "shadow"));
        retire(&conn, &id).unwrap();
        assert!(live_templates(&conn, "HDFC").unwrap().is_empty());
        assert!(template_for_cluster(&conn, &c).unwrap().is_none());
        assert_eq!(list_all(&conn).unwrap()[0].status, "retired");
    }
}
