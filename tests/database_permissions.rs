use std::{net::SocketAddr, sync::Arc};

use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header::CONTENT_TYPE},
};
use chrono::{Duration, TimeZone, Utc};
use ladybird_reports::{
    application::{
        ReportIngestionService, backfill_failure_reasons, check_stored_reports, fold_earlier_repeats, run_stack_indexer,
    },
    domain::{
        AttachmentManifest, AttachmentMediaType, AuditAction, DiagnosticField, FieldKind, FieldValue, GithubLinkState,
        GithubSyncSource, IssueId, IssueReportAction, IssueSearch, IssueState, ReportFix, ReportFixKind, ReportId,
        ReportKind, ReportManifest, ReportState, ReportStateAction, STACK_SIGNATURE_VERSION, StorageState,
        SubmissionId, UploadId, proof_is_valid, sha256_hex,
    },
    infrastructure::{
        SecretCipher,
        attachments::FileAttachmentStore,
        database::{AdminDatabase, IngestDatabase, NewSession, ReportQuery, initialize_database},
        github::{GithubIssue, GithubIssueState},
    },
    web::public::{PublicState, router},
};
use sqlx::postgres::{PgListener, PgPoolOptions};
use tower::ServiceExt;

#[tokio::test]
async fn generated_reporting_role_has_only_the_ingestion_surface() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("ladybird_reports=debug")
        .try_init();

    let Some(admin_url) = std::env::var("TEST_ADMIN_DATABASE_URL").ok() else {
        eprintln!("skipping PostgreSQL permission test: TEST_ADMIN_DATABASE_URL is unset");
        return;
    };

    let cipher = SecretCipher::new([19; 32]);
    let (admin_pool, bootstrap) = initialize_database(&admin_url, None, &cipher)
        .await
        .expect("initialize database");
    let mut stack_index_listener = PgListener::connect_with(&admin_pool)
        .await
        .expect("connect stack index listener");
    stack_index_listener
        .listen(STACK_INDEX_CHANNEL)
        .await
        .expect("listen for stack index work");
    let obsolete_report_columns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns
         WHERE (table_name = 'reports'
                AND column_name IN ('deleted_at', 'hidden_at', 'confirmed_at', 'assigned_at'))
            OR (table_name = 'attachments' AND column_name = 'deleted_at')",
    )
    .fetch_one(&admin_pool)
    .await
    .expect("inspect report schema");
    assert_eq!(obsolete_report_columns, 0);
    let reporting_url = bootstrap
        .generated_reporting_database_url
        .expect("reporting role was generated");
    let reporting_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&reporting_url)
        .await
        .expect("connect with generated reporting role");

    let reporting_configuration: serde_json::Value = sqlx::query_scalar("SELECT reporting_runtime_configuration()")
        .fetch_one(&reporting_pool)
        .await
        .expect("reporting role reads its runtime configuration projection");
    assert!(reporting_configuration.get("limits").is_some());
    assert!(reporting_configuration.get("discord").is_none());
    assert!(
        reporting_configuration.get("audit").is_none(),
        "administrative settings stay out of the ingestion projection"
    );

    assert!(
        sqlx::query("SELECT value FROM runtime_configuration")
            .execute(&reporting_pool)
            .await
            .is_err(),
        "reporting role must not read configuration secrets directly"
    );

    let configured: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM field_definitions)")
        .fetch_one(&reporting_pool)
        .await
        .expect("reporting role reads field definitions");
    assert!(configured);

    let signal_number_kind: String =
        sqlx::query_scalar("SELECT kind FROM field_definitions WHERE key = 'signal_number'")
            .fetch_one(&reporting_pool)
            .await
            .expect("reporting role reads the numeric signal definition");
    assert_eq!(signal_number_kind, "number");

    // Exactly the allowlisted functions, none of them through PUBLIC: functions that later migrations add are closed
    // until someone opens them on purpose.
    let executable: Vec<String> = sqlx::query_scalar(
        "SELECT p.proname::text
         FROM pg_proc AS p
         JOIN pg_namespace AS n ON n.oid = p.pronamespace
         WHERE n.nspname = 'public'
            AND has_function_privilege(current_user, p.oid, 'EXECUTE')
         ORDER BY 1",
    )
    .fetch_all(&reporting_pool)
    .await
    .expect("list the functions the reporting role can execute");
    assert_eq!(
        executable,
        [
            "accept_report",
            "accept_stack_signature",
            "acquire_upload_lease",
            "configure_report_retention",
            "consume_rate_limit",
            "find_report_receipt",
            "issue_challenge",
            "mark_report_storage_ready",
            "pending_report_storage",
            "release_upload_lease",
            "reporting_runtime_configuration",
            "source_has_active_rate_limit",
            "staging_upload_is_referenced",
            "sweep_expired_ingestion_state",
        ]
    );

    assert!(
        sqlx::query("SELECT * FROM report_stack_signatures LIMIT 1")
            .execute(&reporting_pool)
            .await
            .is_err(),
        "reporting role cannot read derived stack signatures"
    );

    assert!(
        sqlx::query("SELECT * FROM reports LIMIT 1")
            .execute(&reporting_pool)
            .await
            .is_err(),
        "reporting role must not read reports directly"
    );
    assert!(
        sqlx::query(
            "INSERT INTO reports (
                id, submission_id, manifest_digest, kind, client_version,
                build, storage_state, staging_id
         )
             VALUES (
                '01a0a536-01d5-75ca-b634-044fcf62031d',
                '01a0a536-01d7-7cd4-b896-87f0f6ea6239',
                repeat('a', 64), 'web_compat', 'test', '', 'ready',
                '01a0a536-01da-727a-a015-ec57e365079a'
             )",
        )
        .execute(&reporting_pool)
        .await
        .is_err(),
        "reporting role must not insert reports directly"
    );

    assert!(
        sqlx::query(
            "INSERT INTO issues (
                id, title, github_number, github_url,
                github_repository
             )
             VALUES (
                '550e8400-e29b-41d4-a716-446655440000',
                'invalid identifier',
                9000,
                'https://github.com/LadybirdBrowser/ladybird/issues/9000',
                'LadybirdBrowser/ladybird'
             )",
        )
        .execute(&admin_pool)
        .await
        .is_err(),
        "database checks must reject UUID versions other than v7"
    );

    let (_, verified) = initialize_database(&admin_url, Some(&reporting_url), &cipher)
        .await
        .expect("verify configured reporting role");
    assert!(verified.generated_reporting_database_url.is_none());

    let pending_credentials: i64 = sqlx::query_scalar("SELECT count(*) FROM bootstrap_credentials")
        .fetch_one(&admin_pool)
        .await
        .expect("count bootstrap credentials");
    assert_eq!(pending_credentials, 0);

    sqlx::query(
        "UPDATE runtime_configuration
         SET value = jsonb_set(
            jsonb_set(value, '{proof_of_work,expected_work}', '1'),
            '{limits,minimum_free_storage_bytes}', '0'
         )",
    )
    .execute(&admin_pool)
    .await
    .expect("lower test-only proof and storage limits");

    let attachment_directory = tempfile::tempdir().expect("create attachment directory");
    let attachments = FileAttachmentStore::open(attachment_directory.path())
        .await
        .expect("open attachment store");
    let ingest_database = IngestDatabase::connect(&reporting_url)
        .await
        .expect("connect ingestion adapter");
    let ingestion = ReportIngestionService::new(ingest_database.clone(), attachments.clone(), [23; 32]);
    let attachment_bytes = b"Ladybird crash report, format 1\nProcess: WebContent\n";
    let manifest = ReportManifest {
        protocol: 1,
        submission_id: uuid::Builder::from_random_bytes(rand::random())
            .into_uuid()
            .try_into()
            .expect("a UUIDv4 is a valid submission ID"),
        kind: ReportKind::WebCompat,
        client_version: "integration-test".into(),
        build: "Debug ARM64".into(),
        fields: vec![
            DiagnosticField {
                key: "future-client-field".into(),
                value: FieldValue::Text("accepted but marked unknown".into()),
            },
            DiagnosticField {
                key: "stack".into(),
                value: FieldValue::StackTrace("#0 0x1 Web::Box::paint()\n#1 0x2 Web::paint()".into()),
            },
            DiagnosticField {
                key: "platform_features".into(),
                value: serde_json::from_value(serde_json::json!({
                    "type": "platform_features",
                    "value": [{ "id": "gpu_painting", "state": "Enabled", "added_later": true }],
                }))
                .expect("platform features field"),
            },
        ],
        attachments: vec![AttachmentManifest {
            id: String::from("diagnostics")
                .try_into()
                .expect("valid attachment reference"),
            name: "crash-diagnostics.txt".into(),
            media_type: AttachmentMediaType::PlainText,
            size: attachment_bytes.len() as u64,
            sha256: sha256_hex(attachment_bytes),
        }],
    };
    let application = router(PublicState {
        ingestion: ingestion.clone(),
        database: ingest_database.clone(),
        client_address_key: Arc::new([29; 32]),
    });
    let peer = ConnectInfo("127.0.0.1:12345".parse::<SocketAddr>().unwrap());
    let prepared = prepare_report(&application, &admin_pool, peer, &manifest).await;
    let manifest_digest = sha256_hex(&prepared.manifest_bytes);
    let (status, receipt) = post_report(&application, &admin_pool, &prepared, attachment_bytes).await;
    assert_eq!(status, StatusCode::OK);
    let report_id = receipt.expect("report receipt");

    let admin_database = AdminDatabase::from_pool(admin_pool.clone());
    // Nothing shows the report until the admin service has checked that its source did not send it before.
    assert!(
        admin_database
            .report_details(report_id)
            .await
            .expect("read stored report")
            .is_none()
    );
    assert_eq!(
        check_stored_reports(&admin_database, &attachments)
            .await
            .expect("check stored reports"),
        1
    );
    let oauth_state_hash = "1".repeat(64);
    let requested_report = "/reports/01a0a536-01cd-7ac7-a3cf-ae6a2d5030e5?source=discord";
    admin_database
        .store_oauth_state(&oauth_state_hash, requested_report)
        .await
        .expect("store requested URL with sign-in state");
    assert_eq!(
        admin_database
            .consume_oauth_state(&oauth_state_hash)
            .await
            .expect("consume sign-in state"),
        Some(requested_report.to_owned())
    );
    assert_eq!(
        admin_database
            .consume_oauth_state(&oauth_state_hash)
            .await
            .expect("check one-time sign-in state"),
        None
    );
    let report = admin_database
        .report_details(report_id)
        .await
        .expect("read report as administrator")
        .expect("accepted report exists");
    assert_eq!(report.report.client_version, "integration-test");
    assert_eq!(report.fields.len(), 3);
    let platform_features = report
        .fields
        .iter()
        .find(|field| field.key == "platform_features")
        .expect("platform features are stored");
    assert_eq!(platform_features.kind, FieldKind::PlatformFeatures);
    assert_eq!(platform_features.current_kind, Some(FieldKind::PlatformFeatures));
    assert_eq!(platform_features.value[0]["added_later"], true);
    assert_eq!(report.attachments.len(), 1);
    let stored_attachment = &report.attachments[0];
    assert_eq!(
        stored_attachment.storage_key,
        format!("reports/{report_id}/{}", stored_attachment.id)
    );
    assert_eq!(
        attachments
            .read(&stored_attachment.storage_key)
            .await
            .expect("read stored attachment"),
        attachment_bytes
    );
    // Text is stored compressed, while the size and digest on record are those of what was uploaded.
    let on_disk = std::fs::read(
        attachments
            .report_directory(report_id)
            .join(stored_attachment.id.to_string()),
    )
    .expect("read stored attachment file");
    assert!(on_disk.starts_with(&[0x1f, 0x8b]), "stored as gzip");
    assert_ne!(on_disk, attachment_bytes);
    assert_eq!(stored_attachment.size, attachment_bytes.len() as i64);
    let recorded_digest: String = sqlx::query_scalar("SELECT sha256 FROM attachments WHERE id = $1")
        .bind(stored_attachment.id)
        .fetch_one(&admin_pool)
        .await
        .expect("read attachment digest");
    assert_eq!(recorded_digest, sha256_hex(attachment_bytes));
    let client_reference: String = sqlx::query_scalar("SELECT client_reference FROM attachments WHERE id = $1")
        .bind(stored_attachment.id)
        .fetch_one(&admin_pool)
        .await
        .expect("read attachment reference");
    assert_eq!(client_reference, "diagnostics");
    assert!(report.fields.iter().any(|field| !field.recognized_at_submission));
    assert!(report.report.has_submission_source);
    assert!(!report.report.submission_source_is_blocked);
    assert!(report.report.expires_at.is_some());

    // The stack trace was signed while the report was accepted; the indexer only matches it.
    let unmatched = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT fingerprint IS NOT NULL AND matched_at IS NULL
             FROM report_stack_signatures WHERE report_id = $1",
        )
        .bind(report_id)
        .fetch_one(&admin_pool)
        .await
        .expect("read the signature stored with the report")
    };
    assert!(unmatched().await);

    // The report list tells which reports share a signature.
    let listed = admin_database
        .list_reports(&ReportQuery::default())
        .await
        .expect("list reports");
    assert!(
        listed
            .iter()
            .find(|listed| listed.id == report_id)
            .is_some_and(|listed| listed.signature.is_some())
    );
    admin_database
        .index_pending_stack_traces()
        .await
        .expect("match the signature");
    assert!(!unmatched().await);

    // The accept_report SQL function spells this action out as text.
    let submitted_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = $1 AND entity_id = $2")
            .bind(AuditAction::ReportSubmitted)
            .bind(report.report.id.0)
            .fetch_one(&admin_pool)
            .await
            .expect("count report submission audit events");
    assert_eq!(submitted_events, 1);

    // Becoming ready announces the report to the stack indexer; changing a field definition announces that any report
    // may need another look.
    wait_for_stack_index_notification(&mut stack_index_listener, &report.report.id.to_string()).await;
    sqlx::query("UPDATE field_definitions SET kind = kind WHERE key = 'stack'")
        .execute(&admin_pool)
        .await
        .expect("touch a field definition");
    wait_for_stack_index_notification(&mut stack_index_listener, "").await;

    assert_repeated_submissions_are_folded(&application, &admin_pool, &admin_database, &attachments).await;

    // Each text enum mirrors a CHECK constraint; they must list the same values.
    assert_constraint_values(&admin_pool, "reports_state_valid", ReportState::ALL).await;
    assert_constraint_values(&admin_pool, "issues_state_valid", IssueState::ALL).await;
    assert_constraint_values(&admin_pool, "issues_github_state_check", GithubLinkState::ALL).await;
    assert_constraint_values(&admin_pool, "reports_storage_state_check", StorageState::ALL).await;
    assert_constraint_values(&admin_pool, "reports_kind_check", ReportKind::ALL).await;
    assert_constraint_values(&admin_pool, "reports_fix_kind_valid", ReportFixKind::ALL).await;
    assert_constraint_values(&admin_pool, "report_fields_kind_check", FieldKind::ALL).await;
    assert_constraint_values(&admin_pool, "field_definitions_kind_check", FieldKind::ALL).await;
    assert!(report.events.iter().any(|event| event.action == "report.submitted"));

    sqlx::query("INSERT INTO maintainers (github_id, login) VALUES (999, 'integration-test')")
        .execute(&admin_pool)
        .await
        .expect("create maintainer for moderation action");

    let configuration = admin_database
        .configuration()
        .await
        .expect("load runtime configuration");
    assert_eq!(configuration.github.membership_recheck_seconds, 30 * 60);
    assert_eq!(configuration.session_lifetime_seconds, 24 * 60 * 60);
    assert_eq!(configuration.github.token_refresh_before_seconds, 15 * 60);
    assert_eq!(configuration.audit.denied_sign_in_window_seconds, 10 * 60);
    let stored_window: Option<i64> = sqlx::query_scalar(
        "SELECT (value->'audit'->>'denied_sign_in_window_seconds')::bigint
         FROM runtime_configuration",
    )
    .fetch_one(&admin_pool)
    .await
    .expect("read stored denied sign-in window");
    assert_eq!(stored_window, Some(600), "the migration backfills the setting");
    let original_team = configuration.github.authorization_team.clone();

    let integration_session_hash = "9".repeat(64);
    admin_database
        .create_session(new_session(&original_team, &integration_session_hash))
        .await
        .expect("create audited session");
    admin_database
        .delete_session(&integration_session_hash, 999)
        .await
        .expect("delete audited session");

    let session_audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM audit_events
         WHERE actor = 999
            AND action IN ('session.signed_in', 'session.signed_out')",
    )
    .fetch_one(&admin_pool)
    .await
    .expect("count session audit events");
    assert_eq!(session_audit_count, 2);

    // Background verification picks one session per person, and only when one of their sessions has an old check.
    let verified_session_hash = "8".repeat(64);
    let second_session_hash = "7".repeat(64);
    for hash in [&verified_session_hash, &second_session_hash] {
        admin_database
            .create_session(new_session(&original_team, hash))
            .await
            .expect("create session to verify");
    }
    let due = |verified_before: Duration| {
        let admin_database = admin_database.clone();
        async move {
            admin_database
                .due_session_per_user(verified_before)
                .await
                .expect("list sessions due for verification")
                .into_iter()
                .filter(|session| session.github_id == 999)
                .count()
        }
    };
    assert_eq!(due(Duration::hours(1)).await, 0, "just verified");
    sqlx::query(
        "UPDATE sessions SET membership_verified_at = now() - interval '2 hours'
         WHERE token_hash = $1",
    )
    .bind(&verified_session_hash)
    .execute(&admin_pool)
    .await
    .expect("age the membership check of one session");
    assert_eq!(
        due(Duration::hours(1)).await,
        1,
        "one session of two is stale, and the person is listed once"
    );
    admin_database
        .refresh_membership_verification_for_user(999)
        .await
        .expect("verify the person");
    assert_eq!(due(Duration::hours(1)).await, 0, "verified again");
    let unverified: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sessions
         WHERE github_id = 999 AND membership_verified_at < now() - interval '1 minute'",
    )
    .fetch_one(&admin_pool)
    .await
    .expect("count stale sessions");
    assert_eq!(unverified, 0, "all of their sessions are verified");
    admin_database
        .delete_session(&second_session_hash, 999)
        .await
        .expect("delete second session");
    admin_database
        .delete_session(&verified_session_hash, 999)
        .await
        .expect("delete verified session");

    // A denied account is not a maintainer, so it is recorded without an actor, and repeated denials of the same
    // account do not flood the log.
    sqlx::query("DELETE FROM audit_events WHERE action = 'session.denied'")
        .execute(&admin_pool)
        .await
        .expect("clear denied sign-in events");
    for _ in 0..3 {
        admin_database
            .record_denied_sign_in(424_242, "outsider", 600)
            .await
            .expect("record denied sign-in");
    }
    admin_database
        .record_denied_sign_in(424_243, "another-outsider", 600)
        .await
        .expect("record denied sign-in for another account");

    let denied: Vec<(Option<i64>, String)> = sqlx::query_as(
        "SELECT actor, details->>'login'
         FROM audit_events
         WHERE action = 'session.denied'
         ORDER BY id",
    )
    .fetch_all(&admin_pool)
    .await
    .expect("read denied sign-in events");
    assert_eq!(
        denied,
        vec![(None, "outsider".to_owned()), (None, "another-outsider".to_owned()),]
    );

    sqlx::query(
        "UPDATE audit_events
         SET created_at = now() - interval '11 minutes'
         WHERE action = 'session.denied'",
    )
    .execute(&admin_pool)
    .await
    .expect("age denied sign-in events");
    admin_database
        .record_denied_sign_in(424_242, "outsider", 600)
        .await
        .expect("record denied sign-in after the window");
    let denied_count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'session.denied'")
        .fetch_one(&admin_pool)
        .await
        .expect("count denied sign-in events");
    assert_eq!(denied_count, 3);

    // The window is configurable: a shorter one lets a repeat through sooner, and zero records every denial.
    sqlx::query(
        "UPDATE audit_events
         SET created_at = now() - interval '90 seconds'
         WHERE action = 'session.denied'",
    )
    .execute(&admin_pool)
    .await
    .expect("age denied sign-in events");
    admin_database
        .record_denied_sign_in(424_242, "outsider", 600)
        .await
        .expect("record denied sign-in inside a long window");
    assert_eq!(count_denied_sign_ins(&admin_pool).await, 3);
    admin_database
        .record_denied_sign_in(424_242, "outsider", 60)
        .await
        .expect("record denied sign-in outside a short window");
    assert_eq!(count_denied_sign_ins(&admin_pool).await, 4);
    for _ in 0..2 {
        admin_database
            .record_denied_sign_in(424_242, "outsider", 0)
            .await
            .expect("record denied sign-in without throttling");
    }
    assert_eq!(count_denied_sign_ins(&admin_pool).await, 6);

    let team_change_session_hash = "8".repeat(64);
    admin_database
        .create_session(NewSession {
            encrypted_refresh_token: Some("encrypted-refresh-token"),
            access_token_expires_at: Some(Utc::now() + Duration::hours(8)),
            refresh_token_expires_at: Some(Utc::now() + Duration::days(180)),
            ..new_session(&original_team, &team_change_session_hash)
        })
        .await
        .expect("create session under original team policy");
    assert!(
        admin_database
            .extend_session(&team_change_session_hash, Duration::hours(24))
            .await
            .expect("extend active session")
    );
    let extended_lifetime: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - now())::double precision
         FROM sessions WHERE token_hash = $1",
    )
    .bind(&team_change_session_hash)
    .fetch_one(&admin_pool)
    .await
    .expect("read extended session expiry");
    assert!(extended_lifetime > 23.0 * 60.0 * 60.0);

    let mut configuration = Arc::unwrap_or_clone(
        admin_database
            .configuration()
            .await
            .expect("load runtime configuration"),
    );
    let admin_listener = admin_database
        .start_configuration_cache()
        .await
        .expect("start admin configuration listener");
    let reporting_listener = ingest_database
        .start_configuration_cache()
        .await
        .expect("start reporting configuration listener");
    configuration.github.authorization_team = "ExampleOrg/reports-reviewers".into();
    admin_database
        .update_configuration(&configuration, 999)
        .await
        .expect("change access team");
    assert!(
        admin_database
            .find_session(&team_change_session_hash)
            .await
            .expect("look up former session")
            .is_none(),
        "changing the access team must revoke previously verified sessions"
    );
    assert_eq!(
        admin_database
            .configuration()
            .await
            .expect("load updated configuration")
            .github
            .authorization_team,
        "ExampleOrg/reports-reviewers"
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if ingest_database
                .configuration()
                .await
                .expect("read cached reporting configuration")
                .github
                .authorization_team
                == "ExampleOrg/reports-reviewers"
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("reporting process received configuration notification");
    assert!(
        admin_database
            .create_session(new_session(&original_team, &"7".repeat(64)))
            .await
            .is_err(),
        "a login verified under the old team must be rejected"
    );
    configuration.github.authorization_team = original_team;
    admin_database
        .update_configuration(&configuration, 999)
        .await
        .expect("restore access team for browser tests");
    admin_listener.abort();
    reporting_listener.abort();

    attachments
        .remove_report(report_id)
        .await
        .expect("remove expired report files");
    admin_database
        .block_report_source(report_id, 999, false)
        .await
        .expect("block report source");

    let blocked_challenge_request = post_challenge(peer, &manifest_digest);
    let blocked_challenge_response = application
        .clone()
        .oneshot(blocked_challenge_request)
        .await
        .expect("blocked challenge response");
    assert_eq!(blocked_challenge_response.status(), StatusCode::TOO_MANY_REQUESTS);

    admin_database
        .unblock_report_source(report_id, 999)
        .await
        .expect("unblock report source");

    let unblocked_challenge_request = post_challenge(peer, &manifest_digest);
    let unblocked_challenge_response = application
        .oneshot(unblocked_challenge_request)
        .await
        .expect("unblocked challenge response");
    assert_eq!(unblocked_challenge_response.status(), StatusCode::OK);

    sqlx::raw_sql(
        "UPDATE challenges SET expires_at = now() - interval '1 second';
         UPDATE rate_buckets SET expires_at = now() - interval '1 second';
         INSERT INTO oauth_states (state_hash, expires_at)
         VALUES (repeat('e', 64), now() - interval '1 second');
         INSERT INTO sessions (
            token_hash, github_id, encrypted_access_token, csrf_token, expires_at
         ) VALUES (
            repeat('f', 64), 999, 'expired-token', 'expired-csrf',
            now() - interval '1 second'
         )",
    )
    .execute(&admin_pool)
    .await
    .expect("create expired maintenance records");

    let ingestion_sweep = ingest_database
        .sweep_expired_state()
        .await
        .expect("sweep expired ingestion state");
    assert!(ingestion_sweep.challenges_deleted >= 2);
    assert!(ingestion_sweep.rate_buckets_deleted >= 1);

    // A link shares a report for 24 hours, then expires, and goes away with its report.
    assert!(
        sqlx::query("SELECT * FROM report_shares LIMIT 1")
            .execute(&reporting_pool)
            .await
            .is_err(),
        "reporting role cannot read share links"
    );
    let share_hash = ladybird_reports::infrastructure::hash_secret("integration-share-token");
    let expires_at = admin_database
        .create_report_share(report_id, 999, &share_hash)
        .await
        .expect("create share link");
    let lifetime = expires_at - chrono::Utc::now();
    assert!(
        lifetime > chrono::Duration::hours(23) && lifetime <= chrono::Duration::hours(24),
        "{lifetime}"
    );
    let opened = admin_database
        .open_report_share(&share_hash)
        .await
        .expect("open share link")
        .expect("a new link works");
    assert_eq!(opened.report_id, report_id);
    assert!(
        admin_database
            .open_report_share(&ladybird_reports::infrastructure::hash_secret("another token"))
            .await
            .expect("open unknown link")
            .is_none()
    );
    let use_count: i64 = sqlx::query_scalar("SELECT use_count FROM report_shares")
        .fetch_one(&admin_pool)
        .await
        .expect("read how often the link was opened");
    assert_eq!(use_count, 1);

    sqlx::query(
        "UPDATE report_shares
         SET created_at = now() - interval '25 hours', expires_at = now() - interval '1 hour'",
    )
    .execute(&admin_pool)
    .await
    .expect("expire the link");
    assert!(
        admin_database
            .open_report_share(&share_hash)
            .await
            .expect("open expired link")
            .is_none()
    );

    let share_actions: Vec<String> =
        sqlx::query_scalar("SELECT action FROM audit_events WHERE action LIKE 'report.share_%' ORDER BY id")
            .fetch_all(&admin_pool)
            .await
            .expect("read share audit events");
    assert_eq!(share_actions, ["report.share_create"]);
    admin_database
        .create_report_share(
            report_id,
            999,
            &ladybird_reports::infrastructure::hash_secret("share-until-purge"),
        )
        .await
        .expect("create a link that is still there when its report is purged");

    sqlx::query("UPDATE reports SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(report_id)
        .execute(&admin_pool)
        .await
        .expect("expire accepted report");
    sqlx::query(
        "INSERT INTO audit_events (action, created_at)
         VALUES ('test.too_old', now() - interval '4000 days'),
                ('test.recent', now() - interval '1 day')",
    )
    .execute(&admin_pool)
    .await
    .expect("record an old and a recent audit event");
    let admin_sweep = admin_database
        .begin_maintenance_sweep(3_650, 48, 3_650)
        .await
        .expect("begin admin maintenance sweep");
    assert_eq!(admin_sweep.audit_events_deleted, 1);
    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT action FROM audit_events WHERE action LIKE 'test.%' ORDER BY action")
            .fetch_all(&admin_pool)
            .await
            .expect("read the remaining audit events");
    assert_eq!(remaining, ["test.recent"]);
    assert_eq!(admin_sweep.sessions_deleted, 1);
    assert_eq!(admin_sweep.oauth_states_deleted, 1);
    assert!(admin_sweep.reports_ready_for_purge.contains(&report_id));
    assert_eq!(admin_sweep.report_shares_deleted, 1, "only the expired link");

    admin_database
        .finish_report_purge(report_id)
        .await
        .expect("purge expired report");
    assert!(
        admin_database
            .report_details(report_id)
            .await
            .expect("query purged report")
            .is_none()
    );
    let shares_left: i64 = sqlx::query_scalar("SELECT count(*) FROM report_shares WHERE report_id = $1")
        .bind(report_id)
        .fetch_one(&admin_pool)
        .await
        .expect("count links of the purged report");
    assert_eq!(shares_left, 0, "links go with their report");

    let issue_id = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, github_number, github_url,
            github_repository
         )
         VALUES (
            $1,
            'Assigned integration report',
            4812,
            'https://github.com/LadybirdBrowser/ladybird/issues/4812',
            'LadybirdBrowser/ladybird'
         )",
    )
    .bind(issue_id)
    .execute(&admin_pool)
    .await
    .expect("create issue for source block test");

    let first_triage_report = ReportId::new();
    let second_triage_report = ReportId::new();
    let other_triage_report = ReportId::new();
    let assigned_report = ReportId::new();
    for (test_report_id, assigned_issue) in [
        (first_triage_report, None),
        (second_triage_report, None),
        (other_triage_report, None),
        (assigned_report, Some(issue_id)),
    ] {
        sqlx::query(
            "INSERT INTO reports (
                id,
                submission_id,
                manifest_digest,
                kind,
                client_version,
                build,
                storage_state,
                staging_id,
                source_client_key,
                issue_id,
                state
             ) VALUES (
                $1,
                $2,
                repeat('7', 64),
                'crash',
                'source-block-test',
                '',
                'ready',
                $3,
                repeat('8', 64),
                $4,
                CASE WHEN $4::uuid IS NULL THEN 'triage' ELSE 'confirmed' END
             )",
        )
        .bind(test_report_id)
        .bind(SubmissionId::new())
        .bind(UploadId::new())
        .bind(assigned_issue)
        .execute(&admin_pool)
        .await
        .expect("create report for source block test");
    }

    assert!(
        admin_database
            .set_report_state(second_triage_report, ReportState::Confirmed, 999, None)
            .await
            .is_err(),
        "an unlinked report cannot be confirmed"
    );
    sqlx::query("UPDATE reports SET state = 'confirmed' WHERE id = $1")
        .bind(second_triage_report)
        .execute(&admin_pool)
        .await
        .expect("represent a previously confirmed unlinked report");
    assert!(
        admin_database
            .set_report_state(second_triage_report, ReportState::Triage, 999, None)
            .await
            .is_err(),
        "an unlinked confirmed report cannot be manually returned to triage"
    );

    let block_without_rejection = admin_database
        .block_report_source(other_triage_report, 999, false)
        .await
        .expect("block source without changing report states");
    assert_eq!(block_without_rejection.rejected_triage_reports, 0);
    let current_state: String = sqlx::query_scalar("SELECT state FROM reports WHERE id = $1")
        .bind(other_triage_report)
        .fetch_one(&admin_pool)
        .await
        .expect("read current report state");
    assert_eq!(current_state, "triage");
    admin_database
        .unblock_report_source(other_triage_report, 999)
        .await
        .expect("unblock source");

    let block_outcome = admin_database
        .block_report_source(first_triage_report, 999, true)
        .await
        .expect("block source and reject its triage reports");
    assert_eq!(block_outcome.rejected_triage_reports, 2);

    let rejected_triage_reports: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM reports
         WHERE source_client_key = repeat('8', 64)
            AND issue_id IS NULL
            AND state = 'rejected'",
    )
    .fetch_one(&admin_pool)
    .await
    .expect("count rejected triage reports");
    assert_eq!(rejected_triage_reports, 2);

    let confirmed_report_is_visible: bool = sqlx::query_scalar(
        "SELECT state = 'confirmed'
         FROM reports
         WHERE id = $1",
    )
    .bind(second_triage_report)
    .fetch_one(&admin_pool)
    .await
    .expect("check confirmed report after source block");
    assert!(confirmed_report_is_visible);

    admin_database
        .set_report_state(second_triage_report, ReportState::Rejected, 999, None)
        .await
        .expect("reject the confirmed report");
    let rejected_report_is_retained: bool = sqlx::query_scalar(
        "SELECT state = 'rejected'
         FROM reports
         WHERE id = $1",
    )
    .bind(second_triage_report)
    .fetch_one(&admin_pool)
    .await
    .expect("check rejected report retention state");
    assert!(rejected_report_is_retained);

    let assigned_report_is_visible: bool = sqlx::query_scalar(
        "SELECT state = 'confirmed'
         FROM reports
         WHERE id = $1",
    )
    .bind(assigned_report)
    .fetch_one(&admin_pool)
    .await
    .expect("check assigned report after source block");
    assert!(assigned_report_is_visible);
    assert!(
        admin_database
            .set_report_state(assigned_report, ReportState::Triage, 999, None)
            .await
            .is_err(),
        "a linked report cannot return to triage"
    );

    sqlx::query(
        "UPDATE reports
         SET created_at = now() - interval '49 hours'
         WHERE id = $1",
    )
    .bind(first_triage_report)
    .execute(&admin_pool)
    .await
    .expect("expire the report source identifier");
    admin_database
        .begin_maintenance_sweep(3_650, 48, 3_650)
        .await
        .expect("sweep expired source identifiers");
    let source_key: Option<String> = sqlx::query_scalar("SELECT source_client_key FROM reports WHERE id = $1")
        .bind(first_triage_report)
        .fetch_one(&admin_pool)
        .await
        .expect("read expired source identifier");
    assert!(source_key.is_none());
    let blocked_report = admin_database
        .report_details(first_triage_report)
        .await
        .expect("read report after source expiry")
        .expect("report still exists");
    assert!(blocked_report.report.submission_source_is_blocked);
    admin_database
        .unblock_report_source(first_triage_report, 999)
        .await
        .expect("unblock from the report after its source identifier expired");
    sqlx::query(
        "UPDATE source_rate_limits
         SET lifted_at = now() - interval '49 hours'
         WHERE source_report_id = $1",
    )
    .bind(first_triage_report)
    .execute(&admin_pool)
    .await
    .expect("age the lifted block");
    admin_database
        .begin_maintenance_sweep(3_650, 48, 3_650)
        .await
        .expect("sweep inactive block records");
    let inactive_block_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM source_rate_limits WHERE source_report_id = $1")
            .bind(first_triage_report)
            .fetch_one(&admin_pool)
            .await
            .expect("count inactive blocks");
    assert_eq!(inactive_block_count, 0);

    let first_github_report = ReportId::new();
    let second_github_report = ReportId::new();
    let third_github_report = ReportId::new();
    let late_github_report = ReportId::new();
    for github_report in [
        first_github_report,
        second_github_report,
        third_github_report,
        late_github_report,
    ] {
        sqlx::query(
            "INSERT INTO reports (
                id,
                submission_id,
                manifest_digest,
                kind,
                client_version,
                build,
                storage_state,
                staging_id
             ) VALUES (
                $1,
                $2,
                repeat('9', 64),
                'crash',
                'github-link-test',
                '',
                'ready',
                $3
             )",
        )
        .bind(github_report)
        .bind(SubmissionId::new())
        .bind(UploadId::new())
        .execute(&admin_pool)
        .await
        .expect("create report for GitHub issue assignment test");
    }

    let reused_issue = admin_database
        .assign_report_to_github_issue(
            &github_issue(4812, "Assigned integration report"),
            first_github_report,
            "LadybirdBrowser/ladybird",
            999,
        )
        .await
        .expect("assign report to issue already linked to GitHub");
    assert_eq!(reused_issue.issue_id, issue_id);
    assert!(!reused_issue.created);

    let created_issue = admin_database
        .assign_report_to_github_issue(
            &github_issue(4813, "New linked issue"),
            second_github_report,
            "LadybirdBrowser/ladybird",
            999,
        )
        .await
        .expect("create issue for an unlinked GitHub issue");
    assert!(created_issue.created);

    let mut edited_github_issue = github_issue(4813, "Renamed on GitHub");
    edited_github_issue.body = Some("Description edited on GitHub.".into());
    let reused_created_issue = admin_database
        .assign_report_to_github_issue(
            &edited_github_issue,
            third_github_report,
            "LadybirdBrowser/ladybird",
            999,
        )
        .await
        .expect("reuse issue created for the same GitHub issue");
    assert_eq!(reused_created_issue.issue_id, created_issue.issue_id);
    assert!(!reused_created_issue.created);
    let assigned_states: Vec<String> = sqlx::query_scalar("SELECT state FROM reports WHERE id = ANY($1) ORDER BY id")
        .bind(&[first_github_report, second_github_report, third_github_report][..])
        .fetch_all(&admin_pool)
        .await
        .expect("read states after GitHub issue assignments");
    assert_eq!(assigned_states, vec!["confirmed"; 3]);
    let synchronized_issue = admin_database
        .find_issue(created_issue.issue_id)
        .await
        .expect("load synchronized issue")
        .expect("tracked issue exists");
    assert_eq!(synchronized_issue.title, "Renamed on GitHub");
    assert_eq!(synchronized_issue.description, "Description edited on GitHub.");
    let sync_audit: serde_json::Value = sqlx::query_scalar(
        "SELECT details FROM audit_events
         WHERE entity_id = $1 AND action = 'issue.sync_github'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(created_issue.issue_id)
    .fetch_one(&admin_pool)
    .await
    .expect("read GitHub issue sync audit");
    assert_eq!(sync_audit["title_changed"], true);
    assert_eq!(sync_audit["description_changed"], true);

    let linked_issues = admin_database
        .issues_linked_to_github_numbers("LadybirdBrowser/ladybird", &[4812, 4813, 9999])
        .await
        .expect("load internal issues for GitHub search results");
    assert_eq!(linked_issues.len(), 2);
    assert!(linked_issues.iter().any(|link| {
        link.issue_id == issue_id && link.github_number == 4812 && link.title == "Assigned integration report"
    }));

    let active_issue_count: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM issues
         WHERE github_number = 4813
            AND merged_into IS NULL",
    )
    .fetch_one(&admin_pool)
    .await
    .expect("count active internal issues for one GitHub issue");
    assert_eq!(active_issue_count, 1);

    let created_issue_audit: serde_json::Value = sqlx::query_scalar(
        "SELECT details
         FROM audit_events
         WHERE entity_id = $1 AND action = 'issue.create'",
    )
    .bind(created_issue.issue_id)
    .fetch_one(&admin_pool)
    .await
    .expect("read issue creation audit");
    assert_eq!(created_issue_audit["github_number"], 4813);
    assert_eq!(created_issue_audit["report_id"], second_github_report.to_string());

    let mut closed_github_issue = github_issue(4813, "New linked issue");
    closed_github_issue.state = GithubIssueState::Closed;
    admin_database
        .sync_github_issue(
            "LadybirdBrowser/ladybird",
            &closed_github_issue,
            None,
            GithubSyncSource::Assignment,
        )
        .await
        .expect("synchronize GitHub closure");
    let resolved_at: Option<chrono::DateTime<Utc>> = sqlx::query_scalar("SELECT resolved_at FROM issues WHERE id = $1")
        .bind(created_issue.issue_id)
        .fetch_one(&admin_pool)
        .await
        .expect("check synchronized issue state");
    assert!(resolved_at.is_some());
    let resolved_state: String = sqlx::query_scalar("SELECT state FROM issues WHERE id = $1")
        .bind(created_issue.issue_id)
        .fetch_one(&admin_pool)
        .await
        .expect("check issue state after GitHub closure");
    assert_eq!(resolved_state, "resolved");
    // A resolved issue can still be found and given reports, which are resolved along with it.
    let found_issues = admin_database
        .search_issues("New linked issue")
        .await
        .expect("search for the resolved issue");
    assert!(found_issues.iter().any(|issue| issue.id == created_issue.issue_id));
    admin_database
        .assign_report_to_issue(late_github_report, created_issue.issue_id, 999)
        .await
        .expect("add a report to a resolved issue");
    let late_state: String = sqlx::query_scalar("SELECT state FROM reports WHERE id = $1")
        .bind(late_github_report)
        .fetch_one(&admin_pool)
        .await
        .expect("read state of report added to a resolved issue");
    assert_eq!(late_state, "resolved");
    let late_state_audit: serde_json::Value = sqlx::query_scalar(
        "SELECT details FROM audit_events
         WHERE entity_id = $1 AND action = 'report.update_state'",
    )
    .bind(late_github_report.0)
    .fetch_one(&admin_pool)
    .await
    .expect("read state audit of report added to a resolved issue");
    assert_eq!(late_state_audit["from"], "triage");
    assert_eq!(late_state_audit["to"], "resolved");

    let mut transferred_issue = github_issue(8888, "Transferred GitHub issue");
    transferred_issue.id = 94813;
    transferred_issue.html_url = "https://github.com/LadybirdBrowser/other/issues/8888".into();
    admin_database
        .sync_github_issue(
            "LadybirdBrowser/other",
            &transferred_issue,
            None,
            GithubSyncSource::Assignment,
        )
        .await
        .expect("detect issue transfer by stable GitHub identity");
    assert!(
        admin_database
            .assign_report_to_github_issue(&transferred_issue, first_github_report, "LadybirdBrowser/other", 999,)
            .await
            .is_err(),
        "transferred GitHub issue must not create a second Reports issue"
    );

    admin_database
        .mark_github_issue_unavailable(
            "LadybirdBrowser/ladybird",
            4813,
            Some(94813),
            GithubLinkState::Missing,
            GithubSyncSource::Webhook,
        )
        .await
        .expect("mark deleted GitHub issue");
    admin_database
        .sync_github_issue(
            "LadybirdBrowser/ladybird",
            &github_issue(4813, "Stale webhook title"),
            None,
            GithubSyncSource::Webhook,
        )
        .await
        .expect("ignore a late update after deletion");
    let github_state: String = sqlx::query_scalar("SELECT github_state FROM issues WHERE id = $1")
        .bind(created_issue.issue_id)
        .fetch_one(&admin_pool)
        .await
        .expect("check GitHub state after stale webhook");
    assert_eq!(github_state, "missing");
    admin_database
        .replace_github_issue(
            created_issue.issue_id,
            "LadybirdBrowser/ladybird",
            &github_issue(4814, "Replacement GitHub issue"),
            999,
        )
        .await
        .expect("replace deleted GitHub link");
    let old_github_link = admin_database
        .issues_linked_to_github_numbers("LadybirdBrowser/ladybird", &[4813])
        .await
        .expect("resolve historical GitHub link");
    assert_eq!(old_github_link.len(), 1);
    assert_eq!(old_github_link[0].issue_id, created_issue.issue_id);
    let matching_issues = admin_database
        .list_issues(&IssueSearch::parse("github:4813").unwrap())
        .await
        .expect("find issue by its previous GitHub number");
    assert!(matching_issues.iter().any(|issue| issue.id == created_issue.issue_id));

    let linked_before_rejection: i64 = sqlx::query_scalar("SELECT count(*) FROM reports WHERE issue_id = $1")
        .bind(created_issue.issue_id)
        .fetch_one(&admin_pool)
        .await
        .expect("count reports linked to issue before rejection");
    assert_eq!(linked_before_rejection, 3);

    admin_database
        .unlink_report_from_issue(created_issue.issue_id, second_github_report, 999)
        .await
        .expect("unlink one report from its issue");
    let unlinked_assignment: Option<IssueId> = sqlx::query_scalar("SELECT issue_id FROM reports WHERE id = $1")
        .bind(second_github_report)
        .fetch_one(&admin_pool)
        .await
        .expect("check unlinked report");
    assert_eq!(unlinked_assignment, None);
    let unlinked_state: String = sqlx::query_scalar("SELECT state FROM reports WHERE id = $1")
        .bind(second_github_report)
        .fetch_one(&admin_pool)
        .await
        .expect("check unlinked report state");
    assert_eq!(unlinked_state, "triage");

    let reports_unlinked = admin_database
        .reject_issue(created_issue.issue_id, 999, IssueReportAction::Unlink)
        .await
        .expect("reject tracked issue and unlink its reports");
    assert_eq!(reports_unlinked as i64, linked_before_rejection - 1);
    assert_eq!(
        admin_database
            .find_issue(created_issue.issue_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        IssueState::Rejected
    );
    let remaining_assignments: i64 = sqlx::query_scalar("SELECT count(*) FROM reports WHERE issue_id = $1")
        .bind(created_issue.issue_id)
        .fetch_one(&admin_pool)
        .await
        .expect("count assignments to rejected issue");
    assert_eq!(remaining_assignments, 0);
    let rejection_audit: serde_json::Value = sqlx::query_scalar(
        "SELECT details FROM audit_events
         WHERE entity_id = $1 AND action = 'issue.update_state'",
    )
    .bind(created_issue.issue_id)
    .fetch_one(&admin_pool)
    .await
    .expect("read issue rejection audit");
    assert_eq!(rejection_audit["reports_updated"], reports_unlinked);

    let retracked = admin_database
        .assign_report_to_github_issue(
            &github_issue(4814, "Re-tracked GitHub issue"),
            second_github_report,
            "LadybirdBrowser/ladybird",
            999,
        )
        .await
        .expect("track the same GitHub issue after hiding its old record");
    assert!(retracked.created);
    assert_ne!(retracked.issue_id, created_issue.issue_id);

    sqlx::query("DELETE FROM discord_report_notifications")
        .execute(&admin_pool)
        .await
        .expect("clear notification queue before focused checks");
    sqlx::query(
        "UPDATE discord_delivery_state
         SET
            lease_id = NULL,
            leased_report_id = NULL,
            lease_expires_at = NULL,
            paused_until = NULL,
            consecutive_failures = 0",
    )
    .execute(&admin_pool)
    .await
    .expect("reset Discord delivery state before focused checks");

    let rolled_back_report = ReportId::new();
    let mut rolled_back_transaction = admin_pool.begin().await.expect("begin rolled-back report transaction");
    sqlx::query(
        "INSERT INTO reports (
            id, submission_id, manifest_digest, kind, client_version,
            build, storage_state, staging_id
         ) VALUES ($1, $2, repeat('a', 64), 'crash', 'rolled-back', '', 'ready', $3)",
    )
    .bind(rolled_back_report)
    .bind(SubmissionId::new())
    .bind(UploadId::new())
    .execute(&mut *rolled_back_transaction)
    .await
    .expect("insert report inside transaction");
    rolled_back_transaction
        .rollback()
        .await
        .expect("roll back report transaction");

    let rolled_back_notification_count: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM discord_report_notifications
         WHERE report_id = $1",
    )
    .bind(rolled_back_report)
    .fetch_one(&admin_pool)
    .await
    .expect("count notifications for rolled-back report");
    assert_eq!(rolled_back_notification_count, 0);

    let first_notification_report = ReportId::new();
    let second_notification_report = ReportId::new();
    for notification_report in [first_notification_report, second_notification_report] {
        sqlx::query(
            "INSERT INTO reports (
                id, submission_id, manifest_digest, kind, client_version,
                build, storage_state, staging_id
             ) VALUES (
                $1, $2, repeat('b', 64), 'crash',
                'notification-test', 'macOS arm64', 'ready', $3
             )",
        )
        .bind(notification_report)
        .bind(SubmissionId::new())
        .bind(UploadId::new())
        .execute(&admin_pool)
        .await
        .expect("create report with transactional Discord notification");
    }

    sqlx::query(
        "INSERT INTO report_fields
            (report_id, key, kind, value, recognized_at_submission)
         VALUES
            ($1, 'process', 'text', '\"WebContent\"'::jsonb, true),
            ($1, 'platform', 'text', '\"macOS\"'::jsonb, true),
            ($1, 'signal', 'text', '\"SIGSEGV (11)\"'::jsonb, true)",
    )
    .bind(first_notification_report)
    .execute(&admin_pool)
    .await
    .expect("add fields used to generate the Discord report title");

    // Each kind of report is announced through its own webhook, so a kind without one is not claimed.
    assert!(
        admin_database
            .claim_discord_notification(40, &[ReportKind::WebCompat])
            .await
            .expect("claim Discord notification of another kind")
            .is_none()
    );
    assert!(
        admin_database
            .claim_discord_notification(40, &[])
            .await
            .expect("claim Discord notification without a webhook")
            .is_none()
    );

    let first_notification = admin_database
        .claim_discord_notification(40, &[ReportKind::Crash, ReportKind::WebCompat])
        .await
        .expect("claim first Discord notification")
        .expect("first Discord notification exists");
    assert_eq!(first_notification.attempt_count, 0);
    assert_eq!(first_notification.client_version, "notification-test");
    assert_eq!(first_notification.title, "Crash report · WebContent · macOS · SIGSEGV");

    assert!(
        admin_database
            .defer_discord_notification(
                first_notification.report_id,
                first_notification.lease_id,
                30,
                Some(503),
                "response",
            )
            .await
            .expect("defer first Discord notification")
    );
    assert!(
        admin_database
            .claim_discord_notification(40, &[ReportKind::Crash, ReportKind::WebCompat])
            .await
            .expect("check globally paused Discord queue")
            .is_none()
    );

    sqlx::query("UPDATE discord_delivery_state SET paused_until = now()")
        .execute(&admin_pool)
        .await
        .expect("resume Discord queue for integration test");
    let retried_notification = admin_database
        .claim_discord_notification(40, &[ReportKind::Crash, ReportKind::WebCompat])
        .await
        .expect("reclaim deferred Discord notification")
        .expect("deferred Discord notification remains queued");
    assert_eq!(retried_notification.report_id, first_notification.report_id);
    assert_eq!(retried_notification.attempt_count, 1);
    assert!(
        admin_database
            .finish_discord_notification(retried_notification.report_id, retried_notification.lease_id, 0,)
            .await
            .expect("finish retried Discord notification")
    );

    let second_notification = admin_database
        .claim_discord_notification(40, &[ReportKind::Crash, ReportKind::WebCompat])
        .await
        .expect("claim second Discord notification")
        .expect("second Discord notification exists");
    assert_ne!(second_notification.report_id, first_notification.report_id);
    assert!(
        admin_database
            .finish_discord_notification(second_notification.report_id, second_notification.lease_id, 0,)
            .await
            .expect("finish second Discord notification")
    );

    assert!(
        admin_database
            .claim_discord_notification(40, &[ReportKind::Crash, ReportKind::WebCompat])
            .await
            .expect("check drained Discord queue")
            .is_none()
    );

    // The backfill interprets old multiline stacks and new stack_trace fields without changing either submitted value
    // or assigning either report.
    let original_stacks = [
        "#0 abcdef1234567890 0x100 Web::Window::close() at /old/WebContent\n#1 abcdef1234567890 0x200 Web::Page::destroy() at /old/WebContent",
        "#0 1234567890abcdef 0x999 Web::Window::close() at /new/WebContent\n#1 1234567890abcdef 0xaaa Web::Page::destroy() at /new/WebContent",
    ];
    let stack_reports = [ReportId::new(), ReportId::new()];
    for (index, stack_report) in stack_reports.iter().enumerate() {
        sqlx::query(
            "INSERT INTO reports (
                id, submission_id, manifest_digest, kind, client_version,
                build, storage_state, staging_id
             ) VALUES (
                $1, $2, repeat('c', 64), 'crash',
                'stack-index-test', 'macOS arm64', 'ready', $3
             )",
        )
        .bind(stack_report)
        .bind(SubmissionId::new())
        .bind(UploadId::new())
        .execute(&admin_pool)
        .await
        .expect("create stack report");
        sqlx::query(
            "INSERT INTO report_fields
                (report_id, key, kind, value, recognized_at_submission)
             VALUES ($1, 'stack', $2, $3, true)",
        )
        .bind(stack_report)
        .bind(if index == 0 { "multiline" } else { "stack_trace" })
        .bind(serde_json::json!(original_stacks[index]))
        .execute(&admin_pool)
        .await
        .expect("store original stack text");
    }

    assert_eq!(
        admin_database
            .index_pending_stack_traces()
            .await
            .expect("backfill existing reports"),
        2
    );
    let stored_stack: serde_json::Value =
        sqlx::query_scalar("SELECT value FROM report_fields WHERE report_id = $1 AND key = 'stack'")
            .bind(stack_reports[0])
            .fetch_one(&admin_pool)
            .await
            .expect("read unchanged submitted stack");
    assert_eq!(stored_stack, serde_json::json!(original_stacks[0]));
    let still_unassigned: i64 =
        sqlx::query_scalar("SELECT count(*) FROM reports WHERE id = ANY($1) AND issue_id IS NULL")
            .bind(&stack_reports[..])
            .fetch_one(&admin_pool)
            .await
            .expect("check matching never assigns reports");
    assert_eq!(still_unassigned, 2);

    sqlx::query("UPDATE report_stack_signatures SET algorithm_version = 0 WHERE report_id = $1")
        .bind(stack_reports[0])
        .execute(&admin_pool)
        .await
        .expect("mark an old signature for regeneration");
    assert_eq!(
        admin_database
            .index_pending_stack_traces()
            .await
            .expect("reprocess outdated signature"),
        1
    );
    let current_version: i32 =
        sqlx::query_scalar("SELECT algorithm_version FROM report_stack_signatures WHERE report_id = $1")
            .bind(stack_reports[0])
            .fetch_one(&admin_pool)
            .await
            .expect("read regenerated signature");
    assert_eq!(current_version, STACK_SIGNATURE_VERSION);

    let matching_issue = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, github_number, github_url,
            github_repository, github_state
         ) VALUES (
            $1, 'Matching stack', 60001,
            'https://github.com/LadybirdBrowser/ladybird/issues/60001',
            'LadybirdBrowser/ladybird', 'open'
         )",
    )
    .bind(matching_issue)
    .execute(&admin_pool)
    .await
    .expect("create open issue for signature matching");
    admin_database
        .assign_report_to_issue(stack_reports[0], matching_issue, 999)
        .await
        .expect("link first report manually");

    admin_database
        .set_report_state(stack_reports[0], ReportState::Rejected, 999, None)
        .await
        .expect("reject a linked report");
    let unmatched_report = insert_stack_report_for_matching(&admin_pool, original_stacks[1], 0).await;
    admin_database
        .index_report_stack_traces(unmatched_report)
        .await
        .expect("index report while its matching issue report is rejected");
    let unmatched_issue: Option<IssueId> = sqlx::query_scalar("SELECT issue_id FROM reports WHERE id = $1")
        .bind(unmatched_report)
        .fetch_one(&admin_pool)
        .await
        .expect("read issue for unmatched report");
    assert_eq!(unmatched_issue, None);

    admin_database
        .assign_report_to_issue(stack_reports[0], matching_issue, 999)
        .await
        .expect("reconfirm a report by adding it to the same issue");
    let restored_state: String = sqlx::query_scalar("SELECT state FROM reports WHERE id = $1")
        .bind(stack_reports[0])
        .fetch_one(&admin_pool)
        .await
        .expect("read restored report state");
    assert_eq!(restored_state, "confirmed");

    let matching_report = insert_stack_report_for_matching(&admin_pool, original_stacks[1], 0).await;
    let queued_before_indexing: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM discord_report_notifications WHERE report_id = $1
         )",
    )
    .bind(matching_report)
    .fetch_one(&admin_pool)
    .await
    .expect("check transactional notification enqueue");
    assert!(queued_before_indexing);

    admin_database
        .index_report_stack_traces(matching_report)
        .await
        .expect("index matching report asynchronously");
    let linked_issue: Option<IssueId> = sqlx::query_scalar("SELECT issue_id FROM reports WHERE id = $1")
        .bind(matching_report)
        .fetch_one(&admin_pool)
        .await
        .expect("read automatically linked issue");
    assert_eq!(linked_issue, Some(matching_issue));
    let linked_state: String = sqlx::query_scalar("SELECT state FROM reports WHERE id = $1")
        .bind(matching_report)
        .fetch_one(&admin_pool)
        .await
        .expect("read automatically linked report state");
    assert_eq!(linked_state, "confirmed");
    let queued_after_matching: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM discord_report_notifications WHERE report_id = $1
         )",
    )
    .bind(matching_report)
    .fetch_one(&admin_pool)
    .await
    .expect("check matched report notification suppression");
    assert!(!queued_after_matching);

    // A report linked by hand before it's indexed is left as it is, without waiting for its issue, which GitHub sync
    // locks while it updates the issue's reports.
    let linked_by_hand = insert_stack_report_for_matching(&admin_pool, original_stacks[1], 0).await;
    admin_database
        .assign_report_to_issue(linked_by_hand, matching_issue, 999)
        .await
        .expect("link a report by hand before it's indexed");
    let mut sync = admin_pool.begin().await.expect("begin a sync of the issue");
    let sync_process: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *sync)
        .await
        .expect("read the sync's process");
    sqlx::query("SELECT 1 FROM issues WHERE id = $1 FOR UPDATE")
        .bind(matching_issue)
        .execute(&mut *sync)
        .await
        .expect("lock the issue as its sync does");
    let indexing = tokio::spawn({
        let admin_database = admin_database.clone();
        async move { admin_database.index_report_stack_traces(linked_by_hand).await }
    });
    let waited_for_issue = waits_for_lock_of(&admin_pool, sync_process, &indexing).await;
    sync.rollback().await.expect("end the sync of the issue");
    indexing
        .await
        .expect("join the indexing")
        .expect("index the report linked by hand");
    assert!(!waited_for_issue);

    admin_database
        .unlink_report_from_issue(matching_issue, matching_report, 999)
        .await
        .expect("intentionally unlink the automatically matched report");
    let potential_matches = admin_database
        .issue_signature_matches(matching_issue, false)
        .await
        .expect("find unlinked triage reports with the issue signature");
    assert!(potential_matches.iter().any(|report| report.id == matching_report));
    assert!(
        potential_matches
            .iter()
            .all(|report| report.state == ReportState::Triage)
    );
    sqlx::query("UPDATE report_stack_signatures SET algorithm_version = 0 WHERE report_id = $1")
        .bind(matching_report)
        .execute(&admin_pool)
        .await
        .expect("mark unlinked signature for reindexing");
    admin_database
        .index_report_stack_traces(matching_report)
        .await
        .expect("reindex intentionally unlinked report");
    let relinked_issue: Option<IssueId> = sqlx::query_scalar("SELECT issue_id FROM reports WHERE id = $1")
        .bind(matching_report)
        .fetch_one(&admin_pool)
        .await
        .expect("check reindexed issue assignment");
    assert_eq!(relinked_issue, None);

    let separate_stack = "#0 abcdef1234567890 0x100 Web::Document::destroy() at /WebContent\n#1 abcdef1234567890 0x200 Web::Page::close() at /WebContent";
    let first_unlinked = insert_stack_report_for_matching(&admin_pool, separate_stack, 7).await;
    let later_unlinked = insert_stack_report_for_matching(&admin_pool, separate_stack, 0).await;
    let recent_duplicate = insert_stack_report_for_matching(&admin_pool, separate_stack, 0).await;
    admin_database
        .index_report_stack_traces(first_unlinked)
        .await
        .expect("index first unlinked report");
    admin_database
        .index_report_stack_traces(later_unlinked)
        .await
        .expect("index report outside the five-minute window");
    admin_database
        .index_report_stack_traces(recent_duplicate)
        .await
        .expect("index recent duplicate");

    let first_queued: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM discord_report_notifications WHERE report_id = $1)")
            .bind(first_unlinked)
            .fetch_one(&admin_pool)
            .await
            .expect("check first unlinked notification");
    let duplicate_queued: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM discord_report_notifications WHERE report_id = $1)")
            .bind(recent_duplicate)
            .fetch_one(&admin_pool)
            .await
            .expect("check recent duplicate notification");
    let later_queued: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM discord_report_notifications WHERE report_id = $1)")
            .bind(later_unlinked)
            .fetch_one(&admin_pool)
            .await
            .expect("check out-of-window notification");
    assert!(first_queued);
    assert!(later_queued);
    assert!(!duplicate_queued);

    check_fixed_in_version_matching(&admin_pool, &admin_database).await;
    check_matching_an_issue_github_reopens(&admin_pool, &admin_database).await;
    check_alert_of_a_regression_beside_an_unmatched_report(&admin_pool, &admin_database).await;

    let rejected_group = admin_database
        .assign_report_to_github_issue(
            &github_issue(9999, "Reject this group"),
            first_unlinked,
            "LadybirdBrowser/ladybird",
            999,
        )
        .await
        .expect("create a group to reject with its report");
    assert_eq!(
        admin_database
            .reject_issue(rejected_group.issue_id, 999, IssueReportAction::Reject)
            .await
            .expect("reject issue and linked report"),
        1
    );
    let rejected_report: (String, Option<IssueId>) =
        sqlx::query_as("SELECT state, issue_id FROM reports WHERE id = $1")
            .bind(first_unlinked)
            .fetch_one(&admin_pool)
            .await
            .expect("check rejected report");
    assert_eq!(rejected_report.0, "rejected");
    assert_eq!(rejected_report.1, Some(rejected_group.issue_id));
    assert_eq!(
        admin_database
            .find_issue(rejected_group.issue_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        IssueState::Rejected
    );

    let duplicate_report =
        insert_stack_report_for_matching(&admin_pool, "#0 in Duplicate::crash() at liblagom.so", 0).await;
    let duplicate_source = github_issue(10_001, "Duplicate source");
    let source_assignment = admin_database
        .assign_report_to_github_issue(&duplicate_source, duplicate_report, "LadybirdBrowser/ladybird", 999)
        .await
        .expect("create issue for duplicate source");
    let mut closed_duplicate = duplicate_source.clone();
    closed_duplicate.state = GithubIssueState::Closed;
    closed_duplicate.state_reason = Some("duplicate".into());
    admin_database
        .sync_github_issue_with_installation(
            "LadybirdBrowser/ladybird",
            &closed_duplicate,
            None,
            GithubSyncSource::Webhook,
            Some(42),
        )
        .await
        .expect("mark duplicate resolved and queue move");
    let job = admin_database
        .claim_github_duplicate()
        .await
        .expect("claim duplicate job")
        .expect("duplicate job exists");
    let destination = admin_database
        .finish_github_duplicate(&job, Some(&github_issue(10_002, "Canonical issue")))
        .await
        .expect("move duplicate reports")
        .expect("canonical issue was created");
    let source: (String, Option<IssueId>) = sqlx::query_as("SELECT state, merged_into FROM issues WHERE id = $1")
        .bind(source_assignment.issue_id)
        .fetch_one(&admin_pool)
        .await
        .expect("read duplicate source");
    assert_eq!(source, ("resolved".into(), Some(destination)));
    let moved_report: (String, Option<IssueId>) = sqlx::query_as("SELECT state, issue_id FROM reports WHERE id = $1")
        .bind(duplicate_report)
        .fetch_one(&admin_pool)
        .await
        .expect("read moved report");
    assert_eq!(moved_report, ("confirmed".into(), Some(destination)));
    let canonical_number: i64 = sqlx::query_scalar("SELECT github_number FROM issues WHERE id = $1")
        .bind(destination)
        .fetch_one(&admin_pool)
        .await
        .expect("read canonical issue");
    assert_eq!(canonical_number, 10_002);
    assert_eq!(
        admin_database
            .finish_github_duplicate(&job, Some(&github_issue(10_002, "Canonical issue")))
            .await
            .expect("duplicate job is idempotent"),
        None
    );

    let another_report =
        insert_stack_report_for_matching(&admin_pool, "#0 in AnotherDuplicate::crash() at liblagom.so", 0).await;
    let another_source = admin_database
        .assign_report_to_github_issue(
            &github_issue(10_003, "Another duplicate"),
            another_report,
            "LadybirdBrowser/ladybird",
            999,
        )
        .await
        .expect("create another source issue");
    let mut another_closure = github_issue(10_003, "Another duplicate");
    another_closure.state = GithubIssueState::Closed;
    another_closure.state_reason = Some("duplicate".into());
    admin_database
        .sync_github_issue_with_installation(
            "LadybirdBrowser/ladybird",
            &another_closure,
            None,
            GithubSyncSource::Webhook,
            Some(42),
        )
        .await
        .expect("queue another duplicate");
    let job = admin_database
        .claim_github_duplicate()
        .await
        .expect("claim another duplicate")
        .expect("another job exists");
    assert_eq!(job.source_issue_id, another_source.issue_id);
    assert_eq!(
        admin_database
            .finish_github_duplicate(&job, Some(&github_issue(10_002, "Canonical issue")))
            .await
            .expect("reuse canonical issue"),
        Some(destination)
    );
    let destination_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM issues WHERE github_number = 10002 AND merged_into IS NULL")
            .fetch_one(&admin_pool)
            .await
            .expect("count canonical issues");
    assert_eq!(destination_count, 1);

    assert_reports_follow_their_issue(&admin_pool, &admin_database).await;
    assert_bulk_report_actions(&admin_pool, &admin_database).await;
    assert_rejection_reasons_are_recorded(&admin_pool, &admin_database).await;
    assert_reports_resolve_with_a_fix(&admin_pool, &admin_database).await;
    assert_repeats_lead_to_the_report_they_repeat(&admin_pool, &admin_database).await;

    // The indexer is event-driven. Reports that became ready before it started are found by its startup check, spanning
    // more than one batch; a report that becomes ready afterwards is found because the database announces it, as the
    // worker has no timer to find it otherwise.
    let missed_reports = {
        let mut ids = Vec::new();
        for index in 0..55 {
            let stack = format!("#0 in Missed{index}::crash() at liblagom.so");
            ids.push(insert_stack_report_for_matching(&admin_pool, &stack, 0).await);
        }
        ids
    };
    assert_eq!(indexed_count(&admin_pool, &missed_reports).await, 0);

    let indexer = tokio::spawn(run_stack_indexer(admin_database.clone(), attachments.clone()));
    wait_until_indexed(&admin_pool, &missed_reports).await;

    let late_report = insert_stack_report_for_matching(&admin_pool, "#0 in Announced::crash() at liblagom.so", 0).await;
    wait_until_indexed(&admin_pool, &[late_report]).await;
    indexer.abort();

    assert_signatures_are_new_in_the_version_they_first_came_from(&admin_pool, &admin_database).await;
}

