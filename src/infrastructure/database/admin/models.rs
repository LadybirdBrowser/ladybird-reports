use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::Value;

use crate::domain::{
    AttachmentId, DiscordDeliveryLeaseId, FieldKind, GithubLinkState, IssueId, IssueState, ReportFix, ReportFixKind,
    ReportId, ReportKind, ReportSearch, ReportState,
};

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct SessionRecord {
    pub github_id: i64,
    pub login: String,
    pub csrf_token: String,
    pub token_hash: String,
    pub encrypted_access_token: String,
    pub encrypted_refresh_token: Option<String>,
    pub access_token_expires_at: Option<DateTime<Utc>>,
    pub membership_verified_at: DateTime<Utc>,
}

pub struct NewSession<'a> {
    pub github_id: i64,
    pub login: &'a str,
    pub authorized_team: &'a str,
    pub token_hash: &'a str,
    pub encrypted_access_token: &'a str,
    pub encrypted_refresh_token: Option<&'a str>,
    pub access_token_expires_at: Option<DateTime<Utc>>,
    pub refresh_token_expires_at: Option<DateTime<Utc>>,
    pub csrf_token: &'a str,
    pub lifetime: Duration,
}

#[derive(Clone, Debug, Default)]
pub struct ReportQuery {
    pub search: ReportSearch,
    pub issue_id: Option<IssueId>,
    pub since: Option<NaiveDate>,
    pub until: Option<NaiveDate>,
    pub after: Option<DateTime<Utc>>,
    pub before: Option<DateTime<Utc>>,
    pub before_id: Option<ReportId>,
}

/// How many reports there are per state, and how many arrived to be triaged recently.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReportStateCounts {
    pub triage: i64,
    pub confirmed: i64,
    pub resolved: i64,
    pub rejected: i64,
    pub new_triage: i64,
}

/// How many issues there are per state.
#[derive(Clone, Copy, Debug, Default)]
pub struct IssueStateCounts {
    pub unresolved: i64,
    pub needs_attention: i64,
    pub resolved: i64,
    pub rejected: i64,
}

/// What a link opens: the report it shares, and until when.
#[derive(Clone, Copy, Debug, sqlx::FromRow)]
pub struct ReportShareAccess {
    pub report_id: ReportId,
    pub expires_at: DateTime<Utc>,
}

/// The title, platform, architecture and URL are filled in after loading, so they are not read from the row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ReportSummary {
    pub id: ReportId,
    #[sqlx(skip)]
    pub title: String,
    pub kind: ReportKind,
    pub client_version: String,
    #[sqlx(skip)]
    pub platform: Option<String>,
    #[sqlx(skip)]
    pub architecture: Option<String>,
    #[sqlx(skip)]
    pub url: Option<String>,
    pub state: ReportState,
    pub created_at: DateTime<Utc>,
    /// The stack signature, for the lists that group reports by it.
    #[sqlx(default)]
    pub signature: Option<String>,
    /// How often the source of the report sent it again after the first time.
    #[sqlx(default)]
    pub resubmissions: i64,
    /// Read by the report list, which gives them in JSON.
    #[sqlx(default)]
    pub issue_id: Option<IssueId>,
    #[sqlx(default)]
    pub build: String,
}

