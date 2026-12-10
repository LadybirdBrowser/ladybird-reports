use std::collections::BTreeMap;

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    application::{IssueProposal, propose_issue, title_for_report},
    domain::{
        AttachmentId, FieldKind, GithubLinkState, IssueId, IssueState, ParsedStackTrace, PlatformFeatureRow, ReportFix,
        ReportFixKind, ReportId, ReportKind, ReportSearch, ReportState, ReportStateAction, StackTraceRow,
        field_value_text, filter_expression, is_commit_id, parse_stack_trace, platform_feature_rows, release_has_fix,
        stack_fingerprint,
    },
    error::{AppError, Result},
    infrastructure::{
        database::{
            IssueRecord, PotentialIssueMatch, REPORT_PAGE_SIZE, ReportDetails, ReportQuery, ReportSummary,
            SEARCH_VALUE_LIMIT, StoredAttachment,
        },
        github::is_commit_hash_prefix,
    },
};

use super::super::{
    AdminState, FilterBar, FilterOption, TemplateResponse,
    authentication::{Navigation, validated_return_to},
    session::Session,
    templates::{HistoryEvent, Timestamp, display_timestamp},
};
use super::issues::RegressionProposal;

#[derive(Deserialize)]
pub struct ReportFilters {
    #[serde(default = "default_report_search")]
    q: String,
    issue: Option<IssueId>,
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
    after: Option<DateTime<Utc>>,
    before: Option<DateTime<Utc>>,
    before_id: Option<ReportId>,
}

#[derive(Template)]
#[template(path = "reports/index.html")]
pub struct ReportsTemplate {
    navigation: Option<Navigation>,
    asset_version: &'static str,
    search: String,
    reports: Vec<ReportRow>,
    next_page: Option<String>,
    new_triage: i64,
    filter_bar: FilterBar,
}

#[derive(Template)]
#[template(path = "reports/_list.html")]
pub struct ReportListTemplate {
    reports: Vec<ReportRow>,
    next_page: Option<String>,
}

pub struct ReportRow {
    pub(super) id: ReportId,
    pub(super) title: String,
    pub(super) metadata: String,
    state_label: &'static str,
    state_tone: &'static str,
    pub(super) received_at: Timestamp,
    /// How often the report was received, when its source sent it more than once.
    pub(super) times_received: Option<i64>,
    pub(super) signature: Option<String>,
}

impl From<ReportSummary> for ReportRow {
    fn from(report: ReportSummary) -> Self {
        let (state_label, state_tone) = report_state(report.state);

        Self {
            metadata: report_list_metadata(&report),
            received_at: display_timestamp(report.created_at),
            times_received: (report.resubmissions > 0).then_some(report.resubmissions + 1),
            id: report.id,
            title: report.title,
            state_label,
            state_tone,
            signature: report.signature,
        }
    }
}

#[derive(Serialize)]
pub struct ReportListResponse {
    reports: Vec<ReportListEntry>,
    /// The address of the next page, while there is one.
    next: Option<String>,
}

#[derive(Serialize)]
pub struct ReportListEntry {
    id: ReportId,
    kind: &'static str,
    title: String,
    state: &'static str,
    version: String,
    build: String,
    received_at: DateTime<Utc>,
    times_received: i64,
    signature: Option<String>,
    issue_id: Option<IssueId>,
    fields: Map<String, Value>,
}

#[derive(Deserialize)]
pub struct ReportSearchQuery {
    #[serde(default)]
    pub(super) query: String,
}

#[derive(Deserialize)]
pub struct CompletionQuery {
    #[serde(default)]
    pub(super) token: String,
}

#[derive(Serialize)]
pub struct CompletionResponse {
    pub(super) results: Vec<Completion>,
}

#[derive(Serialize)]
pub struct Completion {
    pub(super) replacement: String,
    pub(super) label: String,
    pub(super) description: String,
}

#[derive(Serialize)]
pub struct EntitySearchResponse {
    pub(super) results: Vec<EntitySearchOption>,
}

#[derive(Serialize)]
pub struct EntitySearchOption {
    pub(super) value: String,
    pub(super) label: String,
    pub(super) description: String,
    pub(super) identifier: String,
    pub(super) badge: String,
    pub(super) badge_tone: &'static str,
    pub(super) footnote: String,
    pub(super) group: Option<&'static str>,
}

/// An issue whose reports share this report's stack signature.
pub struct PotentialIssueView {
    id: IssueId,
    title: String,
    github_number: i64,
    github_state: GithubLinkState,
    /// For an issue that says which release fixed it, that release and this report's.
    fix_note: Option<String>,
    possible_regression: bool,
    /// Set for a possible regression of a resolved issue that it can reopen.
    regression: Option<RegressionProposal>,
}

impl PotentialIssueView {
    /// `released_at` is when the report's release was published, if it is listed. Only a report in triage can reopen the
    /// issue as a regression.
    fn new(
        issue: PotentialIssueMatch,
        report_version: &str,
        released_at: Option<DateTime<Utc>>,
        report_in_triage: bool,
    ) -> Self {
        let fix_note = issue.fixed_in_version.as_deref().map(|fixed_in| match released_at {
            Some(_) => format!("Fixed in {fixed_in}; this report is from {report_version}"),
            None => format!("Fixed in {fixed_in}; {report_version} isn't a listed release"),
        });
        // An open issue that names the release with its fix takes the report as it is.
        let possible_regression = issue.state == IssueState::Resolved
            && issue
                .fixed_at
                .zip(released_at)
                .is_some_and(|(fixed_at, released_at)| release_has_fix(released_at, fixed_at));
        let reopenable = report_in_triage && issue.github_state == GithubLinkState::Closed;
        let regression = issue
            .fixed_in_version
            .as_deref()
            .filter(|_| possible_regression && reopenable)
            .map(|fixed_in| RegressionProposal::new(report_version, fixed_in));

        Self {
            id: issue.id,
            title: issue.title,
            github_number: issue.github_number,
            github_state: issue.github_state,
            fix_note,
            possible_regression,
            regression,
        }
    }
}

