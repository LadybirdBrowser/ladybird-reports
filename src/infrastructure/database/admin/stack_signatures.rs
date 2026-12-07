use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Row, postgres::PgListener};

use crate::{
    domain::{
        AuditAction, IssueId, ReportId, ReportKind, ReportState, STACK_SIGNATURE_VERSION, SignatureMatch,
        parse_stack_trace, stack_fingerprint,
    },
    error::Result,
    infrastructure::database::AdminDatabase,
};

use super::{NewSignature, PotentialIssueMatch, ReportSummary, insert_audit_event, lock_issue_operations};

/// Stack traces indexed per batch.
const STACK_INDEX_BATCH_SIZE: usize = 50;

/// The fields that tell one machine from another when counting them. The kernel is left out, since an update changes it
/// on the same machine.
const MACHINE_FIELDS: &[&str] = &[
    "platform",
    "architecture",
    "distribution",
    "os_version",
    "logical_cpus",
    "memory",
    "install_method",
    "desktop",
    "gpu_device",
];

/// A report describes its system when it has one of these, which reports have had since 2026.48.2. Without them, the
/// platform and architecture alone would make most older reports one machine.
const SYSTEM_DESCRIPTION_FIELDS: &[&str] = &["logical_cpus", "memory"];

/// Notified when stack traces may need indexing: a report became ready (the payload is its id) or a field definition
/// changed (an empty payload).
const STACK_INDEX_CHANNEL: &str = "ladybird_reports_stack_index";

