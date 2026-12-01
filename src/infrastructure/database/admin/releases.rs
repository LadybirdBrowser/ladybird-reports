use chrono::{DateTime, Utc};

use crate::{
    domain::{AuditAction, IssueId},
    error::{AppError, Result},
    infrastructure::database::AdminDatabase,
};

use super::{Release, insert_audit_event, lock_issue_operations};

impl AdminDatabase {
    /// The listed releases, newest first, with the issues still in use that name them.
    pub async fn releases(&self) -> Result<Vec<Release>> {
        sqlx::query_as(
            "SELECT releases.version, releases.published_at,
                    count(issues.id) AS fixed_issue_count,
                    (array_agg(issues.id ORDER BY issues.github_number))[1] AS fixed_issue_id,
                    min(issues.github_number) AS fixed_issue_number
             FROM releases
             LEFT JOIN issues
                ON issues.fixed_in_version = releases.version
                AND issues.state <> 'rejected'
                AND issues.merged_into IS NULL
             GROUP BY releases.version
             ORDER BY releases.published_at DESC, releases.version DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// When a listed release was published, or nothing for a version that isn't listed.
    pub async fn release_published_at(&self, version: &str) -> Result<Option<DateTime<Utc>>> {
        sqlx::query_scalar("SELECT published_at FROM releases WHERE version = $1")
            .bind(version)
            .fetch_optional(&self.pool)
            .await
            .map_err(Into::into)
    }

    /// Lists a release, and links the reports from it that predate an issue's fix. Returns how many were linked.
    pub async fn add_release(&self, version: &str, published_at: DateTime<Utc>, actor: i64) -> Result<usize> {
        validate_release_version(version)?;

        let mut transaction = self.pool.begin().await?;
        lock_issue_operations(&mut transaction).await?;

        let added = sqlx::query(
            "INSERT INTO releases (version, published_at) VALUES ($1, $2)
             ON CONFLICT (version) DO NOTHING",
        )
        .bind(version)
        .bind(published_at)
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            == 1;
        if !added {
            return Err(AppError::Conflict("That release is already listed"));
        }

        insert_audit_event(
            &mut *transaction,
            Some(actor),
            AuditAction::ReleaseCreate,
            None,
            serde_json::json!({ "version": version, "published_at": published_at }),
        )
        .await?;
        let linked = self
            .link_reports_before_fixes(&mut transaction, version, published_at, actor)
            .await?;
        transaction.commit().await?;
        Ok(linked)
    }

    /// Changes when a release was published, and links the reports that this places before an issue's fix. Reports that
    /// are linked already stay linked. Returns how many were linked.
    pub async fn update_release(&self, version: &str, published_at: DateTime<Utc>, actor: i64) -> Result<usize> {
        let mut transaction = self.pool.begin().await?;
        lock_issue_operations(&mut transaction).await?;

        let previous: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT published_at FROM releases WHERE version = $1 FOR UPDATE")
                .bind(version)
                .fetch_optional(&mut *transaction)
                .await?;
        let previous = previous.ok_or(AppError::NotFound("Release not found"))?;
        if previous == published_at {
            transaction.commit().await?;
            return Ok(0);
        }

        sqlx::query("UPDATE releases SET published_at = $2 WHERE version = $1")
            .bind(version)
            .bind(published_at)
            .execute(&mut *transaction)
            .await?;
        insert_audit_event(
            &mut *transaction,
            Some(actor),
            AuditAction::ReleaseUpdate,
            None,
            serde_json::json!({ "version": version, "from": previous, "to": published_at }),
        )
        .await?;
        let linked = self
            .link_reports_before_fixes(&mut transaction, version, published_at, actor)
            .await?;
        transaction.commit().await?;
        Ok(linked)
    }

    /// Removes a release that no issue in use names. A rejected or merged issue's Fixed in links nothing and can't be
    /// changed on its page any more, so it is cleared instead.
    pub async fn remove_release(&self, version: &str, actor: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        lock_issue_operations(&mut transaction).await?;

        let named: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM issues
                WHERE fixed_in_version = $1 AND state <> 'rejected' AND merged_into IS NULL
             )",
        )
        .bind(version)
        .fetch_one(&mut *transaction)
        .await?;
        if named {
            return Err(AppError::Conflict(
                "An issue names this release as the one with its fix",
            ));
        }

        let retired: Vec<IssueId> = sqlx::query_scalar(
            "UPDATE issues SET fixed_in_version = NULL, updated_at = now()
             WHERE fixed_in_version = $1
             RETURNING id",
        )
        .bind(version)
        .fetch_all(&mut *transaction)
        .await?;
        for issue_id in retired {
            insert_audit_event(
                &mut *transaction,
                Some(actor),
                AuditAction::IssueUpdateFixedIn,
                Some(issue_id.0),
                serde_json::json!({ "from": version, "to": null }),
            )
            .await?;
        }

        let published_at: Option<DateTime<Utc>> =
            sqlx::query_scalar("DELETE FROM releases WHERE version = $1 RETURNING published_at")
                .bind(version)
                .fetch_optional(&mut *transaction)
                .await?;
        let published_at = published_at.ok_or(AppError::NotFound("Release not found"))?;

        insert_audit_event(
            &mut *transaction,
            Some(actor),
            AuditAction::ReleaseDelete,
            None,
            serde_json::json!({ "version": version, "published_at": published_at }),
        )
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Links the reports that a release published at `published_at` places before the fix of an issue: its own reports,
    /// for every issue whose fix is in a later release, and any release's, for an issue whose fix is in this one, since
    /// the fix's time may have changed. Otherwise reports from other releases are left alone, since a maintainer may have
    /// unlinked them.
    async fn link_reports_before_fixes(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        version: &str,
        published_at: DateTime<Utc>,
        actor: i64,
    ) -> Result<usize> {
        // Locked as setting Fixed in does, so that closing an issue waits for these links and resolves the reports too.
        let fixes: Vec<(IssueId, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT issues.id, fix.version, fix.published_at
             FROM issues
             JOIN releases AS fix ON fix.version = issues.fixed_in_version
             WHERE issues.merged_into IS NULL
                AND issues.state <> 'rejected'
                AND (fix.version = $1 OR fix.published_at > $2)
             ORDER BY issues.id
             FOR UPDATE OF issues",
        )
        .bind(version)
        .bind(published_at)
        .fetch_all(&mut **transaction)
        .await?;

        let mut linked = 0;
        for (issue_id, fix_version, fixed_at) in fixes {
            let only = (fix_version != version).then_some(version);
            linked += self
                .link_reports_from_before_fix(transaction, issue_id, fixed_at, only, actor)
                .await?;
        }
        Ok(linked)
    }
}

fn validate_release_version(version: &str) -> Result<()> {
    if version.is_empty() || version.len() > 256 || version.trim() != version {
        return Err(AppError::InvalidRequest("Invalid release version"));
    }

    Ok(())
}
