//! Creates and resolves ambiguity clusters.
//!
//! Where the scorer is unsure, the ambiguity is recorded rather than guessed
//! away. Resolution applies the user's decision and records it as training
//! signal, so the same ambiguity is less likely to recur.
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

const CLUSTER_OVERLAP_WINDOW_DAYS: i64 = 3;

const HIGH_SCORE_CLUSTER_REASON_THRESHOLD: f64 = 0.75;

#[allow(clippy::too_many_arguments)]
/// Creates a cluster recording an unresolved ambiguity.
///
/// The alternative to guessing. A wrong merge destroys a transaction and a wrong
/// split inflates spending, so the ambiguity is preserved for the user instead.
pub fn create_ambiguity_cluster(
    conn: &Connection,
    observation_id: &str,
    instrument_id: &str,
    amount_minor: i64,
    direction: &str,
    event_time: &str,
    top_score: f64,
    competing_candidates: &[crate::reconciliation::scorer::ScoredCandidate],
) -> Result<String> {
    if let Some(existing_cluster_id) =
        find_overlapping_open_cluster(conn, instrument_id, amount_minor, direction, event_time)?
    {
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, observation_id, member_role, added_at)
             VALUES (?1, ?2, ?3, 'incoming', CURRENT_TIMESTAMP)",
            params![Uuid::new_v4().to_string(), existing_cluster_id, observation_id],
        )?;
        return Ok(existing_cluster_id);
    }

    let cluster_id = Uuid::new_v4().to_string();
    let reason = if top_score > HIGH_SCORE_CLUSTER_REASON_THRESHOLD {
        "multiple_high_score_candidates"
    } else {
        "mid_range_score"
    };

    conn.execute(
        "INSERT INTO reconciliation_clusters (id, cluster_status, reason, created_at)
         VALUES (?1, 'open', ?2, CURRENT_TIMESTAMP)",
        params![cluster_id, reason],
    )?;

    conn.execute(
        "INSERT INTO reconciliation_cluster_members (id, cluster_id, observation_id, member_role, added_at)
         VALUES (?1, ?2, ?3, 'incoming', CURRENT_TIMESTAMP)",
        params![Uuid::new_v4().to_string(), cluster_id, observation_id],
    )?;

    let candidate_roles = ["candidate_a", "candidate_b", "candidate_other"];
    for (i, candidate) in competing_candidates.iter().enumerate() {
        let member_role = candidate_roles.get(i).copied().unwrap_or("candidate_other");
        let member_id = Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO reconciliation_cluster_members (id, cluster_id, canonical_transaction_id, member_role, match_score, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, CURRENT_TIMESTAMP)",
            params![member_id, cluster_id, candidate.candidate_id, member_role, candidate.score],
        )?;
    }

    Ok(cluster_id)
}

/// Finds an existing open cluster overlapping these members.
///
/// Prevents the same ambiguity being raised twice, which would ask the user the
/// same question again.
fn find_overlapping_open_cluster(
    conn: &Connection,
    instrument_id: &str,
    amount_minor: i64,
    direction: &str,
    event_time: &str,
) -> Result<Option<String>> {
    let window_seconds = CLUSTER_OVERLAP_WINDOW_DAYS * 24 * 60 * 60;
    let cluster_id: Option<String> = conn
        .query_row(
            "SELECT DISTINCT c.id
             FROM reconciliation_clusters c
             JOIN reconciliation_cluster_members m ON m.cluster_id = c.id
             LEFT JOIN transactions t ON t.id = m.canonical_transaction_id
             LEFT JOIN transaction_observations o ON o.id = m.observation_id
             WHERE c.cluster_status = 'open'
               AND COALESCE(t.instrument_id, o.instrument_id) = ?1
               AND COALESCE(t.amount_minor, o.amount_minor) = ?2
               AND COALESCE(t.direction, o.direction) = ?3
               AND ABS(strftime('%s', COALESCE(t.best_event_time, o.event_time)) - strftime('%s', ?4)) <= ?5
             LIMIT 1",
            params![instrument_id, amount_minor, direction, event_time, window_seconds],
            |row| row.get(0),
        )
        .optional()?;
    Ok(cluster_id)
}