#[derive(Template)]
#[template(path = "reports/show.html")]
pub struct ReportTemplate {
    navigation: Option<Navigation>,
    asset_version: &'static str,
    report: ReportView,
    linked_issue: Option<IssueRecord>,
    potential_issues: Vec<PotentialIssueView>,
    issue_proposal: IssueProposal,
    known_groups: Vec<FieldGroup>,
    unknown_groups: Vec<FieldGroup>,
    screenshot: Option<AttachmentView>,
    attachments: Vec<AttachmentView>,
    events: Vec<HistoryEvent>,
    url_dialog_field: CopyTarget,
    share_dialog_field: CopyTarget,
    /// When the repeat whose ID the page was opened for was received.
    repeat_received_at: Option<Timestamp>,
}

#[derive(Deserialize)]
pub struct ReportPageQuery {
    repeat: Option<String>,
}

#[derive(Template)]
#[template(path = "reports/missing.html")]
pub struct MissingReportTemplate {
    navigation: Option<Navigation>,
    asset_version: &'static str,
    id: ReportId,
}

/// What the copy button in the untrusted URL dialog says it copies.
pub struct CopyTarget {
    label: &'static str,
}

pub struct ReportView {
    id: ReportId,
    title: String,
    state: ReportState,
    overview: Vec<OverviewField>,
    is_assigned: bool,
    /// The fix that resolved the report, when one did with no issue.
    fix: Option<ReportFix>,
    has_submission_source: bool,
    submission_source_is_blocked: bool,
}

pub struct OverviewField {
    label: &'static str,
    value: String,
    filter_url: Option<String>,
    full_width: bool,
    link: FieldLink,
}

/// How a field value is made clickable.
pub enum FieldLink {
    None,
    /// An address from the client. Never linked directly: a dialog warns first.
    UntrustedUrl,
    /// The commit in the upstream repository, built here from a validated ID.
    Commit(String),
    /// A time shown like every other timestamp.
    Time(DateTime<Utc>),
}

pub struct FieldView {
    key: String,
    label: String,
    kind: FieldKind,
    value: String,
    is_multiline: bool,
    stack: Option<ParsedStackTrace>,
    stack_signature: Option<StackSignatureView>,
    filter_url: Option<String>,
    link: FieldLink,
    known: bool,
    platform_features: Option<PlatformFeaturesView>,
}

pub struct PlatformFeaturesView {
    rows: Vec<PlatformFeatureRow>,
    /// Whether the report described its features at all, which Ladybird's crash reports have done since they first could.
    reported: bool,
}

pub struct FieldGroup {
    inline: bool,
    fields: Vec<FieldView>,
}

pub struct StackSignatureView {
    short: String,
    full: String,
}

#[derive(Clone)]
pub struct AttachmentView {
    id: AttachmentId,
    name: String,
    media_type: String,
    size: String,
}

#[derive(Serialize)]
pub struct ReportResponse {
    id: ReportId,
    kind: &'static str,
    title: String,
    state: &'static str,
    version: String,
    build: String,
    received_at: DateTime<Utc>,
    times_received: i64,
    /// The fix that resolved the report, when one did with no issue.
    fix: Option<FixResponse>,
    issue: Option<IssueResponse>,
    /// The issues whose reports share the report's stack signature, while it is linked to none.
    suggested_issues: Vec<SuggestedIssueResponse>,
    fields: Map<String, Value>,
    /// The stack trace fields by key, parsed into frames.
    stacks: BTreeMap<String, StackResponse>,
    attachments: Vec<AttachmentResponse>,
    events: Vec<EventResponse>,
}

#[derive(Serialize)]
pub struct FixResponse {
    kind: &'static str,
    reference: String,
    title: String,
    url: String,
}

#[derive(Serialize)]
pub struct IssueResponse {
    id: IssueId,
    title: String,
    state: &'static str,
    github_number: i64,
    github_url: String,
    github_state: &'static str,
}

#[derive(Serialize)]
pub struct SuggestedIssueResponse {
    id: IssueId,
    title: String,
    github_state: &'static str,
}

#[derive(Serialize)]
pub struct StackResponse {
    signature: Option<String>,
    frames: Vec<StackFrameResponse>,
    /// Whether the stack had more lines than are parsed. Its field holds all of them.
    truncated: bool,
}

#[derive(Serialize)]
pub struct StackFrameResponse {
    number: u32,
    symbol: Option<String>,
    module: Option<String>,
    build_id: Option<String>,
    address: Option<String>,
}

#[derive(Serialize)]
pub struct AttachmentResponse {
    id: AttachmentId,
    name: String,
    media_type: String,
    size: i64,
    url: String,
}

#[derive(Serialize)]
pub struct EventResponse {
    action: String,
    actor: Option<String>,
    at: DateTime<Utc>,
    details: Value,
}

pub async fn index(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Query(filters): Query<ReportFilters>,
) -> Result<TemplateResponse<ReportsTemplate>> {
    let (list, counts) = tokio::try_join!(load_report_list(&state, &filters), state.database.report_state_counts(),)?;
    let filter_bar = FilterBar::new(
        "Filter by report status",
        "/",
        &default_report_search(),
        &filters.q,
        [
            (ReportState::Triage, counts.triage),
            (ReportState::Confirmed, counts.confirmed),
            (ReportState::Resolved, counts.resolved),
            (ReportState::Rejected, counts.rejected),
        ]
        .map(|(report, count)| {
            let (label, tone) = report_state(report);
            FilterOption {
                label,
                tone,
                count: Some(count),
                expression: format!("state:{}", report.as_str()),
            }
        }),
    );

    Ok(TemplateResponse(ReportsTemplate {
        navigation: Some(Navigation::for_session(&state, &session)),
        asset_version: super::assets::asset_version(),
        search: filters.q,
        reports: list.reports,
        next_page: list.next_page,
        new_triage: counts.new_triage,
        filter_bar,
    }))
}

pub async fn list(
    State(state): State<AdminState>,
    Query(filters): Query<ReportFilters>,
) -> Result<TemplateResponse<ReportListTemplate>> {
    Ok(TemplateResponse(load_report_list(&state, &filters).await?))
}

async fn load_report_list(state: &AdminState, filters: &ReportFilters) -> Result<ReportListTemplate> {
    let (reports, next_page) = report_page(state, filters, "/api/report-list").await?;
    let reports = reports.into_iter().map(ReportRow::from).collect();

    Ok(ReportListTemplate { reports, next_page })
}