/// The reports of an issue are confirmed while it is open and resolved when it is, whichever way they are linked or the
/// issue changes.
async fn assert_reports_follow_their_issue(pool: &sqlx::PgPool, database: &AdminDatabase) {
    async fn state_of(pool: &sqlx::PgPool, report_id: ReportId) -> String {
        sqlx::query_scalar("SELECT state FROM reports WHERE id = $1")
            .bind(report_id)
            .fetch_one(pool)
            .await
            .expect("read report state")
    }
    async fn issue_state(pool: &sqlx::PgPool, issue_id: IssueId, state: &str, github: &str) {
        sqlx::query(
            "UPDATE issues
             SET state = $2, github_state = $3,
                 resolved_at = CASE WHEN $2 = 'resolved' THEN now() END
             WHERE id = $1",
        )
        .bind(issue_id)
        .bind(state)
        .bind(github)
        .execute(pool)
        .await
        .expect("change issue state");
    }
    async fn automatic_changes(pool: &sqlx::PgPool, report_id: ReportId) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE entity_id = $1 AND action = 'report.update_state'
                AND details->>'source' = 'issue'",
        )
        .bind(report_id.0)
        .fetch_one(pool)
        .await
        .expect("count automatic state changes")
    }

    let issue_id = IssueId::new();
    sqlx::query(
        "INSERT INTO issues
            (id, title, description, github_number, github_url, github_repository)
         VALUES ($1, 'Follows its reports', '', 9100,
            'https://github.com/example/example/issues/9100', 'example/example')",
    )
    .bind(issue_id)
    .execute(pool)
    .await
    .expect("insert issue");
    let tracked = insert_stack_report_for_matching(pool, "#0 in Follow0::crash() at liblagom.so", 0).await;
    let linked_later = insert_stack_report_for_matching(pool, "#0 in Follow1::crash() at liblagom.so", 0).await;
    sqlx::query("UPDATE reports SET issue_id = $2, state = 'confirmed' WHERE id = $1")
        .bind(tracked)
        .bind(issue_id)
        .execute(pool)
        .await
        .expect("link report");
    assert_eq!(state_of(pool, tracked).await, "confirmed");

    // Resolving the issue resolves its reports, and reopening it undoes that.
    issue_state(pool, issue_id, "resolved", "closed").await;
    assert_eq!(state_of(pool, tracked).await, "resolved");
    assert_eq!(automatic_changes(pool, tracked).await, 1);
    issue_state(pool, issue_id, "unresolved", "open").await;
    assert_eq!(state_of(pool, tracked).await, "confirmed");
    assert_eq!(automatic_changes(pool, tracked).await, 2);

    // A report that is linked, or confirmed again, takes the issue's state.
    issue_state(pool, issue_id, "resolved", "closed").await;
    sqlx::query("UPDATE reports SET issue_id = $2, state = 'confirmed' WHERE id = $1")
        .bind(linked_later)
        .bind(issue_id)
        .execute(pool)
        .await
        .expect("link report to the resolved issue");
    assert_eq!(state_of(pool, linked_later).await, "resolved");
    sqlx::query("UPDATE reports SET state = 'rejected' WHERE id = $1")
        .bind(tracked)
        .execute(pool)
        .await
        .expect("reject report");
    database
        .set_report_state(tracked, ReportState::Confirmed, 999, None)
        .await
        .expect("restore the report");
    assert_eq!(state_of(pool, tracked).await, "resolved");

    // A report that was taken out of triage by hand is not touched by an issue that it is not linked to.
    let unlinked = insert_stack_report_for_matching(pool, "#0 in Follow2::crash() at liblagom.so", 0).await;
    issue_state(pool, issue_id, "unresolved", "open").await;
    assert_eq!(state_of(pool, unlinked).await, "triage");
    assert_eq!(state_of(pool, tracked).await, "confirmed");
}