impl AdminDatabase {
    pub async fn potential_issue_matches(&self, report_id: ReportId) -> Result<Vec<PotentialIssueMatch>> {
        // Open issues come first, then resolved ones whose fix the report's release has (as `release_has_fix` decides), so
        // that the other resolved issues can't crowd either out.
        sqlx::query_as(
            "SELECT issues.id, issues.title, issues.state, issues.github_number, issues.github_state,
                    issues.fixed_in_version, fix.published_at AS fixed_at
             FROM report_stack_signatures AS source
             JOIN reports AS incoming ON incoming.id = source.report_id
             JOIN report_stack_signatures AS linked
                ON linked.fingerprint = source.fingerprint
                AND linked.algorithm_version = source.algorithm_version
             JOIN reports AS linked_report
                ON linked_report.id = linked.report_id
                AND linked_report.kind = incoming.kind
             JOIN issues ON issues.id = linked_report.issue_id
             LEFT JOIN releases AS fix ON fix.version = issues.fixed_in_version
             LEFT JOIN releases AS report_release ON report_release.version = incoming.client_version
             WHERE source.report_id = $1
                AND source.algorithm_version = $2
                AND source.fingerprint IS NOT NULL
                AND incoming.issue_id IS NULL
                AND incoming.storage_state = 'ready'
                AND linked_report.storage_state = 'ready'
                AND issues.merged_into IS NULL
                AND ((issues.state IN ('unresolved', 'needs_attention') AND issues.resolved_at IS NULL)
                    OR (issues.state = 'resolved'
                        AND issues.fixed_in_version IS NOT NULL
                        AND linked_report.state IN ('confirmed', 'resolved')))
             GROUP BY issues.id, fix.version, report_release.version
             ORDER BY issues.state = 'resolved',
                COALESCE(report_release.published_at >= fix.published_at, false) DESC,
                count(DISTINCT linked_report.id) DESC,
                issues.updated_at DESC
             LIMIT 5",
        )
        .bind(report_id)
        .bind(STACK_SIGNATURE_VERSION)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// The reports in triage with the signature of one of the issue's reports. With `accepted_reports_only`, as for the
    /// possible regressions of a resolved issue, a rejected report of the issue doesn't count.
    pub async fn issue_signature_matches(
        &self,
        issue_id: IssueId,
        accepted_reports_only: bool,
    ) -> Result<Vec<ReportSummary>> {
        let mut reports: Vec<ReportSummary> = sqlx::query_as(
            "SELECT reports.id, reports.kind, reports.client_version,
                    reports.state, reports.created_at
             FROM reports
             WHERE reports.issue_id IS NULL
                AND reports.state = 'triage'
                AND reports.storage_state = 'ready'
                AND EXISTS (
                    SELECT 1
                    FROM report_stack_signatures AS candidate
                    JOIN report_stack_signatures AS linked_signature
                        ON linked_signature.fingerprint = candidate.fingerprint
                        AND linked_signature.algorithm_version = candidate.algorithm_version
                    JOIN reports AS linked
                        ON linked.id = linked_signature.report_id
                    WHERE candidate.report_id = reports.id
                        AND candidate.algorithm_version = $2
                        AND candidate.fingerprint IS NOT NULL
                        AND linked.issue_id = $1
                        AND linked.kind = reports.kind
                        AND linked.storage_state = 'ready'
                        AND (NOT $3 OR linked.state IN ('confirmed', 'resolved'))
                )
             ORDER BY reports.created_at DESC, reports.id DESC
             LIMIT 20",
        )
        .bind(issue_id)
        .bind(STACK_SIGNATURE_VERSION)
        .bind(accepted_reports_only)
        .fetch_all(&self.pool)
        .await?;
        self.populate_report_titles(&mut reports).await?;
        Ok(reports)
    }

    /// The stack signatures whose earliest report came from `version`, the most reported first.
    pub async fn new_signatures(&self, version: &str) -> Result<Vec<NewSignature>> {
        let rows = sqlx::query(
            "WITH signed AS (
                SELECT
                    signatures.fingerprint,
                    reports.id,
                    reports.kind,
                    reports.client_version,
                    reports.created_at,
                    reports.issue_id
                FROM report_stack_signatures AS signatures
                JOIN reports ON reports.id = signatures.report_id
                WHERE signatures.algorithm_version = $2
                    AND signatures.fingerprint IS NOT NULL
                    AND reports.storage_state = 'ready'
                    AND reports.state <> 'rejected'
            ),
            new AS (
                SELECT fingerprint
                FROM (
                    SELECT DISTINCT ON (fingerprint) fingerprint, client_version
                    FROM signed
                    ORDER BY fingerprint, created_at, id
                ) AS earliest
                WHERE client_version = $1
            ),
            newest AS (
                SELECT DISTINCT ON (fingerprint) fingerprint, id, kind, client_version
                FROM signed
                JOIN new USING (fingerprint)
                ORDER BY fingerprint, created_at DESC, id DESC
            ),
            per_version AS (
                SELECT fingerprint, jsonb_object_agg(client_version, count) AS reports_per_version
                FROM (
                    SELECT fingerprint, client_version, count(*) AS count
                    FROM signed
                    JOIN new USING (fingerprint)
                    GROUP BY fingerprint, client_version
                ) AS counts
                GROUP BY fingerprint
            )
            SELECT
                signed.fingerprint,
                newest.id AS example_id,
                newest.kind AS example_kind,
                newest.client_version AS example_version,
                count(*) AS reports,
                count(DISTINCT COALESCE(machine.description, jsonb_build_object('report', signed.id)))
                    AS approximate_machines,
                per_version.reports_per_version,
                min(signed.created_at) AS first_seen,
                max(signed.created_at) AS last_seen,
                COALESCE(array_agg(DISTINCT signed.issue_id) FILTER (WHERE signed.issue_id IS NOT NULL), '{}')
                    AS issue_ids
             FROM signed
             JOIN newest USING (fingerprint)
             JOIN per_version USING (fingerprint)
             LEFT JOIN LATERAL (
                SELECT jsonb_object_agg(fields.key, fields.value #>> '{}') AS description
                FROM report_fields AS fields
                WHERE fields.report_id = signed.id AND fields.key = ANY($3)
                HAVING bool_or(fields.key = ANY($4))
             ) AS machine ON true
             GROUP BY signed.fingerprint, newest.id, newest.kind, newest.client_version, per_version.reports_per_version
             ORDER BY reports DESC, signed.fingerprint",
        )
        .bind(version)
        .bind(STACK_SIGNATURE_VERSION)
        .bind(MACHINE_FIELDS)
        .bind(SYSTEM_DESCRIPTION_FIELDS)
        .fetch_all(&self.pool)
        .await?;

        let example_ids = rows.iter().map(|row| row.get("example_id")).collect::<Vec<ReportId>>();
        let mut title_fields = self.report_title_fields(&example_ids).await?;

        Ok(rows
            .into_iter()
            .map(|row| {
                let example_report_id = row.get("example_id");
                let kind: ReportKind = row.get("example_kind");
                let version: String = row.get("example_version");
                let title = title_fields
                    .remove(&example_report_id)
                    .unwrap_or_default()
                    .title(kind, &version);
                let reports_per_version: Value = row.get("reports_per_version");
                let issue_ids: Vec<uuid::Uuid> = row.get("issue_ids");

                NewSignature {
                    fingerprint: row.get("fingerprint"),
                    example_report_id,
                    title,
                    reports: row.get("reports"),
                    approximate_machines: row.get("approximate_machines"),
                    reports_per_version: serde_json::from_value(reports_per_version).unwrap_or_default(),
                    first_seen: row.get("first_seen"),
                    last_seen: row.get("last_seen"),
                    issue_ids: issue_ids.into_iter().map(IssueId).collect(),
                }
            })
            .collect())
    }

    /// Starts listening for indexing work. Subscribe before the first scan: work that appears while that scan runs then
    /// still has a notification waiting.
    pub async fn listen_for_stack_index_work(&self) -> Result<PgListener> {
        let mut listener = PgListener::connect_with(&self.pool).await?;
        listener.listen(STACK_INDEX_CHANNEL).await?;

        Ok(listener)
    }

    /// Indexes every pending stack trace, a batch at a time, pausing between full batches so a large backlog does not
    /// monopolise the database. Returns how many traces it indexed.
    pub async fn drain_pending_stack_traces(&self, pause: Duration) -> Result<usize> {
        let mut total = 0;

        loop {
            let count = self.index_pending_stack_traces().await?;
            total += count;

            if count < STACK_INDEX_BATCH_SIZE {
                return Ok(total);
            }

            tokio::time::sleep(pause).await;
        }
    }

    /// Rebuild a bounded batch. Old signatures are replaced when the algorithm changes. A full batch
    /// (`STACK_INDEX_BATCH_SIZE`) means more may be waiting.
    pub async fn index_pending_stack_traces(&self) -> Result<usize> {
        let pending = self.stack_traces_to_index(None, STACK_INDEX_BATCH_SIZE as i64).await?;
        let count = pending.len();
        self.store_stack_signatures(pending).await?;
        Ok(count)
    }

    pub async fn index_report_stack_traces(&self, report_id: ReportId) -> Result<()> {
        let pending = self.stack_traces_to_index(Some(report_id), 64).await?;
        self.store_stack_signatures(pending).await
    }

    async fn stack_traces_to_index(&self, report_id: Option<ReportId>, limit: i64) -> Result<Vec<PendingStackTrace>> {
        sqlx::query_as(
            "SELECT reports.id AS report_id, reports.kind, reports.client_version,
                    reports.auto_match_eligible,
                    traces.text,
                    signal.value #>> '{}' AS signal,
                    process.value #>> '{}' AS process,
                    failure.value #>> '{}' AS failure_reason
             FROM report_stack_traces AS traces
             JOIN reports ON reports.id = traces.report_id
             LEFT JOIN report_fields AS signal
                ON signal.report_id = reports.id AND signal.key = 'signal'
             LEFT JOIN report_fields AS process
                ON process.report_id = reports.id AND process.key = 'process'
             LEFT JOIN report_fields AS failure
                ON failure.report_id = reports.id AND failure.key = 'failure_reason'
             LEFT JOIN report_stack_signatures AS signatures
                ON signatures.report_id = reports.id
             WHERE reports.storage_state = 'ready'
                AND ($1::uuid IS NULL OR reports.id = $1)
                AND (signatures.report_id IS NULL
                    OR signatures.algorithm_version <> $2
                    OR signatures.matched_at IS NULL)
             ORDER BY reports.created_at, reports.id
             LIMIT $3",
        )
        .bind(report_id)
        .bind(STACK_SIGNATURE_VERSION)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    async fn store_stack_signatures(&self, pending: Vec<PendingStackTrace>) -> Result<()> {
        for trace in pending {
            let fingerprint = stack_fingerprint(
                trace.kind,
                trace.process.as_deref(),
                trace.signal.as_deref(),
                trace.failure_reason.as_deref(),
                &parse_stack_trace(&trace.text),
            );

            let mut transaction = self.pool.begin().await?;

            // Share the issue-operation lock so a merge or hide cannot race with selecting the issue for an incoming
            // report. It also serializes matching reports indexed by two admin instances.
            lock_issue_operations(&mut transaction).await?;

            // A report arrives with its signature; only its matching is left.
            let matched: bool = sqlx::query_scalar(
                "SELECT COALESCE(
                    (SELECT matched_at IS NOT NULL
                     FROM report_stack_signatures WHERE report_id = $1),
                    false)",
            )
            .bind(trace.report_id)
            .fetch_one(&mut *transaction)
            .await?;

            sqlx::query(
                "INSERT INTO report_stack_signatures
                    (report_id, algorithm_version, fingerprint)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (report_id) DO UPDATE SET
                    algorithm_version = excluded.algorithm_version,
                    fingerprint = excluded.fingerprint",
            )
            .bind(trace.report_id)
            .bind(STACK_SIGNATURE_VERSION)
            .bind(&fingerprint)
            .execute(&mut *transaction)
            .await?;

            if !matched {
                if trace.auto_match_eligible
                    && let Some(fingerprint) = fingerprint
                {
                    self.match_indexed_report(&mut transaction, &trace, &fingerprint)
                        .await?;
                }

                sqlx::query("UPDATE report_stack_signatures SET matched_at = now() WHERE report_id = $1")
                    .bind(trace.report_id)
                    .execute(&mut *transaction)
                    .await?;
            }

            transaction.commit().await?;
        }
        Ok(())
    }

    async fn match_indexed_report(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        trace: &PendingStackTrace,
        fingerprint: &str,
    ) -> Result<()> {
        let open: Vec<IssueId> = sqlx::query_scalar(
            "SELECT DISTINCT issues.id
             FROM report_stack_signatures AS signatures
             JOIN reports ON reports.id = signatures.report_id
             JOIN issues ON issues.id = reports.issue_id
             WHERE signatures.report_id <> $1
                AND signatures.algorithm_version = $2
                AND signatures.fingerprint = $3
                AND reports.kind = $4
                AND reports.storage_state = 'ready'
                AND reports.state = 'confirmed'
                AND issues.state <> 'rejected'
                AND issues.merged_into IS NULL
                AND issues.resolved_at IS NULL
                AND issues.github_state = 'open'
             LIMIT 2",
        )
        .bind(trace.report_id)
        .bind(STACK_SIGNATURE_VERSION)
        .bind(fingerprint)
        .bind(trace.kind)
        .fetch_all(&mut **transaction)
        .await?;

        if open.len() > 1 {
            tracing::warn!(
                event = "stack_index.ambiguous_issue_match",
                report_id = %trace.report_id,
                signature = fingerprint,
            );
            return Ok(());
        }

        // A resolved issue only takes reports from releases published before its fix, so it has to say which release
        // that is.
        let fixed: Vec<(IssueId, String, DateTime<Utc>)> = if open.is_empty() {
            sqlx::query_as(
                "SELECT DISTINCT issues.id, fix.version, fix.published_at
                 FROM report_stack_signatures AS signatures
                 JOIN reports ON reports.id = signatures.report_id
                 JOIN issues ON issues.id = reports.issue_id
                 JOIN releases AS fix ON fix.version = issues.fixed_in_version
                 WHERE signatures.report_id <> $1
                    AND signatures.algorithm_version = $2
                    AND signatures.fingerprint = $3
                    AND reports.kind = $4
                    AND reports.storage_state = 'ready'
                    AND reports.state IN ('confirmed', 'resolved')
                    AND issues.state = 'resolved'
                    AND issues.merged_into IS NULL
                 LIMIT 2",
            )
            .bind(trace.report_id)
            .bind(STACK_SIGNATURE_VERSION)
            .bind(fingerprint)
            .bind(trace.kind)
            .fetch_all(&mut **transaction)
            .await?
        } else {
            Vec::new()
        };
        let released_at: Option<DateTime<Utc>> = if fixed.is_empty() {
            None
        } else {
            sqlx::query_scalar("SELECT published_at FROM releases WHERE version = $1")
                .bind(&trace.client_version)
                .fetch_optional(&mut **transaction)
                .await?
        };

        let fixes: Vec<(IssueId, DateTime<Utc>)> = fixed
            .iter()
            .map(|(issue_id, _, fixed_at)| (*issue_id, *fixed_at))
            .collect();
        let linked = match SignatureMatch::of(&open, &fixes, released_at) {
            SignatureMatch::Open(issue_id) => Some((issue_id, ReportState::Confirmed, None)),
            SignatureMatch::Fixed(issue_id) => Some((issue_id, ReportState::Resolved, Some(fixed[0].1.as_str()))),
            SignatureMatch::PossibleRegression(_) | SignatureMatch::None => None,
        };
        if let Some((issue_id, state, fixed_in)) = linked
            && self
                .link_matched_report(transaction, trace, fingerprint, issue_id, state, fixed_in)
                .await?
        {
            // A signature already associated with an issue needs no Discord alert.
            sqlx::query("DELETE FROM discord_report_notifications WHERE report_id = $1")
                .bind(trace.report_id)
                .execute(&mut **transaction)
                .await?;
            return Ok(());
        }

        // With no linked issue, only suppress the alert when another unlinked report with this signature arrived in the
        // preceding five minutes and has been matched. One that was linked raised no alert, such as a report from
        // before a fix, and one that hasn't been matched yet may still be linked.
        let recent_duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1
                FROM report_stack_signatures AS signatures
                JOIN reports ON reports.id = signatures.report_id
                JOIN reports AS incoming ON incoming.id = $1
                WHERE signatures.report_id <> $1
                    AND signatures.algorithm_version = $2
                    AND signatures.fingerprint = $3
                    AND signatures.matched_at IS NOT NULL
                    AND reports.kind = $4
                    AND reports.storage_state = 'ready'
                    AND reports.state <> 'rejected'
                    AND reports.issue_id IS NULL
                    AND reports.created_at BETWEEN
                        incoming.created_at - interval '5 minutes' AND incoming.created_at
            )",
        )
        .bind(trace.report_id)
        .bind(STACK_SIGNATURE_VERSION)
        .bind(fingerprint)
        .bind(trace.kind)
        .fetch_one(&mut **transaction)
        .await?;