pub async fn json_list(
    State(state): State<AdminState>,
    Query(filters): Query<ReportFilters>,
) -> Result<Json<ReportListResponse>> {
    let (reports, next) = report_page(&state, &filters, "/api/reports").await?;
    let ids = reports.iter().map(|report| report.id).collect::<Vec<_>>();
    let mut fields = state.database.fields_by_report(&ids).await?;

    let reports = reports
        .into_iter()
        .map(|report| ReportListEntry {
            id: report.id,
            kind: report.kind.as_str(),
            title: report.title,
            state: report.state.as_str(),
            version: report.client_version,
            build: report.build,
            received_at: report.created_at,
            times_received: report.resubmissions + 1,
            signature: report.signature,
            issue_id: report.issue_id,
            fields: fields.remove(&report.id).unwrap_or_default(),
        })
        .collect();

    Ok(Json(ReportListResponse { reports, next }))
}

/// A page of the reports that the filters find, and the address of the next page at `path`, if there is one.
async fn report_page(
    state: &AdminState,
    filters: &ReportFilters,
    path: &str,
) -> Result<(Vec<ReportSummary>, Option<String>)> {
    if filters.before.is_some() != filters.before_id.is_some() {
        return Err(AppError::InvalidRequest("Incomplete report cursor"));
    }

    let query = ReportQuery {
        search: ReportSearch::parse(&filters.q)?,
        issue_id: filters.issue,
        since: filters.since,
        until: filters.until,
        after: filters.after,
        before: filters.before,
        before_id: filters.before_id,
    };

    let mut reports = state.database.list_reports(&query).await?;
    let has_more = reports.len() > REPORT_PAGE_SIZE;
    reports.truncate(REPORT_PAGE_SIZE);
    let next_page = reports
        .last()
        .filter(|_| has_more)
        .map(|last| filters.next_page_url(path, last));

    Ok((reports, next_page))
}

pub async fn search_options(
    State(state): State<AdminState>,
    Query(parameters): Query<ReportSearchQuery>,
) -> Result<Json<EntitySearchResponse>> {
    let search = parameters.query.trim();

    if search.len() > 128 {
        return Err(AppError::InvalidRequest("Report search is too long"));
    }

    let results = state
        .database
        .search_reports(search)
        .await?
        .into_iter()
        .map(|report| {
            let (state_label, badge_tone) = report_state(report.state);
            let badge = report
                .issue_title
                .map(|title| format!("{state_label} · {title}"))
                .unwrap_or_else(|| state_label.into());
            let description = report_metadata(
                report.platform.as_deref(),
                report.architecture.as_deref(),
                &report.client_version,
            );

            EntitySearchOption {
                value: report.id.to_string(),
                label: report.title,
                description,
                identifier: report.id.to_string(),
                badge,
                badge_tone,
                footnote: format!("Received {}", display_timestamp(report.created_at).text()),
                group: None,
            }
        })
        .collect();

    Ok(Json(EntitySearchResponse { results }))
}

pub async fn search_completions(
    State(state): State<AdminState>,
    Query(parameters): Query<CompletionQuery>,
) -> Result<Json<CompletionResponse>> {
    let token = parameters.token.trim();
    if token.len() > 128 {
        return Err(AppError::InvalidRequest("Search token is too long"));
    }

    let Some((key, value_prefix)) = token.split_once(':') else {
        let prefix = token.to_ascii_lowercase();
        let mut keys = vec![
            ("state", "Workflow state"),
            ("kind", "Report type"),
            ("version", "Browser version"),
            ("build", "Build description"),
            ("id", "Report ID"),
        ];
        let definitions = state.database.field_definitions().await?;
        for definition in &definitions {
            if !matches!(definition.kind.as_str(), "multiline" | "stack_trace" | "attachment") {
                keys.push((&definition.key, &definition.label));
            }
        }
        keys.sort_unstable_by(|left, right| left.0.cmp(right.0));
        keys.dedup_by(|left, right| left.0 == right.0);

        let results = keys
            .into_iter()
            .filter(|(key, _)| key.to_ascii_lowercase().starts_with(&prefix))
            .take(12)
            .map(|(key, description)| Completion {
                replacement: format!("{key}:"),
                label: format!("{key}:"),
                description: description.to_owned(),
            })
            .collect();

        return Ok(Json(CompletionResponse { results }));
    };

    let key = key.to_ascii_lowercase();
    let prefix = value_prefix.trim_matches('"').to_ascii_lowercase();
    let values = match key.as_str() {
        "state" => ReportState::ALL.iter().map(|state| state.as_str().to_owned()).collect(),
        "kind" => ReportKind::ALL.iter().map(|kind| kind.as_str().to_owned()).collect(),
        "id" | "report" => Vec::new(),
        _ => {
            let values = state.database.report_search_values(&key).await?;
            if values.len() > SEARCH_VALUE_LIMIT {
                Vec::new()
            } else {
                values
            }
        }
    };
    let results = values
        .into_iter()
        .filter(|value| value.to_ascii_lowercase().starts_with(&prefix))
        .take(12)
        .map(|value| Completion {
            replacement: filter_expression(&key, &value),
            label: value,
            description: format!("Value for {key}"),
        })
        .collect();

    Ok(Json(CompletionResponse { results }))
}

fn report_kind_label(kind: ReportKind) -> &'static str {
    match kind {
        ReportKind::Crash => "Crash report",
        ReportKind::WebCompat => "Web compatibility report",
    }
}

pub(super) fn report_list_metadata(report: &ReportSummary) -> String {
    let metadata = report_metadata(
        report.platform.as_deref(),
        report.architecture.as_deref(),
        &report.client_version,
    );
    let url = report.url.as_deref().map(str::trim).filter(|url| !url.is_empty());

    match url {
        Some(url) if metadata.is_empty() => url.to_owned(),
        Some(url) => format!("{metadata} · {url}"),
        None => metadata,
    }
}

fn report_metadata(platform: Option<&str>, architecture: Option<&str>, version: &str) -> String {
    [platform, architecture, Some(version)]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(64).collect::<String>())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The page for an ID that names no report. A repeat's ID opens the report it repeats instead, as its source was told
/// that ID for it, and an issue's ID, which is easily mistaken for a report's, opens the issue.
async fn missing_report(state: &AdminState, session: &Session, report_id: ReportId) -> Result<Response> {
    if let Some(original) = state.database.report_with_repeat(report_id).await? {
        return Ok(Redirect::to(&format!("/reports/{original}?repeat={report_id}")).into_response());
    }

    let issue_id = IssueId(report_id.0);
    if state.database.find_issue(issue_id).await?.is_some() {
        return Ok(Redirect::to(&format!("/issues/{issue_id}")).into_response());
    }

    let page = MissingReportTemplate {
        navigation: Some(Navigation::for_session(state, session)),
        asset_version: super::assets::asset_version(),
        id: report_id,
    };

    Ok((StatusCode::NOT_FOUND, TemplateResponse(page)).into_response())
}