async fn assert_bulk_report_actions(pool: &sqlx::PgPool, database: &AdminDatabase) {
    async fn state_of(pool: &sqlx::PgPool, report_id: ReportId) -> (String, Option<IssueId>) {
        sqlx::query_as("SELECT state, issue_id FROM reports WHERE id = $1")
            .bind(report_id)
            .fetch_one(pool)
            .await
            .expect("read report state and issue")
    }
    async fn insert_issue(pool: &sqlx::PgPool, github_number: i64) -> IssueId {
        let issue_id = IssueId::new();
        sqlx::query(
            "INSERT INTO issues
                (id, title, description, github_number, github_url, github_repository)
             VALUES ($1, 'Bulk actions', '', $2,
                'https://github.com/example/example/issues/' || $2, 'example/example')",
        )
        .bind(issue_id)
        .bind(github_number)
        .execute(pool)
        .await
        .expect("insert issue");
        issue_id
    }

    let issue = insert_issue(pool, 9200).await;
    let other_issue = insert_issue(pool, 9201).await;
    let mut reports = Vec::new();
    for index in 0..3 {
        let stack = format!("#0 in Bulk{index}::crash() at liblagom.so");
        reports.push(insert_stack_report_for_matching(pool, &stack, 0).await);
    }

    // Several reports are linked to an issue at once, and linking them again changes nothing.
    for _ in 0..2 {
        database
            .assign_reports_to_issue(&reports, issue, 999)
            .await
            .expect("link the reports");
        for &report in &reports {
            assert_eq!(state_of(pool, report).await, ("confirmed".into(), Some(issue)));
        }
    }

    // All or none: a report that is on another issue keeps every report from being linked.
    let elsewhere = insert_stack_report_for_matching(pool, "#0 in Bulk3::crash() at liblagom.so", 0).await;
    database
        .assign_report_to_issue(elsewhere, other_issue, 999)
        .await
        .expect("link a report to the other issue");
    let unlinked = insert_stack_report_for_matching(pool, "#0 in Bulk4::crash() at liblagom.so", 0).await;
    assert!(
        database
            .assign_reports_to_issue(&[unlinked, elsewhere], issue, 999)
            .await
            .is_err(),
        "a report on another issue fails the whole request"
    );
    assert_eq!(state_of(pool, unlinked).await, ("triage".into(), None));

    // Rejecting reports rejects all of them, and rejecting them again changes nothing.
    let changed = database
        .apply_report_state_action(&reports, ReportStateAction::Reject, 999, None)
        .await
        .expect("reject the reports");
    assert_eq!(changed, 3);
    assert_eq!(
        database
            .apply_report_state_action(&reports, ReportStateAction::Reject, 999, None)
            .await
            .expect("reject the reports again"),
        0
    );
    for &report in &reports {
        assert_eq!(state_of(pool, report).await, ("rejected".into(), Some(issue)));
    }

    // Confirming restores linked reports; one that isn't linked fails the whole request.
    database
        .apply_report_state_action(&[unlinked], ReportStateAction::Reject, 999, None)
        .await
        .expect("reject the unlinked report");
    assert!(
        database
            .apply_report_state_action(&[reports[0], unlinked], ReportStateAction::Confirm, 999, None)
            .await
            .is_err(),
        "an unlinked report can't be confirmed"
    );
    assert_eq!(state_of(pool, reports[0]).await, ("rejected".into(), Some(issue)));
    assert_eq!(
        database
            .apply_report_state_action(&reports[..2], ReportStateAction::Confirm, 999, None)
            .await
            .expect("confirm the linked reports"),
        2
    );
    assert_eq!(state_of(pool, reports[1]).await, ("confirmed".into(), Some(issue)));

    // A confirmed report of a resolved issue is resolved, as the issue is.
    sqlx::query("UPDATE issues SET state = 'resolved', github_state = 'closed', resolved_at = now() WHERE id = $1")
        .bind(issue)
        .execute(pool)
        .await
        .expect("resolve the issue");
    database
        .apply_report_state_action(&reports[2..], ReportStateAction::Confirm, 999, None)
        .await
        .expect("confirm the report of the resolved issue");
    assert_eq!(state_of(pool, reports[2]).await, ("resolved".into(), Some(issue)));

    // Returning to triage unlinks linked reports and restores rejected ones that aren't linked.
    assert_eq!(
        database
            .apply_report_state_action(
                &[reports[0], reports[1], unlinked],
                ReportStateAction::ReturnToTriage,
                999,
                None,
            )
            .await
            .expect("return the reports to triage"),
        3
    );
    for report in [reports[0], reports[1], unlinked] {
        assert_eq!(state_of(pool, report).await, ("triage".into(), None));
    }
    let unlink_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events
         WHERE entity_id = $1 AND action = 'report.update_issue' AND details->>'to' IS NULL",
    )
    .bind(reports[1].0)
    .fetch_one(pool)
    .await
    .expect("count unlink events");
    assert_eq!(unlink_events, 1);

    // A report that doesn't exist fails the whole request.
    assert!(
        database
            .apply_report_state_action(&[reports[0], ReportId::new()], ReportStateAction::Reject, 999, None)
            .await
            .is_err(),
        "an unknown report fails the whole request"
    );
    assert_eq!(state_of(pool, reports[0]).await, ("triage".into(), None));
}

