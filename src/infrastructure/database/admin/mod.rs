mod authentication;
mod failure_reasons;
mod github_duplicates;
mod github_sync;
mod issues;
mod maintenance;
mod models;
mod notifications;
mod releases;
mod repeats;
mod report_shares;
mod reports;
mod settings;
mod stack_signatures;

pub use failure_reasons::FAILURE_REASON_BATCH_SIZE;
pub(crate) use issues::validate_issue_text;
pub use models::*;
pub use repeats::RepeatCheck;
pub use reports::{REPORT_PAGE_SIZE, SEARCH_VALUE_LIMIT};

use sqlx::PgPool;

use crate::{domain::AuditAction, error::Result};

use super::{ConfigurationCache, connect_pool};

#[derive(Clone)]
pub struct AdminDatabase {
    pub(super) pool: PgPool,
    pub(super) configuration_cache: ConfigurationCache,
}

impl AdminDatabase {
    pub async fn connect(database_url: &str) -> Result<Self> {
        Ok(Self {
            pool: connect_pool(database_url).await?,
            configuration_cache: ConfigurationCache::default(),
        })
    }

    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            pool,
            configuration_cache: ConfigurationCache::default(),
        }
    }

    pub async fn start_configuration_cache(&self) -> Result<tokio::task::JoinHandle<()>> {
        self.configuration_cache
            .start(
                &self.pool,
                "SELECT value FROM runtime_configuration WHERE singleton = true",
            )
            .await
    }

    pub async fn healthcheck(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }
}

/// Serializes the operations that change issues and the reports linked to them, so an assignment cannot race with a
/// merge or hide.
async fn lock_issue_operations(transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(891125)")
        .execute(&mut **transaction)
        .await?;

    Ok(())
}

/// Appends one row to the audit log. Pass `serde_json::json!({})` when the event has no details; that is what the
/// column defaults to.
async fn insert_audit_event<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    actor: Option<i64>,
    action: AuditAction,
    entity_id: Option<uuid::Uuid>,
    details: serde_json::Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_events (actor, action, entity_id, details)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(actor)
    .bind(action)
    .bind(entity_id)
    .bind(details)
    .execute(executor)
    .await?;

    Ok(())
}
