use chrono::{DateTime, Utc};

use crate::{
    domain::AuditAction,
    error::{AppError, Result},
    infrastructure::database::AdminDatabase,
};

use super::{Release, insert_audit_event};

impl AdminDatabase {
    /// The listed releases, newest first.
    pub async fn releases(&self) -> Result<Vec<Release>> {
        sqlx::query_as(
            "SELECT version, published_at
             FROM releases
             ORDER BY published_at DESC, version DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn add_release(&self, version: &str, published_at: DateTime<Utc>, actor: i64) -> Result<()> {
        validate_release_version(version)?;

        let mut transaction = self.pool.begin().await?;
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
        transaction.commit().await?;
        Ok(())
    }

    pub async fn update_release(&self, version: &str, published_at: DateTime<Utc>, actor: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        let previous: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT published_at FROM releases WHERE version = $1 FOR UPDATE")
                .bind(version)
                .fetch_optional(&mut *transaction)
                .await?;
        let previous = previous.ok_or(AppError::NotFound("Release not found"))?;
        if previous == published_at {
            transaction.commit().await?;
            return Ok(());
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
        transaction.commit().await?;
        Ok(())
    }

    pub async fn remove_release(&self, version: &str, actor: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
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
}

fn validate_release_version(version: &str) -> Result<()> {
    if version.is_empty() || version.len() > 256 || version.trim() != version {
        return Err(AppError::InvalidRequest("Invalid release version"));
    }

    Ok(())
}
