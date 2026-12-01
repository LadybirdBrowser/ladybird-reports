use askama::Template;
use axum::{
    Extension, Form,
    extract::{Query, State},
    http::StatusCode,
    response::Redirect,
};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Deserialize;

use crate::{
    domain::{
        AuditAction, AuditEntity, FieldDefinition, FieldKind, RuntimeConfiguration, SETTING_DEFINITIONS,
        SettingDefinition,
    },
    error::{AppError, Result},
    infrastructure::database::{AuditEvent, Release},
};

use super::super::{
    AdminState, TemplateResponse,
    authentication::Navigation,
    session::Session,
    templates::{Timestamp, display_timestamp},
};

#[derive(Template)]
#[template(path = "settings/show.html")]
pub struct SettingsTemplate {
    navigation: Option<Navigation>,
    asset_version: &'static str,
    configuration: String,
    updated_at: DateTime<Utc>,
    fields: Vec<FieldDefinition>,
    setting_definitions: &'static [SettingDefinition],
    releases: Vec<ReleaseView>,
    /// What the form for adding a release starts with, since a release is usually added as it is published.
    now: String,
}

pub struct ReleaseView {
    version: String,
    published_at: String,
    /// Set when an issue's Fixed in names the release, which can't be removed then.
    fixed_issues: Option<FixedIssuesLink>,
}

/// A link to an issue whose Fixed in names a release, worded for how many issues do.
pub struct FixedIssuesLink {
    url: String,
    label: String,
}

impl ReleaseView {
    fn new(release: Release) -> Self {
        let fixed_issues = release
            .fixed_issue_id
            .zip(release.fixed_issue_number)
            .map(|(id, number)| FixedIssuesLink {
                url: format!("/issues/{id}"),
                label: match release.fixed_issue_count {
                    1 => format!("issue #{number}"),
                    count => format!("{count} issues"),
                },
            });

        Self {
            version: release.version,
            published_at: datetime_input_value(release.published_at),
            fixed_issues,
        }
    }
}

#[derive(Template)]
#[template(path = "settings/operations.html")]
pub struct OperationsTemplate {
    navigation: Option<Navigation>,
    asset_version: &'static str,
    events: Vec<EventView>,
    next_page: Option<String>,
}

#[derive(Template)]
#[template(path = "settings/_operations_list.html")]
pub struct OperationsListTemplate {
    events: Vec<EventView>,
    next_page: Option<String>,
}

pub struct EventView {
    action: String,
    actor: String,
    target_label: Option<String>,
    target_url: Option<String>,
    details: String,
    created_at: Timestamp,
}

pub async fn show(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
) -> Result<TemplateResponse<SettingsTemplate>> {
    let configuration = state.database.configuration_record().await?;
    let configuration_json = serde_json::to_string_pretty(&configuration.value).map_err(AppError::internal)?;

    Ok(TemplateResponse(SettingsTemplate {
        navigation: Some(Navigation::for_session(&state, &session)),
        asset_version: super::assets::asset_version(),
        configuration: configuration_json,
        updated_at: configuration.updated_at,
        fields: state.database.field_definitions().await?,
        setting_definitions: SETTING_DEFINITIONS,
        releases: state
            .database
            .releases()
            .await?
            .into_iter()
            .map(ReleaseView::new)
            .collect(),
        now: datetime_input_value(Utc::now()),
    }))
}

#[derive(Deserialize)]
pub struct ConfigurationForm {
    csrf: String,
    configuration: String,
}

pub async fn update(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Form(form): Form<ConfigurationForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;

    let configuration: RuntimeConfiguration = serde_json::from_str(&form.configuration)
        .map_err(|_| AppError::InvalidRequest("Invalid configuration JSON"))?;

    state
        .database
        .update_configuration(&configuration, session.github_id)
        .await?;

    tracing::info!(event = "configuration.update", actor = session.login,);

    Ok(Redirect::to("/settings"))
}

#[derive(Deserialize)]
pub struct FieldDefinitionForm {
    csrf: String,
    key: String,
    label: String,
    kind: String,
}

pub async fn update_field(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Form(form): Form<FieldDefinitionForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;

    let kind = FieldKind::parse(&form.kind).ok_or(AppError::InvalidRequest("Invalid field type"))?;
    state
        .database
        .upsert_field_definition(&form.key, &form.label, &kind, session.github_id)
        .await?;

    tracing::info!(
        event = "field_definition.update",
        field_key = form.key,
        actor = session.login,
    );

    Ok(Redirect::to("/settings"))
}

#[derive(Deserialize)]
pub struct FieldOrderForm {
    csrf: String,
    keys: String,
}