/// A rejection records the reason it was given, alone or in bulk, and records none when it wasn't given one.
async fn assert_rejection_reasons_are_recorded(pool: &sqlx::PgPool, database: &AdminDatabase) {
    async fn rejection_reason(pool: &sqlx::PgPool, report_id: ReportId) -> Option<String> {
        sqlx::query_scalar(
            "SELECT details->>'reason' FROM audit_events
             WHERE entity_id = $1 AND action = 'report.update_state' AND details->>'to' = 'rejected'
             ORDER BY id DESC
             LIMIT 1",
        )
        .bind(report_id.0)
        .fetch_one(pool)
        .await
        .expect("read the rejection event")
    }

    let mut reports = Vec::new();
    for index in 0..4 {
        reports.push(
            insert_stack_report_for_matching(pool, &format!("#0 in Reason{index}::crash() at liblagom.so"), 0).await,
        );
    }

    database
        .set_report_state(reports[0], ReportState::Rejected, 999, Some("No symbols to go on"))
        .await
        .expect("reject a report with a reason");
    assert_eq!(
        rejection_reason(pool, reports[0]).await.as_deref(),
        Some("No symbols to go on")
    );
    database
        .set_report_state(reports[1], ReportState::Rejected, 999, None)
        .await
        .expect("reject a report without a reason");
    assert_eq!(rejection_reason(pool, reports[1]).await, None);

    assert_eq!(
        database
            .apply_report_state_action(
                &reports[2..],
                ReportStateAction::Reject,
                999,
                Some("No way to reproduce"),
            )
            .await
            .expect("reject reports with a reason"),
        2
    );
    for report in &reports[2..] {
        assert_eq!(
            rejection_reason(pool, *report).await.as_deref(),
            Some("No way to reproduce")
        );
    }
}

