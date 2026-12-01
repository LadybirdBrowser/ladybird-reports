use chrono::{DateTime, Utc};
use sqlx::{Postgres, QueryBuilder, Row};

use crate::{
    domain::{
        AuditAction, GithubSyncSource, IssueId, IssueReportAction, IssueSearch, IssueState, ReportId, ReportState,
        STACK_SIGNATURE_VERSION, release_has_fix,
    },
    error::{AppError, Result},
    infrastructure::{
        database::AdminDatabase,
        github::{GithubIssue, GithubIssueState},
    },
};

use super::{
    GithubIssueAssignment, GithubIssueLink, IssueDetails, IssueRecord, IssueStateCounts, IssueSummary, ReportSummary,
    insert_audit_event, lock_issue_operations, reports::in_lock_order,
};

impl AdminDatabase {
    /// The issues per state, without those that were merged into another, as in the list.
    pub async fn issue_state_counts(&self) -> Result<IssueStateCounts> {
        let totals = sqlx::query_as::<_, (IssueState, i64)>(
            "SELECT state, count(*) FROM issues WHERE merged_into IS NULL GROUP BY state",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut counts = IssueStateCounts::default();
        for (state, count) in totals {
            match state {
                IssueState::Unresolved => counts.unresolved = count,
                IssueState::NeedsAttention => counts.needs_attention = count,
                IssueState::Resolved => counts.resolved = count,
                IssueState::Rejected => counts.rejected = count,
            }
        }
        Ok(counts)
    }

    pub async fn list_issues(&self, search: &IssueSearch) -> Result<Vec<IssueSummary>> {
        let mut sql = QueryBuilder::<Postgres>::new(
            "SELECT
                issues.id,
                issues.title,
                issues.state,
                issues.github_number,
                issues.created_at,
                count(reports.id) AS report_count
             FROM issues
             LEFT JOIN reports
                ON reports.issue_id = issues.id
                AND reports.storage_state = 'ready'
             WHERE issues.merged_into IS NULL",
        );

        if !search.states.is_empty() {
            sql.push(" AND issues.state = ANY(").push_bind(&search.states).push(")");
        }
        if !search.github_numbers.is_empty() {
            sql.push(" AND (issues.github_number = ANY(")
                .push_bind(&search.github_numbers)
                .push(
                    ") OR EXISTS (
                    SELECT 1 FROM issue_github_aliases AS aliases
                    WHERE aliases.issue_id = issues.id
                        AND aliases.github_number = ANY(",
                )
                .push_bind(&search.github_numbers)
                .push(")))");
        }
        if !search.ids.is_empty() {
            sql.push(" AND (");
            for (index, id) in search.ids.iter().enumerate() {
                if index > 0 {
                    sql.push(" OR ");
                }
                sql.push("position(")
                    .push_bind(id)
                    .push(" in lower(issues.id::text)) > 0");
            }
            sql.push(")");
        }
        for term in &search.terms {
            let number = term.trim_start_matches('#');
            sql.push(" AND (position(lower(")
                .push_bind(term)
                .push(") in lower(issues.title)) > 0 OR position(")
                .push_bind(number)
                .push(" in issues.github_number::text) > 0 OR position(lower(")
                .push_bind(term)
                .push(") in lower(issues.id::text)) > 0)");
        }

        sql.push(" GROUP BY issues.id ORDER BY issues.updated_at DESC LIMIT 200");
        sql.build_query_as::<IssueSummary>()
            .fetch_all(&self.pool)
            .await
            .map_err(Into::into)
    }

    pub async fn search_issues(&self, search: &str) -> Result<Vec<IssueSummary>> {
        sqlx::query_as(
            "SELECT
                issues.id,
                issues.title,
                issues.state,
                issues.github_number,
                issues.created_at,
                count(reports.id) AS report_count
             FROM issues
             LEFT JOIN reports
                ON reports.issue_id = issues.id
                AND reports.storage_state = 'ready'
             WHERE issues.merged_into IS NULL
                AND issues.state IN ('unresolved', 'needs_attention', 'resolved')
                AND (
                    $1 = ''
                    OR position(lower($1) in lower(issues.title)) > 0
                    OR position(lower($1) in issues.id::text) > 0
                    OR issues.github_number::text = trim(leading '#' from $1)
                )
             GROUP BY issues.id
             ORDER BY
                issues.state = 'resolved',
                CASE
                    WHEN $1 <> '' AND lower(issues.title) LIKE lower($1) || '%' THEN 0
                    ELSE 1
                END,
                issues.updated_at DESC
             LIMIT 20",
        )
        .bind(search)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn issues_linked_to_github_numbers(
        &self,
        repository: &str,
        github_numbers: &[i64],
    ) -> Result<Vec<GithubIssueLink>> {
        if github_numbers.is_empty() {
            return Ok(Vec::new());
        }

        let rows = sqlx::query(
            "WITH RECURSIVE linked AS (
                SELECT id, merged_into, github_number, 0 AS depth
                FROM issues
                WHERE lower(github_repository) = lower($1)
                    AND github_number = ANY($2)
                    AND state <> 'rejected'
                UNION ALL
                SELECT aliases.issue_id, issues.merged_into,
                       aliases.github_number, 0 AS depth
                FROM issue_github_aliases AS aliases
                JOIN issues ON issues.id = aliases.issue_id
                WHERE lower(aliases.github_repository) = lower($1)
                    AND aliases.github_number = ANY($2)
                    AND issues.state <> 'rejected'
                UNION ALL
                SELECT issues.id, issues.merged_into, linked.github_number,
                       linked.depth + 1
                FROM linked
                JOIN issues ON issues.id = linked.merged_into
                WHERE linked.depth < 16
                    AND issues.state <> 'rejected'
             )
             SELECT linked.id, linked.github_number, issues.title,
                    issues.github_state
             FROM linked
             JOIN issues ON issues.id = linked.id
             WHERE linked.merged_into IS NULL
                AND issues.state <> 'rejected'",
        )
        .bind(repository)
        .bind(github_numbers)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| GithubIssueLink {
                issue_id: row.get("id"),
                github_number: row.get("github_number"),
                title: row.get("title"),
                github_state: row.get("github_state"),
            })
            .collect())
    }