/// A report with the issue it is linked to, or with the issues it may match while it is linked to none. Nothing for an
/// ID that names no report.
async fn load_report(
    state: &AdminState,
    report_id: ReportId,
) -> Result<Option<(ReportDetails, Option<IssueRecord>, Vec<PotentialIssueMatch>)>> {
    let Some(details) = state.database.report_details(report_id).await? else {
        return Ok(None);
    };
    let potential_issues = if details.report.issue_id.is_none() {
        state.database.potential_issue_matches(report_id).await?
    } else {
        Vec::new()
    };
    let linked_issue = match details.report.issue_id {
        Some(issue_id) => state.database.find_issue(issue_id).await?,
        None => None,
    };

    Ok(Some((details, linked_issue, potential_issues)))
}

/// A report as JSON. A repeat's ID answers with the report it repeats, as the report's page does, since its source was
/// told that ID for it.
pub async fn json_show(State(state): State<AdminState>, Path(report_id): Path<ReportId>) -> Result<Response> {
    let Some((details, linked_issue, potential_issues)) = load_report(&state, report_id).await? else {
        return match state.database.report_with_repeat(report_id).await? {
            Some(original) => Ok(Redirect::to(&format!("/api/reports/{original}")).into_response()),
            None => Err(AppError::NotFound("Report not found")),
        };
    };
    let signature_context = SignatureContext::of(&details);

    let stacks = details
        .fields
        .iter()
        .filter(|field| field.is_stack_trace())
        .map(|field| {
            let parsed = parse_stack_trace(&field_value_text(&field.value));
            let stack = StackResponse {
                signature: signature_context.signature(&parsed),
                frames: parsed
                    .rows
                    .into_iter()
                    .filter_map(StackFrameResponse::from_row)
                    .collect(),
                truncated: parsed.truncated,
            };

            (field.key.clone(), stack)
        })
        .collect();
    let resubmissions = state.database.report_resubmissions(report_id).await?;

    Ok(Json(ReportResponse {
        id: details.report.id,
        kind: details.report.kind.as_str(),
        title: title_for_report(&details),
        state: details.report.state.as_str(),
        version: details.report.client_version.clone(),
        build: details.report.build.clone(),
        received_at: details.report.created_at,
        times_received: resubmissions + 1,
        fix: details.report.fix().map(|fix| FixResponse {
            kind: fix.kind.as_str(),
            reference: fix.reference,
            title: fix.title,
            url: fix.url,
        }),
        issue: linked_issue.map(|issue| IssueResponse {
            id: issue.id,
            title: issue.title,
            state: issue.state.as_str(),
            github_number: issue.github_number,
            github_url: issue.github_url,
            github_state: issue.github_state.as_str(),
        }),
        suggested_issues: potential_issues
            .into_iter()
            .map(|issue| SuggestedIssueResponse {
                id: issue.id,
                title: issue.title,
                github_state: issue.github_state.as_str(),
            })
            .collect(),
        fields: details
            .fields
            .into_iter()
            .map(|field| (field.key, field.value))
            .collect(),
        stacks,
        attachments: details
            .attachments
            .into_iter()
            .map(|attachment| AttachmentResponse {
                url: format!("/attachments/{}", attachment.id),
                id: attachment.id,
                name: attachment.name,
                media_type: attachment.media_type,
                size: attachment.size,
            })
            .collect(),
        events: details
            .events
            .into_iter()
            .map(|event| EventResponse {
                action: event.action,
                actor: event.actor_login,
                at: event.created_at,
                details: event.details,
            })
            .collect(),
    })
    .into_response())
}

impl StackFrameResponse {
    /// Lines of a stack that aren't frames, such as a note that it may be partial, are left out.
    fn from_row(row: StackTraceRow) -> Option<Self> {
        let present = |value: String| (!value.is_empty()).then_some(value);
        // A row without a symbol holds what the page shows in its place, which isn't part of the report.
        let (symbol, module) = if row.unavailable {
            (None, None)
        } else {
            (present(row.symbol), present(row.module))
        };

        Some(Self {
            number: row.number?,
            symbol,
            module,
            build_id: present(row.build_id),
            address: row.address.starts_with("0x").then_some(row.address),
        })
    }
}