/// A report that isn't linked to an issue is resolved by the fix that resolved it, alone or in bulk, and keeps the fix
/// only while it stays resolved and unlinked. A linked one follows its issue.
async fn assert_reports_resolve_with_a_fix(pool: &sqlx::PgPool, database: &AdminDatabase) {
    async fn state_and_fix(pool: &sqlx::PgPool, report_id: ReportId) -> (String, Option<String>) {
        sqlx::query_as("SELECT state, fix_reference FROM reports WHERE id = $1")
            .bind(report_id)
            .fetch_one(pool)
            .await
            .expect("read report state and fix")
    }
    let pull_request = ReportFix {
        kind: ReportFixKind::PullRequest,
        reference: "8100".into(),
        title: "LibWeb: Fix the crash".into(),
        url: "https://github.com/example/example/pull/8100".into(),
    };
    let commit = ReportFix {
        kind: ReportFixKind::Commit,
        reference: "0123456789abcdef0123456789abcdef01234567".into(),
        title: "LibWeb: Stop the crash".into(),
        url: "https://github.com/example/example/commit/0123456789abcdef0123456789abcdef01234567".into(),
    };

    let issue_id = IssueId::new();
    sqlx::query(
        "INSERT INTO issues
            (id, title, description, github_number, github_url, github_repository)
         VALUES ($1, 'Resolves its own reports', '', 9300,
            'https://github.com/example/example/issues/9300', 'example/example')",
    )
    .bind(issue_id)
    .execute(pool)
    .await
    .expect("insert issue");
    let mut reports = Vec::new();
    for index in 0..4 {
        reports.push(
            insert_stack_report_for_matching(pool, &format!("#0 in Fixed{index}::crash() at liblagom.so"), 0).await,
        );
    }
    let [single, first, second, linked] = reports[..] else {
        unreachable!()
    };
    sqlx::query("UPDATE reports SET issue_id = $2, state = 'confirmed' WHERE id = $1")
        .bind(linked)
        .bind(issue_id)
        .execute(pool)
        .await
        .expect("link report");

    // Resolving takes a fix: A report in triage can't be resolved by itself.
    assert!(
        database
            .set_report_state(single, ReportState::Resolved, 999, None)
            .await
            .is_err(),
        "a report is resolved with an issue or a fix"
    );

    // One report: resolved with a fix, which the audit log records, and reopened, which drops the fix.
    assert_eq!(
        database
            .resolve_reports_with_fix(&[single], &pull_request, 999)
            .await
            .expect("resolve a report with a merged pull request"),
        1
    );
    assert_eq!(
        state_and_fix(pool, single).await,
        ("resolved".into(), Some("8100".into()))
    );
    let fix_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events
         WHERE entity_id = $1 AND action = 'report.update_state' AND actor = 999
            AND details->>'to' = 'resolved' AND details->'fix'->>'reference' = '8100'",
    )
    .bind(single.0)
    .fetch_one(pool)
    .await
    .expect("count fix events");
    assert_eq!(fix_events, 1);
    database
        .set_report_state(single, ReportState::Triage, 999, None)
        .await
        .expect("reopen a report a fix resolved");
    assert_eq!(state_and_fix(pool, single).await, ("triage".into(), None));

    // A fix doesn't resolve a linked report, which follows its issue, nor a rejected one; and the database keeps a fix
    // only on a resolved report that isn't linked.
    assert!(
        database
            .resolve_reports_with_fix(&[first, linked], &commit, 999)
            .await
            .is_err(),
        "a linked report fails the whole request"
    );
    assert_eq!(state_and_fix(pool, first).await, ("triage".into(), None));
    assert!(
        sqlx::query(
            "UPDATE reports SET fix_kind = 'commit', fix_reference = 'a', fix_title = 't', fix_url = 'u' WHERE id = $1"
        )
        .bind(first)
        .execute(pool)
        .await
        .is_err(),
        "a report in triage holds no fix"
    );

    // In bulk, all of the selected reports or none of them; a report already resolved with the fix is left alone, and
    // another fix replaces the one it holds.
    assert_eq!(
        database
            .resolve_reports_with_fix(&[first, second], &commit, 999)
            .await
            .expect("resolve reports with a commit"),
        2
    );
    assert_eq!(
        database
            .resolve_reports_with_fix(&[first, second], &commit, 999)
            .await
            .expect("resolve the reports again"),
        0
    );
    assert_eq!(
        database
            .resolve_reports_with_fix(&[first], &pull_request, 999)
            .await
            .expect("resolve a report with another fix"),
        1
    );
    assert_eq!(
        state_and_fix(pool, first).await,
        ("resolved".into(), Some("8100".into()))
    );

    // Leaving the resolved state, or being linked to an issue, drops the fix.
    database
        .apply_report_state_action(&[second], ReportStateAction::Reject, 999, None)
        .await
        .expect("reject a report a fix resolved");
    assert_eq!(state_and_fix(pool, second).await, ("rejected".into(), None));
    assert!(
        database
            .resolve_reports_with_fix(&[second], &commit, 999)
            .await
            .is_err(),
        "a rejected report is restored before a fix resolves it"
    );
    sqlx::query("UPDATE reports SET issue_id = $2, state = 'confirmed' WHERE id = $1")
        .bind(first)
        .bind(issue_id)
        .execute(pool)
        .await
        .expect("link a report a fix resolved");
    assert_eq!(state_and_fix(pool, first).await, ("confirmed".into(), None));
}

/// A repeat's ID leads to the report it repeats, whose page finds the repeat. Another report's page doesn't.
async fn assert_repeats_lead_to_the_report_they_repeat(pool: &sqlx::PgPool, database: &AdminDatabase) {
    let report_id = insert_stack_report_for_matching(pool, "#0 in Repeated::crash() at liblagom.so", 0).await;
    let other_report = insert_stack_report_for_matching(pool, "#0 in Unrepeated::crash() at liblagom.so", 0).await;
    let repeat_id = ReportId::new();
    let received_at: chrono::DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO report_repeats (id, report_id, submission_id, manifest_digest, received_at)
         SELECT $1, id, $2, manifest_digest, created_at + interval '1 minute' FROM reports WHERE id = $3
         RETURNING received_at",
    )
    .bind(repeat_id)
    .bind(SubmissionId::new())
    .bind(report_id)
    .fetch_one(pool)
    .await
    .expect("record the repeat");

    assert_eq!(
        database
            .report_with_repeat(repeat_id)
            .await
            .expect("find the repeated report"),
        Some(report_id)
    );
    assert_eq!(
        database
            .report_with_repeat(ReportId::new())
            .await
            .expect("find nothing"),
        None
    );
    assert_eq!(
        database
            .repeat_received_at(report_id, repeat_id)
            .await
            .expect("look up the repeat"),
        Some(received_at)
    );
    assert_eq!(
        database
            .repeat_received_at(other_report, repeat_id)
            .await
            .expect("look up the repeat on another report"),
        None
    );
}