    pub async fn assign_report_to_github_issue(
        &self,
        issue: &GithubIssue,
        report_id: ReportId,
        repository: &str,
        actor: i64,
    ) -> Result<GithubIssueAssignment> {
        self.assign_reports_to_github_issue(issue, &[report_id], repository, actor)
            .await
    }

    /// Links ready reports to the issue that tracks an open GitHub issue, creating that issue first if nothing tracks
    /// it yet: all of them, or none if one of them can't be linked.
    pub async fn assign_reports_to_github_issue(
        &self,
        issue: &GithubIssue,
        report_ids: &[ReportId],
        repository: &str,
        actor: i64,
    ) -> Result<GithubIssueAssignment> {
        let report_ids = in_lock_order(report_ids);
        let Some(&first_report_id) = report_ids.first() else {
            return Err(AppError::InvalidRequest("Select a report"));
        };
        let description = issue.body.as_deref().unwrap_or_default();
        validate_issue_text(&issue.title, description)?;
        if issue.state != GithubIssueState::Open || !issue.belongs_to_repository(repository) {
            return Err(AppError::Conflict("GitHub issue is not open in this repository"));
        }

        self.sync_github_issue(repository, issue, Some(actor), GithubSyncSource::Assignment)
            .await?;

        let mut transaction = self.pool.begin().await?;
        lock_issue_operations(&mut transaction).await?;

        let existing_issue_id: Option<IssueId> = sqlx::query_scalar(
            "WITH RECURSIVE chain AS (
                SELECT id, merged_into, 0 AS depth
                FROM issues
                WHERE state <> 'rejected'
                    AND ((lower(github_repository) = lower($1)
                        AND github_number = $2)
                        OR github_issue_id = $3)
                UNION ALL
                SELECT aliases.issue_id, issues.merged_into, 0 AS depth
                FROM issue_github_aliases AS aliases
                JOIN issues ON issues.id = aliases.issue_id
                WHERE issues.state <> 'rejected'
                    AND ((lower(aliases.github_repository) = lower($1)
                        AND aliases.github_number = $2)
                        OR aliases.github_issue_id = $3)
                UNION ALL
                SELECT issues.id, issues.merged_into, chain.depth + 1
                FROM chain
                JOIN issues ON issues.id = chain.merged_into
                WHERE chain.depth < 16
                    AND issues.state <> 'rejected'
             )
             SELECT id FROM chain WHERE merged_into IS NULL
             ORDER BY depth DESC LIMIT 1",
        )
        .bind(repository)
        .bind(issue.number)
        .bind(issue.id)
        .fetch_optional(&mut *transaction)
        .await?;