pub async fn show(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Query(query): Query<ReportPageQuery>,
) -> Result<Response> {
    let Some((details, linked_issue, potential_issues)) = load_report(&state, report_id).await? else {
        return missing_report(&state, &session, report_id).await;
    };
    let repeat_received_at = match query.repeat.and_then(|repeat| repeat.parse::<ReportId>().ok()) {
        Some(repeat) => state
            .database
            .repeat_received_at(report_id, repeat)
            .await?
            .map(Timestamp),
        None => None,
    };
    let potential_issues = if potential_issues.is_empty() {
        Vec::new()
    } else {
        let version = details.report.client_version.as_str();
        let released_at = state.database.release_published_at(version).await?;
        let in_triage = details.report.state == ReportState::Triage;
        potential_issues
            .into_iter()
            .map(|issue| PotentialIssueView::new(issue, version, released_at, in_triage))
            .collect()
    };
    let issue_proposal = propose_issue(&details);
    let platform = field_string(&details.fields, "platform").unwrap_or_else(|| "Unknown".into());
    let architecture = field_string(&details.fields, "architecture").unwrap_or_else(|| "Unknown".into());
    let github_repository = state.database.configuration().await?.github.repository.clone();
    let page_url = field_string(&details.fields, "url").filter(|url| !url.trim().is_empty());

    let mut overview = vec![
        OverviewField::searchable(
            "Report type",
            report_kind_label(details.report.kind),
            "kind",
            details.report.kind.as_str(),
        ),
        OverviewField::searchable(
            "Browser version",
            &details.report.client_version,
            "version",
            &details.report.client_version,
        ),
    ];

    // Where the report came from belongs with the other facts at the top, but only when the client sent one.
    if let Some(page_url) = &page_url {
        let mut field = OverviewField::searchable("Page URL", page_url, "url", page_url);
        field.full_width = true;
        field.link = untrusted_url_link(page_url);
        overview.push(field);
    }

    // Pair the platform with the submission time, so the two share a row.
    overview.push(OverviewField {
        label: "Platform & Architecture",
        value: format!("{platform} · {architecture}"),
        filter_url: Some(fields_filter_url(&[
            ("platform", &platform),
            ("architecture", &architecture),
        ])),
        full_width: false,
        link: FieldLink::None,
    });

    overview.push(OverviewField {
        label: "Submitted",
        value: display_timestamp(details.report.created_at).text(),
        filter_url: Some(submitted_date_filter_url(details.report.created_at.date_naive())),
        full_width: false,
        link: FieldLink::Time(details.report.created_at),
    });

    // Older clients only supplied the combined build envelope. Put that long value on its own row, after the shorter
    // submission details. Newer clients expose its parts as regular fields below, so avoid repeating them here.
    if !details.fields.iter().any(|field| field.key == "build_configuration") {
        let mut build = OverviewField::searchable("Build", &details.report.build, "build", &details.report.build);
        build.full_width = true;
        overview.push(build);
    }

    let report_view = ReportView {
        id: details.report.id,
        title: title_for_report(&details),
        state: details.report.state,
        overview,
        is_assigned: details.report.issue_id.is_some(),
        fix: details.report.fix(),
        has_submission_source: details.report.has_submission_source,
        submission_source_is_blocked: details.report.submission_source_is_blocked,
    };

    let mut known_fields = Vec::new();
    let mut unknown_fields = Vec::new();

    let signature_context = SignatureContext::of(&details);
    let report_kind = details.report.kind;

    for field in details.fields {
        let value = field_value_text(&field.value);
        let known = field.current_label.is_some();
        let is_stack = field.is_stack_trace();
        let key = field.key;

        // Shown in the overview instead, as long as there is something to show.
        if matches!(key.as_str(), "platform" | "architecture") || (key == "url" && page_url.is_some()) {
            continue;
        }

        let stack = is_stack.then(|| parse_stack_trace(&value));
        let stack_signature = stack.as_ref().and_then(|parsed| {
            signature_context.signature(parsed).map(|full| StackSignatureView {
                short: full[..12].to_owned(),
                full,
            })
        });
        let linked_kind = match field.current_kind {
            Some(kind @ (FieldKind::Url | FieldKind::CommitId)) => kind,
            _ => field.kind,
        };
        let display_kind = if is_stack { FieldKind::StackTrace } else { linked_kind };
        let link = match linked_kind {
            FieldKind::Url => untrusted_url_link(&value),
            FieldKind::CommitId if is_commit_id(&value) => FieldLink::Commit(format!(
                "https://github.com/{github_repository}/commit/{}",
                value.to_ascii_lowercase()
            )),
            _ => FieldLink::None,
        };
        let platform_features = (field.kind == FieldKind::PlatformFeatures)
            .then(|| platform_feature_rows(&field.value))
            .flatten()
            .map(|rows| PlatformFeaturesView { rows, reported: true });
        let holds_text_block = matches!(
            field.kind,
            FieldKind::Multiline | FieldKind::StackTrace | FieldKind::PlatformFeatures
        );
        let view = FieldView {
            label: field.current_label.clone().unwrap_or_else(|| key.clone()),
            is_multiline: is_stack || holds_text_block,
            stack,
            stack_signature,
            filter_url: (!holds_text_block).then(|| field_filter_url(&key, &value)),
            link,
            kind: display_kind,
            key,
            value,
            known,
            platform_features,
        };

        if known {
            known_fields.push(view);
        } else {
            unknown_fields.push(view);
        }
    }

    // Every crash report says what its process decided about its platform features, even when it has none, so one
    // that does not was written before reports could.
    let describes_platform_features = known_fields
        .iter()
        .chain(&unknown_fields)
        .any(|field| field.key == "platform_features");
    if report_kind == ReportKind::Crash && !describes_platform_features {
        known_fields.push(FieldView {
            key: "platform_features".into(),
            label: "Platform features".into(),
            kind: FieldKind::PlatformFeatures,
            value: String::new(),
            is_multiline: true,
            stack: None,
            stack_signature: None,
            filter_url: None,
            link: FieldLink::None,
            known: true,
            platform_features: Some(PlatformFeaturesView {
                rows: Vec::new(),
                reported: false,
            }),
        });
    }

    let mut attachments: Vec<AttachmentView> = details
        .attachments
        .into_iter()
        .map(|attachment| AttachmentView {
            id: attachment.id,
            name: attachment.name,
            media_type: attachment.media_type,
            size: format_attachment_size(attachment.size),
        })
        .collect();
    attachments.sort_by_cached_key(|attachment| attachment.name.to_lowercase());
    // A web compatibility report comes with a screenshot of the page, which is shown with the overview.
    let screenshot = attachments
        .iter()
        .find(|attachment| attachment.media_type == "image/png")
        .cloned();

    let events = details.events.into_iter().map(HistoryEvent::from).collect();

    Ok(TemplateResponse(ReportTemplate {
        navigation: Some(Navigation::for_session(&state, &session)),
        asset_version: super::assets::asset_version(),
        report: report_view,
        linked_issue,
        potential_issues,
        issue_proposal,
        known_groups: group_fields(known_fields),
        unknown_groups: group_fields(unknown_fields),
        screenshot,
        attachments,
        events,
        url_dialog_field: CopyTarget { label: "URL" },
        share_dialog_field: CopyTarget { label: "share link" },
        repeat_received_at,
    })
    .into_response())
}

fn group_fields(fields: Vec<FieldView>) -> Vec<FieldGroup> {
    let mut groups: Vec<FieldGroup> = Vec::new();

    for field in fields {
        let inline = !field.is_multiline;
        if inline
            && let Some(group) = groups.last_mut()
            && group.inline
        {
            group.fields.push(field);
            continue;
        }

        groups.push(FieldGroup {
            inline,
            fields: vec![field],
        });
    }

    groups
}

impl OverviewField {
    fn searchable(label: &'static str, value: &str, key: &str, search_value: &str) -> Self {
        Self {
            label,
            value: value.into(),
            filter_url: Some(field_filter_url(key, search_value)),
            full_width: false,
            link: FieldLink::None,
        }
    }
}

#[derive(Deserialize)]
pub struct IssueAssignmentForm {
    csrf: String,
    issue_selection: String,
}