pub async fn reorder_fields(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Form(form): Form<FieldOrderForm>,
) -> Result<StatusCode> {
    session.verify_csrf(&form.csrf)?;

    let keys = form
        .keys
        .split(',')
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();

    state
        .database
        .reorder_field_definitions(&keys, session.github_id)
        .await?;

    tracing::info!(
        event = "field_definitions.reorder",
        field_count = keys.len(),
        actor = session.login,
    );

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct ReleaseForm {
    csrf: String,
    version: String,
    published_at: String,
}

pub async fn add_release(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Form(form): Form<ReleaseForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;

    let version = form.version.trim();
    let published_at = parse_datetime_input(&form.published_at)?;
    let linked = state
        .database
        .add_release(version, published_at, session.github_id)
        .await?;

    tracing::info!(event = "release.create", version, linked, actor = session.login);
    Ok(Redirect::to("/settings#releases"))
}

pub async fn update_release(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Form(form): Form<ReleaseForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;

    let published_at = parse_datetime_input(&form.published_at)?;
    let linked = state
        .database
        .update_release(&form.version, published_at, session.github_id)
        .await?;

    tracing::info!(
        event = "release.update",
        version = form.version,
        linked,
        actor = session.login
    );
    Ok(Redirect::to("/settings#releases"))
}

#[derive(Deserialize)]
pub struct RemoveReleaseForm {
    csrf: String,
    version: String,
}

pub async fn remove_release(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
    Form(form): Form<RemoveReleaseForm>,
) -> Result<Redirect> {
    session.verify_csrf(&form.csrf)?;

    state.database.remove_release(&form.version, session.github_id).await?;

    tracing::info!(event = "release.delete", version = form.version, actor = session.login);
    Ok(Redirect::to("/settings#releases"))
}

/// The value of a `datetime-local` input, which has no time zone: the Settings page shows release times in UTC.
fn datetime_input_value(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%S").to_string()
}

fn parse_datetime_input(text: &str) -> Result<DateTime<Utc>> {
    // A browser leaves out the seconds when they are zero.
    ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"]
        .into_iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
        .map(|time| time.and_utc())
        .ok_or(AppError::InvalidRequest("Invalid release time"))
}

const OPERATIONS_PAGE_SIZE: usize = 100;

#[derive(Deserialize)]
pub struct OperationsQuery {
    before_id: Option<i64>,
}

pub async fn operations(
    State(state): State<AdminState>,
    Extension(session): Extension<Session>,
) -> Result<TemplateResponse<OperationsTemplate>> {
    let list = load_operations(&state, None).await?;

    Ok(TemplateResponse(OperationsTemplate {
        navigation: Some(Navigation::for_session(&state, &session)),
        asset_version: super::assets::asset_version(),
        events: list.events,
        next_page: list.next_page,
    }))
}

pub async fn operations_list(
    State(state): State<AdminState>,
    Query(query): Query<OperationsQuery>,
) -> Result<TemplateResponse<OperationsListTemplate>> {
    Ok(TemplateResponse(load_operations(&state, query.before_id).await?))
}

async fn load_operations(state: &AdminState, before_id: Option<i64>) -> Result<OperationsListTemplate> {
    // One extra row tells us whether another page exists without a count query.
    let mut events = state
        .database
        .operations_page(before_id, OPERATIONS_PAGE_SIZE as i64 + 1)
        .await?;
    let has_more = events.len() > OPERATIONS_PAGE_SIZE;
    events.truncate(OPERATIONS_PAGE_SIZE);

    let next_page = events
        .last()
        .filter(|_| has_more)
        .map(|last| format!("/api/operations-list?before_id={}", last.id));

    Ok(OperationsListTemplate {
        events: events.into_iter().map(event_view).collect(),
        next_page,
    })
}

fn event_view(event: AuditEvent) -> EventView {
    // Rows written by earlier releases may hold actions that no longer exist.
    let action = AuditAction::parse(&event.action);
    let target = event.entity_id.map(|id| {
        let identifier = id.to_string();
        let suffix = &identifier[identifier.len() - 8..];
        let (label, section) = match AuditEntity::of_stored_action(&event.action) {
            AuditEntity::Issue => (format!("Issue {suffix}"), "issues"),
            AuditEntity::Report => (format!("Report {suffix}"), "reports"),
        };
        let has_page = action.is_none_or(AuditAction::entity_has_page);

        (label, has_page.then(|| format!("/{section}/{id}")))
    });

    let actor = event
        .actor_login
        .or_else(|| denied_sign_in_login(action, &event.details))
        .unwrap_or_else(|| "system".into());

    EventView {
        action: event.action,
        actor,
        target_label: target.as_ref().map(|(label, _)| label.clone()),
        target_url: target.and_then(|(_, url)| url),
        details: event.details.to_string(),
        created_at: display_timestamp(event.created_at),
    }
}

/// A denied sign-in has no maintainer actor, so the account that tried to sign in is shown instead of "system".
fn denied_sign_in_login(action: Option<AuditAction>, details: &serde_json::Value) -> Option<String> {
    if action != Some(AuditAction::SessionDenied) {
        return None;
    }

    details.get("login")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::domain::IssueId;

    #[test]
    fn release_times_round_trip_through_the_input_in_utc() {
        let time = Utc.with_ymd_and_hms(2026, 11, 30, 2, 6, 48).unwrap();
        assert_eq!(datetime_input_value(time), "2026-11-30T02:06:48");
        assert_eq!(parse_datetime_input("2026-11-30T02:06:48").unwrap(), time);
        assert_eq!(
            parse_datetime_input("2026-11-30T02:06").unwrap(),
            Utc.with_ymd_and_hms(2026, 11, 30, 2, 6, 0).unwrap()
        );
        assert!(parse_datetime_input("30/11/2026 02:06").is_err());
    }

    #[test]
    fn a_release_that_issues_name_links_to_one_of_them() {
        let release = |count, issue: Option<IssueId>| Release {
            version: "2026.48.1".into(),
            published_at: Utc.with_ymd_and_hms(2026, 11, 28, 23, 14, 59).unwrap(),
            fixed_issue_count: count,
            fixed_issue_id: issue,
            fixed_issue_number: issue.map(|_| 5000),
        };
        let issue = IssueId::new();

        assert!(ReleaseView::new(release(0, None)).fixed_issues.is_none());
        let one = ReleaseView::new(release(1, Some(issue))).fixed_issues.unwrap();
        assert_eq!(one.label, "issue #5000");
        assert_eq!(one.url, format!("/issues/{issue}"));
        let several = ReleaseView::new(release(3, Some(issue))).fixed_issues.unwrap();
        assert_eq!(several.label, "3 issues");
        assert_eq!(several.url, format!("/issues/{issue}"));
    }
}