        let (issue_id, created) = if let Some(issue_id) = existing_issue_id {
            let active: bool = sqlx::query_scalar(
                "SELECT resolved_at IS NULL AND github_state IN ('open', 'unknown')
                 FROM issues WHERE id = $1 AND state <> 'rejected'",
            )
            .bind(issue_id)
            .fetch_one(&mut *transaction)
            .await?;
            if !active {
                return Err(AppError::Conflict("Tracked issue is not open"));
            }
            (issue_id, false)
        } else {
            let issue_id = IssueId::new();
            sqlx::query(
                "INSERT INTO issues (
                    id,
                    title,
                    description,
                    github_number,
                    github_url,
                    github_repository,
                    github_issue_id,
                    github_state,
                    github_updated_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'open', $8)",
            )
            .bind(issue_id)
            .bind(issue.title.trim())
            .bind(description)
            .bind(issue.number)
            .bind(&issue.html_url)
            .bind(repository)
            .bind(issue.id)
            .bind(issue.updated_at)
            .execute(&mut *transaction)
            .await?;

            insert_audit_event(
                &mut *transaction,
                Some(actor),
                AuditAction::IssueCreate,
                Some(issue_id.0),
                if report_ids.len() == 1 {
                    serde_json::json!({
                        "github_number": issue.number,
                        "github_url": issue.html_url,
                        "report_id": first_report_id,
                    })
                } else {
                    serde_json::json!({
                        "github_number": issue.number,
                        "github_url": issue.html_url,
                        "report_ids": report_ids,
                    })
                },
            )
            .await?;

