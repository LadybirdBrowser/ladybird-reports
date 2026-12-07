use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Query, State},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    domain::{IssueId, ReportId},
    error::{AppError, Result},
};

use super::super::AdminState;

#[derive(Deserialize)]
pub struct NewSignaturesQuery {
    version: Option<String>,
}

#[derive(Serialize)]
pub struct NewSignaturesResponse {
    version: String,
    signatures: Vec<NewSignatureEntry>,
}

#[derive(Serialize)]
pub struct NewSignatureEntry {
    signature: String,
    /// The title of the newest report with the signature, the one `example_report_id` names.
    title: String,
    example_report_id: ReportId,
    reports: i64,
    approximate_machines: i64,
    reports_per_version: BTreeMap<String, i64>,
    first_seen: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    issue_ids: Vec<IssueId>,
}

pub async fn new_in_version(
    State(state): State<AdminState>,
    Query(query): Query<NewSignaturesQuery>,
) -> Result<Json<NewSignaturesResponse>> {
    let version = query
        .version
        .filter(|version| !version.is_empty())
        .ok_or(AppError::InvalidRequest("Choose a version"))?;
    let signatures = state
        .database
        .new_signatures(&version)
        .await?
        .into_iter()
        .map(|signature| NewSignatureEntry {
            signature: signature.fingerprint,
            title: signature.title,
            example_report_id: signature.example_report_id,
            reports: signature.reports,
            approximate_machines: signature.approximate_machines,
            reports_per_version: signature.reports_per_version,
            first_seen: signature.first_seen,
            last_seen: signature.last_seen,
            issue_ids: signature.issue_ids,
        })
        .collect();

    Ok(Json(NewSignaturesResponse { version, signatures }))
}