pub async fn assign_to_issue(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Form(form): Form<IssueAssignmentForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    state.database.ensure_report_unassigned(report_id).await?;

    let issue_id = add_reports_to_selected_issue(&state, &session, &form.issue_selection, &[report_id]).await?;

    tracing::info!(
        event = "report.update_issue",
        %report_id,
        %issue_id,
        actor = session.login,
    );

    Ok(Redirect::to(&format!("/issues/{issue_id}")))
}

#[derive(Deserialize)]
pub struct FixSelectionForm {
    csrf: String,
    fix_selection: String,
}

/// Resolves a report that isn't linked to an issue with the fix chosen in the fix selector.
pub async fn resolve_with_fix(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Form(form): Form<FixSelectionForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let fix = selected_fix(&state, &session, &form.fix_selection).await?;
    state
        .database
        .resolve_reports_with_fix(&[report_id], &fix, session.github_id)
        .await?;
    tracing::info!(
        event = "report.resolve_with_fix",
        %report_id,
        fix = fix.url,
        actor = session.login,
    );
    Ok(report_redirect(report_id))
}

/// The longest title a report keeps of the fix that resolved it.
const FIX_TITLE_LIMIT: usize = 512;

/// The fix chosen in the fix selector: a merged pull request (`pull:<number>`) or a commit on the repository's default
/// branch (`commit:<hash>`), as GitHub describes it now.
async fn selected_fix(state: &AdminState, session: &Session, selection: &str) -> Result<ReportFix> {
    let (kind, value) = if let Some(value) = selection.strip_prefix("pull:") {
        (ReportFixKind::PullRequest, value)
    } else if let Some(value) = selection.strip_prefix("commit:") {
        (ReportFixKind::Commit, value)
    } else {
        return Err(AppError::InvalidRequest("Select a pull request or a commit"));
    };

    let configuration = state.database.configuration().await?;
    let repository = &configuration.github.repository;
    let access_token = session.github_access_token(state)?;
    let fix = match kind {
        ReportFixKind::PullRequest => {
            let number = value
                .parse::<i64>()
                .ok()
                .filter(|number| *number > 0)
                .ok_or(AppError::InvalidRequest("Select a pull request"))?;
            let pull_request = state.github.pull_request(&access_token, repository, number).await?;
            if pull_request.merged_at.is_none() {
                return Err(AppError::InvalidRequest("Only a merged pull request resolves a report"));
            }
            ReportFix {
                kind,
                reference: pull_request.number.to_string(),
                title: pull_request.title.chars().take(FIX_TITLE_LIMIT).collect(),
                url: pull_request.html_url,
            }
        }
        ReportFixKind::Commit => {
            if !is_commit_hash_prefix(value) {
                return Err(AppError::InvalidRequest("Select a commit"));
            }
            let commit = state.github.commit(&access_token, repository, value).await?;
            if !state
                .github
                .default_branch_contains(&access_token, repository, &commit.sha)
                .await?
            {
                return Err(AppError::InvalidRequest(
                    "Only a commit on the default branch resolves a report",
                ));
            }
            ReportFix {
                kind,
                title: commit.subject().chars().take(FIX_TITLE_LIMIT).collect(),
                reference: commit.sha,
                url: commit.html_url,
            }
        }
    };
    Ok(fix)
}

/// Links reports to the issue chosen in the issue selector: a tracked issue (`issue:<id>`), or a GitHub issue
/// (`github:<number>`) that starts being tracked if nothing tracks it yet.
async fn add_reports_to_selected_issue(
    state: &AdminState,
    session: &Session,
    selection: &str,
    report_ids: &[ReportId],
) -> Result<IssueId> {
    if let Some(value) = selection.strip_prefix("issue:") {
        let issue_id = value
            .parse::<IssueId>()
            .map_err(|_| AppError::InvalidRequest("Select an issue"))?;
        state
            .database
            .assign_reports_to_issue(report_ids, issue_id, session.github_id)
            .await?;
        Ok(issue_id)
    } else if let Some(value) = selection.strip_prefix("github:") {
        let github_number = value
            .parse::<i64>()
            .map_err(|_| AppError::InvalidRequest("Select an issue"))?;
        if github_number < 1 {
            return Err(AppError::InvalidRequest("Select an issue"));
        }

        let configuration = state.database.configuration().await?;
        let access_token = session.github_access_token(state)?;
        let github_issue = state
            .github
            .issue(&access_token, &configuration.github.repository, github_number)
            .await?;
        Ok(state
            .database
            .assign_reports_to_github_issue(
                &github_issue,
                report_ids,
                &configuration.github.repository,
                session.github_id,
            )
            .await?
            .issue_id)
    } else {
        Err(AppError::InvalidRequest("Select an issue"))
    }
}

/// The most reports one bulk action takes: four pages of the report list.
const BULK_REPORT_LIMIT: usize = 200;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkReportAction {
    AddToIssue,
    ResolveWithFix,
    Confirm,
    ReturnToTriage,
    Reject,
}

#[derive(Deserialize)]
pub struct BulkReportForm {
    csrf: String,
    action: BulkReportAction,
    /// The selected report IDs, separated by spaces.
    reports: String,
    #[serde(default)]
    issue_selection: String,
    #[serde(default)]
    fix_selection: String,
    /// Why the reports are rejected, for the reject action.
    #[serde(default)]
    reason: String,
    /// The report list to return to, with its search.
    #[serde(default)]
    return_to: String,
}

/// Applies one action to the reports selected in the report list, all or none of them.
pub async fn bulk_action(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Form(form): Form<BulkReportForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;

    let report_ids = form
        .reports
        .split_whitespace()
        .map(str::parse::<ReportId>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| AppError::InvalidRequest("Select reports"))?;
    if report_ids.is_empty() {
        return Err(AppError::InvalidRequest("Select reports"));
    }
    if report_ids.len() > BULK_REPORT_LIMIT {
        return Err(AppError::InvalidRequest("Select at most 200 reports at a time"));
    }

    let state_action = match form.action {
        BulkReportAction::ResolveWithFix => {
            let fix = selected_fix(&state, &session, &form.fix_selection).await?;
            let changed = state
                .database
                .resolve_reports_with_fix(&report_ids, &fix, session.github_id)
                .await?;
            tracing::info!(
                event = "report.bulk_resolve_with_fix",
                reports = report_ids.len(),
                changed,
                fix = fix.url,
                actor = session.login,
            );
            return Ok(Redirect::to(validated_return_to(&form.return_to).unwrap_or("/")));
        }
        BulkReportAction::AddToIssue => {
            let issue_id = add_reports_to_selected_issue(&state, &session, &form.issue_selection, &report_ids).await?;
            tracing::info!(
                event = "report.bulk_update_issue",
                reports = report_ids.len(),
                %issue_id,
                actor = session.login,
            );
            return Ok(Redirect::to(&format!("/issues/{issue_id}")));
        }
        BulkReportAction::Confirm => ReportStateAction::Confirm,
        BulkReportAction::ReturnToTriage => ReportStateAction::ReturnToTriage,
        BulkReportAction::Reject => ReportStateAction::Reject,
    };

    let reason = match state_action {
        ReportStateAction::Reject => rejection_reason(&form.reason)?,
        _ => None,
    };
    let changed = state
        .database
        .apply_report_state_action(&report_ids, state_action, session.github_id, reason)
        .await?;
    tracing::info!(
        event = "report.bulk_update_state",
        action = ?state_action,
        reports = report_ids.len(),
        changed,
        actor = session.login,
    );

    Ok(Redirect::to(validated_return_to(&form.return_to).unwrap_or("/")))
}

