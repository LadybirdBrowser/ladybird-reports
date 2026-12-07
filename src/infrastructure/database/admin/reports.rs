use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use sqlx::{Postgres, QueryBuilder, Row};

use crate::{
    domain::{
        AttachmentId, AuditAction, IssueId, IssueState, REPORT_TITLE_STACK_CHARACTERS, ReportFix, ReportFixKind,
        ReportId, ReportKind, ReportState, ReportStateAction, ReportTitleInput, STACK_SIGNATURE_VERSION, TitleStyle,
        generate_report_title, release_has_fix,
    },
    error::{AppError, Result},
    infrastructure::database::AdminDatabase,
};

use super::{
    AuditEvent, BlockReportSourceOutcome, ReportDetails, ReportQuery, ReportRecord, ReportSearchResult,
    ReportStateCounts, ReportSummary, StoredAttachment, StoredDiagnosticField, insert_audit_event,
    lock_issue_operations,
};

#[derive(Default)]
pub(super) struct TitleFields {
    failure_reason: Option<String>,
    stack_trace: Option<String>,
    process: Option<String>,
    platform: Option<String>,
    architecture: Option<String>,
    signal: Option<String>,
    url: Option<String>,
}

impl TitleFields {
    pub(super) fn title(&self, kind: ReportKind, client_version: &str) -> String {
        generate_report_title(ReportTitleInput {
            style: TitleStyle::Report,
            kind,
            url: self.url.as_deref(),
            client_version,
            failure_reason: self.failure_reason.as_deref(),
            stack_trace: self.stack_trace.as_deref(),
            process: self.process.as_deref(),
            platform: self.platform.as_deref(),
            signal: self.signal.as_deref(),
        })
    }
}

/// Reports per page. `list_reports` loads one extra row so a caller can tell whether another page exists.
pub const REPORT_PAGE_SIZE: usize = 50;

/// How often the source of `reports` sent it again after the first time, as an expression that a query selects. A macro,
/// so that `concat!` can put it in a query's fixed text.
macro_rules! resubmissions_sql {
    () => {
        "(SELECT count(*) FROM report_repeats WHERE report_repeats.report_id = reports.id)"
    };
}
pub(super) use resubmissions_sql;

/// The most distinct values offered as completions for a search key. One more is loaded, so a key with too many values
/// to be useful can be recognised.
pub const SEARCH_VALUE_LIMIT: usize = 25;

const SEARCH_VALUE_QUERY_LIMIT: i64 = SEARCH_VALUE_LIMIT as i64 + 1;

/// A report a fix is asked to resolve, as far as deciding whether it can.
#[derive(sqlx::FromRow)]
struct FixCandidate {
    id: ReportId,
    state: ReportState,
    issue_id: Option<IssueId>,
    fix_kind: Option<ReportFixKind>,
    fix_reference: Option<String>,
}

impl AdminDatabase {
    pub async fn ensure_report_unassigned(&self, report_id: ReportId) -> Result<()> {
        let issue_id: Option<Option<IssueId>> = sqlx::query_scalar(
            "SELECT issue_id FROM reports
             WHERE id = $1 AND storage_state = 'ready'",
        )
        .bind(report_id)
        .fetch_optional(&self.pool)
        .await?;

        match issue_id {
            Some(None) => Ok(()),
            Some(Some(_)) => Err(AppError::Conflict(
                "Unlink the report before adding it to another issue",
            )),
            None => Err(AppError::NotFound("Report not found")),
        }
    }

