use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;

use crate::{
    domain::{AuditAction, ReportId, ReportKind, SubmissionId},
    error::Result,
};

use super::AdminDatabase;

/// Held while a report is checked, so that admin replicas check reports one at a time, oldest first. A report is then
/// always compared with the earlier reports of its source, after they were checked themselves.
const REPEAT_CHECK_LOCK: i64 = 891126;

/// What became of a report whose files were stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepeatCheck {
    /// It differs from what its source sent before, and is shown.
    Ready(ReportId),
    /// Its source sent the same report before, which now counts it.
    Repeated { report_id: ReportId, original: ReportId },
}

#[derive(sqlx::FromRow)]
struct Submission {
    id: ReportId,
    submission_id: SubmissionId,
    manifest_digest: String,
    kind: ReportKind,
    client_version: String,
    build: String,
    source_client_key: Option<String>,
    created_at: DateTime<Utc>,
}

/// What a client sent with a report, beyond its kind, version and build, in a fixed order.
#[derive(PartialEq)]
struct SubmittedContents {
    fields: Vec<(String, String, Value)>,
    attachments: Vec<(String, String, String, i64, String)>,
}

impl AdminDatabase {
    /// Checks the oldest report whose files were stored, if there is one. A report that repeats one its source sent
    /// before is recorded on that report and deleted. Any other becomes ready, which is when it is shown, indexed and
    /// announced.
    pub async fn check_next_stored_report(&self) -> Result<Option<RepeatCheck>> {
        let mut transaction = self.pool.begin().await?;
        lock_repeat_checks(&mut transaction).await?;

        let Some(report) = sqlx::query_as::<_, Submission>(
            "SELECT id, submission_id, manifest_digest, kind, client_version, build, source_client_key, created_at
             FROM reports WHERE storage_state = 'stored' ORDER BY created_at, id LIMIT 1",
        )
        .fetch_optional(&mut *transaction)
        .await?
        else {
            return Ok(None);
        };

        let outcome = match earlier_report_with_same_contents(&mut transaction, &report).await? {
            Some(original) => fold_repeat(&mut transaction, &report, original).await?,
            None => {
                sqlx::query("UPDATE reports SET storage_state = 'ready', updated_at = now() WHERE id = $1")
                    .bind(report.id)
                    .execute(&mut *transaction)
                    .await?;

                RepeatCheck::Ready(report.id)
            }
        };

        transaction.commit().await?;
        Ok(Some(outcome))
    }

    /// Folds the reports in triage that repeat an earlier report from the same source, which arrived before reports
    /// were checked on arrival. Only reports no maintainer has linked or moved on are folded, and only while their
    /// source identifier is kept. A later run finds nothing left to fold.
    pub async fn fold_earlier_repeats(&self) -> Result<Vec<RepeatCheck>> {
        let mut transaction = self.pool.begin().await?;
        lock_repeat_checks(&mut transaction).await?;

        let reports = sqlx::query_as::<_, Submission>(
            "SELECT id, submission_id, manifest_digest, kind, client_version, build, source_client_key, created_at
             FROM reports
             WHERE storage_state = 'ready' AND state = 'triage' AND issue_id IS NULL AND source_client_key IS NOT NULL
             ORDER BY created_at, id",
        )
        .fetch_all(&mut *transaction)
        .await?;

        let mut folded = Vec::new();
        for report in reports {
            if let Some(original) = earlier_report_with_same_contents(&mut transaction, &report).await? {
                folded.push(fold_repeat(&mut transaction, &report, original).await?);
            }
        }

        transaction.commit().await?;
        Ok(folded)
    }