/// A source that sends the same report again has it counted on the report it sent first, instead of getting another
/// report in triage. Anything else it sends, and the same report from another source, is a report of its own.
async fn assert_repeated_submissions_are_folded(
    application: &axum::Router,
    pool: &sqlx::PgPool,
    database: &AdminDatabase,
    attachments: &FileAttachmentStore,
) {
    let crash_loop = ConnectInfo("127.0.0.21:12345".parse::<SocketAddr>().unwrap());
    let elsewhere = ConnectInfo("127.0.0.22:12345".parse::<SocketAddr>().unwrap());
    let diagnostics = b"Verification failed: !m_painted at Libraries/LibWeb/Painting/Paintable.cpp:12\n";
    let manifest = |process: &str| ReportManifest {
        protocol: 1,
        submission_id: SubmissionId::new(),
        kind: ReportKind::Crash,
        client_version: "repeat-test".into(),
        build: "Release".into(),
        fields: vec![DiagnosticField {
            key: "process".into(),
            value: FieldValue::Text(process.into()),
        }],
        attachments: vec![AttachmentManifest {
            id: String::from("diagnostics")
                .try_into()
                .expect("valid attachment reference"),
            name: "crash-diagnostics.txt".into(),
            media_type: AttachmentMediaType::PlainText,
            size: diagnostics.len() as u64,
            sha256: sha256_hex(diagnostics),
        }],
    };
    let post = |report| async move { post_report(application, pool, report, diagnostics).await };
    let submit = |peer, manifest: ReportManifest| async move {
        let report = prepare_report(application, pool, peer, &manifest).await;
        let (_, receipt) = post_report(application, pool, &report, diagnostics).await;
        receipt.expect("submitted report has a receipt")
    };
    let check = || async {
        check_stored_reports(database, attachments)
            .await
            .expect("check stored reports")
    };
    let exists = |report_id: ReportId| async move {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM reports WHERE id = $1)")
            .bind(report_id)
            .fetch_one(pool)
            .await
            .expect("look for report")
    };
    // When the source of a report sent it again, as the report's activity lists it.
    let resubmissions = |report_id| async move {
        let details = database.report_details(report_id).await.expect("read report");
        let events = details.expect("report is shown").events;
        events
            .into_iter()
            .filter(|event| event.action == "report.resubmitted")
            .map(|event| event.created_at)
            .collect::<Vec<_>>()
    };

    let first = submit(crash_loop, manifest("ladybird-render")).await;
    assert_eq!(check().await, 1);

    // The admin service reads a failure reason from the diagnostics. A repeat does not send it, but has the same
    // diagnostics, so it still matches.
    backfill_failure_reasons(database, attachments)
        .await
        .expect("derive failure reasons");
    let derived: bool =
        sqlx::query_scalar("SELECT derived FROM report_fields WHERE report_id = $1 AND key = 'failure_reason'")
            .bind(first)
            .fetch_one(pool)
            .await
            .expect("read the derived failure reason");
    assert!(derived);

    // A repeat is deleted, with its files and challenge, and counted on the report it repeats. Its client gave its
    // submission a version 4 UUID, which clients may.
    let repeated_manifest = ReportManifest {
        submission_id: SubmissionId::try_from(uuid::Uuid::from_u128(0x01a0a536_0000_4000_8000_000000000042))
            .expect("a version 4 UUID is a submission ID"),
        ..manifest("ladybird-render")
    };
    let repeated_report = prepare_report(application, pool, crash_loop, &repeated_manifest).await;
    let repeated = post(&repeated_report).await.1.expect("repeat has a receipt");
    assert_eq!(check().await, 1);
    assert!(!exists(repeated).await);
    assert!(!attachments.report_directory(repeated).exists());
    assert_eq!(resubmissions(first).await.len(), 1);
    let leftovers: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM challenges WHERE report_id = $1)
            + (SELECT count(*) FROM audit_events WHERE entity_id = $1)",
    )
    .bind(repeated)
    .fetch_one(pool)
    .await
    .expect("count what refers to the repeat");
    assert_eq!(leftovers, 0);

    // A retry of its submission, with its challenge or a new one, gets its receipt again and is not counted again,
    // and its submission ID stays bound to its manifest.
    assert_eq!(post(&repeated_report).await, (StatusCode::OK, Some(repeated)));
    let retry = prepare_report(application, pool, crash_loop, &repeated_manifest).await;
    assert_eq!(post(&retry).await, (StatusCode::OK, Some(repeated)));
    let conflicting = ReportManifest {
        build: "Debug".into(),
        ..repeated_manifest
    };
    let conflicting = prepare_report(application, pool, crash_loop, &conflicting).await;
    assert_eq!(post(&conflicting).await.0, StatusCode::CONFLICT);
    assert_eq!(check().await, 0);
    assert_eq!(resubmissions(first).await.len(), 1);

    // The repeat lasts as long as the report it repeats, even once the audit log no longer keeps its event.
    sqlx::query("DELETE FROM audit_events WHERE entity_id = $1 AND action = $2")
        .bind(first)
        .bind(AuditAction::ReportResubmitted)
        .execute(pool)
        .await
        .expect("drop the repeat's event");
    assert_eq!(post(&retry).await, (StatusCode::OK, Some(repeated)));

    // Anything that differs is another report, as is the same report from another source.
    let different = submit(crash_loop, manifest("ladybird-webcontent")).await;
    let other_source = submit(elsewhere, manifest("ladybird-render")).await;
    assert_eq!(check().await, 2);
    assert!(exists(different).await && exists(other_source).await);

    // Reports are checked oldest first, so of two copies stored before either was checked, the second is the repeat.
    let older = submit(elsewhere, manifest("ladybird-gpu")).await;
    let newer = submit(elsewhere, manifest("ladybird-gpu")).await;
    assert_eq!(check().await, 2);
    assert!(exists(older).await && !exists(newer).await);

    // The report list counts the resubmissions.
    let listed = database
        .list_reports(&ReportQuery::default())
        .await
        .expect("list reports");
    let count_of = |report_id| {
        listed
            .iter()
            .find(|listed| listed.id == report_id)
            .map(|listed| listed.resubmissions)
    };
    assert_eq!((count_of(first), count_of(different)), (Some(1), Some(0)));

    // So does the issue it is linked to.
    let issue_id = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (id, title, description, github_number, github_url, github_repository)
         VALUES ($1, 'Sent repeatedly', '', 9310, 'https://github.com/example/example/issues/9310', 'example/example')",
    )
    .bind(issue_id)
    .execute(pool)
    .await
    .expect("insert an issue for the repeated report");
    sqlx::query("UPDATE reports SET issue_id = $1, state = 'confirmed' WHERE id = $2")
        .bind(issue_id)
        .bind(first)
        .execute(pool)
        .await
        .expect("link the repeated report");
    let issue = database
        .issue_details(issue_id)
        .await
        .expect("load the issue")
        .expect("the issue exists");
    let counted = issue
        .reports
        .iter()
        .map(|report| report.resubmissions)
        .collect::<Vec<_>>();
    assert_eq!(counted, vec![1]);

    // Repeats that were shown before reports were checked on arrival are folded as well, at the time they were
    // received, unless a maintainer has moved them on.
    let mut earlier = Vec::new();
    for _ in 0..3 {
        earlier.push(submit(crash_loop, manifest("ladybird-earlier")).await);
    }
    sqlx::query(
        "UPDATE reports
         SET storage_state = 'ready', state = CASE WHEN id = $2 THEN 'rejected' ELSE 'triage' END
         WHERE id = ANY($1)",
    )
    .bind(earlier.iter().map(|report_id| report_id.0).collect::<Vec<_>>())
    .bind(earlier[2])
    .execute(pool)
    .await
    .expect("show the reports as before");
    let received: chrono::DateTime<Utc> = sqlx::query_scalar("SELECT created_at FROM reports WHERE id = $1")
        .bind(earlier[1])
        .fetch_one(pool)
        .await
        .expect("read when the repeat was received");
    // The report to fold was repeated itself, as one shown before an earlier copy was stored can be. Its repeat moves
    // to the report it repeats.
    let repeat_received: chrono::DateTime<Utc> = sqlx::query_scalar(
        "WITH repeat AS (
            INSERT INTO report_repeats (id, report_id, submission_id, manifest_digest, received_at)
            SELECT $1, id, $2, manifest_digest, created_at + interval '1 second' FROM reports WHERE id = $3
            RETURNING id, report_id, received_at
         ),
         event AS (
            INSERT INTO audit_events (action, entity_id, details, created_at)
            SELECT $4, report_id, jsonb_build_object('report_id', id), received_at FROM repeat
         )
         SELECT received_at FROM repeat",
    )
    .bind(ReportId::new())
    .bind(SubmissionId::new())
    .bind(earlier[1])
    .bind(AuditAction::ReportResubmitted)
    .fetch_one(pool)
    .await
    .expect("record a repeat of the report to fold");
    // The report to fold has the submission ID of a repeat folded already, as a submission sent again while its first
    // copy was uploading has once that copy is folded. It's folded all the same.
    sqlx::query(
        "UPDATE reports SET submission_id = (SELECT submission_id FROM report_repeats WHERE id = $1) WHERE id = $2",
    )
    .bind(repeated)
    .bind(earlier[1])
    .execute(pool)
    .await
    .expect("give the report to fold a repeat's submission ID");
    assert_eq!(
        fold_earlier_repeats(database, attachments)
            .await
            .expect("fold earlier repeats"),
        1
    );
    assert!(exists(earlier[0]).await && !exists(earlier[1]).await && exists(earlier[2]).await);
    let copies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM report_repeats
         WHERE submission_id = (SELECT submission_id FROM report_repeats WHERE id = $1)",
    )
    .bind(repeated)
    .fetch_one(pool)
    .await
    .expect("count the copies of the submission");
    assert_eq!(copies, 2);
    let repeats: Vec<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT received_at FROM report_repeats WHERE report_id = $1 ORDER BY received_at")
            .bind(earlier[0])
            .fetch_all(pool)
            .await
            .expect("read the repeats of the earlier report");
    assert_eq!(repeats, vec![received, repeat_received]);
    let mut listed = resubmissions(earlier[0]).await;
    listed.sort();
    assert_eq!(listed, vec![received, repeat_received]);
    assert_eq!(
        fold_earlier_repeats(database, attachments).await.expect("fold again"),
        0
    );

    // A retry of the submission is given the copy with its manifest, and the first such copy if there are several.
    let receipt = |digest: String| async move {
        sqlx::query_as::<_, (uuid::Uuid, bool)>(
            "SELECT report_id, digest_matches
             FROM find_report_receipt((SELECT submission_id FROM report_repeats WHERE id = $1), $2)",
        )
        .bind(repeated)
        .bind(digest)
        .fetch_one(pool)
        .await
        .expect("find the receipt of the submission")
    };
    let folded_digest: String = sqlx::query_scalar("SELECT manifest_digest FROM report_repeats WHERE id = $1")
        .bind(earlier[1])
        .fetch_one(pool)
        .await
        .expect("read the manifest digest of the folded copy");
    assert_eq!(receipt(folded_digest.clone()).await, (earlier[1].0, true));
    sqlx::query("UPDATE report_repeats SET manifest_digest = $2 WHERE id = $1")
        .bind(repeated)
        .bind(&folded_digest)
        .execute(pool)
        .await
        .expect("give the first copy the same manifest");
    assert_eq!(receipt(folded_digest).await, (repeated.0, true));
}

/// A report whose challenge is solved, ready to be posted once or more.
struct PreparedReport {
    peer: ConnectInfo<SocketAddr>,
    manifest_bytes: Vec<u8>,
    token: String,
    nonce: u64,
}

async fn prepare_report(
    application: &axum::Router,
    pool: &sqlx::PgPool,
    peer: ConnectInfo<SocketAddr>,
    manifest: &ReportManifest,
) -> PreparedReport {
    let manifest_bytes = serde_json::to_vec(manifest).expect("serialize manifest");
    // Each test request may come from the same address; only the requests themselves are under test here.
    sqlx::query("DELETE FROM rate_buckets")
        .execute(pool)
        .await
        .expect("reset rate limits");
    let response = application
        .clone()
        .oneshot(post_challenge(peer, &sha256_hex(&manifest_bytes)))
        .await
        .expect("challenge response");
    assert_eq!(response.status(), StatusCode::OK);
    let challenge: serde_json::Value = serde_json::from_slice(
        &to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("read challenge response"),
    )
    .expect("decode challenge response");
    let token = challenge["token"].as_str().expect("challenge token").to_owned();
    let expected_work = challenge["expected_work"].as_u64().expect("challenge work factor");
    let nonce = (0..u64::MAX)
        .find(|nonce| proof_is_valid(&token, *nonce, expected_work))
        .expect("find proof nonce");
    PreparedReport {
        peer,
        manifest_bytes,
        token,
        nonce,
    }
}

/// Submits a report with one attachment, named `diagnostics`, and returns the status and the receipt, if any.
async fn post_report(
    application: &axum::Router,
    pool: &sqlx::PgPool,
    report: &PreparedReport,
    attachment_bytes: &[u8],
) -> (StatusCode, Option<ReportId>) {
    sqlx::query("DELETE FROM rate_buckets")
        .execute(pool)
        .await
        .expect("reset rate limits");
    let boundary = "ladybird-reports-repeat-test";
    let mut body = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"manifest\"\r\n\
         Content-Type: application/json\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&report.manifest_bytes);
    body.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\n\
             Content-Disposition: form-data; name=\"diagnostics\"; filename=\"crash-diagnostics.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(attachment_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/reports")
        .header(CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .header("x-ladybird-challenge", &report.token)
        .header("x-ladybird-nonce", report.nonce)
        .extension(report.peer)
        .body(Body::from(body))
        .expect("build report request");
    let response = application.clone().oneshot(request).await.expect("report response");
    let status = response.status();
    let body: serde_json::Value = serde_json::from_slice(
        &to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("read report response"),
    )
    .expect("decode report response");
    let receipt = body["receipt"]
        .as_str()
        .map(|receipt| receipt.parse().expect("receipt is a report UUID"));
    (status, receipt)
}

fn new_session<'a>(authorized_team: &'a str, token_hash: &'a str) -> NewSession<'a> {
    NewSession {
        github_id: 999,
        login: "integration-test",
        authorized_team,
        token_hash,
        encrypted_access_token: "encrypted-token",
        encrypted_refresh_token: None,
        access_token_expires_at: None,
        refresh_token_expires_at: None,
        csrf_token: "integration-csrf",
        lifetime: Duration::minutes(5),
    }
}

fn post_challenge(peer: ConnectInfo<SocketAddr>, manifest_digest: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/v1/challenges")
        .header(CONTENT_TYPE, "application/json")
        .extension(peer)
        .body(Body::from(
            serde_json::json!({ "manifest_digest": manifest_digest }).to_string(),
        ))
        .expect("build challenge request")
}

/// Asserts that a CHECK constraint on text values allows exactly the variants of `E`.
async fn assert_constraint_values<E: std::fmt::Display>(pool: &sqlx::PgPool, constraint: &str, variants: &[E]) {
    let definition: String =
        sqlx::query_scalar("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = $1")
            .bind(constraint)
            .fetch_one(pool)
            .await
            .unwrap_or_else(|error| panic!("read constraint {constraint}: {error}"));

    // Quoted values appear at the odd positions when splitting on the quote.
    let allowed = definition
        .split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>();
    let declared = variants
        .iter()
        .map(ToString::to_string)
        .collect::<std::collections::BTreeSet<_>>();

    assert_eq!(declared, allowed, "{constraint} and its Rust enum disagree");
}

const STACK_INDEX_CHANNEL: &str = "ladybird_reports_stack_index";

/// Waits for a stack index announcement with exactly this payload, skipping others.
async fn wait_for_stack_index_notification(listener: &mut PgListener, payload: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let notification = listener.recv().await.expect("receive stack index work");
            if notification.payload() == payload {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no stack index announcement with payload {payload:?}"));
}

async fn indexed_count(pool: &sqlx::PgPool, report_ids: &[ReportId]) -> i64 {
    let ids = report_ids.iter().map(|id| id.0).collect::<Vec<_>>();

    sqlx::query_scalar(
        "SELECT count(DISTINCT report_id) FROM report_stack_signatures
         WHERE report_id = ANY($1)",
    )
    .bind(ids)
    .fetch_one(pool)
    .await
    .expect("count indexed reports")
}

async fn wait_until_indexed(pool: &sqlx::PgPool, report_ids: &[ReportId]) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while indexed_count(pool, report_ids).await != report_ids.len() as i64 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} reports were not indexed in time", report_ids.len()));
}

async fn count_denied_sign_ins(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'session.denied'")
        .fetch_one(pool)
        .await
        .expect("count denied sign-in events")
}

/// A report from before the fix whose issue GitHub sync reopens while the report is being linked becomes confirmed,
/// and its activity says so. The releases it names are listed by `check_fixed_in_version_matching`, which runs first.
async fn check_matching_an_issue_github_reopens(pool: &sqlx::PgPool, database: &AdminDatabase) {
    let reopened_stack = "#0 fedcba9876543210 0xd00 Web::HTML::HTMLMediaElement::reopened_while_linking() at /WebContent\n#1 fedcba9876543210 0xe00 Web::Page::reopened_caller() at /WebContent";
    let reopened_issue = insert_issue_fixed_in(
        pool,
        database,
        reopened_stack,
        60014,
        "Reopened while a report is linked",
    )
    .await;
    let from_before_fix = insert_stack_report(pool, "2026.47.7", reopened_stack, 0, &[]).await;
    let mut sync = pool.begin().await.expect("begin a sync of the issue");
    let sync_process: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *sync)
        .await
        .expect("read the sync's process");
    sqlx::query("SELECT 1 FROM issues WHERE id = $1 FOR UPDATE")
        .bind(reopened_issue)
        .execute(&mut *sync)
        .await
        .expect("lock the issue as its sync does");
    let indexing = tokio::spawn({
        let database = database.clone();
        async move { database.index_report_stack_traces(from_before_fix).await }
    });
    assert!(
        waits_for_lock_of(pool, sync_process, &indexing).await,
        "the report was linked without waiting for its issue"
    );
    sqlx::query("UPDATE issues SET state = 'unresolved', github_state = 'open', resolved_at = NULL WHERE id = $1")
        .bind(reopened_issue)
        .execute(&mut *sync)
        .await
        .expect("reopen the issue as its sync does");
    sync.commit().await.expect("finish the sync of the issue");
    indexing
        .await
        .expect("join the indexing")
        .expect("index the report from before the fix");
    let linked_to: (Option<IssueId>, String) = sqlx::query_as("SELECT issue_id, state FROM reports WHERE id = $1")
        .bind(from_before_fix)
        .fetch_one(pool)
        .await
        .expect("read the issue and state of the report");
    assert_eq!(linked_to, (Some(reopened_issue), "confirmed".to_owned()));
    let linked: serde_json::Value =
        sqlx::query_scalar("SELECT details FROM audit_events WHERE action = $1 AND entity_id = $2")
            .bind(AuditAction::ReportUpdateIssue.as_str())
            .bind(from_before_fix.0)
            .fetch_one(pool)
            .await
            .expect("read the audit event of linking the report");
    assert!(linked.get("fixed_in").is_none());
    let state_change: serde_json::Value =
        sqlx::query_scalar("SELECT details FROM audit_events WHERE action = $1 AND entity_id = $2")
            .bind(AuditAction::ReportUpdateState.as_str())
            .bind(from_before_fix.0)
            .fetch_one(pool)
            .await
            .expect("read the audit event of the report's new state");
    assert_eq!(state_change["to"], "confirmed");
}