#[derive(Deserialize)]
pub struct UnlinkReportForm {
    csrf: String,
    issue_id: IssueId,
}

pub async fn unlink_from_issue(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Form(form): Form<UnlinkReportForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    state
        .database
        .unlink_report_from_issue(form.issue_id, report_id, session.github_id)
        .await?;

    tracing::info!(
        event = "report.update_issue",
        %report_id,
        from = %form.issue_id,
        to = "none",
        actor = session.login,
    );
    Ok(report_redirect(report_id))
}

/// The states a maintainer can set directly. Rejecting has its own action.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportWorkflowState {
    Triage,
    Confirmed,
}

impl From<ReportWorkflowState> for ReportState {
    fn from(state: ReportWorkflowState) -> Self {
        match state {
            ReportWorkflowState::Triage => Self::Triage,
            ReportWorkflowState::Confirmed => Self::Confirmed,
        }
    }
}

fn report_redirect(report_id: ReportId) -> Redirect {
    Redirect::to(&format!("/reports/{report_id}"))
}

#[derive(Deserialize)]
pub struct ReportStateForm {
    csrf: String,
    state: ReportWorkflowState,
}

pub async fn set_state(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Form(form): Form<ReportStateForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let target = ReportState::from(form.state);
    let previous = state
        .database
        .set_report_state(report_id, target, session.github_id, None)
        .await?;

    if let Some(previous) = previous {
        tracing::info!(
            event = "report.update_state",
            from = %previous,
            to = %target,
            %report_id,
            actor = session.login,
        );
    }
    Ok(report_redirect(report_id))
}

/// The longest reason a rejection records.
const REJECTION_REASON_LIMIT: usize = 500;

/// The reason given for a rejection, if any: what was typed, without surrounding whitespace.
fn rejection_reason(reason: &str) -> Result<Option<&str>> {
    let reason = reason.trim();
    if reason.chars().count() > REJECTION_REASON_LIMIT {
        return Err(AppError::InvalidRequest("Give a reason of at most 500 characters"));
    }
    Ok((!reason.is_empty()).then_some(reason))
}

#[derive(Deserialize)]
pub struct RejectReportForm {
    csrf: String,
    #[serde(default)]
    reason: String,
}

pub async fn reject(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Form(form): Form<RejectReportForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let reason = rejection_reason(&form.reason)?;
    let previous = state
        .database
        .set_report_state(report_id, ReportState::Rejected, session.github_id, reason)
        .await?;

    if let Some(previous) = previous {
        tracing::warn!(
            event = "report.update_state",
            %report_id,
            from = %previous,
            to = %ReportState::Rejected,
            actor = session.login,
        );
    }
    Ok(report_redirect(report_id))
}

#[derive(Deserialize)]
pub struct SourceRateLimitForm {
    csrf: String,
    #[serde(default)]
    remove_triage_reports: bool,
}

pub async fn block_ip(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Form(form): Form<SourceRateLimitForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let outcome = state
        .database
        .block_report_source(report_id, session.github_id, form.remove_triage_reports)
        .await?;

    tracing::warn!(
        event = "submission_source.update_state",
        %report_id,
        from = "allowed",
        to = "blocked",
        triage_reports_rejected = outcome.rejected_triage_reports,
        actor = session.login,
    );

    Ok(report_redirect(report_id))
}

pub async fn unblock_ip(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Form(form): Form<SourceRateLimitForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    state
        .database
        .unblock_report_source(report_id, session.github_id)
        .await?;

    tracing::warn!(
        event = "submission_source.update_state",
        %report_id,
        from = "blocked",
        to = "allowed",
        actor = session.login,
    );

    Ok(report_redirect(report_id))
}

pub async fn attachment(
    State(state): State<AdminState>,
    Path(attachment_id): Path<AttachmentId>,
    Query(display): Query<AttachmentDisplay>,
) -> Result<Response> {
    let attachment = state
        .database
        .attachment(attachment_id)
        .await?
        .ok_or(AppError::NotFound("Attachment not found"))?;

    attachment_response(&state, &attachment, display.inline, true).await
}

/// An attachment as a response. A signed-in maintainer's browser may keep it, as attachments never change; one opened
/// through a link that expires is not kept.
pub(super) async fn attachment_response(
    state: &AdminState,
    attachment: &StoredAttachment,
    inline: bool,
    cacheable: bool,
) -> Result<Response> {
    let bytes = state.attachments.read(&attachment.storage_key).await?;
    let content_type = if attachment.media_type == "image/png" {
        "image/png"
    } else {
        "text/plain; charset=utf-8"
    };
    let disposition = attachment_disposition(&attachment.name, inline);

    let mut response = (
        [
            ("content-type", content_type),
            ("content-disposition", disposition.as_str()),
        ],
        bytes,
    )
        .into_response();
    if cacheable {
        response.headers_mut().insert(
            "cache-control",
            axum::http::HeaderValue::from_static("private, max-age=31536000, immutable"),
        );
    }

    Ok(response)
}

#[derive(Deserialize)]
pub struct AttachmentDisplay {
    #[serde(default)]
    inline: bool,
}