        if recent_duplicate {
            sqlx::query("DELETE FROM discord_report_notifications WHERE report_id = $1")
                .bind(trace.report_id)
                .execute(&mut **transaction)
                .await?;
        }

        Ok(())
    }

    /// Links a report that matched an issue by its signature, and gives it `state`: confirmed for an open issue, or
    /// resolved for a resolved one whose fix its release predates. Returns whether it was linked.
    async fn link_matched_report(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        trace: &PendingStackTrace,
        fingerprint: &str,
        issue_id: IssueId,
        state: ReportState,
        fixed_in: Option<&str>,
    ) -> Result<bool> {
        let report: Option<(ReportState, bool)> =
            sqlx::query_as("SELECT state, issue_id IS NOT NULL FROM reports WHERE id = $1 FOR UPDATE")
                .bind(trace.report_id)
                .fetch_optional(&mut **transaction)
                .await?;
        let Some((previous_state, linked)) = report else {
            return Ok(false);
        };

        // A report linked since the batch read it is left before taking the issue's lock: GitHub sync locks an issue,
        // then its linked reports.
        if linked {
            return Ok(false);
        }

        // Only a report in triage is resolved with an issue's fix: one resolved with a fix of its own keeps that.
        if state == ReportState::Resolved && previous_state != ReportState::Triage {
            return Ok(false);
        }

        // A change to the issue's state waits for this link, or this link for it, so the report follows the state the
        // issue ends up in.
        sqlx::query("SELECT 1 FROM issues WHERE id = $1 FOR SHARE")
            .bind(issue_id)
            .execute(&mut **transaction)
            .await?;

        // The batch read whether the report may be matched before taking the lock, and a maintainer may have unlinked
        // it since. The report takes the state of the issue as it is now, which GitHub sync may have changed since the
        // batch chose `state`.
        let stored_state: Option<ReportState> = sqlx::query_scalar(
            "UPDATE reports
             SET issue_id = $2, state = $3,
                 updated_at = now()
             WHERE id = $1
                AND issue_id IS NULL
                AND state <> 'rejected'
                AND storage_state = 'ready'
                AND auto_match_eligible
             RETURNING state",
        )
        .bind(trace.report_id)
        .bind(issue_id)
        .bind(state)
        .fetch_optional(&mut **transaction)
        .await?;
        let Some(state) = stored_state else {
            return Ok(false);
        };

        let mut details = serde_json::json!({
            "from": null,
            "to": issue_id,
            "source": "stack_signature",
            "signature": fingerprint,
        });
        if let Some(fixed_in) = fixed_in
            && state == ReportState::Resolved
        {
            details["fixed_in"] = fixed_in.into();
        }
        insert_audit_event(
            &mut **transaction,
            None,
            AuditAction::ReportUpdateIssue,
            Some(trace.report_id.0),
            details,
        )
        .await?;

        if previous_state != state {
            insert_audit_event(
                &mut **transaction,
                None,
                AuditAction::ReportUpdateState,
                Some(trace.report_id.0),
                serde_json::json!({
                    "from": previous_state,
                    "to": state,
                    "source": "stack_signature",
                }),
            )
            .await?;
        }
        Ok(true)
    }
}

#[derive(sqlx::FromRow)]
struct PendingStackTrace {
    report_id: ReportId,
    kind: ReportKind,
    client_version: String,
    text: String,
    signal: Option<String>,
    process: Option<String>,
    failure_reason: Option<String>,
    auto_match_eligible: bool,
}