/// A possible regression keeps its alert beside a report from before the fix that arrived just before it but hasn't
/// been matched yet: that report is linked to the issue once it is, and its own alert goes then.
async fn check_alert_of_a_regression_beside_an_unmatched_report(pool: &sqlx::PgPool, database: &AdminDatabase) {
    let stack = "#0 fedcba9876543210 0xf00 Web::HTML::HTMLMediaElement::regressed_beside_unmatched() at /WebContent\n#1 fedcba9876543210 0x1000 Web::Page::regressed_caller() at /WebContent";
    let issue = insert_issue_fixed_in(pool, database, stack, 60015, "Regressed beside an unmatched report").await;
    let alert_queued = |report_id: ReportId| async move {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM discord_report_notifications WHERE report_id = $1)")
            .bind(report_id)
            .fetch_one(pool)
            .await
            .expect("check the alert of a report")
    };

    // The report from before the fix has the signature it was accepted with, but the indexer hasn't matched it yet.
    let from_before_fix = insert_stack_report(pool, "2026.47.7", stack, 2, &[]).await;
    sqlx::query(
        "INSERT INTO report_stack_signatures (report_id, algorithm_version, fingerprint)
         SELECT $1, algorithm_version, fingerprint
         FROM report_stack_signatures
         WHERE report_id = (SELECT id FROM reports WHERE issue_id = $2)",
    )
    .bind(from_before_fix)
    .bind(issue)
    .execute(pool)
    .await
    .expect("give the report the signature it was accepted with");
    let regression = insert_stack_report(pool, "2026.48.1", stack, 1, &[]).await;
    database
        .index_report_stack_traces(regression)
        .await
        .expect("index the possible regression");
    assert!(alert_queued(regression).await);

    database
        .index_report_stack_traces(from_before_fix)
        .await
        .expect("index the report from before the fix");
    let linked_issue: Option<IssueId> = sqlx::query_scalar("SELECT issue_id FROM reports WHERE id = $1")
        .bind(from_before_fix)
        .fetch_one(pool)
        .await
        .expect("read the issue of the report from before the fix");
    assert_eq!(linked_issue, Some(issue));
    assert!(!alert_queued(from_before_fix).await);
    assert!(alert_queued(regression).await);
}

/// A resolved issue fixed in 2026.48.1, which `check_fixed_in_version_matching` lists, with one report from before its
/// fix, which gives it the signature of `stack`.
async fn insert_issue_fixed_in(
    pool: &sqlx::PgPool,
    database: &AdminDatabase,
    stack: &str,
    github_number: i64,
    title: &str,
) -> IssueId {
    let issue = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, github_number, github_url, github_repository, github_state, state, resolved_at
         ) VALUES ($1, $2, $3, $4, 'LadybirdBrowser/ladybird', 'closed', 'resolved', now())",
    )
    .bind(issue)
    .bind(title)
    .bind(github_number)
    .bind(format!(
        "https://github.com/LadybirdBrowser/ladybird/issues/{github_number}"
    ))
    .execute(pool)
    .await
    .expect("create a resolved issue");
    let seed = insert_stack_report(pool, "2026.47.7", stack, 30, &[]).await;
    database
        .index_report_stack_traces(seed)
        .await
        .expect("index the issue's first report");
    database
        .assign_report_to_issue(seed, issue, 999)
        .await
        .expect("link the issue's first report");
    sqlx::query("UPDATE issues SET fixed_in_version = '2026.48.1' WHERE id = $1")
        .bind(issue)
        .execute(pool)
        .await
        .expect("name the release with the issue's fix");
    issue
}

/// Whether `task` starts waiting for a lock that the database session `process` holds, rather than finishing first. A
/// task that does neither within a minute fails the test instead of hanging it.
async fn waits_for_lock_of<T>(pool: &sqlx::PgPool, process: i32, task: &tokio::task::JoinHandle<T>) -> bool {
    let wait = async {
        loop {
            if task.is_finished() {
                return false;
            }
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY (pg_blocking_pids(pid)))",
            )
            .bind(process)
            .fetch_one(pool)
            .await
            .expect("check whether anything waits for the lock");
            if blocked {
                return true;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), wait)
        .await
        .expect("the task neither finished nor waited for the lock within a minute")
}

/// A crash report with the stack signature of a resolved issue that says which release fixed it is linked to the issue,
/// and resolved, when it comes from a listed release published before that one. From that release or a later one, it
/// stays in triage as a possible regression.
async fn check_fixed_in_version_matching(pool: &sqlx::PgPool, database: &AdminDatabase) {
    let november = |day: u32| Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap();
    for (version, day) in [("2026.47.7", 23), ("2026.48.1", 28), ("2026.48.2", 30)] {
        database
            .add_release(version, november(day), 999)
            .await
            .expect("list a release");
    }
    let stack = "#0 fedcba9876543210 0x300 Web::HTML::HTMLMediaElement::fixed_in_release() at /WebContent\n#1 fedcba9876543210 0x400 Web::Page::fixed_in_caller() at /WebContent";
    let issue_and_state = |report_id: ReportId| async move {
        sqlx::query_as::<_, (Option<IssueId>, String)>("SELECT issue_id, state FROM reports WHERE id = $1")
            .bind(report_id)
            .fetch_one(pool)
            .await
            .expect("read the issue and state of a report")
    };
    let triage = (None, "triage".to_owned());

    let fixed_issue = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, github_number, github_url,
            github_repository, github_state, state, resolved_at
         ) VALUES (
            $1, 'Fixed in a release', 60002,
            'https://github.com/LadybirdBrowser/ladybird/issues/60002',
            'LadybirdBrowser/ladybird', 'closed', 'resolved', now()
         )",
    )
    .bind(fixed_issue)
    .execute(pool)
    .await
    .expect("create a resolved issue");
    let resolved = (Some(fixed_issue), "resolved".to_owned());

    // The issue's first report gives it its signature.
    let first = insert_stack_report(pool, "2026.47.7", stack, 30, &[]).await;
    database
        .index_report_stack_traces(first)
        .await
        .expect("index the issue's first report");
    database
        .assign_report_to_issue(first, fixed_issue, 999)
        .await
        .expect("link the issue's first report");

    // A resolved issue that doesn't say which release fixed it takes no reports.
    let waiting_older = insert_stack_report(pool, "2026.47.7", stack, 20, &[]).await;
    let waiting_newer = insert_stack_report(pool, "2026.48.2", stack, 20, &[]).await;
    for report in [waiting_older, waiting_newer] {
        database
            .index_report_stack_traces(report)
            .await
            .expect("index a report before the fix release is known");
        assert_eq!(issue_and_state(report).await, triage);
    }

    // Only a listed release can be saved.
    assert!(
        database
            .set_issue_fixed_in_version(fixed_issue, Some("2026.49.0"), 999)
            .await
            .is_err()
    );

    // Saving the release links the reports in triage from releases published before it, and only those.
    assert_eq!(
        database
            .set_issue_fixed_in_version(fixed_issue, Some("2026.48.1"), 999)
            .await
            .expect("save the release that fixed the issue"),
        1
    );
    assert_eq!(issue_and_state(waiting_older).await, resolved);
    assert_eq!(issue_and_state(waiting_newer).await, triage);
    let saved: serde_json::Value =
        sqlx::query_scalar("SELECT details FROM audit_events WHERE action = $1 AND entity_id = $2")
            .bind(AuditAction::IssueUpdateFixedIn.as_str())
            .bind(fixed_issue.0)
            .fetch_one(pool)
            .await
            .expect("read the audit event of saving the release");
    assert_eq!(saved["to"], "2026.48.1");

    // Reports that arrive afterwards are linked as they are indexed, unless they come from the release with the fix or a
    // later one, or from a version that isn't a listed release.
    let older = insert_stack_report(pool, "2026.47.7", stack, 0, &[]).await;
    let regression = insert_stack_report(pool, "2026.48.1", stack, 0, &[]).await;
    let unlisted = insert_stack_report(pool, "2026.47.8", stack, 0, &[]).await;
    let source_build = insert_stack_report(pool, "0.1.0", stack, 0, &[]).await;
    for report in [older, regression, unlisted, source_build] {
        database
            .index_report_stack_traces(report)
            .await
            .expect("index a report after the fix release is known");
    }
    assert_eq!(issue_and_state(older).await, resolved);
    assert_eq!(issue_and_state(regression).await, triage);
    assert_eq!(issue_and_state(unlisted).await, triage);
    assert_eq!(issue_and_state(source_build).await, triage);

    // A report from before the fix that was resolved with a fix of its own before it was indexed keeps that fix, and the
    // Discord alert of a report that isn't linked. It arrived long before the others, so it has no recent duplicate.
    let resolved_with_fix = insert_stack_report(pool, "2026.47.7", stack, 600, &[]).await;
    let own_fix = ReportFix {
        kind: ReportFixKind::PullRequest,
        reference: "8200".into(),
        title: "LibWeb: Fix the crash differently".into(),
        url: "https://github.com/example/example/pull/8200".into(),
    };
    database
        .resolve_reports_with_fix(&[resolved_with_fix], &own_fix, 999)
        .await
        .expect("resolve a report with its own fix");
    database
        .index_report_stack_traces(resolved_with_fix)
        .await
        .expect("index a report resolved with its own fix");
    assert_eq!(issue_and_state(resolved_with_fix).await, (None, "resolved".to_owned()));
    let kept_fix: Option<String> = sqlx::query_scalar("SELECT fix_reference FROM reports WHERE id = $1")
        .bind(resolved_with_fix)
        .fetch_one(pool)
        .await
        .expect("read the fix of a report resolved with its own fix");
    assert_eq!(kept_fix.as_deref(), Some("8200"));
    let own_fix_alert_queued: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM discord_report_notifications WHERE report_id = $1)")
            .bind(resolved_with_fix)
            .fetch_one(pool)
            .await
            .expect("check the alert of a report resolved with its own fix");
    assert!(own_fix_alert_queued);

    // The report from before the fix, which arrived with it, doesn't count as a duplicate that suppresses the possible
    // regression's alert.
    let regression_alert_queued: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM discord_report_notifications WHERE report_id = $1)")
            .bind(regression)
            .fetch_one(pool)
            .await
            .expect("check the alert of a possible regression");
    assert!(regression_alert_queued);

    // Listing a release that was missing links its reports from before the fix.
    assert_eq!(
        database
            .add_release("2026.47.8", november(24), 999)
            .await
            .expect("list a missing release"),
        1
    );
    assert_eq!(issue_and_state(unlisted).await, resolved);

    // So does a corrected time that places a release before the fix.
    assert_eq!(
        database
            .update_release("2026.48.2", november(27), 999)
            .await
            .expect("correct when a release was published"),
        1
    );
    assert_eq!(issue_and_state(waiting_newer).await, resolved);
    assert_eq!(issue_and_state(regression).await, triage);

    // And so does a later time for the release with the fix.
    database
        .add_release("2026.48.0", november(29), 999)
        .await
        .expect("list a release published after the fix");
    let between = insert_stack_report(pool, "2026.48.0", stack, 0, &[]).await;
    database
        .index_report_stack_traces(between)
        .await
        .expect("index a report from after the fix");
    assert_eq!(issue_and_state(between).await, triage);
    assert_eq!(
        database
            .update_release("2026.48.1", november(29) + Duration::hours(1), 999)
            .await
            .expect("correct when the release with the fix was published"),
        1
    );
    assert_eq!(issue_and_state(between).await, resolved);
    assert_eq!(issue_and_state(regression).await, triage);

    // A maintainer's unlinking holds when the same release is saved again, and when another release is listed.
    database
        .unlink_report_from_issue(fixed_issue, between, 999)
        .await
        .expect("unlink a report from before the fix");
    assert_eq!(issue_and_state(between).await, triage);
    assert_eq!(
        database
            .set_issue_fixed_in_version(fixed_issue, Some("2026.48.1"), 999)
            .await
            .expect("save the same release again"),
        0
    );
    assert_eq!(issue_and_state(between).await, triage);
    assert_eq!(
        database
            .add_release("2026.47.9", november(25), 999)
            .await
            .expect("list a release with no reports"),
        0
    );
    assert_eq!(issue_and_state(between).await, triage);

    // A release that an issue names can't be removed.
    assert!(database.remove_release("2026.48.1", 999).await.is_err());
    let linked: serde_json::Value =
        sqlx::query_scalar("SELECT details FROM audit_events WHERE action = $1 AND entity_id = $2")
            .bind(AuditAction::ReportUpdateIssue.as_str())
            .bind(older.0)
            .fetch_one(pool)
            .await
            .expect("read the audit event of linking a report from an older release");
    assert_eq!(linked["source"], "stack_signature");
    assert_eq!(linked["fixed_in"], "2026.48.1");
    let alert_queued: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM discord_report_notifications WHERE report_id = $1)")
            .bind(older)
            .fetch_one(pool)
            .await
            .expect("check the alert of a linked report");
    assert!(!alert_queued);

    // A possible regression is suggested on both sides.
    let suggested = database
        .potential_issue_matches(regression)
        .await
        .expect("find issues for a possible regression");
    assert!(suggested.iter().any(|issue| {
        issue.id == fixed_issue
            && issue.fixed_in_version.as_deref() == Some("2026.48.1")
            && issue.fixed_at == Some(november(29) + Duration::hours(1))
    }));
    let matches = database
        .issue_signature_matches(fixed_issue, true)
        .await
        .expect("find reports in triage with the issue's signature");
    assert!(matches.iter().any(|candidate| candidate.id == regression));

    // It can't be added to the resolved issue, which would resolve it, but only by reopening the issue as a regression.
    assert!(
        database
            .assign_report_to_issue(regression, fixed_issue, 999)
            .await
            .is_err()
    );
    assert_eq!(issue_and_state(regression).await, triage);

    // A report from a release with the fix but with another signature is added, as a maintainer chooses.
    let other_crash_stack = "#0 fedcba9876543210 0xb00 Web::HTML::HTMLMediaElement::other_crash() at /WebContent\n#1 fedcba9876543210 0xc00 Web::Page::other_caller() at /WebContent";
    let other_crash = insert_stack_report(pool, "2026.48.1", other_crash_stack, 0, &[]).await;
    database
        .index_report_stack_traces(other_crash)
        .await
        .expect("index a report with another signature");
    database
        .assign_report_to_issue(other_crash, fixed_issue, 999)
        .await
        .expect("add a report with another signature to the resolved issue");
    assert_eq!(issue_and_state(other_crash).await, resolved);

    // Adding several reports compares them with the issue's reports from before, so one from before the fix that is
    // linked first doesn't turn one from the release with the fix into a possible regression.
    let selected_stack = "#0 fedcba9876543210 0xd00 Web::HTML::HTMLMediaElement::selected_crash() at /WebContent\n#1 fedcba9876543210 0xe00 Web::Page::selected_caller() at /WebContent";
    let selected_before_fix = insert_stack_report(pool, "2026.47.7", selected_stack, 0, &[]).await;
    let selected_with_fix = insert_stack_report(pool, "2026.48.1", selected_stack, 0, &[]).await;
    for report in [selected_before_fix, selected_with_fix] {
        database
            .index_report_stack_traces(report)
            .await
            .expect("index a selected report");
    }
    database
        .assign_reports_to_issue(&[selected_with_fix, selected_before_fix], fixed_issue, 999)
        .await
        .expect("add reports from before and with the fix together");
    assert_eq!(issue_and_state(selected_before_fix).await, resolved);
    assert_eq!(issue_and_state(selected_with_fix).await, resolved);

    // Forgetting the release links nothing.
    assert_eq!(
        database
            .set_issue_fixed_in_version(fixed_issue, None, 999)
            .await
            .expect("forget the release that fixed the issue"),
        0
    );
    assert_eq!(
        database
            .find_issue(fixed_issue)
            .await
            .expect("read the issue")
            .expect("the issue exists")
            .fixed_in_version,
        None
    );

    // Saving the release again leaves a report in triage that an open issue's reports share a signature with too, as the
    // stack indexer would.
    let shared_with_open_issue = insert_stack_report(pool, "2026.47.7", stack, 0, &[]).await;
    database
        .index_report_stack_traces(shared_with_open_issue)
        .await
        .expect("index a report while no issue takes it");
    let open_issue = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, github_number, github_url, github_repository, github_state, state
         ) VALUES (
            $1, 'The same crash, still open', 60003,
            'https://github.com/LadybirdBrowser/ladybird/issues/60003',
            'LadybirdBrowser/ladybird', 'open', 'unresolved'
         )",
    )
    .bind(open_issue)
    .execute(pool)
    .await
    .expect("create an open issue");
    let open_seed = insert_stack_report(pool, "2026.47.7", stack, 0, &[]).await;
    database
        .index_report_stack_traces(open_seed)
        .await
        .expect("index the open issue's report");
    database
        .assign_report_to_issue(open_seed, open_issue, 999)
        .await
        .expect("link the open issue's report");
    assert_eq!(
        database
            .set_issue_fixed_in_version(fixed_issue, Some("2026.48.1"), 999)
            .await
            .expect("save the release again"),
        0
    );
    assert_eq!(issue_and_state(shared_with_open_issue).await, triage);

    // A rejected report doesn't give its issue a signature to link reports by.
    let rejected_stack = "#0 fedcba9876543210 0x500 Web::HTML::HTMLMediaElement::rejected_seed() at /WebContent\n#1 fedcba9876543210 0x600 Web::Page::rejected_caller() at /WebContent";
    let rejected_seed_issue = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, github_number, github_url, github_repository, github_state, state, resolved_at
         ) VALUES (
            $1, 'Fixed, with a rejected report', 60004,
            'https://github.com/LadybirdBrowser/ladybird/issues/60004',
            'LadybirdBrowser/ladybird', 'closed', 'resolved', now()
         )",
    )
    .bind(rejected_seed_issue)
    .execute(pool)
    .await
    .expect("create a resolved issue");
    let rejected_seed = insert_stack_report(pool, "2026.47.7", rejected_stack, 10, &[]).await;
    database
        .index_report_stack_traces(rejected_seed)
        .await
        .expect("index the issue's report");
    database
        .assign_report_to_issue(rejected_seed, rejected_seed_issue, 999)
        .await
        .expect("link the issue's report");
    database
        .set_report_state(rejected_seed, ReportState::Rejected, 999, None)
        .await
        .expect("reject the issue's report");
    let same_signature = insert_stack_report(pool, "2026.47.7", rejected_stack, 5, &[]).await;
    database
        .index_report_stack_traces(same_signature)
        .await
        .expect("index a report with the rejected report's signature");
    assert_eq!(
        database
            .set_issue_fixed_in_version(rejected_seed_issue, Some("2026.47.9"), 999)
            .await
            .expect("save the release that fixed the issue"),
        0
    );
    assert_eq!(issue_and_state(same_signature).await, triage);
    // Nor does it make the issue suggest itself for reports with that signature, on either side.
    let suggested = database
        .potential_issue_matches(same_signature)
        .await
        .expect("find issues for a report with the rejected report's signature");
    assert!(suggested.iter().all(|issue| issue.id != rejected_seed_issue));
    let matches = database
        .issue_signature_matches(rejected_seed_issue, true)
        .await
        .expect("find reports with the signature of the issue's accepted reports");
    assert!(matches.iter().all(|candidate| candidate.id != same_signature));

    // Once that issue is rejected, its release can be removed, which clears the issue's Fixed in.
    database
        .reject_issue(rejected_seed_issue, 999, IssueReportAction::Unlink)
        .await
        .expect("reject the issue");
    let listed = database.releases().await.expect("list the releases");
    let release = listed
        .iter()
        .find(|release| release.version == "2026.47.9")
        .expect("the release is listed");
    assert_eq!(release.fixed_issue_count, 0);
    database
        .remove_release("2026.47.9", 999)
        .await
        .expect("remove a release that only a rejected issue names");
    assert_eq!(
        database
            .find_issue(rejected_seed_issue)
            .await
            .expect("read the rejected issue")
            .expect("the rejected issue exists")
            .fixed_in_version,
        None
    );

    // A resolved issue that doesn't name a release with its fix doesn't keep another one's reports in triage, as it
    // doesn't for the stack indexer.
    let shared_stack = "#0 fedcba9876543210 0x700 Web::HTML::HTMLMediaElement::shared_signature() at /WebContent\n#1 fedcba9876543210 0x800 Web::Page::shared_caller() at /WebContent";
    let mut shared_issues = Vec::new();
    for (title, number) in [
        ("Fixed in a release, again", 60005),
        ("Fixed, with no release named", 60006),
    ] {
        let issue = IssueId::new();
        sqlx::query(
            "INSERT INTO issues (
                id, title, github_number, github_url, github_repository, github_state, state, resolved_at
             ) VALUES (
                $1, $2, $3, 'https://github.com/LadybirdBrowser/ladybird/issues/' || $3,
                'LadybirdBrowser/ladybird', 'closed', 'resolved', now()
             )",
        )
        .bind(issue)
        .bind(title)
        .bind(number)
        .execute(pool)
        .await
        .expect("create a resolved issue");
        let seed = insert_stack_report(pool, "2026.47.7", shared_stack, 10, &[]).await;
        database
            .index_report_stack_traces(seed)
            .await
            .expect("index the issue's report");
        database
            .assign_report_to_issue(seed, issue, 999)
            .await
            .expect("link the issue's report");
        shared_issues.push(issue);
    }
    let shared = insert_stack_report(pool, "2026.47.7", shared_stack, 5, &[]).await;
    database
        .index_report_stack_traces(shared)
        .await
        .expect("index a report that both issues' reports share a signature with");
    assert_eq!(
        database
            .set_issue_fixed_in_version(shared_issues[0], Some("2026.48.1"), 999)
            .await
            .expect("save the release that fixed one of the issues"),
        1
    );
    assert_eq!(
        issue_and_state(shared).await,
        (Some(shared_issues[0]), "resolved".to_owned())
    );

    // A report's suggestions keep an open issue, and a resolved one that it could be a regression of, even with fewer
    // reports than five resolved ones it predates the fix of.
    let crowded_stack = "#0 fedcba9876543210 0x900 Web::HTML::HTMLMediaElement::crowded_signature() at /WebContent\n#1 fedcba9876543210 0xa00 Web::Page::crowded_caller() at /WebContent";
    let insert_unmatched_report = |minutes_ago: i32| async move {
        let report = insert_stack_report(pool, "2026.47.7", crowded_stack, minutes_ago, &[]).await;
        sqlx::query("UPDATE reports SET auto_match_eligible = false WHERE id = $1")
            .bind(report)
            .execute(pool)
            .await
            .expect("keep a report from being matched");
        database
            .index_report_stack_traces(report)
            .await
            .expect("index a report with the crowded signature");
        report
    };
    for number in 60007..60012 {
        let issue = IssueId::new();
        sqlx::query(
            "INSERT INTO issues (
                id, title, github_number, github_url, github_repository, github_state, state, resolved_at,
                fixed_in_version
             ) VALUES (
                $1, 'Fixed in a release, once more', $2, 'https://github.com/LadybirdBrowser/ladybird/issues/' || $2,
                'LadybirdBrowser/ladybird', 'closed', 'resolved', now(), '2026.48.1'
             )",
        )
        .bind(issue)
        .bind(number)
        .execute(pool)
        .await
        .expect("create a resolved issue that names its fix release");
        for _ in 0..2 {
            let seed = insert_unmatched_report(10).await;
            database
                .assign_report_to_issue(seed, issue, 999)
                .await
                .expect("link a report of the resolved issue");
        }
    }
    let crowded_open_issue = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, github_number, github_url, github_repository, github_state, state
         ) VALUES (
            $1, 'The crowded crash, still open', 60012,
            'https://github.com/LadybirdBrowser/ladybird/issues/60012',
            'LadybirdBrowser/ladybird', 'open', 'unresolved'
         )",
    )
    .bind(crowded_open_issue)
    .execute(pool)
    .await
    .expect("create an open issue");
    let open_seed = insert_unmatched_report(10).await;
    database
        .assign_report_to_issue(open_seed, crowded_open_issue, 999)
        .await
        .expect("link the open issue's report");
    // Its report was linked before the issue named the release with its fix.
    let crowded_regressed_issue = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, github_number, github_url, github_repository, github_state, state, resolved_at
         ) VALUES (
            $1, 'The crowded crash, fixed in its release', 60013,
            'https://github.com/LadybirdBrowser/ladybird/issues/60013',
            'LadybirdBrowser/ladybird', 'closed', 'resolved', now()
         )",
    )
    .bind(crowded_regressed_issue)
    .execute(pool)
    .await
    .expect("create a resolved issue");
    let regressed_seed = insert_unmatched_report(10).await;
    database
        .assign_report_to_issue(regressed_seed, crowded_regressed_issue, 999)
        .await
        .expect("link the report of the resolved issue");
    sqlx::query("UPDATE issues SET fixed_in_version = '2026.47.7' WHERE id = $1")
        .bind(crowded_regressed_issue)
        .execute(pool)
        .await
        .expect("name the report's release as the one with the fix");
    let crowded = insert_unmatched_report(5).await;
    let suggested: Vec<IssueId> = database
        .potential_issue_matches(crowded)
        .await
        .expect("find issues for a report that seven issues match")
        .into_iter()
        .map(|issue| issue.id)
        .collect();
    assert_eq!(suggested[..2], [crowded_open_issue, crowded_regressed_issue]);
}