fn attachment_disposition(name: &str, inline: bool) -> String {
    let fallback = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let encoded = name
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect::<String>();

    let kind = if inline { "inline" } else { "attachment" };
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn format_attachment_size(bytes: i64) -> String {
    let mut size = bytes as f64;
    let mut unit = "bytes";
    for next_unit in ["KiB", "MiB", "GiB", "TiB"] {
        if size < 1024.0 {
            break;
        }
        size /= 1024.0;
        unit = next_unit;
    }

    let precision = usize::from(unit != "bytes");
    format!("{size:.precision$} {unit}")
}

impl ReportFilters {
    /// The page after `last` at `path`, with the same filters.
    fn next_page_url(&self, path: &str, last: &ReportSummary) -> String {
        let mut url = reqwest::Url::parse("http://localhost/").expect("static URL is valid");

        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("q", &self.q)
                .append_pair("before", &last.created_at.to_rfc3339())
                .append_pair("before_id", &last.id.to_string());

            if let Some(issue_id) = self.issue {
                query.append_pair("issue", &issue_id.to_string());
            }
            if let Some(since) = self.since {
                query.append_pair("since", &since.to_string());
            }
            if let Some(until) = self.until {
                query.append_pair("until", &until.to_string());
            }
            if let Some(after) = self.after {
                query.append_pair("after", &after.to_rfc3339());
            }
        }

        format!("{path}?{}", url.query().unwrap_or_default())
    }
}

/// The label shown for a state and the badge tone, which is named after it.
fn report_state(state: ReportState) -> (&'static str, &'static str) {
    let label = match state {
        ReportState::Triage => "Needs triage",
        ReportState::Confirmed => "Confirmed",
        ReportState::Resolved => "Resolved",
        ReportState::Rejected => "Rejected",
    };

    (label, state.as_str())
}

fn default_report_search() -> String {
    "state:triage state:confirmed".into()
}

/// Only web addresses are offered for opening; anything else stays plain text.
fn untrusted_url_link(value: &str) -> FieldLink {
    match reqwest::Url::parse(value.trim()) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => FieldLink::UntrustedUrl,
        _ => FieldLink::None,
    }
}

fn field_string(fields: &[crate::infrastructure::database::StoredDiagnosticField], key: &str) -> Option<String> {
    fields
        .iter()
        .find(|field| field.key == key)
        .and_then(|field| field.value.as_str())
        .map(str::to_owned)
}

/// What a report's stack signatures take from the rest of the report.
struct SignatureContext {
    kind: ReportKind,
    process: Option<String>,
    signal: Option<String>,
    failure_reason: Option<String>,
}

impl SignatureContext {
    fn of(details: &ReportDetails) -> Self {
        Self {
            kind: details.report.kind,
            process: field_string(&details.fields, "process"),
            signal: field_string(&details.fields, "signal"),
            failure_reason: field_string(&details.fields, "failure_reason"),
        }
    }

    fn signature(&self, stack: &ParsedStackTrace) -> Option<String> {
        stack_fingerprint(
            self.kind,
            self.process.as_deref(),
            self.signal.as_deref(),
            self.failure_reason.as_deref(),
            stack,
        )
    }
}

fn field_filter_url(key: &str, value: &str) -> String {
    fields_filter_url(&[(key, value)])
}

fn fields_filter_url(filters: &[(&str, &str)]) -> String {
    let expression = filters
        .iter()
        .map(|(key, value)| filter_expression(key, value))
        .collect::<Vec<_>>()
        .join(" ");
    let mut url = reqwest::Url::parse("http://localhost/").expect("static URL is valid");
    url.query_pairs_mut().append_pair("q", &expression);

    format!("/?{}", url.query().unwrap_or_default())
}

fn submitted_date_filter_url(date: NaiveDate) -> String {
    let mut url = reqwest::Url::parse("http://localhost/").expect("static URL is valid");
    url.query_pairs_mut()
        .append_pair("q", "")
        .append_pair("since", &date.to_string())
        .append_pair("until", &date.to_string());

    format!("/?{}", url.query().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use super::{
        GithubLinkState, IssueId, IssueState, PotentialIssueMatch, PotentialIssueView, Utc, attachment_disposition,
        format_attachment_size, rejection_reason,
    };

    #[test]
    fn only_a_resolved_issue_suggests_a_possible_regression() {
        let fixed_at = Utc.with_ymd_and_hms(2026, 11, 28, 23, 14, 59).unwrap();
        let issue = |state| PotentialIssueMatch {
            id: IssueId::new(),
            title: "Fixed in a nightly".into(),
            state,
            github_number: 5000,
            github_state: GithubLinkState::Closed,
            fixed_in_version: Some("2026.48.1".into()),
            fixed_at: Some(fixed_at),
        };
        let released_at = Some(fixed_at + Duration::days(1));

        let resolved = PotentialIssueView::new(issue(IssueState::Resolved), "2026.48.2", released_at, true);
        assert!(resolved.possible_regression);
        assert!(resolved.regression.is_some());
        let open = PotentialIssueView::new(issue(IssueState::Unresolved), "2026.48.2", released_at, true);
        assert!(!open.possible_regression);
        assert!(open.regression.is_none());

        // A report that isn't in triage, such as a rejected one, can't reopen the issue.
        let rejected = PotentialIssueView::new(issue(IssueState::Resolved), "2026.48.2", released_at, false);
        assert!(rejected.possible_regression);
        assert!(rejected.regression.is_none());
    }

    #[test]
    fn rejection_reason_is_trimmed_and_bounded() {
        assert_eq!(rejection_reason("").unwrap(), None);
        assert_eq!(rejection_reason("  \n ").unwrap(), None);
        assert_eq!(rejection_reason("  No symbols\n").unwrap(), Some("No symbols"));
        assert_eq!(rejection_reason(&"é".repeat(500)).unwrap().map(str::len), Some(1000));
        assert!(rejection_reason(&"x".repeat(501)).is_err());
    }

    #[test]
    fn attachment_sizes_use_binary_units() {
        assert_eq!(format_attachment_size(1023), "1023 bytes");
        assert_eq!(format_attachment_size(3756), "3.7 KiB");
        assert_eq!(format_attachment_size(1_048_576), "1.0 MiB");
    }

    #[test]
    fn attachment_names_are_safe_in_download_headers() {
        assert_eq!(
            attachment_disposition("crash notes-ä.txt", false),
            "attachment; filename=\"crash_notes-_.txt\"; filename*=UTF-8''crash%20notes-%C3%A4.txt"
        );
        assert_eq!(
            attachment_disposition("crash notes-ä.txt", true),
            "inline; filename=\"crash_notes-_.txt\"; filename*=UTF-8''crash%20notes-%C3%A4.txt"
        );
    }
}