    /// The report that a repeat was folded into, found by the ID its submission was given.
    pub async fn report_with_repeat(&self, repeat_id: ReportId) -> Result<Option<ReportId>> {
        sqlx::query_scalar(
            "SELECT reports.id
             FROM report_repeats
             JOIN reports ON reports.id = report_repeats.report_id
             WHERE report_repeats.id = $1 AND reports.storage_state = 'ready'",
        )
        .bind(repeat_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// When the source of a report sent it again as `repeat_id`, if it did.
    pub async fn repeat_received_at(&self, report_id: ReportId, repeat_id: ReportId) -> Result<Option<DateTime<Utc>>> {
        sqlx::query_scalar("SELECT received_at FROM report_repeats WHERE id = $1 AND report_id = $2")
            .bind(repeat_id)
            .bind(report_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(Into::into)
    }
}

async fn lock_repeat_checks(connection: &mut PgConnection) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(REPEAT_CHECK_LOCK)
        .execute(connection)
        .await?;

    Ok(())
}

/// Deletes a repeat and records it on the report it repeats, at the time it was received. Its fields and attachments
/// go with it, and its files once this is committed. Its challenge goes as well, rather than being freed for another
/// submission, and its own submission event, which the new event takes the place of. Repeats already recorded on it
/// move to the report it repeats, with their events: `fold_earlier_repeats` can fold a report that was shown, and
/// repeated, before an earlier copy of it was stored.
async fn fold_repeat(connection: &mut PgConnection, report: &Submission, original: ReportId) -> Result<RepeatCheck> {
    // Moved before the report is deleted, which would delete them with it.
    sqlx::query(
        "WITH events AS (UPDATE audit_events SET entity_id = $2 WHERE entity_id = $1 AND action = $3)
         UPDATE report_repeats SET report_id = $2 WHERE report_id = $1",
    )
    .bind(report.id)
    .bind(original)
    .bind(AuditAction::ReportResubmitted)
    .execute(&mut *connection)
    .await?;
    sqlx::query(
        "WITH
            challenge AS (DELETE FROM challenges WHERE report_id = $1),
            submitted AS (DELETE FROM audit_events WHERE entity_id = $1 AND action = 'report.submitted')
         DELETE FROM reports WHERE id = $1",
    )
    .bind(report.id)
    .execute(&mut *connection)
    .await?;
    // The repeat keeps what a retry of the submission is matched by, so that it receives the same receipt.
    sqlx::query(
        "INSERT INTO report_repeats (id, report_id, submission_id, manifest_digest, received_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(report.id)
    .bind(original)
    .bind(report.submission_id)
    .bind(&report.manifest_digest)
    .bind(report.created_at)
    .execute(&mut *connection)
    .await?;
    sqlx::query(
        "INSERT INTO audit_events (action, entity_id, details, created_at)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(AuditAction::ReportResubmitted)
    .bind(original)
    .bind(serde_json::json!({
        "report_id": report.id,
        "submission_id": report.submission_id,
        "manifest_digest": report.manifest_digest,
    }))
    .bind(report.created_at)
    .execute(&mut *connection)
    .await?;

    Ok(RepeatCheck::Repeated {
        report_id: report.id,
        original,
    })
}

/// The most recent shown report that the same source sent before, with the same contents. Most sources have no
/// earlier report that is still linked to them, and an earlier one usually differs in its kind, version or build, so
/// their fields and attachments are rarely compared. A report whose source identifier was cleared matches nothing.
async fn earlier_report_with_same_contents(
    connection: &mut PgConnection,
    report: &Submission,
) -> Result<Option<ReportId>> {
    let candidates: Vec<ReportId> = sqlx::query_scalar(
        "SELECT id FROM reports
         WHERE source_client_key = $1 AND storage_state = 'ready' AND kind = $2 AND client_version = $3 AND build = $4
            AND (created_at, id) < ($5, $6)
         ORDER BY created_at DESC",
    )
    .bind(&report.source_client_key)
    .bind(report.kind)
    .bind(&report.client_version)
    .bind(&report.build)
    .bind(report.created_at)
    .bind(report.id)
    .fetch_all(&mut *connection)
    .await?;

    if candidates.is_empty() {
        return Ok(None);
    }

    let contents = submitted_contents(connection, report.id).await?;
    for candidate in candidates {
        if submitted_contents(connection, candidate).await? == contents {
            return Ok(Some(candidate));
        }
    }

    Ok(None)
}

/// The fields and attachments a client sent with a report. Fields the service derived itself are left out: the only
/// one, a failure reason read from the diagnostics attachment, follows from an attachment that is compared already.
async fn submitted_contents(connection: &mut PgConnection, report_id: ReportId) -> Result<SubmittedContents> {
    let fields =
        sqlx::query_as("SELECT key, kind, value FROM report_fields WHERE report_id = $1 AND NOT derived ORDER BY key")
            .bind(report_id)
            .fetch_all(&mut *connection)
            .await?;
    let attachments = sqlx::query_as(
        "SELECT client_reference, name, media_type, size, sha256 FROM attachments WHERE report_id = $1
         ORDER BY client_reference",
    )
    .bind(report_id)
    .fetch_all(&mut *connection)
    .await?;

    Ok(SubmittedContents { fields, attachments })
}