/// Applies the user's decision and records it as training signal.
pub fn resolve_cluster(
    conn: &Connection,
    cluster_id: &str,
    observation_id: &str,
    action: &str,
    chosen_canonical_id: Option<&str>,
) -> Result<()> {
    if !matches!(
        action,
        "confirm_match" | "reject_candidate" | "keep_separate" | "mark_unresolved"
    ) {
        anyhow::bail!("Unknown cluster resolution action: '{}'", action);
    }

    if action == "mark_unresolved" {
        conn.execute(
            "UPDATE reconciliation_clusters SET cluster_status = 'deferred' WHERE id = ?1",
            params![cluster_id],
        )?;

        crate::db::audit_log::insert(
            conn,
            &crate::db::audit_log::AuditLogRow {
                id: Uuid::new_v4().to_string(),
                actor_type: Some("user".to_string()),
                actor_id: Some("user_id".to_string()),
                action: Some("cluster_deferred".to_string()),
                resource_type: Some("reconciliation_cluster".to_string()),
                resource_id: Some(cluster_id.to_string()),
                before_json: None,
                after_json: None,
                created_at: chrono::Utc::now(),
            },
        )?;

        return Ok(());
    }

    let new_status = if action == "reject_candidate" {
        "rejected"
    } else {
        "resolved"
    };
    conn.execute(
        "UPDATE reconciliation_clusters SET cluster_status = ?2, resolved_at = CURRENT_TIMESTAMP WHERE id = ?1",
        params![cluster_id, new_status],
    )?;

    match action {
        "confirm_match" => {
            if let Some(canonical_id) = chosen_canonical_id {
                crate::db::transaction_observations::update_canonical_transaction_id(
                    conn,
                    observation_id,
                    Some(canonical_id),
                )?;
            }
        }
        // Both mean "not the same payment": the incoming evidence becomes its
        // own transaction. Reject used to fall through and create nothing, so
        // the payment vanished from the ledger (audit F10-1).
        "keep_separate" | "reject_candidate" => {
            if let Some(obs_row) =
                crate::db::transaction_observations::get_observation(conn, observation_id)?
            {
                let incoming_obs = crate::reconciliation::engine::IncomingObservation {
                    id: obs_row.id,
                    instrument_id: obs_row.instrument_id.unwrap_or_default(),
                    amount_minor: obs_row.amount_minor.unwrap_or(0),
                    currency: obs_row.currency.unwrap_or_default(),
                    direction: obs_row.direction.unwrap_or_default(),
                    event_time: obs_row
                        .event_time
                        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
                        .unwrap_or_default(),
                    reference_id: obs_row.reference_id,
                    merchant_raw: obs_row.merchant_raw,
                    source_pipeline: obs_row.source_pipeline.unwrap_or_default(),
                    source_record_id: obs_row.source_record_id.unwrap_or_default(),
                    emi_total_installments: obs_row.emi_total_installments,
                    emi_original_amount_minor: obs_row.emi_original_amount_minor,
                    fingerprint: None,
                    confidence_score: None,
                    event_time_confidence: obs_row.event_time_confidence,
                    channel: obs_row.channel,
                    counterparty_kind: obs_row.counterparty_kind,
                    counterparty_vpa: obs_row.counterparty_vpa,
                    counterparty_account: obs_row.counterparty_account,
                };
                crate::reconciliation::canonical::create_canonical_transaction(
                    conn,
                    &incoming_obs,
                )?;
            }
        }
        _ => {}
    }

    crate::reconciliation::audit::append_match_decision(
        conn,
        observation_id,
        chosen_canonical_id,
        1.0,
        // Only a confirmed match is a confirmation; the other actions reject
        // the suggested match (audit F10-3).
        if action == "confirm_match" {
            crate::reconciliation::audit::DecisionType::ManuallyConfirmed
        } else {
            crate::reconciliation::audit::DecisionType::RejectedMatch
        },
        Some("user_id"),
    )?;

    crate::db::audit_log::insert(
        conn,
        &crate::db::audit_log::AuditLogRow {
            id: Uuid::new_v4().to_string(),
            actor_type: Some("user".to_string()),
            actor_id: Some("user_id".to_string()),
            action: Some("cluster_resolved".to_string()),
            resource_type: Some("reconciliation_cluster".to_string()),
            resource_id: Some(cluster_id.to_string()),
            before_json: None,
            after_json: None,
            created_at: chrono::Utc::now(),
        },
    )?;

    Ok(())
}

/// What an unmerge undid, so the caller can tell the UI.
#[derive(Debug, PartialEq)]
pub enum UnmergeOutcome {
    /// Nothing to undo: unknown cluster, or it is already open.
    NotUndoable,
    /// Reopened; `deleted_transaction` is the canonical the resolution had
    /// created for the incoming payment (Keep Separate / Reject), if any.
    Reopened { deleted_transaction: Option<String> },
}