async fn insert_stack_report_for_matching(pool: &sqlx::PgPool, stack: &str, minutes_ago: i32) -> ReportId {
    insert_stack_report(pool, "matching-test", stack, minutes_ago, &[]).await
}

/// A ready crash report from `version`, with the stack trace and any other fields as text.
async fn insert_stack_report(
    pool: &sqlx::PgPool,
    version: &str,
    stack: &str,
    minutes_ago: i32,
    fields: &[(&str, &str)],
) -> ReportId {
    let report_id = ReportId::new();
    // One transaction, so the announcement that a report is ready is delivered only once its stack is there to be
    // found.
    let mut transaction = pool.begin().await.expect("begin test stack report");
    sqlx::query(
        "INSERT INTO reports (
            id, submission_id, manifest_digest, kind, client_version,
            build, storage_state, staging_id, created_at
         ) VALUES (
            $1, $2, repeat('d', 64), 'crash', $3,
            'release', 'ready', $4, now() - make_interval(mins => $5)
         )",
    )
    .bind(report_id)
    .bind(SubmissionId::new())
    .bind(version)
    .bind(UploadId::new())
    .bind(minutes_ago)
    .execute(&mut *transaction)
    .await
    .expect("insert test stack report");
    sqlx::query(
        "INSERT INTO report_fields
            (report_id, key, kind, value, recognized_at_submission)
         VALUES ($1, 'stack', 'stack_trace', $2, true)",
    )
    .bind(report_id)
    .bind(serde_json::json!(stack))
    .execute(&mut *transaction)
    .await
    .expect("insert test stack");
    for (key, value) in fields {
        sqlx::query(
            "INSERT INTO report_fields
                (report_id, key, kind, value, recognized_at_submission)
             VALUES ($1, $2, 'text', $3, true)",
        )
        .bind(report_id)
        .bind(key)
        .bind(serde_json::json!(value))
        .execute(&mut *transaction)
        .await
        .expect("insert test stack report field");
    }
    transaction.commit().await.expect("commit test stack report");
    report_id
}

/// A signature is new in the version its earliest report that wasn't rejected came from, with its reports from every
/// version counted, reports that describe the same system counted as one machine, and its issues listed. A report that
/// doesn't give its processors and memory describes too little to be matched with another.
async fn assert_signatures_are_new_in_the_version_they_first_came_from(pool: &sqlx::PgPool, database: &AdminDatabase) {
    async fn created_at(pool: &sqlx::PgPool, report_id: ReportId) -> chrono::DateTime<Utc> {
        sqlx::query_scalar("SELECT created_at FROM reports WHERE id = $1")
            .bind(report_id)
            .fetch_one(pool)
            .await
            .expect("read when a report was received")
    }

    let one = [("logical_cpus", "8"), ("memory", "16 GiB"), ("distribution", "ubuntu")];
    let other = [("logical_cpus", "4"), ("memory", "8 GiB"), ("distribution", "fedora")];
    let frame = |function: &str| {
        format!("#0 0720361fd22e36d09658b81f4ceaf8c9 0x1f3c3 Web::{function}() at Build/release/lib/liblagom-web.dylib")
    };
    let new_in_two = &frame("FirstSeenInTwo");
    let rejected = insert_stack_report(pool, "signature-version-1", new_in_two, 60, &one).await;
    let first = insert_stack_report(pool, "signature-version-2", new_in_two, 50, &one).await;
    let linked = insert_stack_report(pool, "signature-version-2", new_in_two, 40, &one).await;
    let newest = insert_stack_report(pool, "signature-version-3", new_in_two, 30, &other).await;
    let undescribed = [("distribution", "ubuntu")];
    insert_stack_report(pool, "signature-version-3", new_in_two, 33, &undescribed).await;
    insert_stack_report(pool, "signature-version-3", new_in_two, 32, &undescribed).await;
    let new_in_one = &frame("FirstSeenInOne");
    insert_stack_report(pool, "signature-version-1", new_in_one, 55, &one).await;
    insert_stack_report(pool, "signature-version-2", new_in_one, 45, &one).await;
    insert_stack_report(pool, "signature-version-3", &frame("OnlyInThree"), 35, &one).await;
    // Two machines whose fields, joined with the characters a value may also hold, would read the same.
    let delimited = &frame("DelimitedValues");
    let held_in_a_value = [
        ("logical_cpus", "8"),
        ("memory", "16 GiB"),
        ("desktop", "KDE;distribution=ubuntu"),
    ];
    let held_apart = [
        ("logical_cpus", "8"),
        ("memory", "16 GiB"),
        ("desktop", "KDE"),
        ("distribution", "ubuntu"),
    ];
    insert_stack_report(pool, "signature-version-4", delimited, 25, &held_in_a_value).await;
    insert_stack_report(pool, "signature-version-4", delimited, 24, &held_apart).await;
    database
        .set_report_state(rejected, ReportState::Rejected, 999, None)
        .await
        .expect("reject the earliest report");
    let issue_id = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (id, title, description, github_number, github_url, github_repository)
         VALUES ($1, 'New in a version', 'Linked to one report.', 30001,
            'https://github.com/example/example/issues/30001', 'example/example')",
    )
    .bind(issue_id)
    .execute(pool)
    .await
    .expect("insert an issue for the new signatures");
    database
        .assign_report_to_issue(linked, issue_id, 999)
        .await
        .expect("link a report with the new signature");
    database
        .drain_pending_stack_traces(std::time::Duration::ZERO)
        .await
        .expect("sign the reports");

    let new = database
        .new_signatures("signature-version-2")
        .await
        .expect("list the signatures new in version 2");
    assert_eq!(
        new.len(),
        1,
        "only the signature whose earliest accepted report came from version 2"
    );
    let signature = &new[0];
    assert!(signature.title.contains("FirstSeenInTwo"));
    assert_eq!(signature.example_report_id, newest);
    assert_eq!(signature.reports, 5);
    assert_eq!(
        signature.approximate_machines, 4,
        "one machine sent two, and each report without its processors and memory counts as its own"
    );
    assert_eq!(
        signature.reports_per_version,
        [
            ("signature-version-2".to_owned(), 2),
            ("signature-version-3".to_owned(), 3)
        ]
        .into()
    );
    assert_eq!(signature.first_seen, created_at(pool, first).await);
    assert_eq!(signature.last_seen, created_at(pool, newest).await);
    assert_eq!(signature.issue_ids, vec![issue_id]);

    let new = database
        .new_signatures("signature-version-1")
        .await
        .expect("list the signatures new in version 1");
    assert_eq!(
        new.len(),
        1,
        "the rejected report doesn't make its signature new in version 1"
    );
    assert!(new[0].title.contains("FirstSeenInOne"));

    let new = database
        .new_signatures("signature-version-4")
        .await
        .expect("list the signatures new in version 4");
    assert_eq!(new.len(), 1);
    assert_eq!((new[0].reports, new[0].approximate_machines), (2, 2));
}

fn github_issue(number: i64, title: &str) -> GithubIssue {
    GithubIssue {
        id: number + 90_000,
        number,
        title: title.into(),
        body: Some("Created while assigning a report.".into()),
        html_url: format!("https://github.com/LadybirdBrowser/ladybird/issues/{number}"),
        state: GithubIssueState::Open,
        updated_at: Utc::now(),
        state_reason: None,
    }
}
