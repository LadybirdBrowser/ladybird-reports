use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
};
use chrono::{DateTime, Utc};
use comrak::{Options, markdown_to_html};
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

use crate::{
    application::{SCREENSHOT_PLACEHOLDER, embed_screenshot, screenshot_attachment},
    domain::{
        GithubLinkState, GithubSyncSource, IssueId, IssueReportAction, IssueSearch, IssueState, ReportId, ReportState,
        release_has_fix,
    },
    error::{AppError, Result},
    infrastructure::database::{IssueRecord, IssueSummary, Release, ReportDetails},
};

use super::super::{
    AdminState, FilterBar, FilterOption, TemplateResponse,
    authentication::Navigation,
    session::{CsrfForm, Session},
    templates::HistoryEvent,
};
use super::{
    github::ensure_github_reports_link,
    reports::{Completion, CompletionQuery, CompletionResponse, ReportRow},
};

#[derive(Deserialize)]
pub struct IssueFilters {
    #[serde(default = "default_issue_search")]
    q: String,
}

#[derive(Template)]
#[template(path = "issues/index.html")]
pub struct IssuesTemplate {
    navigation: Option<Navigation>,
    asset_version: &'static str,
    search: String,
    issues: Vec<IssueSummary>,
    filter_bar: FilterBar,
}

#[derive(Template)]
#[template(path = "issues/_list.html")]
pub struct IssueListTemplate {
    issues: Vec<IssueSummary>,
}

#[derive(Template)]
#[template(path = "issues/show.html")]
pub struct IssueTemplate {
    navigation: Option<Navigation>,
    asset_version: &'static str,
    issue: IssueRecord,
    description_html: String,
    reports: Vec<ReportRow>,
    potential_matches: Vec<PotentialMatchRow>,
    /// The release that fixed a resolved issue, when its potential matches are the reports from it or later.
    regressions_since: Option<String>,
    /// How many reports saving the release that fixed the issue just linked to it.
    linked_reports: Option<usize>,
    releases: Vec<ReleaseOption>,
    events: Vec<HistoryEvent>,
    github_field_warning: bool,
}

#[derive(Deserialize)]
pub struct IssueQuery {
    linked: Option<usize>,
}

/// A listed release, as the Fixed in form offers it.
pub struct ReleaseOption {
    version: String,
    label: String,
    selected: bool,
}

impl ReleaseOption {
    fn new(release: Release, fixed_in: Option<&str>) -> Self {
        Self {
            label: format!("{} · {}", release.version, release.published_at.format("%-d %b %Y")),
            selected: fixed_in == Some(release.version.as_str()),
            version: release.version,
        }
    }
}

pub struct PotentialMatchRow {
    report: ReportRow,
    /// Set for a possible regression that can reopen the issue.
    regression: Option<RegressionProposal>,
}

/// What reopening an issue as a regression proposes for a report from `fixed_in` or later: a public GitHub comment, which
/// the maintainer can change.
pub struct RegressionProposal {
    pub(super) fixed_in: String,
    pub(super) comment: String,
}

impl RegressionProposal {
    pub(super) fn new(version: &str, fixed_in: &str) -> Self {
        Self {
            comment: format!("A crash report from {version} matches this crash, which was fixed in {fixed_in}."),
            fixed_in: fixed_in.to_owned(),
        }
    }
}

/// Images that were uploaded to GitHub are shown through this service, which fetches them from GitHub: the storage
/// GitHub redirects them to cannot be allowed by name in the content security policy.
fn proxied_image_url(url: &str) -> String {
    url.strip_prefix("https://github.com/user-attachments/assets/")
        .filter(|id| id.len() == 36)
        .and_then(|id| Uuid::parse_str(id).ok())
        .map_or_else(|| url.to_owned(), |id| format!("/github-assets/{id}"))
}