/// Undoes a cluster resolution (audit F10-2). Reopening the cluster alone left
/// a confirmed match linked, so resolving it again could book a duplicate.
///
/// In one savepoint: unlink the incoming observation; soft-delete the canonical
/// the resolution created for it, unless it is one of the cluster's own
/// candidates (a confirmed match) or something else now links to it; reopen
/// the cluster; record it in the audit log.
pub fn unmerge_cluster(conn: &Connection, cluster_id: &str) -> Result<UnmergeOutcome> {
    conn.execute_batch("SAVEPOINT unmerge_cluster")?;
    let result = (|| -> Result<UnmergeOutcome> {
        let status: Option<String> = conn
            .query_row(
                "SELECT cluster_status FROM reconciliation_clusters WHERE id = ?1",
                params![cluster_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(status) = status.filter(|s| s != "open") else {
            return Ok(UnmergeOutcome::NotUndoable);
        };

        let mut deleted_transaction = None;
        let incoming: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT o.id, o.canonical_transaction_id \
                 FROM reconciliation_cluster_members m \
                 JOIN transaction_observations o ON o.id = m.observation_id \
                 WHERE m.cluster_id = ?1 AND m.member_role = 'incoming'",
                params![cluster_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let (Some((obs_id, Some(linked))), true) =
            (incoming, status == "resolved" || status == "rejected")
        {
            let is_candidate: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM reconciliation_cluster_members \
                 WHERE cluster_id = ?1 AND member_role != 'incoming' AND canonical_transaction_id = ?2)",
                params![cluster_id, linked],
                |r| r.get(0),
            )?;
            crate::db::transaction_observations::update_canonical_transaction_id(
                conn, &obs_id, None,
            )?;
            if !is_candidate {
                let still_linked: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM transaction_observations \
                     WHERE canonical_transaction_id = ?1 AND is_deleted = 0)",
                    params![linked],
                    |r| r.get(0),
                )?;
                if !still_linked {
                    crate::db::transactions::delete_transaction(conn, &linked)?;
                    deleted_transaction = Some(linked);
                }
            }
        }

        conn.execute(
            "UPDATE reconciliation_clusters SET cluster_status = 'open', resolved_at = NULL WHERE id = ?1",
            params![cluster_id],
        )?;
        crate::db::audit_log::insert(
            conn,
            &crate::db::audit_log::AuditLogRow {
                id: Uuid::new_v4().to_string(),
                actor_type: Some("user".to_string()),
                actor_id: None,
                action: Some("cluster_unmerged".to_string()),
                resource_type: Some("reconciliation_cluster".to_string()),
                resource_id: Some(cluster_id.to_string()),
                before_json: Some(serde_json::json!({ "cluster_status": status })),
                after_json: Some(serde_json::json!({
                    "cluster_status": "open",
                    "deleted_transaction": deleted_transaction,
                })),
                created_at: chrono::Utc::now(),
            },
        )?;
        Ok(UnmergeOutcome::Reopened {
            deleted_transaction,
        })
    })();
    match result {
        Ok(outcome) => {
            conn.execute_batch("RELEASE unmerge_cluster")?;
            Ok(outcome)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO unmerge_cluster; RELEASE unmerge_cluster");
            Err(e)
        }
    }
}

#[cfg(test)]
mod cluster_creation_tests {
    use super::*;

    fn setup_test_db() -> Connection {
        let conn = crate::db::test_helpers::setup_test_db();
        conn.execute("PRAGMA foreign_keys = OFF;", []).unwrap();
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, instrument_id, amount_minor, direction, event_time) \
             VALUES ('obs_new', 'gmail_transaction', 'msg_new', 'inst_1', 1000, 'debit', '2026-06-10 12:00:00')",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn test_new_cluster_created_for_first_ambiguous_case() {
        let conn = setup_test_db();

        let cluster_id = create_ambiguity_cluster(
            &conn,
            "obs_new",
            "inst_1",
            1000,
            "debit",
            "2026-06-10 12:00:00",
            0.6,
            &[crate::reconciliation::scorer::ScoredCandidate {
                candidate_id: "cand_1".to_string(),
                score: 0.6,
            }],
        )
        .unwrap();