            (issue_id, true)
        };

        self.link_reports(&mut transaction, &report_ids, issue_id, actor)
            .await?;
        transaction.commit().await?;

        Ok(GithubIssueAssignment { issue_id, created })
    }

    pub async fn issue_details(&self, issue_id: IssueId) -> Result<Option<IssueDetails>> {
        let issue = self.find_issue(issue_id).await?;

        let Some(issue) = issue else {
            return Ok(None);
        };

        let load_reports = async {
            let mut reports: Vec<ReportSummary> = sqlx::query_as(
                "SELECT id, kind, client_version, state, created_at,
                    (SELECT count(*) FROM audit_events WHERE entity_id = reports.id AND action = $2) AS resubmissions
                 FROM reports
                 WHERE issue_id = $1
                    AND storage_state = 'ready'
                 ORDER BY created_at DESC",
            )
            .bind(issue_id)
            .bind(AuditAction::ReportResubmitted)
            .fetch_all(&self.pool)
            .await?;
            self.populate_report_titles(&mut reports).await?;
            Ok::<_, AppError>(reports)
        };
        let (reports, events) = tokio::try_join!(load_reports, self.audit_events(issue_id.0))?;

        Ok(Some(IssueDetails { issue, reports, events }))
    }

    /// Records the first listed release with the issue's fix, or forgets it. With a release, the crash reports in triage
    /// that have the issue's stack signature and come from a release published before it are linked to the issue.
    /// Returns how many were.
    pub async fn set_issue_fixed_in_version(
        &self,
        issue_id: IssueId,
        fixed_in: Option<&str>,
        actor: i64,
    ) -> Result<usize> {
        let mut transaction = self.pool.begin().await?;
        lock_issue_operations(&mut transaction).await?;

        let fixed_at = match fixed_in {
            Some(version) => {
                let published_at: Option<DateTime<Utc>> =
                    sqlx::query_scalar("SELECT published_at FROM releases WHERE version = $1 FOR KEY SHARE")
                        .bind(version)
                        .fetch_optional(&mut *transaction)
                        .await?;
                Some(published_at.ok_or(AppError::InvalidRequest("Choose a listed release"))?)
            }
            None => None,
        };

        let previous: Option<Option<String>> = sqlx::query_scalar(
            "SELECT fixed_in_version FROM issues
             WHERE id = $1 AND merged_into IS NULL AND state <> 'rejected'
             FOR UPDATE",
        )
        .bind(issue_id)
        .fetch_optional(&mut *transaction)
        .await?;
        let previous = previous.ok_or(AppError::NotFound("Issue not found"))?;

        if previous.as_deref() != fixed_in {
            sqlx::query("UPDATE issues SET fixed_in_version = $2, updated_at = now() WHERE id = $1")
                .bind(issue_id)
                .bind(fixed_in)
                .execute(&mut *transaction)
                .await?;
            insert_audit_event(
                &mut *transaction,
                Some(actor),
                AuditAction::IssueUpdateFixedIn,
                Some(issue_id.0),
                serde_json::json!({ "from": previous, "to": fixed_in }),
            )
            .await?;
        }

        let linked = match fixed_at {
            Some(fixed_at) => {
                self.link_reports_from_before_fix(&mut transaction, issue_id, fixed_at, None, actor)
                    .await?
            }
            None => 0,
        };
        transaction.commit().await?;
        Ok(linked)
    }

    /// Links the crash reports in triage that have the issue's stack signature and come from a release published before
    /// `fixed_at`, when the issue's fix was, or only those from `version`. Returns how many were.
    ///
    /// Like the stack indexer, this doesn't link a report to the issue when another would take it too: an open issue,
    /// or a resolved one that names the release with its fix. It leaves alone a report that isn't to be linked
    /// automatically, such as one a maintainer unlinked.
    pub(super) async fn link_reports_from_before_fix(
        &self,
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        issue_id: IssueId,
        fixed_at: DateTime<Utc>,
        version: Option<&str>,
        actor: i64,
    ) -> Result<usize> {
        let candidates: Vec<(ReportId, Option<DateTime<Utc>>)> = sqlx::query_as(
            "SELECT reports.id, releases.published_at
             FROM reports
             LEFT JOIN releases ON releases.version = reports.client_version
             WHERE reports.issue_id IS NULL
                AND reports.state = 'triage'
                AND reports.storage_state = 'ready'
                AND reports.auto_match_eligible
                AND ($3::text IS NULL OR reports.client_version = $3)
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
                        AND linked.state IN ('confirmed', 'resolved')
                )
                AND NOT EXISTS (
                    SELECT 1
                    FROM report_stack_signatures AS candidate
                    JOIN report_stack_signatures AS other_signature
                        ON other_signature.fingerprint = candidate.fingerprint
                        AND other_signature.algorithm_version = candidate.algorithm_version
                    JOIN reports AS other
                        ON other.id = other_signature.report_id
                    JOIN issues AS other_issue
                        ON other_issue.id = other.issue_id
                    WHERE candidate.report_id = reports.id
                        AND candidate.algorithm_version = $2
                        AND other.issue_id <> $1
                        AND other.kind = reports.kind
                        AND other.storage_state = 'ready'
                        AND other_issue.merged_into IS NULL
                        AND (
                            (other.state = 'confirmed'
                                AND other_issue.state <> 'rejected'
                                AND other_issue.resolved_at IS NULL
                                AND other_issue.github_state = 'open')
                            OR (other.state IN ('confirmed', 'resolved')
                                AND other_issue.state = 'resolved'
                                AND other_issue.fixed_in_version IS NOT NULL)
                        )
                )",
        )
        .bind(issue_id)
        .bind(STACK_SIGNATURE_VERSION)
        .bind(version)
        .fetch_all(&mut **transaction)
        .await?;
        let older: Vec<ReportId> = candidates
            .into_iter()
            .filter(|(_, released_at)| released_at.is_some_and(|released_at| !release_has_fix(released_at, fixed_at)))
            .map(|(report_id, _)| report_id)
            .collect();

        self.link_reports(transaction, &older, issue_id, actor).await?;
        Ok(older.len())
    }

    pub async fn find_issue(&self, issue_id: IssueId) -> Result<Option<IssueRecord>> {
        sqlx::query_as(
            "SELECT
                id,
                title,
                description,
                state,
                resolved_at,
                merged_into,
                fixed_in_version,
                github_number,
                github_repository,
                github_issue_id,
                github_state,
                github_url,
                github_reports_field_id,
                github_reports_link_url
             FROM issues
             WHERE id = $1",
        )
        .bind(issue_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn unlink_report_from_issue(&self, issue_id: IssueId, report_id: ReportId, actor: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        lock_issue_operations(&mut transaction).await?;

        let issue_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM issues WHERE id = $1
             )",
        )
        .bind(issue_id)
        .fetch_one(&mut *transaction)
        .await?;
        if !issue_exists {
            return Err(AppError::NotFound("Issue not found"));
        }

        let previous_state: ReportState = sqlx::query_scalar(
            "SELECT state FROM reports
             WHERE id = $1 AND issue_id = $2 AND storage_state = 'ready'
             FOR UPDATE",
        )
        .bind(report_id)
        .bind(issue_id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(AppError::NotFound("Assigned report not found"))?;

        self.unlink_report(&mut transaction, report_id, issue_id, previous_state, actor)
            .await?;

        transaction.commit().await?;
        Ok(())
    }

    /// Unlinks a locked report from its issue within the caller's transaction, which returns it to triage, where it isn't
    /// linked automatically again.
    pub(super) async fn unlink_report(
        &self,
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        report_id: ReportId,
        issue_id: IssueId,
        previous_state: ReportState,
        actor: i64,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE reports
             SET issue_id = NULL, state = 'triage', auto_match_eligible = false, updated_at = now()
             WHERE id = $1 AND issue_id = $2
                AND storage_state = 'ready'",
        )
        .bind(report_id)
        .bind(issue_id)
        .execute(&mut **transaction)
        .await?;

        insert_audit_event(
            &mut **transaction,
            Some(actor),
            AuditAction::ReportUpdateIssue,
            Some(report_id.0),
            serde_json::json!({ "from": issue_id, "to": null }),
        )
        .await?;

        if previous_state != ReportState::Triage {
            self.audit_report_state_change(transaction, report_id, actor, previous_state, ReportState::Triage, None)
                .await?;
        }
        Ok(())
    }

    pub async fn reject_issue(&self, issue_id: IssueId, actor: i64, report_action: IssueReportAction) -> Result<u64> {
        let reject_reports = report_action == IssueReportAction::Reject;
        let mut transaction = self.pool.begin().await?;
        lock_issue_operations(&mut transaction).await?;

        let previous_state: IssueState =
            sqlx::query_scalar("SELECT state FROM issues WHERE id = $1 AND state <> 'rejected' FOR UPDATE")
                .bind(issue_id)
                .fetch_optional(&mut *transaction)
                .await?
                .ok_or(AppError::NotFound("Issue not found"))?;

        let result = sqlx::query(
            "UPDATE issues
             SET state = 'rejected', updated_at = now()
             WHERE id = $1 AND state <> 'rejected'",
        )
        .bind(issue_id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            return Err(AppError::NotFound("Issue not found"));
        }

        // Merged source records point at this issue, so reject them as well.
        let merged_sources_rejected = sqlx::query(
            "WITH RECURSIVE sources AS (
                SELECT id FROM issues WHERE merged_into = $1
                UNION ALL
                SELECT issues.id FROM issues
                JOIN sources ON issues.merged_into = sources.id
             )
             UPDATE issues
             SET state = 'rejected', updated_at = now()
             WHERE id IN (SELECT id FROM sources) AND state <> 'rejected'",
        )
        .bind(issue_id)
        .execute(&mut *transaction)
        .await?
        .rows_affected();

        let reports_target = if reject_reports {
            ReportState::Rejected
        } else {
            ReportState::Triage
        };
        let reports_updated: i64 = sqlx::query_scalar(
            "WITH previous AS MATERIALIZED (
                SELECT id, state FROM reports WHERE issue_id = $1 FOR UPDATE
             ),
             updated AS (
                UPDATE reports
                SET issue_id = CASE WHEN $3 THEN reports.issue_id ELSE NULL END,
                    state = $4,
                    updated_at = now()
                FROM previous
                WHERE reports.id = previous.id
                RETURNING reports.id, previous.state AS previous_state
             ),
             issue_events AS (
                INSERT INTO audit_events (actor, action, entity_id, details)
                SELECT $2, $5::text, id,
                       jsonb_build_object('from', $1::uuid, 'to', NULL)
                FROM updated WHERE NOT $3
                RETURNING 1
             ),
             state_events AS (
                INSERT INTO audit_events (actor, action, entity_id, details)
                SELECT $2, $6::text, id,
                       jsonb_build_object('from', previous_state, 'to', $4::text)
                FROM updated
                WHERE previous_state <> $4
                RETURNING 1
             )
             SELECT count(*) FROM updated",
        )
        .bind(issue_id)
        .bind(actor)
        .bind(reject_reports)
        .bind(reports_target)
        .bind(AuditAction::ReportUpdateIssue)
        .bind(AuditAction::ReportUpdateState)
        .fetch_one(&mut *transaction)
        .await?;

        insert_audit_event(
            &mut *transaction,
            Some(actor),
            AuditAction::IssueUpdateState,
            Some(issue_id.0),
            serde_json::json!({
                "from": previous_state,
                "to": IssueState::Rejected,
                "report_action": report_action,
                "reports_updated": reports_updated,
                "merged_sources_rejected": merged_sources_rejected,
            }),
        )
        .await?;

        transaction.commit().await?;
        Ok(reports_updated as u64)
    }
}

pub(crate) fn validate_issue_text(title: &str, description: &str) -> Result<()> {
    if title.trim().is_empty() || title.chars().count() > 256 {
        return Err(AppError::InvalidRequest("Issue title must be 1 to 256 characters"));
    }

    if description.chars().count() > 256 * 1024 {
        return Err(AppError::InvalidRequest("Issue description is too large"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_issue_text;

    #[test]
    fn github_issue_text_limits_count_characters() {
        assert!(validate_issue_text(&"界".repeat(256), "").is_ok());
        assert!(validate_issue_text(&"界".repeat(257), "").is_err());
    }
}