#[derive(Clone, Debug)]
pub struct GithubIssueLink {
    pub issue_id: IssueId,
    pub github_number: i64,
    pub title: String,
    pub github_state: GithubLinkState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GithubIssueAssignment {
    pub issue_id: IssueId,
    pub created: bool,
}

#[derive(Clone, Debug)]
pub struct PendingDiscordNotification {
    pub report_id: ReportId,
    pub lease_id: DiscordDeliveryLeaseId,
    pub title: String,
    pub kind: ReportKind,
    pub client_version: String,
    pub build: String,
    pub fields: Value,
    pub created_at: DateTime<Utc>,
    pub attempt_count: u32,
}

#[derive(Clone, Debug)]
pub struct ReportSearchResult {
    pub id: ReportId,
    pub title: String,
    pub client_version: String,
    pub platform: Option<String>,
    pub architecture: Option<String>,
    pub issue_title: Option<String>,
    pub state: ReportState,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ReportRecord {
    pub id: ReportId,
    pub kind: ReportKind,
    pub client_version: String,
    pub build: String,
    pub issue_id: Option<IssueId>,
    pub state: ReportState,
    pub has_submission_source: bool,
    pub submission_source_is_blocked: bool,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub fix_kind: Option<ReportFixKind>,
    pub fix_reference: Option<String>,
    pub fix_title: Option<String>,
    pub fix_url: Option<String>,
}

impl ReportRecord {
    /// The fix that resolved the report, if one did with no issue.
    pub fn fix(&self) -> Option<ReportFix> {
        Some(ReportFix {
            kind: self.fix_kind?,
            reference: self.fix_reference.clone()?,
            title: self.fix_title.clone()?,
            url: self.fix_url.clone()?,
        })
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct StoredDiagnosticField {
    pub key: String,
    pub kind: FieldKind,
    pub value: Value,
    pub recognized_at_submission: bool,
    pub current_label: Option<String>,
    pub current_kind: Option<FieldKind>,
}

impl StoredDiagnosticField {
    /// Whether the field holds a stack trace: it was submitted or is now defined as one, or it is the multiline `stack`
    /// field of an older client.
    pub fn is_stack_trace(&self) -> bool {
        self.kind == FieldKind::StackTrace
            || self.current_kind == Some(FieldKind::StackTrace)
            || (self.key == "stack" && self.kind == FieldKind::Multiline)
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct StoredAttachment {
    pub id: AttachmentId,
    pub name: String,
    pub media_type: String,
    pub size: i64,
    pub storage_key: String,
}

#[derive(Clone, Debug)]
pub struct ReportDetails {
    pub report: ReportRecord,
    pub fields: Vec<StoredDiagnosticField>,
    pub attachments: Vec<StoredAttachment>,
    pub events: Vec<AuditEvent>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockReportSourceOutcome {
    pub rejected_triage_reports: u64,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct IssueSummary {
    pub id: IssueId,
    pub title: String,
    pub state: IssueState,
    pub github_number: i64,
    pub report_count: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct PotentialIssueMatch {
    pub id: IssueId,
    pub title: String,
    pub state: IssueState,
    pub github_number: i64,
    pub github_state: GithubLinkState,
    pub fixed_in_version: Option<String>,
    /// When the release named by `fixed_in_version` was published.
    pub fixed_at: Option<DateTime<Utc>>,
}

/// A stack signature whose earliest report came from a given version, with the reports it has from every version.
/// Rejected reports aren't counted.
#[derive(Clone, Debug)]
pub struct NewSignature {
    pub fingerprint: String,
    /// The newest report with the signature, and its title.
    pub example_report_id: ReportId,
    pub title: String,
    pub reports: i64,
    /// Reports that describe the same system count once, and each one that doesn't describe its system counts alone.
    pub approximate_machines: i64,
    pub reports_per_version: BTreeMap<String, i64>,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub issue_ids: Vec<IssueId>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct IssueRecord {
    pub id: IssueId,
    pub title: String,
    pub state: IssueState,
    pub description: String,
    pub resolved_at: Option<DateTime<Utc>>,
    pub merged_into: Option<IssueId>,
    pub fixed_in_version: Option<String>,
    pub github_number: i64,
    pub github_repository: String,
    pub github_issue_id: Option<i64>,
    pub github_state: GithubLinkState,
    pub github_url: String,
    pub github_reports_field_id: Option<i64>,
    pub github_reports_link_url: Option<String>,
}

#[derive(Clone, Debug)]
pub struct IssueDetails {
    pub issue: IssueRecord,
    pub reports: Vec<ReportSummary>,
    pub events: Vec<AuditEvent>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct AuditEvent {
    pub id: i64,
    pub action: String,
    pub actor_login: Option<String>,
    pub entity_id: Option<uuid::Uuid>,
    pub details: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ConfigurationRecord {
    pub value: Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Release {
    pub version: String,
    pub published_at: DateTime<Utc>,
    /// How many issues' Fixed in names it, which keeps it from being removed, and the one of them with the lowest GitHub
    /// number.
    pub fixed_issue_count: i64,
    pub fixed_issue_id: Option<IssueId>,
    pub fixed_issue_number: Option<i64>,
}
