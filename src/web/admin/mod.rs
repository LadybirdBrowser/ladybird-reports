mod authentication;
mod filter_bar;
mod handlers;
mod session;
mod templates;

use std::sync::Arc;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware,
    routing::{get, post},
};
use tower_http::compression::CompressionLayer;

use crate::infrastructure::{
    SecretCipher, attachments::FileAttachmentStore, database::AdminDatabase, github::GithubClient,
};

pub use filter_bar::{FilterBar, FilterOption, FilterPill};
pub use templates::TemplateResponse;

#[derive(Clone)]
pub struct AdminState {
    pub database: AdminDatabase,
    pub attachments: FileAttachmentStore,
    pub github: GithubClient,
    pub github_webhook_secret: Option<Arc<str>>,
    pub secret_cipher: SecretCipher,
    pub bootstrap_reporting_database_url: Option<Arc<str>>,
}

pub fn router(state: AdminState) -> Router {
    let authenticated = Router::new()
        .route("/", get(handlers::reports::index))
        .route("/reports/{id}", get(handlers::reports::show))
        .route("/api/reports/{id}", get(handlers::reports::json_show))
        .route("/api/report-options", get(handlers::reports::search_options))
        .route("/api/report-list", get(handlers::reports::list))
        .route("/api/reports", get(handlers::reports::json_list))
        .route(
            "/api/report-search-completions",
            get(handlers::reports::search_completions),
        )
        .route("/api/issue-options", get(handlers::github::issue_options))
        .route("/api/fix-options", get(handlers::github::fix_options))
        .route("/api/signatures/new", get(handlers::signatures::new_in_version))
        .route("/reports/{id}/block-ip", post(handlers::reports::block_ip))
        .route("/reports/{id}/unblock-ip", post(handlers::reports::unblock_ip))
        .route("/reports/bulk", post(handlers::reports::bulk_action))
        .route("/reports/{report_id}/issue", post(handlers::reports::assign_to_issue))
        .route("/reports/{report_id}/fix", post(handlers::reports::resolve_with_fix))
        .route(
            "/reports/{report_id}/unlink",
            post(handlers::reports::unlink_from_issue),
        )
        .route("/reports/{report_id}/state", post(handlers::reports::set_state))
        .route("/reports/{report_id}/reject", post(handlers::reports::reject))
        // Compressed in transit like any text, which the pages of the admin are not: they carry tokens next to
        // content that a visitor can choose.
        .route(
            "/attachments/{id}",
            get(handlers::reports::attachment).layer(CompressionLayer::new()),
        )
        .route("/github-assets/{id}", get(handlers::issues::github_image))
        .route("/reports/{id}/shares", post(handlers::shares::create))
        .route("/issues", get(handlers::issues::index))
        .route("/api/issue-list", get(handlers::issues::list))
        .route(
            "/api/issue-search-completions",
            get(handlers::issues::search_completions),
        )
        .route("/reports/{id}/issues", post(handlers::issues::create_from_report))
        .route("/issues/{id}", get(handlers::issues::show))
        .route("/issues/{id}/reject", post(handlers::issues::reject))
        .route("/issues/{id}/fixed-in", post(handlers::issues::set_fixed_in))
        .route("/issues/{id}/regressions", post(handlers::issues::reopen_as_regression))
        .route(
            "/issues/{id}/reports/{report_id}/unlink",
            post(handlers::issues::unlink_report),
        )
        .route("/issues/{id}/github", post(handlers::issues::replace_github_link))
        .route("/issues/{id}/github/new", post(handlers::issues::create_replacement))
        .route("/settings", get(handlers::settings::show))
        .route("/settings", post(handlers::settings::update))
        .route("/settings/fields", post(handlers::settings::update_field))
        .route("/settings/fields/order", post(handlers::settings::reorder_fields))
        .route("/settings/releases", post(handlers::settings::add_release))
        .route("/settings/releases/update", post(handlers::settings::update_release))
        .route("/settings/releases/remove", post(handlers::settings::remove_release))
        .route("/operations", get(handlers::settings::operations))
        .route("/api/operations-list", get(handlers::settings::operations_list))
        .route("/logout", post(authentication::logout))
        .route_layer(middleware::from_fn_with_state(state.clone(), session::require_session));

    let routes = Router::new()
        .merge(authenticated)
        .route("/login", get(authentication::login))
        .route("/auth/github", get(authentication::start_github_login))
        .route("/auth/callback", get(authentication::github_callback))
        .route(
            "/webhooks/github",
            post(handlers::github_webhook::receive).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        // Opened without a session: the token in the address is the permission.
        .route("/share/{token}", get(handlers::shares::shared_report))
        .route(
            "/share/{token}/attachments/{attachment_id}",
            get(handlers::shares::shared_attachment).layer(CompressionLayer::new()),
        )
        .route("/assets/{name}", get(handlers::assets::unversioned_asset))
        .route("/assets/{version}/{name}", get(handlers::assets::versioned_asset))
        .route("/health/live", get(handlers::assets::live))
        .route("/health/ready", get(handlers::assets::ready))
        .layer(middleware::from_fn(super::admin_response_headers));

    super::with_observability(routes).with_state(state)
}