pub async fn github_image(State(state): State<AdminState>, Path(id): Path<Uuid>) -> Result<Response> {
    let (content_type, bytes) = state.github.issue_image(id).await?;

    Ok((
        [
            ("content-type", content_type),
            // An uploaded image never changes.
            ("cache-control", "private, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response())
}

fn render_issue_description(markdown: &str) -> String {
    let mut options = Options::default();
    options.extension.image_url_rewriter = Some(Arc::new(|url: &str| proxied_image_url(url)));
    options.extension.table = true;
    options.extension.strikethrough = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.alerts = true;
    options.render.escape = true;
    options.render.hardbreaks = true;

    // GitHub issue bodies can include HTML. Leave it escaped because the description is supplied by another service and
    // inserted into our UI.
    markdown_to_html(markdown, &options)
}

#[cfg(test)]
mod markdown_tests {
    use super::{proxied_image_url, render_issue_description};

    #[test]
    fn images_uploaded_to_github_are_shown_through_this_service() {
        let id = "9e556ce5-f2f6-4e1a-bbfd-1f4a53fd53eb";
        assert_eq!(
            proxied_image_url(&format!("https://github.com/user-attachments/assets/{id}")),
            format!("/github-assets/{id}")
        );
        assert!(
            render_issue_description(&format!("![x](https://github.com/user-attachments/assets/{id})"))
                .contains(&format!("src=\"/github-assets/{id}\""))
        );

        for url in [
            "https://example.test/a.png",
            "https://github.com/user-attachments/assets/not-a-uuid",
            "https://github.com/user-attachments/assets/9e556ce5f2f64e1abbfd1f4a53fd53eb",
            "https://github.com/user-attachments/assets/9e556ce5-f2f6-4e1a-bbfd-1f4a53fd53eb/x",
            "http://github.com/user-attachments/assets/9e556ce5-f2f6-4e1a-bbfd-1f4a53fd53eb",
        ] {
            assert_eq!(proxied_image_url(url), url);
        }
    }

    #[test]
    fn renders_github_markdown_without_trusting_raw_html() {
        let html = render_issue_description(
            "| Field | Value |\n| --- | --- |\n| Stack | `frame` |\n\n- [x] Checked\n\n<script>alert(1)</script>",
        );

        assert!(html.contains("<table>"));
        assert!(html.contains("<code>frame</code>"));
        assert!(html.contains("type=\"checkbox\""));
        assert!(html.contains("&lt;script&gt;"));
        assert!(!render_issue_description("[bad](javascript:alert(1))").contains("href=\"javascript:"));
    }

    #[test]
    fn preserves_line_breaks_between_links_in_github_issue_bodies() {
        let html = render_issue_description(
            "Here are some sample files:\n\nhttps://example.com/first\nhttps://example.com/second\n\nTrace:\n```\nframe one\nframe two\n```",
        );

        assert!(html.contains(concat!(
            "<a href=\"https://example.com/first\">https://example.com/first</a>",
            "<br />\n",
            "<a href=\"https://example.com/second\">",
        )));
        assert!(html.contains("frame one\nframe two"));
    }
}

pub async fn index(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Query(filters): Query<IssueFilters>,
) -> Result<TemplateResponse<IssuesTemplate>> {
    let (list, counts) = tokio::try_join!(load_issue_list(&state, &filters), state.database.issue_state_counts(),)?;
    let filter_bar = FilterBar::new(
        "Filter by issue status",
        "/issues",
        &default_issue_search(),
        &filters.q,
        [
            (IssueState::Unresolved, counts.unresolved),
            (IssueState::NeedsAttention, counts.needs_attention),
            (IssueState::Resolved, counts.resolved),
            (IssueState::Rejected, counts.rejected),
        ]
        .map(|(issue, count)| {
            let (label, tone) = issue_state(issue);
            FilterOption {
                label,
                tone,
                count: Some(count),
                expression: format!("state:{}", issue.as_str()),
            }
        }),
    );

    Ok(TemplateResponse(IssuesTemplate {
        navigation: Some(Navigation::for_session(&state, &session)),
        asset_version: super::assets::asset_version(),
        search: filters.q,
        issues: list.issues,
        filter_bar,
    }))
}

pub async fn list(
    State(state): State<AdminState>,
    Query(filters): Query<IssueFilters>,
) -> Result<TemplateResponse<IssueListTemplate>> {
    Ok(TemplateResponse(load_issue_list(&state, &filters).await?))
}

async fn load_issue_list(state: &AdminState, filters: &IssueFilters) -> Result<IssueListTemplate> {
    let issues = state.database.list_issues(&IssueSearch::parse(&filters.q)?).await?;

    Ok(IssueListTemplate { issues })
}

pub async fn search_completions(Query(parameters): Query<CompletionQuery>) -> Result<Json<CompletionResponse>> {
    let token = parameters.token.trim();
    if token.len() > 128 {
        return Err(AppError::InvalidRequest("Search token is too long"));
    }

    let results = if let Some((key, prefix)) = token.split_once(':') {
        if !key.eq_ignore_ascii_case("state") {
            Vec::new()
        } else {
            IssueState::ALL
                .iter()
                .map(|state| state.as_str())
                .filter(|value| value.starts_with(&prefix.to_ascii_lowercase()))
                .map(|value| Completion {
                    replacement: format!("state:{value}"),
                    label: value.replace('_', " "),
                    description: "Issue state".into(),
                })
                .collect()
        }
    } else {
        [
            ("state", "Workflow state"),
            ("github", "GitHub issue number"),
            ("id", "Reports issue ID"),
        ]
        .into_iter()
        .filter(|(key, _)| key.starts_with(&token.to_ascii_lowercase()))
        .map(|(key, description)| Completion {
            replacement: format!("{key}:"),
            label: format!("{key}:"),
            description: description.into(),
        })
        .collect()
    };

    Ok(Json(CompletionResponse { results }))
}

/// The label shown for a state and the tone of its pill, which follows the badge of the issue list.
fn issue_state(state: IssueState) -> (&'static str, &'static str) {
    match state {
        IssueState::Unresolved => ("Unresolved", "triage"),
        IssueState::NeedsAttention => ("Needs attention", "warning"),
        IssueState::Resolved => ("Resolved", "resolved"),
        IssueState::Rejected => ("Rejected", "rejected"),
    }
}

fn default_issue_search() -> String {
    "state:unresolved state:needs_attention".into()
}

#[derive(Deserialize)]
pub struct CreateIssueForm {
    csrf: String,
    title: String,
    #[serde(default)]
    description: String,
}

pub async fn create_from_report(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(report_id): Path<ReportId>,
    Form(form): Form<CreateIssueForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    state.database.ensure_report_unassigned(report_id).await?;
    let details = state
        .database
        .report_details(report_id)
        .await?
        .ok_or(AppError::NotFound("Report not found"))?;

    crate::infrastructure::database::validate_issue_text(&form.title, &form.description)?;

    let configuration = state.database.configuration().await?;
    let access_token = session.github_access_token(&state)?;
    let description = if form.description.contains(SCREENSHOT_PLACEHOLDER) {
        // Upload before creating the issue, so that a failure leaves nothing half done.
        let screenshot_url = upload_screenshot(&state, &configuration.github.repository, &details).await?;
        embed_screenshot(&form.description, &screenshot_url)
    } else {
        form.description
    };
    let github_issue = state
        .github
        .create_issue(
            &access_token,
            &configuration.github.repository,
            form.title.trim(),
            &description,
            configuration.github.labels.for_kind(details.report.kind),
        )
        .await?;
    let assignment = state
        .database
        .assign_report_to_github_issue(
            &github_issue,
            report_id,
            &configuration.github.repository,
            session.github_id,
        )
        .await
        .map_err(|error| {
            tracing::error!(
                event = "issue.create_tracking_failed",
                github_url = github_issue.html_url,
                ?error,
            );
            error
        })?;

    tracing::info!(
        event = "issue.create",
        issue_id = %assignment.issue_id,
        %report_id,
        github_number = github_issue.number,
        actor = session.login,
    );

    Ok(Redirect::to(&format!("/issues/{}", assignment.issue_id)))
}

async fn upload_screenshot(state: &AdminState, repository: &str, details: &ReportDetails) -> Result<String> {
    let screenshot = screenshot_attachment(&details.attachments).ok_or(AppError::InvalidRequest(
        "This report has no screenshot. Remove {screenshot} from the description.",
    ))?;
    let bytes = state.attachments.read(&screenshot.storage_key).await?;

    state
        .github
        .upload_attachment(repository, &screenshot.name, &screenshot.media_type, bytes)
        .await
}

pub async fn show(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(issue_id): Path<IssueId>,
    Query(query): Query<IssueQuery>,
) -> Result<TemplateResponse<IssueTemplate>> {
    let issue_state = state
        .database
        .find_issue(issue_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Issue not found"))?
        .state;

    let github_field_warning = if issue_state == IssueState::Rejected {
        false
    } else {
        match ensure_github_reports_link(&state, &session, issue_id).await {
            Ok(()) => false,
            Err(error) => {
                tracing::warn!(event = "github.reports_link_sync_failed", %issue_id, ?error);
                true
            }
        }
    };

    let details = state
        .database
        .issue_details(issue_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Issue not found"))?;

    let releases = state.database.releases().await?;
    let published_at: HashMap<&str, DateTime<Utc>> = releases
        .iter()
        .map(|release| (release.version.as_str(), release.published_at))
        .collect();
    let is_open = details.issue.state.is_open() && details.issue.resolved_at.is_none();
    let regressions_since = details
        .issue
        .fixed_in_version
        .clone()
        .filter(|_| details.issue.state == IssueState::Resolved);

    // An open issue lists the reports in triage with its signature. A resolved one that says which release fixed it lists
    // those from that release or later, as possible regressions, which can reopen it while its GitHub issue is there.
    let reopenable = details.issue.github_state == GithubLinkState::Closed;
    let potential_matches = if details.issue.merged_into.is_none() && (is_open || regressions_since.is_some()) {
        let fixed_at = regressions_since
            .as_deref()
            .and_then(|version| published_at.get(version).copied());
        state
            .database
            .issue_signature_matches(issue_id, regressions_since.is_some())
            .await?
            .into_iter()
            .filter_map(|report| {
                let regression = match (regressions_since.as_deref(), fixed_at) {
                    (Some(fixed_in), Some(fixed_at)) => {
                        let released_at = published_at.get(report.client_version.as_str())?;
                        if !release_has_fix(*released_at, fixed_at) {
                            return None;
                        }
                        reopenable.then(|| RegressionProposal::new(&report.client_version, fixed_in))
                    }
                    _ => None,
                };
                Some(PotentialMatchRow {
                    report: ReportRow::from(report),
                    regression,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let description_html = render_issue_description(&details.issue.description);

    let reports = details.reports.into_iter().map(ReportRow::from).collect();

    let events = details.events.into_iter().map(HistoryEvent::from).collect();

    let releases = releases
        .into_iter()
        .map(|release| ReleaseOption::new(release, details.issue.fixed_in_version.as_deref()))
        .collect();

    Ok(TemplateResponse(IssueTemplate {
        navigation: Some(Navigation::for_session(&state, &session)),
        asset_version: super::assets::asset_version(),
        issue: details.issue,
        description_html,
        reports,
        potential_matches,
        regressions_since,
        linked_reports: query.linked,
        releases,
        events,
        github_field_warning,
    }))
}

#[derive(Deserialize)]
pub struct FixedInForm {
    csrf: String,
    fixed_in_version: String,
}

pub async fn set_fixed_in(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(issue_id): Path<IssueId>,
    Form(form): Form<FixedInForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let fixed_in = Some(form.fixed_in_version.as_str()).filter(|version| !version.is_empty());

    let linked = state
        .database
        .set_issue_fixed_in_version(issue_id, fixed_in, session.github_id)
        .await?;

    tracing::info!(
        event = "issue.update_fixed_in",
        %issue_id,
        to = fixed_in,
        linked,
        actor = session.login,
    );
    Ok(Redirect::to(&match fixed_in {
        Some(_) if linked > 0 => format!("/issues/{issue_id}?linked={linked}"),
        _ => format!("/issues/{issue_id}"),
    }))
}

/// GitHub's limit on the length of a comment.
const MAXIMUM_COMMENT_CHARACTERS: usize = 65_536;

#[derive(Deserialize)]
pub struct RegressionForm {
    csrf: String,
    report_id: ReportId,
    comment: String,
}

/// Reopens a resolved issue on GitHub, with the maintainer's comment, because one of its possible regressions is one.
/// The release that fixed it is forgotten, since the fix didn't hold, and the report is linked to the reopened issue.
pub async fn reopen_as_regression(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(issue_id): Path<IssueId>,
    Form(form): Form<RegressionForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let comment = form.comment.trim();
    if comment.chars().count() > MAXIMUM_COMMENT_CHARACTERS {
        return Err(AppError::InvalidRequest("The comment is too long"));
    }

    let issue = state
        .database
        .find_issue(issue_id)
        .await?
        .ok_or(AppError::NotFound("Issue not found"))?;
    let fixed_in = issue
        .fixed_in_version
        .as_deref()
        .filter(|_| {
            issue.state == IssueState::Resolved
                && issue.merged_into.is_none()
                && issue.github_state == GithubLinkState::Closed
        })
        .ok_or(AppError::Conflict(
            "Only a resolved issue that says which release fixed it can be reopened as a regression",
        ))?;

    let report = state
        .database
        .report_details(form.report_id)
        .await?
        .ok_or(AppError::NotFound("Report not found"))?
        .report;
    let fixed_at = state.database.release_published_at(fixed_in).await?;
    let released_at = state.database.release_published_at(&report.client_version).await?;
    let from_a_fixed_release = released_at
        .zip(fixed_at)
        .is_some_and(|(released_at, fixed_at)| release_has_fix(released_at, fixed_at));
    let matches_the_issue = report.issue_id.is_none()
        && report.state == ReportState::Triage
        && state
            .database
            .potential_issue_matches(form.report_id)
            .await?
            .iter()
            .any(|candidate| candidate.id == issue_id);
    if !from_a_fixed_release || !matches_the_issue {
        return Err(AppError::Conflict(
            "The report is not a possible regression of this issue",
        ));
    }

    let access_token = session.github_access_token(&state)?;
    let github_issue = state
        .github
        .reopen_issue(&access_token, &issue.github_repository, issue.github_number)
        .await?;

    // Once GitHub has reopened the issue, this can't be tried again, so the changes here are made before the comment,
    // which can't leave them undone then.
    state
        .database
        .sync_github_issue(
            &issue.github_repository,
            &github_issue,
            Some(session.github_id),
            GithubSyncSource::Regression,
        )
        .await?;
    state
        .database
        .set_issue_fixed_in_version(issue_id, None, session.github_id)
        .await?;
    state
        .database
        .assign_report_to_issue(form.report_id, issue_id, session.github_id)
        .await?;

    if !comment.is_empty()
        && let Err(error) = state
            .github
            .comment_on_issue(&access_token, &issue.github_repository, issue.github_number, comment)
            .await
    {
        tracing::warn!(event = "issue.regression_comment_failed", %issue_id, ?error);
        return Err(AppError::Conflict(
            "The issue was reopened and the report linked, but GitHub didn't take the comment",
        ));
    }

    tracing::info!(
        event = "issue.reopen_as_regression",
        %issue_id,
        report_id = %form.report_id,
        commented = !comment.is_empty(),
        actor = session.login,
    );
    Ok(Redirect::to(&format!("/issues/{issue_id}")))
}

pub async fn unlink_report(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path((issue_id, report_id)): Path<(IssueId, ReportId)>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    state
        .database
        .unlink_report_from_issue(issue_id, report_id, session.github_id)
        .await?;

    tracing::info!(event = "report.update_issue", %report_id, from = %issue_id, to = "none", actor = session.login);
    Ok(Redirect::to(&format!("/issues/{issue_id}")))
}

#[derive(Deserialize)]
pub struct RejectIssueForm {
    csrf: String,
    report_action: String,
}

pub async fn reject(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(issue_id): Path<IssueId>,
    Form(form): Form<RejectIssueForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let report_action = form
        .report_action
        .parse::<IssueReportAction>()
        .map_err(|_| AppError::InvalidRequest("Invalid report action"))?;
    let reports_updated = state
        .database
        .reject_issue(issue_id, session.github_id, report_action)
        .await?;

    tracing::warn!(
        event = "issue.update_state",
        %issue_id,
        to = %IssueState::Rejected,
        report_action = %report_action,
        reports_updated,
        actor = session.login,
    );
    Ok(Redirect::to(&format!("/issues/{issue_id}")))
}

#[derive(Deserialize)]
pub struct ReplaceGithubLinkForm {
    csrf: String,
    github_url: String,
}

pub async fn replace_github_link(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(issue_id): Path<IssueId>,
    Form(form): Form<ReplaceGithubLinkForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let configuration = state.database.configuration().await?;
    let number = issue_number_from_url(&form.github_url, &configuration.github.repository)?;
    let token = session.github_access_token(&state)?;
    let replacement = state
        .github
        .issue(&token, &configuration.github.repository, number)
        .await?;
    state
        .database
        .replace_github_issue(
            issue_id,
            &configuration.github.repository,
            &replacement,
            session.github_id,
        )
        .await?;

    tracing::info!(event = "issue.update_github_link", %issue_id, github_number = number);
    Ok(Redirect::to(&format!("/issues/{issue_id}")))
}

pub async fn create_replacement(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Path(issue_id): Path<IssueId>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;
    let details = state
        .database
        .issue_details(issue_id)
        .await?
        .ok_or(AppError::NotFound("Issue not found"))?;
    if !details.issue.github_state.is_unreachable() {
        return Err(AppError::Conflict("Current GitHub issue is still available"));
    }

    let configuration = state.database.configuration().await?;
    let token = session.github_access_token(&state)?;
    let replacement = state
        .github
        .create_issue(
            &token,
            &configuration.github.repository,
            &details.issue.title,
            &details.issue.description,
            &[],
        )
        .await?;
    state
        .database
        .replace_github_issue(
            issue_id,
            &configuration.github.repository,
            &replacement,
            session.github_id,
        )
        .await
        .map_err(|error| {
            tracing::error!(
                event = "issue.replace_tracking_failed",
                github_url = replacement.html_url,
                ?error,
            );
            error
        })?;

    tracing::info!(event = "issue.update_github_link", %issue_id, github_number = replacement.number);
    Ok(Redirect::to(&format!("/issues/{issue_id}")))
}

fn issue_number_from_url(url: &str, repository: &str) -> Result<i64> {
    let url = reqwest::Url::parse(url).map_err(|_| AppError::InvalidRequest("Enter a GitHub issue URL"))?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return Err(AppError::InvalidRequest("Enter a GitHub issue URL"));
    }

    let segments = url
        .path_segments()
        .ok_or(AppError::InvalidRequest("Enter a GitHub issue URL"))?
        .collect::<Vec<_>>();
    if segments.len() != 4
        || !format!("{}/{}", segments[0], segments[1]).eq_ignore_ascii_case(repository)
        || segments[2] != "issues"
    {
        return Err(AppError::InvalidRequest("Issue is not in the configured repository"));
    }

    let number = segments[3]
        .parse::<i64>()
        .map_err(|_| AppError::InvalidRequest("Enter a GitHub issue URL"))?;
    if number < 1 {
        return Err(AppError::InvalidRequest("Enter a GitHub issue URL"));
    }
    Ok(number)
}
