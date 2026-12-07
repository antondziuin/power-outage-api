//! The SQL texts of `street_sweep.py`, as the original writes them.

/// `_CATALOG`: the catalogue keys pass into SQL as one JSON array of [settlement, street] pairs.
pub const CATALOG: &str = r"WITH catalog(idx, settlement, street) AS (
    SELECT key, json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(:keys))";

/// `_SUBSCRIBED`.
pub const SUBSCRIBED: &str = r"EXISTS(SELECT 1 FROM address_subscriptions AS s WHERE s.source_id=:source
    AND s.settlement=c.settlement AND s.street=c.street AND s.enabled=1 AND s.archived=0)";

/// `_WATCHED`: the same validity rules as `IntegrationStore.watched_streets/watches_street`.
pub const WATCHED: &str = r"EXISTS(SELECT 1 FROM integration_watches AS w JOIN integration_clients AS ic ON ic.id=w.client_id
    WHERE w.source_id=:source AND w.settlement=c.settlement AND w.street=c.street
      AND ic.enabled=1 AND ic.token_hash IS NOT NULL AND (w.expires_at IS NULL OR w.expires_at>:now)
      AND EXISTS(SELECT 1 FROM json_each(CASE WHEN json_valid(ic.scopes) THEN ic.scopes ELSE '[]' END)
                 WHERE value='watches:write')
      AND EXISTS(SELECT 1 FROM json_each(CASE WHEN json_valid(ic.allowed_sources) THEN ic.allowed_sources ELSE '[]' END)
                 WHERE value=:source))";

/// `_STREET_JOINS`.
pub const STREET_JOINS: &str = r"FROM catalog AS c
LEFT JOIN address_street_heads AS h ON h.source_id=:source AND h.settlement=c.settlement AND h.street=c.street
LEFT JOIN address_street_responses AS r ON r.id=h.response_id
LEFT JOIN address_sweep_streets AS sw ON sw.source_id=:source AND sw.settlement=c.settlement AND sw.street=c.street";

/// `_watches_known`.
pub const WATCHES_KNOWN: &str =
    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='integration_clients'";

/// `_SUBSCRIBED`, or with `_WATCHED` where integration clients exist.
pub fn covered(watches_known: bool) -> String {
    if watches_known {
        format!("{SUBSCRIBED} OR {WATCHED}")
    } else {
        SUBSCRIBED.to_string()
    }
}

/// `_eligible_where(conn, mode)`.
pub fn eligible_where(watches_known: bool, mode: &str) -> String {
    let fresh = if mode == "missing" {
        "h.source_id IS NULL"
    } else {
        "(r.last_checked_at IS NULL OR r.last_checked_at<:fresh)"
    };
    let covered = covered(watches_known);
    format!(
        "WHERE {fresh} AND (sw.next_retry_at IS NULL OR sw.next_retry_at<=:now) AND NOT ({covered})
            AND NOT EXISTS(SELECT 1 FROM address_sweep_completed_tasks AS completed
                WHERE completed.source_id=:source AND completed.succeeded=1
                AND ((completed.mode=:sweep_mode AND completed.generation=:sweep_generation
                      AND completed.pass_started_at=:sweep_pass)
                     OR (completed.provider='proxy' AND completed.mode<>:sweep_mode
                         AND completed.finished_at>=:receipt_after))
                AND completed.settlement=c.settlement AND completed.street=c.street)"
    )
}

/// The query of `proxy_task`: eligible streets of a chunk the proxy has not tried in this pass.
pub fn proxy_candidates(eligible_where: &str) -> String {
    format!(
        "{CATALOG} SELECT c.idx {STREET_JOINS} {eligible_where} AND NOT EXISTS (
                               SELECT 1 FROM address_sweep_completed_tasks AS attempted
                               WHERE attempted.source_id=:source AND attempted.mode=:sweep_mode
                               AND attempted.generation=:sweep_generation AND attempted.pass_started_at=:sweep_pass
                               AND attempted.settlement=c.settlement AND attempted.street=c.street
                               AND attempted.provider='proxy') ORDER BY c.idx DESC"
    )
}

/// The query of `_coverage`.
pub fn coverage(covered: &str) -> String {
    format!(
        "{CATALOG} SELECT COUNT(*), COALESCE(SUM(h.source_id IS NOT NULL),0),
            COALESCE(SUM(h.source_id IS NULL AND ck.source_id IS NULL AND sw.source_id IS NULL),0),
            COALESCE(SUM({covered}),0)
            {STREET_JOINS}
            LEFT JOIN address_street_checks AS ck ON ck.source_id=:source AND ck.settlement=c.settlement AND ck.street=c.street"
    )
}

/// `INSERT OR IGNORE` of a job row with its defaults (`update_job`, `save_result`).
pub const INSERT_JOB: &str = "INSERT OR IGNORE INTO address_sweep_jobs
                (source_id,mode,delay_seconds,period_seconds,use_proxy,created_at,updated_at) VALUES(?,?,?,?,?,?,?)";