    /// The storage keys of every attachment that holds text.
    pub async fn text_attachment_storage_keys(&self) -> Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT storage_key FROM attachments WHERE media_type = 'text/plain' ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn attachment(&self, attachment_id: AttachmentId) -> Result<Option<StoredAttachment>> {
        sqlx::query_as(
            "SELECT
                attachments.id,
                attachments.name,
                attachments.media_type,
                attachments.size,
                attachments.storage_key
             FROM attachments
             JOIN reports ON reports.id = attachments.report_id
             WHERE attachments.id = $1
                AND reports.storage_state = 'ready'",
        )
        .bind(attachment_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn list_reports(&self, query: &ReportQuery) -> Result<Vec<ReportSummary>> {
        let mut sql = QueryBuilder::<Postgres>::new(
            "SELECT
                reports.id,
                reports.kind,
                reports.client_version,
                reports.state,
                reports.created_at,
                reports.issue_id,
                reports.build,
                (SELECT signatures.fingerprint
                 FROM report_stack_signatures AS signatures
                 WHERE signatures.report_id = reports.id
                    AND signatures.algorithm_version = ",
        );
        sql.push_bind(STACK_SIGNATURE_VERSION)
            .push(") AS signature, ")
            .push(resubmissions_sql!())
            .push(
                " AS resubmissions
                 FROM reports
                 WHERE reports.storage_state = 'ready'",
            );

        for term in &query.search.terms {
            push_text_search(&mut sql, term);
        }

        let mut qualifier_groups: Vec<(&str, Vec<&str>)> = Vec::new();
        for qualifier in &query.search.qualifiers {
            if let Some((_, values)) = qualifier_groups.iter_mut().find(|(key, _)| *key == qualifier.key) {
                values.push(&qualifier.value);
            } else {
                qualifier_groups.push((&qualifier.key, vec![&qualifier.value]));
            }
        }

        for (key, values) in qualifier_groups {
            push_qualified_search(&mut sql, key, &values);
        }

        sql.push(" AND (")
            .push_bind(query.issue_id)
            .push("::uuid IS NULL OR reports.issue_id = ")
            .push_bind(query.issue_id)
            .push(") AND (")
            .push_bind(query.since)
            .push("::date IS NULL OR reports.created_at >= ")
            .push_bind(query.since)
            .push("::date) AND (")
            .push_bind(query.until)
            .push("::date IS NULL OR reports.created_at < ")
            .push_bind(query.until)
            .push("::date + interval '1 day') AND (")
            .push_bind(query.after)
            .push("::timestamptz IS NULL OR reports.created_at > ")
            .push_bind(query.after)
            .push(") AND (")
            .push_bind(query.before)
            .push("::timestamptz IS NULL OR (reports.created_at, reports.id) < (")
            .push_bind(query.before)
            .push(", ")
            .push_bind(query.before_id)
            .push(")) ORDER BY reports.created_at DESC, reports.id DESC LIMIT ")
            .push_bind((REPORT_PAGE_SIZE + 1) as i64);

        let mut reports = sql.build_query_as::<ReportSummary>().fetch_all(&self.pool).await?;
        self.populate_report_titles(&mut reports).await?;
        Ok(reports)
    }

    /// Counted as the report list counts it.
    pub async fn report_resubmissions(&self, report_id: ReportId) -> Result<i64> {
        let count = sqlx::query_scalar(concat!(
            "SELECT ",
            resubmissions_sql!(),
            " FROM reports WHERE reports.id = $1"
        ))
        .bind(report_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(count.unwrap_or_default())
    }

    /// Counts come from two queries, each answered from an index alone: the per-state totals from
    /// `reports_state_counts`, the recent triage reports from the newest end of `reports_triage`.
    pub async fn report_state_counts(&self) -> Result<ReportStateCounts> {
        let totals = sqlx::query_as::<_, (ReportState, i64)>(
            "SELECT state, count(*) FROM reports WHERE storage_state = 'ready' GROUP BY state",
        )
        .fetch_all(&self.pool);
        let new_triage = sqlx::query_scalar::<_, i64>(
            "SELECT count(*)
             FROM reports
             WHERE state = 'triage'
                AND storage_state = 'ready'
                AND created_at >= now() - interval '24 hours'",
        )
        .fetch_one(&self.pool);
        let (totals, new_triage) = tokio::try_join!(totals, new_triage)?;

        let mut counts = ReportStateCounts {
            new_triage,
            ..ReportStateCounts::default()
        };
        for (state, count) in totals {
            match state {
                ReportState::Triage => counts.triage = count,
                ReportState::Confirmed => counts.confirmed = count,
                ReportState::Resolved => counts.resolved = count,
                ReportState::Rejected => counts.rejected = count,
            }
        }
        Ok(counts)
    }

    pub async fn search_reports(&self, search: &str) -> Result<Vec<ReportSearchResult>> {
        let rows = sqlx::query(
            "SELECT
                reports.id,
                reports.kind,
                reports.client_version,
                issues.title AS issue_title,
                reports.state,
                reports.created_at
             FROM reports
             LEFT JOIN issues ON issues.id = reports.issue_id
             WHERE reports.storage_state = 'ready'
                AND (
                    $1 = ''
                    OR position(lower($1) in reports.id::text) > 0
                    OR position(lower($1) in lower(reports.kind)) > 0
                    OR position(lower($1) in lower(reports.client_version)) > 0
                    OR position(lower($1) in lower(reports.build)) > 0
                    OR position(lower($1) in lower(COALESCE(issues.title, ''))) > 0
                )
             ORDER BY
                CASE
                    WHEN $1 <> '' AND reports.id::text LIKE lower($1) || '%' THEN 0
                    ELSE 1
                END,
                reports.issue_id IS NOT NULL,
                reports.created_at DESC,
                reports.id DESC
             LIMIT 20",
        )
        .bind(search)
        .fetch_all(&self.pool)
        .await?;
        let ids = rows.iter().map(|row| row.get("id")).collect::<Vec<ReportId>>();
        let mut title_fields = self.report_title_fields(&ids).await?;

        Ok(rows
            .into_iter()
            .map(|row| {
                let id = row.get("id");
                let kind: ReportKind = row.get("kind");
                let client_version: String = row.get("client_version");
                let fields = title_fields.remove(&id).unwrap_or_default();
                let title = fields.title(kind, &client_version);

                ReportSearchResult {
                    id,
                    title,
                    client_version,
                    platform: fields.platform,
                    architecture: fields.architecture,
                    issue_title: row.get("issue_title"),
                    state: row.get("state"),
                    created_at: row.get("created_at"),
                }
            })
            .collect())
    }

    pub(super) async fn report_title_fields(&self, ids: &[ReportId]) -> Result<HashMap<ReportId, TitleFields>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }

        let ids = ids.iter().map(|id| id.0).collect::<Vec<_>>();
        let rows = sqlx::query(
            "SELECT fields.report_id, fields.key, fields.kind,
                CASE
                    WHEN fields.key = 'failure_reason'
                    THEN left(fields.value #>> '{}', 4096)
                    WHEN fields.kind = 'stack_trace'
                        OR (fields.kind = 'multiline' AND
                            (fields.key = 'stack' OR definitions.kind = 'stack_trace'))
                    THEN left(fields.value #>> '{}', $2)
                    ELSE left(fields.value #>> '{}', 128)
                END AS text_value,
                COALESCE(definitions.kind = 'stack_trace', false) AS configured_stack
             FROM report_fields AS fields
             LEFT JOIN field_definitions AS definitions ON definitions.key = fields.key
             WHERE fields.report_id = ANY($1)
                AND (fields.key IN ('platform', 'architecture', 'process', 'signal', 'url', 'stack', 'failure_reason')
                    OR fields.kind = 'stack_trace'
                    OR definitions.kind = 'stack_trace')",
        )
        .bind(ids)
        .bind(REPORT_TITLE_STACK_CHARACTERS as i32)
        .fetch_all(&self.pool)
        .await?;

        let mut fields = HashMap::<ReportId, TitleFields>::new();
        for row in rows {
            let report_id = row.get("report_id");
            let key: String = row.get("key");
            let kind: String = row.get("kind");
            let text: Option<String> = row.get("text_value");
            let configured_stack: bool = row.get("configured_stack");
            let entry = fields.entry(report_id).or_default();

            match key.as_str() {
                "failure_reason" => entry.failure_reason = text,
                "platform" => entry.platform = text,
                "architecture" => entry.architecture = text,
                "process" => entry.process = text,
                "signal" => entry.signal = text,
                "url" => entry.url = text,
                _ if (kind == "stack_trace" || (kind == "multiline" && (key == "stack" || configured_stack)))
                    && (entry.stack_trace.is_none() || key == "stack") =>
                {
                    entry.stack_trace = text;
                }
                _ => {}
            }
        }

        Ok(fields)
    }

    pub(super) async fn generated_report_title(
        &self,
        report_id: ReportId,
        kind: ReportKind,
        client_version: &str,
    ) -> Result<String> {
        let mut fields = self.report_title_fields(&[report_id]).await?;
        Ok(fields
            .remove(&report_id)
            .unwrap_or_default()
            .title(kind, client_version))
    }

    pub(super) async fn populate_report_titles(&self, reports: &mut [ReportSummary]) -> Result<()> {
        let ids = reports.iter().map(|report| report.id).collect::<Vec<_>>();
        let mut title_fields = self.report_title_fields(&ids).await?;

        for report in reports {
            let fields = title_fields.remove(&report.id).unwrap_or_default();
            report.title = fields.title(report.kind, &report.client_version);
            report.platform = fields.platform;
            report.architecture = fields.architecture;
            report.url = fields.url;
        }

        Ok(())
    }

    /// Each report's submitted fields by key. A report without any has no entry.
    pub async fn fields_by_report(&self, ids: &[ReportId]) -> Result<HashMap<ReportId, Map<String, Value>>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }

        let ids = ids.iter().map(|id| id.0).collect::<Vec<_>>();
        let rows = sqlx::query(
            "SELECT report_id, jsonb_object_agg(key, value) AS fields
             FROM report_fields
             WHERE report_id = ANY($1)
             GROUP BY report_id",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .filter_map(|row| match row.get("fields") {
                Value::Object(fields) => Some((row.get("report_id"), fields)),
                _ => None,
            })
            .collect())
    }

    pub async fn report_details(&self, report_id: ReportId) -> Result<Option<ReportDetails>> {
        let report = self.find_report(report_id).await?;

        let Some(report) = report else {
            return Ok(None);
        };

        let (fields, attachments, events) = tokio::try_join!(
            self.report_fields(report_id),
            self.report_attachments(report_id),
            self.audit_events(report_id.0),
        )?;

        Ok(Some(ReportDetails {
            report,
            fields,
            attachments,
            events,
        }))
    }

    async fn find_report(&self, report_id: ReportId) -> Result<Option<ReportRecord>> {
        sqlx::query_as(
            "SELECT
                id,
                kind,
                client_version,
                build,
                issue_id,
                state,
                (source_client_key IS NOT NULL OR EXISTS (
                    SELECT 1 FROM source_rate_limits
                    WHERE source_rate_limits.source_report_id = reports.id
                        AND source_rate_limits.lifted_at IS NULL
                        AND (source_rate_limits.expires_at IS NULL
                            OR source_rate_limits.expires_at > now())
                )) AS has_submission_source,
                EXISTS (
                    SELECT 1
                    FROM source_rate_limits
                    WHERE (source_rate_limits.client_key = reports.source_client_key
                        OR source_rate_limits.source_report_id = reports.id)
                        AND source_rate_limits.lifted_at IS NULL
                        AND (
                            source_rate_limits.expires_at IS NULL
                            OR source_rate_limits.expires_at > now()
                        )
                ) AS submission_source_is_blocked,
                created_at,
                expires_at,
                fix_kind,
                fix_reference,
                fix_title,
                fix_url
             FROM reports
             WHERE id = $1
                AND storage_state = 'ready'",
        )
        .bind(report_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    async fn report_fields(&self, report_id: ReportId) -> Result<Vec<StoredDiagnosticField>> {
        sqlx::query_as(
            "SELECT
                report_fields.key,
                report_fields.kind,
                report_fields.value,
                report_fields.recognized_at_submission,
                field_definitions.label AS current_label,
                field_definitions.kind AS current_kind
             FROM report_fields
             LEFT JOIN field_definitions
                ON field_definitions.key = report_fields.key
                AND (field_definitions.kind = report_fields.kind
                    OR (field_definitions.kind = 'stack_trace'
                        AND report_fields.kind = 'multiline')
                    OR (field_definitions.kind IN ('url', 'commit_id')
                        AND report_fields.kind = 'text'))
             WHERE report_fields.report_id = $1
             ORDER BY field_definitions.position NULLS LAST, report_fields.key",
        )
        .bind(report_id)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    async fn report_attachments(&self, report_id: ReportId) -> Result<Vec<StoredAttachment>> {
        sqlx::query_as(
            "SELECT id, name, media_type, size, storage_key
             FROM attachments
             WHERE report_id = $1
             ORDER BY created_at, id",
        )
        .bind(report_id)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn assign_report_to_issue(&self, report_id: ReportId, issue_id: IssueId, actor: i64) -> Result<()> {
        self.assign_reports_to_issue(&[report_id], issue_id, actor).await
    }

    /// Links ready reports to an issue in one transaction: all of them, or none if one of them can't be linked.
    pub async fn assign_reports_to_issue(&self, report_ids: &[ReportId], issue_id: IssueId, actor: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await?;

        // Human issue operations share one lock. This prevents an assignment from racing with a merge or hide while
        // keeping ingestion independent.
        lock_issue_operations(&mut transaction).await?;

        let assignable: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1
                FROM issues
                WHERE id = $1
                    AND merged_into IS NULL
                    AND state <> 'rejected'
            )",
        )
        .bind(issue_id)
        .fetch_one(&mut *transaction)
        .await?;

        if !assignable {
            return Err(AppError::InvalidRequest("Issue is not available for report assignment"));
        }

        self.link_reports(&mut transaction, report_ids, issue_id, actor).await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Links ready reports to an issue within the caller's transaction, as link_report() does, locking them in a
    /// fixed order so that two requests for overlapping reports can't deadlock.
    pub(super) async fn link_reports(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        report_ids: &[ReportId],
        issue_id: IssueId,
        actor: i64,
    ) -> Result<()> {
        let report_ids = in_lock_order(report_ids);
        if report_ids.len() > 1 {
            let linked_elsewhere: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM reports
                    WHERE id = ANY($1) AND issue_id IS NOT NULL AND issue_id <> $2
                 )",
            )
            .bind(report_ids.iter().map(|id| id.0).collect::<Vec<_>>())
            .bind(issue_id)
            .fetch_one(&mut **transaction)
            .await?;
            if linked_elsewhere {
                return Err(AppError::Conflict(
                    "Unlink the selected reports that are on another issue before adding them",
                ));
            }
        }
        self.refuse_possible_regressions(transaction, &report_ids, issue_id)
            .await?;

        for report_id in report_ids {
            self.link_report(transaction, report_id, issue_id, actor).await?;
        }
        Ok(())
    }

    /// Refuses to link a possible regression to its resolved issue, which would resolve it: a report with the signature
    /// of the issue's reports that comes from a release with its fix. The issue is reopened as a regression instead.
    /// This runs before any of the reports is linked, so that their order doesn't change the outcome.
    async fn refuse_possible_regressions(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        report_ids: &[ReportId],
        issue_id: IssueId,
    ) -> Result<()> {
        let candidates: Vec<(ReportState, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
            "SELECT reports.state, report_release.published_at, fix.published_at
             FROM reports
             JOIN releases AS report_release ON report_release.version = reports.client_version
             JOIN issues ON issues.id = $2 AND issues.state = 'resolved'
             JOIN releases AS fix ON fix.version = issues.fixed_in_version
             WHERE reports.id = ANY($1)
                AND reports.issue_id IS NULL
                AND EXISTS (
                    SELECT 1
                    FROM report_stack_signatures AS candidate
                    JOIN report_stack_signatures AS linked_signature
                        ON linked_signature.fingerprint = candidate.fingerprint
                        AND linked_signature.algorithm_version = candidate.algorithm_version
                    JOIN reports AS linked
                        ON linked.id = linked_signature.report_id
                    WHERE candidate.report_id = reports.id
                        AND candidate.algorithm_version = $3
                        AND candidate.fingerprint IS NOT NULL
                        AND linked.issue_id = $2
                        AND linked.kind = reports.kind
                        AND linked.storage_state = 'ready'
                        AND linked.state IN ('confirmed', 'resolved')
                )",
        )
        .bind(report_ids.iter().map(|id| id.0).collect::<Vec<_>>())
        .bind(issue_id)
        .bind(STACK_SIGNATURE_VERSION)
        .fetch_all(&mut **transaction)
        .await?;

        let regression = candidates
            .into_iter()
            .find(|(_, released_at, fixed_at)| release_has_fix(*released_at, *fixed_at));
        match regression {
            Some((ReportState::Triage, ..)) => Err(AppError::Conflict(
                "Reopen the issue as a regression to add this report, which may be a regression of it",
            )),
            Some(_) => Err(AppError::Conflict(
                "Return the report to triage, then reopen the issue as a regression to add it",
            )),
            None => Ok(()),
        }
    }

    /// Links a ready report to an issue, within the caller's transaction, and confirms it, or resolves it if the issue
    /// is resolved. An already linked report is only left alone if it is linked to this issue.
    pub(super) async fn link_report(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        report_id: ReportId,
        issue_id: IssueId,
        actor: i64,
    ) -> Result<()> {
        let previous: (Option<IssueId>, ReportState) = sqlx::query_as(
            "SELECT issue_id, state
             FROM reports
             WHERE id = $1
                AND storage_state = 'ready'
             FOR UPDATE",
        )
        .bind(report_id)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(AppError::NotFound("Report not found"))?;

        let issue_state: IssueState = sqlx::query_scalar("SELECT state FROM issues WHERE id = $1")
            .bind(issue_id)
            .fetch_one(&mut **transaction)
            .await?;
        let target = if issue_state == IssueState::Resolved {
            ReportState::Resolved
        } else {
            ReportState::Confirmed
        };

        if previous.0 == Some(issue_id) && previous.1 == target {
            return Ok(());
        }
        if previous.0.is_some() && previous.0 != Some(issue_id) {
            return Err(AppError::Conflict(
                "Unlink the report before adding it to another issue",
            ));
        }

        sqlx::query(
            "UPDATE reports
             SET issue_id = $2, state = $3, updated_at = now()
             WHERE id = $1",
        )
        .bind(report_id)
        .bind(issue_id)
        .bind(target)
        .execute(&mut **transaction)
        .await?;

        if previous.0 != Some(issue_id) {
            insert_audit_event(
                &mut **transaction,
                Some(actor),
                AuditAction::ReportUpdateIssue,
                Some(report_id.0),
                serde_json::json!({
                    "from": previous.0,
                    "to": issue_id,
                }),
            )
            .await?;
        }

        if previous.1 != target {
            self.audit_report_state_change(transaction, report_id, actor, previous.1, target, None)
                .await?;
        }

        Ok(())
    }

    /// Moves one report to another state. A reason, if given, is recorded with the change.
    pub async fn set_report_state(
        &self,
        report_id: ReportId,
        target: ReportState,
        actor: i64,
        reason: Option<&str>,
    ) -> Result<Option<ReportState>> {
        let mut transaction = self.pool.begin().await?;
        let previous: (ReportState, Option<IssueId>) = sqlx::query_as(
            "SELECT state, issue_id
             FROM reports
             WHERE id = $1
                AND storage_state = 'ready'
             FOR UPDATE",
        )
        .bind(report_id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(AppError::NotFound("Report not found"))?;

        if previous.0 == target {
            transaction.commit().await?;
            return Ok(None);
        }
        match (previous.0, target, previous.1) {
            (_, ReportState::Rejected, _) => {}
            (ReportState::Rejected, ReportState::Confirmed, None) => {
                return Err(AppError::InvalidRequest(
                    "Link the report to an issue before confirming it",
                ));
            }
            (ReportState::Rejected, ReportState::Triage, Some(_)) => {
                return Err(AppError::InvalidRequest(
                    "Unlink the report before returning it to triage",
                ));
            }
            (ReportState::Rejected, ReportState::Confirmed | ReportState::Triage, _) => {}
            // A report that a fix resolved, with no issue, is reopened directly.
            (ReportState::Resolved, ReportState::Triage, None) => {}
            (_, ReportState::Resolved, _) => {
                return Err(AppError::InvalidRequest(
                    "Resolve the report with its issue, or with the pull request or commit that fixed it",
                ));
            }
            _ => {
                return Err(AppError::InvalidRequest("Only rejected reports can be restored"));
            }
        }

        // A confirmed report of a resolved issue is resolved, as the issue is.
        let mut target = target;
        if let Some(issue_id) = previous.1.filter(|_| target == ReportState::Confirmed) {
            let issue_state: IssueState = sqlx::query_scalar("SELECT state FROM issues WHERE id = $1")
                .bind(issue_id)
                .fetch_one(&mut *transaction)
                .await?;
            if issue_state == IssueState::Resolved {
                target = ReportState::Resolved;
            }
        }

        sqlx::query(
            "UPDATE reports
             SET state = $2, updated_at = now()
             WHERE id = $1",
        )
        .bind(report_id)
        .bind(target)
        .execute(&mut *transaction)
        .await?;

        self.audit_report_state_change(&mut transaction, report_id, actor, previous.0, target, reason)
            .await?;

        transaction.commit().await?;
        Ok(Some(previous.0))
    }

    /// Resolves ready reports that aren't linked to an issue with the fix that resolved them, in one transaction: all of
    /// them, or none if one of them is linked or rejected. A report that another fix resolved takes this one instead.
    /// Returns how many reports changed.
    pub async fn resolve_reports_with_fix(
        &self,
        report_ids: &[ReportId],
        fix: &ReportFix,
        actor: i64,
    ) -> Result<usize> {
        let report_ids = in_lock_order(report_ids);
        let mut transaction = self.pool.begin().await?;
        lock_issue_operations(&mut transaction).await?;

        let reports: Vec<FixCandidate> = sqlx::query_as(
            "SELECT id, state, issue_id, fix_kind, fix_reference
                 FROM reports
                 WHERE id = ANY($1)
                    AND storage_state = 'ready'
                 ORDER BY id
                 FOR UPDATE",
        )
        .bind(report_ids.iter().map(|id| id.0).collect::<Vec<_>>())
        .fetch_all(&mut *transaction)
        .await?;
        if reports.len() != report_ids.len() {
            return Err(AppError::NotFound("Report not found"));
        }

        let mut changes = Vec::new();
        for FixCandidate {
            id: report_id,
            state,
            issue_id,
            fix_kind,
            fix_reference,
        } in reports
        {
            if issue_id.is_some() {
                return Err(AppError::InvalidRequest(
                    "A report on an issue is resolved with its issue",
                ));
            }
            match state {
                ReportState::Rejected => {
                    return Err(AppError::InvalidRequest(
                        "Restore rejected reports before resolving them",
                    ));
                }
                ReportState::Resolved
                    if fix_kind == Some(fix.kind) && fix_reference.as_deref() == Some(&*fix.reference) => {}
                _ => changes.push((report_id, state)),
            }
        }

        for (report_id, previous) in &changes {
            sqlx::query(
                "UPDATE reports
                 SET state = 'resolved', fix_kind = $2, fix_reference = $3, fix_title = $4, fix_url = $5,
                     updated_at = now()
                 WHERE id = $1",
            )
            .bind(report_id)
            .bind(fix.kind)
            .bind(&fix.reference)
            .bind(&fix.title)
            .bind(&fix.url)
            .execute(&mut *transaction)
            .await?;
            insert_audit_event(
                &mut *transaction,
                Some(actor),
                AuditAction::ReportUpdateState,
                Some(report_id.0),
                serde_json::json!({
                    "from": previous,
                    "to": ReportState::Resolved,
                    "fix": { "kind": fix.kind, "reference": fix.reference, "url": fix.url },
                }),
            )
            .await?;
        }

        transaction.commit().await?;
        Ok(changes.len())
    }

    pub(super) async fn audit_report_state_change(
        &self,
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        report_id: ReportId,
        actor: i64,
        from: ReportState,
        to: ReportState,
        reason: Option<&str>,
    ) -> Result<()> {
        let mut details = serde_json::json!({ "from": from, "to": to });
        if let Some(reason) = reason {
            details["reason"] = reason.into();
        }
        insert_audit_event(
            &mut **transaction,
            Some(actor),
            AuditAction::ReportUpdateState,
            Some(report_id.0),
            details,
        )
        .await
    }

    /// Applies one state change to ready reports in one transaction: all of them change, or none do if one of them
    /// can't make the change. Reports already in the state the change leads to are left alone. A reason, if given, is
    /// recorded with each change. Returns how many reports changed.
    pub async fn apply_report_state_action(
        &self,
        report_ids: &[ReportId],
        action: ReportStateAction,
        actor: i64,
        reason: Option<&str>,
    ) -> Result<usize> {
        let report_ids = in_lock_order(report_ids);
        let mut transaction = self.pool.begin().await?;
        // Returning a linked report to triage unlinks it, which is an issue operation.
        lock_issue_operations(&mut transaction).await?;

        let reports: Vec<(ReportId, ReportState, Option<IssueId>, Option<IssueState>)> = sqlx::query_as(
            "SELECT reports.id, reports.state, reports.issue_id, issues.state
                 FROM reports
                 LEFT JOIN issues ON issues.id = reports.issue_id
                 WHERE reports.id = ANY($1)
                    AND reports.storage_state = 'ready'
                 ORDER BY reports.id
                 FOR UPDATE OF reports",
        )
        .bind(report_ids.iter().map(|id| id.0).collect::<Vec<_>>())
        .fetch_all(&mut *transaction)
        .await?;
        if reports.len() != report_ids.len() {
            return Err(AppError::NotFound("Report not found"));
        }

        enum Change {
            State(ReportState),
            Unlink(IssueId),
        }

        // Every report is checked before any changes, so the error names the first problem rather than whatever the
        // order happened to reach.
        let mut changes = Vec::new();
        for (report_id, state, issue_id, issue_state) in reports {
            let change = match action {
                ReportStateAction::Reject => {
                    (state != ReportState::Rejected).then_some(Change::State(ReportState::Rejected))
                }
                ReportStateAction::Confirm => match (state, issue_id) {
                    (ReportState::Confirmed | ReportState::Resolved, _) => None,
                    // A confirmed report of a resolved issue is resolved, as the issue is.
                    (ReportState::Rejected, Some(_)) => {
                        Some(Change::State(if issue_state == Some(IssueState::Resolved) {
                            ReportState::Resolved
                        } else {
                            ReportState::Confirmed
                        }))
                    }
                    _ => {
                        return Err(AppError::InvalidRequest(
                            "Add the selected reports to an issue to confirm them",
                        ));
                    }
                },
                ReportStateAction::ReturnToTriage => match (state, issue_id) {
                    (_, Some(issue_id)) => Some(Change::Unlink(issue_id)),
                    (ReportState::Triage, None) => None,
                    (ReportState::Rejected | ReportState::Resolved, None) => Some(Change::State(ReportState::Triage)),
                    _ => {
                        return Err(AppError::InvalidRequest(
                            "Only linked, rejected, or resolved reports can return to triage",
                        ));
                    }
                },
            };
            if let Some(change) = change {
                changes.push((report_id, state, change));
            }
        }

        for (report_id, previous, change) in &changes {
            match *change {
                Change::State(target) => {
                    sqlx::query(
                        "UPDATE reports
                         SET state = $2, updated_at = now()
                         WHERE id = $1",
                    )
                    .bind(report_id)
                    .bind(target)
                    .execute(&mut *transaction)
                    .await?;
                    self.audit_report_state_change(&mut transaction, *report_id, actor, *previous, target, reason)
                        .await?;
                }
                Change::Unlink(issue_id) => {
                    self.unlink_report(&mut transaction, *report_id, issue_id, *previous, actor)
                        .await?;
                }
            }
        }

        transaction.commit().await?;
        Ok(changes.len())
    }

    pub async fn report_search_values(&self, key: &str) -> Result<Vec<String>> {
        let rows = match key {
            "version" | "client_version" => {
                sqlx::query_scalar::<_, String>(
                    "SELECT DISTINCT client_version
                     FROM reports
                     WHERE storage_state = 'ready'
                     ORDER BY client_version
                     LIMIT $1",
                )
                .bind(SEARCH_VALUE_QUERY_LIMIT)
                .fetch_all(&self.pool)
                .await?
            }
            "build" => {
                sqlx::query_scalar::<_, String>(
                    "SELECT DISTINCT build
                     FROM reports
                     WHERE storage_state = 'ready'
                        AND build <> ''
                     ORDER BY build
                     LIMIT $1",
                )
                .bind(SEARCH_VALUE_QUERY_LIMIT)
                .fetch_all(&self.pool)
                .await?
            }
            _ => {
                sqlx::query_scalar::<_, String>(
                    "SELECT DISTINCT report_fields.value #>> '{}'
                     FROM report_fields
                     JOIN reports ON reports.id = report_fields.report_id
                     WHERE lower(report_fields.key) = lower($1)
                        AND report_fields.kind IN ('text', 'number', 'boolean')
                        AND reports.storage_state = 'ready'
                        AND length(report_fields.value #>> '{}') <= 128
                     ORDER BY report_fields.value #>> '{}'
                     LIMIT $2",
                )
                .bind(key)
                .bind(SEARCH_VALUE_QUERY_LIMIT)
                .fetch_all(&self.pool)
                .await?
            }
        };

        Ok(rows)
    }

    pub async fn block_report_source(
        &self,
        report_id: ReportId,
        actor: i64,
        remove_triage_reports: bool,
    ) -> Result<BlockReportSourceOutcome> {
        let mut transaction = self.pool.begin().await?;
        let source: Option<String> = sqlx::query_scalar(
            "SELECT source_client_key
             FROM reports
             WHERE id = $1
                AND storage_state = 'ready'
                AND source_client_key IS NOT NULL
             FOR UPDATE",
        )
        .bind(report_id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(AppError::NotFound("Report not found"))?;
        let client_key = source.ok_or(AppError::InvalidRequest(
            "This report has no submission source identifier",
        ))?;

        sqlx::query(
            "INSERT INTO source_rate_limits (
                client_key,
                source_report_id,
                imposed_by,
                expires_at
             )
             VALUES ($1, $2, $3, NULL)
             ON CONFLICT (client_key) DO UPDATE SET
                source_report_id = excluded.source_report_id,
                imposed_by = excluded.imposed_by,
                imposed_at = now(),
                expires_at = NULL,
                lifted_by = NULL,
                lifted_at = NULL",
        )
        .bind(&client_key)
        .bind(report_id)
        .bind(actor)
        .execute(&mut *transaction)
        .await?;

        let rejected_report_ids = if remove_triage_reports {
            sqlx::query_scalar::<_, ReportId>(
                "UPDATE reports
                 SET state = 'rejected', updated_at = now()
                 WHERE source_client_key = $1
                    AND state = 'triage'
                    AND storage_state = 'ready'
                 RETURNING id",
            )
            .bind(&client_key)
            .fetch_all(&mut *transaction)
            .await?
        } else {
            Vec::new()
        };

        if !rejected_report_ids.is_empty() {
            let rejected_ids = rejected_report_ids
                .iter()
                .map(|report_id| report_id.0)
                .collect::<Vec<_>>();
            sqlx::query(
                "INSERT INTO audit_events (actor, action, entity_id, details)
                 SELECT
                    $1,
                    $3::text,
                    rejected.id,
                    jsonb_build_object(
                        'from', $4::text,
                        'to', $5::text,
                        'reason', 'source_blocked'
                    )
                 FROM unnest($2::uuid[]) AS rejected(id)",
            )
            .bind(actor)
            .bind(rejected_ids)
            .bind(AuditAction::ReportUpdateState)
            .bind(ReportState::Triage)
            .bind(ReportState::Rejected)
            .execute(&mut *transaction)
            .await?;
        }

        insert_audit_event(
            &mut *transaction,
            Some(actor),
            AuditAction::SubmissionSourceUpdateState,
            Some(report_id.0),
            serde_json::json!({
                "from": "allowed",
                "to": "blocked",
                "triage_reports_rejected": rejected_report_ids.len(),
            }),
        )
        .await?;

        transaction.commit().await?;
        Ok(BlockReportSourceOutcome {
            rejected_triage_reports: rejected_report_ids.len() as u64,
        })
    }

    pub async fn unblock_report_source(&self, report_id: ReportId, actor: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE source_rate_limits
             SET lifted_by = $2, lifted_at = now()
             WHERE client_key = COALESCE(
                (SELECT source_client_key FROM reports WHERE id = $1),
                (SELECT client_key FROM source_rate_limits
                 WHERE source_report_id = $1 AND lifted_at IS NULL)
             )
                AND lifted_at IS NULL
                AND (expires_at IS NULL OR expires_at > now())",
        )
        .bind(report_id)
        .bind(actor)
        .execute(&mut *transaction)
        .await?;

        if result.rows_affected() != 1 {
            return Err(AppError::InvalidRequest("Submission source is not blocked"));
        }

        insert_audit_event(
            &mut *transaction,
            Some(actor),
            AuditAction::SubmissionSourceUpdateState,
            Some(report_id.0),
            serde_json::json!({ "from": "blocked", "to": "allowed" }),
        )
        .await?;

        transaction.commit().await?;
        Ok(())
    }

    pub(super) async fn audit_events(&self, entity_id: uuid::Uuid) -> Result<Vec<AuditEvent>> {
        sqlx::query_as(
            "SELECT
                audit_events.id,
                audit_events.action,
                maintainers.login AS actor_login,
                audit_events.entity_id,
                audit_events.details,
                audit_events.created_at
             FROM audit_events
             LEFT JOIN maintainers ON maintainers.github_id = audit_events.actor
             WHERE audit_events.entity_id = $1
             ORDER BY audit_events.id DESC
             LIMIT 100",
        )
        .bind(entity_id)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }
}

fn push_text_search(sql: &mut QueryBuilder<Postgres>, term: &str) {
    sql.push(" AND (position(lower(")
        .push_bind(term.to_owned())
        .push(") in lower(reports.id::text)) > 0 OR position(lower(")
        .push_bind(term.to_owned())
        .push(") in lower(reports.kind)) > 0 OR position(lower(")
        .push_bind(term.to_owned())
        .push(") in lower(reports.client_version)) > 0 OR position(lower(")
        .push_bind(term.to_owned())
        .push(
            ") in lower(reports.build)) > 0 OR EXISTS (
            SELECT 1 FROM report_fields
            WHERE report_fields.report_id = reports.id
                AND position(lower(",
        )
        .push_bind(term.to_owned())
        .push(") in lower(report_fields.value #>> '{}')) > 0))");
}

fn push_qualified_search(sql: &mut QueryBuilder<Postgres>, key: &str, values: &[&str]) {
    sql.push(" AND (");
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            sql.push(" OR ");
        }
        push_qualified_search_predicate(sql, key, value);
    }
    sql.push(")");
}

fn push_qualified_search_predicate(sql: &mut QueryBuilder<Postgres>, key: &str, value: &str) {
    match key {
        "state" => {
            let state = ReportState::parse(&value.to_ascii_lowercase())
                .expect("report state qualifiers are validated while parsing");
            sql.push("reports.state = ").push_bind(state);
        }
        "kind" => push_report_column_filter_predicate(sql, "reports.kind", value),
        "version" | "client_version" => {
            push_report_column_filter_predicate(sql, "reports.client_version", value);
        }
        "build" => push_report_column_filter_predicate(sql, "reports.build", value),
        "id" | "report" => {
            push_report_column_filter_predicate(sql, "reports.id::text", value);
        }
        _ => {
            sql.push(
                "EXISTS (
                    SELECT 1 FROM report_fields
                    WHERE report_fields.report_id = reports.id
                        AND lower(report_fields.key) = lower(",
            )
            .push_bind(key.to_owned())
            .push(") AND position(lower(")
            .push_bind(value.to_owned())
            .push(") in lower(report_fields.value #>> '{}')) > 0)");
        }
    }
}

fn push_report_column_filter_predicate(sql: &mut QueryBuilder<Postgres>, column: &str, value: &str) {
    sql.push("lower(")
        .push(column)
        .push(") = lower(")
        .push_bind(value.to_owned())
        .push(")");
}

/// The distinct reports, sorted, so that transactions locking several reports always take the row locks in the same
/// order.
pub(super) fn in_lock_order(report_ids: &[ReportId]) -> Vec<ReportId> {
    let mut report_ids = report_ids.to_vec();
    report_ids.sort_by_key(|report_id| report_id.0);
    report_ids.dedup();
    report_ids
}