        let (status, reason): (String, String) = conn
            .query_row(
                "SELECT cluster_status, reason FROM reconciliation_clusters WHERE id = ?1",
                params![cluster_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "open");
        assert_eq!(reason, "mid_range_score");

        let member_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM reconciliation_cluster_members WHERE cluster_id = ?1",
                params![cluster_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(member_count, 2);
    }

    #[test]
    fn test_candidate_scores_are_persisted_on_members() {
        let conn = setup_test_db();

        let cluster_id = create_ambiguity_cluster(
            &conn,
            "obs_new",
            "inst_1",
            1000,
            "debit",
            "2026-06-10 12:00:00",
            0.6,
            &[
                crate::reconciliation::scorer::ScoredCandidate {
                    candidate_id: "cand_1".to_string(),
                    score: 0.6,
                },
                crate::reconciliation::scorer::ScoredCandidate {
                    candidate_id: "cand_2".to_string(),
                    score: 0.58,
                },
            ],
        )
        .unwrap();

        let mut scores: Vec<Option<f64>> = conn
            .prepare(
                "SELECT match_score FROM reconciliation_cluster_members \
                 WHERE cluster_id = ?1 AND canonical_transaction_id IS NOT NULL \
                 ORDER BY canonical_transaction_id",
            )
            .unwrap()
            .query_map(params![cluster_id], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        scores.sort_by(|a, b| a.partial_cmp(b).unwrap());

        assert_eq!(scores, vec![Some(0.58), Some(0.6)]);

        let incoming_score: Option<f64> = conn
            .query_row(
                "SELECT match_score FROM reconciliation_cluster_members \
                 WHERE cluster_id = ?1 AND member_role = 'incoming'",
                params![cluster_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(incoming_score, None);
    }

    #[test]
    fn test_existing_cluster_extended_for_overlapping_case() {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, instrument_id, amount_minor, direction, event_time) \
             VALUES ('obs_second', 'gmail_transaction', 'msg_second', 'inst_1', 1000, 'debit', '2026-06-11 09:00:00')",
            [],
        )
        .unwrap();

        let first_cluster_id = create_ambiguity_cluster(
            &conn,
            "obs_new",
            "inst_1",
            1000,
            "debit",
            "2026-06-10 12:00:00",
            0.6,
            &[crate::reconciliation::scorer::ScoredCandidate {
                candidate_id: "cand_1".to_string(),
                score: 0.6,
            }],
        )
        .unwrap();

        let second_cluster_id = create_ambiguity_cluster(
            &conn,
            "obs_second",
            "inst_1",
            1000,
            "debit",
            "2026-06-11 09:00:00",
            0.6,
            &[crate::reconciliation::scorer::ScoredCandidate {
                candidate_id: "cand_1".to_string(),
                score: 0.6,
            }],
        )
        .unwrap();

        assert_eq!(
            first_cluster_id, second_cluster_id,
            "must extend the existing cluster, not create a duplicate"
        );

        let cluster_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM reconciliation_clusters", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(cluster_count, 1);

        let member_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM reconciliation_cluster_members WHERE cluster_id = ?1",
                params![first_cluster_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(member_count, 3);
    }

    #[test]
    fn test_cluster_creation_does_not_touch_transactions_table() {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO transactions (id, instrument_id, amount_minor, currency, direction, is_deleted) \
             VALUES ('cand_1', 'inst_1', 1000, 'USD', 'debit', 0)",
            [],
        )
        .unwrap();

        let before_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
            .unwrap();
        let before_snapshot: String = conn
            .query_row(
                "SELECT merchant_display_name FROM transactions WHERE id = 'cand_1'",
                [],
                |r| r.get::<_, Option<String>>(0).map(|v| v.unwrap_or_default()),
            )
            .unwrap();

        create_ambiguity_cluster(
            &conn,
            "obs_new",
            "inst_1",
            1000,
            "debit",
            "2026-06-10 12:00:00",
            0.9,
            &[crate::reconciliation::scorer::ScoredCandidate {
                candidate_id: "cand_1".to_string(),
                score: 0.9,
            }],
        )
        .unwrap();

        let after_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
            .unwrap();
        let after_snapshot: String = conn
            .query_row(
                "SELECT merchant_display_name FROM transactions WHERE id = 'cand_1'",
                [],
                |r| r.get::<_, Option<String>>(0).map(|v| v.unwrap_or_default()),
            )
            .unwrap();

        assert_eq!(before_count, after_count);
        assert_eq!(before_snapshot, after_snapshot);
    }

    #[test]
    fn test_non_overlapping_case_creates_separate_cluster() {
        let conn = setup_test_db();
        conn.execute(
            "INSERT INTO transaction_observations (id, source_pipeline, source_record_id, instrument_id, amount_minor, direction, event_time) \
             VALUES ('obs_other_inst', 'gmail_transaction', 'msg_other', 'inst_2', 1000, 'debit', '2026-06-10 12:00:00')",
            [],
        )
        .unwrap();

        let first_cluster_id = create_ambiguity_cluster(
            &conn,
            "obs_new",
            "inst_1",
            1000,
            "debit",
            "2026-06-10 12:00:00",
            0.6,
            &[crate::reconciliation::scorer::ScoredCandidate {
                candidate_id: "cand_1".to_string(),
                score: 0.6,
            }],
        )
        .unwrap();

        let second_cluster_id = create_ambiguity_cluster(
            &conn,
            "obs_other_inst",
            "inst_2",
            1000,
            "debit",
            "2026-06-10 12:00:00",
            0.6,
            &[crate::reconciliation::scorer::ScoredCandidate {
                candidate_id: "cand_2".to_string(),
                score: 0.6,
            }],
        )
        .unwrap();

        assert_ne!(first_cluster_id, second_cluster_id);
    }
}
