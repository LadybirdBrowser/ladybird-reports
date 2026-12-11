use ladybird_reports::{
    application::backfill_failure_reasons,
    domain::{AttachmentId, AuditAction, IssueId, ReportId, ReportKind, SubmissionId, UploadId, sha256_hex},
    error::Result,
    infrastructure::{
        SecretCipher,
        attachments::FileAttachmentStore,
        database::{AdminDatabase, FAILURE_REASON_BATCH_SIZE},
        hash_secret, random_token, read_secret,
    },
    runtime::required_environment,
};
use sqlx::postgres::PgPoolOptions;

const REPORT_ID: &str = "01a0a536-01cd-7ac7-a3cf-ae6a2d5030e5";
const SUBMISSION_ID: &str = "01a0a536-01d0-7c59-9b22-b9b210042528";
const STAGING_ID: &str = "01a0a536-01d2-7668-ad21-8f997d60ebb3";
const WEB_CONTENT_STACK: &str = include_str!("../../tests/fixtures/webcontent-stack.txt");
/// The stack of the resolved issue's reports, so that they have a signature of their own.
const RESOLVED_STACK: &str = "#0 fedcba9876543210 0x300 Web::HTML::HTMLMediaElement::fixed_in_release() at /WebContent\n#1 fedcba9876543210 0x400 Web::Page::fixed_in_caller() at /WebContent";

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BROWSER_TEST_FIXTURE").as_deref() != Ok("enabled") {
        panic!("browser_test_fixture may only run with BROWSER_TEST_FIXTURE=enabled");
    }

    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&required_environment("ADMIN_DATABASE_URL")?)
        .await?;
    let session_token = random_token();
    let encrypted_access_token =
        SecretCipher::new(read_secret("SESSION_ENCRYPTION_KEY")?).encrypt("browser-test-token")?;

    let mut transaction = pool.begin().await?;

    // Browser tests own a deterministic view of the management database. The PostgreSQL instance is disposable, but
    // Rust integration tests may have populated it earlier in the same local or CI test job.
    sqlx::query(
        "TRUNCATE
            audit_events,
            attachments,
            report_fields,
            reports,
            issues,
            releases,
            sessions,
            maintainers
         RESTART IDENTITY CASCADE",
    )
    .execute(&mut *transaction)
    .await?;

    // The oldest events: enough to push the audit log past one page. They are inserted first so every event created
    // below stays on the first page.
    sqlx::query(
        "INSERT INTO audit_events (action, details, created_at)
         SELECT
            'fixture.history',
            jsonb_build_object('sequence', sequence),
            now() - make_interval(days => 30, mins => sequence)
         FROM generate_series(1, 130) AS sequence",
    )
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        "UPDATE runtime_configuration
         SET value = jsonb_set(
             value || jsonb_build_object('admin_base_url', 'http://127.0.0.1:3100'),
             '{github,reports_issue_field_id}',
             '98500'
         )
         WHERE singleton = true",
    )
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        "INSERT INTO maintainers (github_id, login)
         VALUES (12345, 'browser-tester')
         ON CONFLICT (github_id) DO UPDATE SET login = excluded.login",
    )
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        "INSERT INTO sessions (
            token_hash,
            github_id,
            encrypted_access_token,
            csrf_token,
            membership_verified_at,
            expires_at
         )
         VALUES ($1, 12345, $2, 'browser-test-csrf', now(), now() + interval '1 hour')
         ON CONFLICT (token_hash) DO NOTHING",
    )
    .bind(hash_secret(&session_token))
    .bind(encrypted_access_token)
    .execute(&mut *transaction)
    .await?;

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
            source_client_key
         )
         VALUES (
            $1,
            $2,
            repeat('a', 64),
            'web_compat',
            '0.1.0-browser-test',
            'debug',
            'ready',
            $3,
            repeat('b', 64)
         )
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(REPORT_ID.parse::<ReportId>().expect("valid fixture UUIDv7"))
    .bind(SUBMISSION_ID.parse::<SubmissionId>().expect("valid fixture UUIDv7"))
    .bind(STAGING_ID.parse::<UploadId>().expect("valid fixture UUIDv7"))
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        "INSERT INTO report_fields (
            report_id,
            key,
            kind,
            value,
            recognized_at_submission
         )
         VALUES
            ($1, 'stack', 'multiline', $2, true),
            ($1, 'platform', 'text', $3, true),
            ($1, 'architecture', 'text', $4, true),
            ($1, 'signal', 'text', $5, true),
            ($1, 'future-field', 'text', $6, false),
            ($1, 'git_commit', 'text', $7, true),
            ($1, 'build_configuration', 'text', $8, true),
            ($1, 'cpp_compiler', 'text', $9, true),
            ($1, 'url', 'text', $10, true),
            ($1, 'platform_features', 'platform_features', $11, true)
         ON CONFLICT (report_id, key) DO NOTHING",
    )
    .bind(REPORT_ID.parse::<ReportId>().expect("valid fixture UUIDv7"))
    .bind(serde_json::json!(WEB_CONTENT_STACK.trim()))
    .bind(serde_json::json!("macOS"))
    .bind(serde_json::json!("arm64"))
    .bind(serde_json::json!("SIGABRT"))
    .bind(serde_json::json!("<script>window.fixtureWasExecuted = true</script>"))
    .bind(serde_json::json!("654cf9b187384fa8855eac4fbafaa70e75497083"))
    .bind(serde_json::json!("debug"))
    .bind(serde_json::json!("AppleClang 21.0.0.21000101"))
    .bind(serde_json::json!("https://example.test/checkout?step=payment"))
    .bind(serde_json::json!([
        { "id": "gpu_painting", "process": "Compositor", "state": "Enabled", "forced": false, "reason": "" },
        {
            "id": "ycbcr_import",
            "process": "Compositor",
            "dependency": "gpu_painting",
            "state": "Enabled",
            "forced": true,
            "reason": "Overrides --disable-features",
        },
        {
            "id": "vulkan_video",
            "process": "VideoDecoderServer",
            "dependency": "ycbcr_import",
            "state": "Enabled",
            "forced": false,
            "reason": "",
        },
        {
            "id": "vulkan_video.bundled_ffmpeg",
            "process": "VideoDecoderServer",
            "dependency": "vulkan_video",
            "state": "Blocklisted",
            "forced": false,
            "reason": "NVIDIA driver bug repeats AV1 frames with many tiles (#14510)",
            "rule": "nvidia-av1-tiles",
        },
    ]))
    .execute(&mut *transaction)
    .await?;

    let attachment_id = AttachmentId::new();
    let mut attachment_bytes = b"Ladybird crash report, format 1\n\
        Process: WebContent\n\
        Verification failed: false at Libraries/LibMedia/FFmpeg/FFmpegVideoDecoder.cpp:235\n\
        Native stack (binary build ID, object address):\n#0 unavailable\n"
        .to_vec();
    attachment_bytes.resize(3756, b'x');
    let storage_key = format!("reports/{REPORT_ID}/{attachment_id}");
    let attachment_directory = FileAttachmentStore::open(required_environment("ATTACHMENT_ROOT")?)
        .await?
        .report_directory(REPORT_ID.parse::<ReportId>().expect("valid fixture UUIDv7"));
    if tokio::fs::try_exists(&attachment_directory).await? {
        tokio::fs::remove_dir_all(&attachment_directory).await?;
    }
    tokio::fs::create_dir_all(&attachment_directory).await?;
    tokio::fs::write(attachment_directory.join(attachment_id.to_string()), &attachment_bytes).await?;
    sqlx::query(
        "INSERT INTO attachments
            (id, report_id, client_reference, name, media_type, size, sha256, storage_key)
         VALUES ($1, $2, $3, 'crash-diagnostics.txt', 'text/plain', $4, $5, $6)",
    )
    .bind(attachment_id)
    .bind(REPORT_ID.parse::<ReportId>().expect("valid fixture UUIDv7"))
    .bind("diagnostics")
    .bind(attachment_bytes.len() as i64)
    .bind(sha256_hex(&attachment_bytes))
    .bind(storage_key)
    .execute(&mut *transaction)
    .await?;

    // A tall screenshot, to show that it is shrunk to fit instead of taking over the page.
    let screenshot_id = AttachmentId::new();
    let screenshot_bytes = tall_screenshot_png()?;
    tokio::fs::write(attachment_directory.join(screenshot_id.to_string()), &screenshot_bytes).await?;
    sqlx::query(
        "INSERT INTO attachments
            (id, report_id, client_reference, name, media_type, size, sha256, storage_key)
         VALUES ($1, $2, $3, 'screenshot.png', 'image/png', $4, $5, $6)",
    )
    .bind(screenshot_id)
    .bind(REPORT_ID.parse::<ReportId>().expect("valid fixture UUIDv7"))
    .bind("screenshot")
    .bind(screenshot_bytes.len() as i64)
    .bind(sha256_hex(&screenshot_bytes))
    .bind(format!("reports/{REPORT_ID}/{screenshot_id}"))
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        "INSERT INTO audit_events (actor, action)
         VALUES (12345, $1)",
    )
    .bind(AuditAction::SessionSignedIn)
    .execute(&mut *transaction)
    .await?;

    sqlx::query(
        "INSERT INTO audit_events (action, entity_id, details)
         VALUES ($1, $2, '{\"kind\": \"web_compat\"}'::jsonb)",
    )
    .bind(AuditAction::ReportSubmitted)
    .bind(REPORT_ID.parse::<ReportId>().expect("valid fixture UUIDv7"))
    .execute(&mut *transaction)
    .await?;

    let resolved_issue_id = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id, title, description, github_number, github_url, github_repository,
            state, github_state, resolved_at
         )
         VALUES (
            $1, 'Fixed in a nightly', 'Already fixed.', 5000,
            'https://github.com/LadybirdBrowser/ladybird/issues/5000',
            'LadybirdBrowser/ladybird', 'resolved', 'closed', now()
         )",
    )
    .bind(resolved_issue_id)
    .execute(&mut *transaction)
    .await?;

    let existing_issue_id = IssueId::new();
    sqlx::query(
        "INSERT INTO issues (
            id,
            title,
            description,
            github_number,
            github_url,
            github_repository
         )
         VALUES (
            $1,
            'Intermittent navigation timeout',
            'Reports collected while investigating navigation stalls.',
            4812,
            'https://github.com/LadybirdBrowser/ladybird/issues/4812',
            'LadybirdBrowser/ladybird'
         )",
    )
    .bind(existing_issue_id)
    .execute(&mut *transaction)
    .await?;

    let example_reports = [
        ExampleReport {
            kind: ReportKind::Crash,
            client_version: "Ladybird Nightly 2026-09-15",
            build: "macOS · arm64 · Release",
            platform: "macOS",
            architecture: "arm64",
            hours_ago: 1,
            issue_id: None,
            confirmed: false,
        },
        ExampleReport {
            kind: ReportKind::WebCompat,
            client_version: "Ladybird Nightly 2026-09-15",
            build: "ConfirmedOS · arm64 · Release",
            platform: "ConfirmedOS",
            architecture: "arm64",
            hours_ago: 2,
            issue_id: None,
            confirmed: true,
        },
        ExampleReport {
            kind: ReportKind::WebCompat,
            client_version: "Ladybird Nightly 2026-09-15",
            build: "Linux · x86_64 · Debug",
            platform: "Linux",
            architecture: "x86_64",
            hours_ago: 3,
            issue_id: None,
            confirmed: false,
        },
        ExampleReport {
            kind: ReportKind::Crash,
            client_version: "0.7.0-alpha",
            build: "macOS · arm64 · ASan",
            platform: "macOS",
            architecture: "arm64",
            hours_ago: 7,
            issue_id: None,
            confirmed: false,
        },
        ExampleReport {
            kind: ReportKind::WebCompat,
            client_version: "Ladybird Nightly 2026-09-14",
            build: "Linux · x86_64 · Release",
            platform: "Linux",
            architecture: "x86_64",
            hours_ago: 18,
            issue_id: Some(existing_issue_id),
            confirmed: false,
        },
    ];

    for report in example_reports {
        insert_example_report(&mut transaction, report).await?;
    }

    // Linked to a resolved issue, so the report is resolved too.
    insert_example_report(
        &mut transaction,
        ExampleReport {
            kind: ReportKind::Crash,
            client_version: "Resolved fixture",
            build: "ResolvedOS · arm64 · Release",
            platform: "ResolvedOS",
            architecture: "arm64",
            hours_ago: 5,
            issue_id: Some(resolved_issue_id),
            confirmed: false,
        },
    )
    .await?;

    sqlx::query(
        "INSERT INTO releases (version, published_at) VALUES
            ('2026.47.7', '2026-11-23T01:04:31Z'),
            ('2026.48.1', '2026-11-28T23:14:59Z'),
            ('2026.48.2', '2026-11-30T02:06:48Z')",
    )
    .execute(&mut *transaction)
    .await?;

    // Three reports in triage share the resolved issue's signature: one from a release published before the one the fix
    // test gives the issue, one from a later release, and one from a source build, which isn't a listed release.
    for (client_version, hours_ago) in [("2026.47.7", 4), ("2026.48.2", 3), ("0.1.0", 2)] {
        insert_example_report(
            &mut transaction,
            ExampleReport {
                kind: ReportKind::Crash,
                client_version,
                build: "FixedOS · arm64 · Release",
                platform: "FixedOS",
                architecture: "arm64",
                hours_ago,
                issue_id: None,
                confirmed: false,
            },
        )
        .await?;
    }
    // A rejected report from the later release shares it too, so it can't reopen the issue as a regression.
    insert_example_report(
        &mut transaction,
        ExampleReport {
            kind: ReportKind::Crash,
            client_version: "2026.48.2",
            build: "FixedOS · x86_64 · Release",
            platform: "FixedOS",
            architecture: "x86_64",
            hours_ago: 1,
            issue_id: None,
            confirmed: false,
        },
    )
    .await?;
    sqlx::query("UPDATE reports SET state = 'rejected' WHERE build = 'FixedOS · x86_64 · Release'")
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "UPDATE report_fields SET value = $1
         WHERE key = 'stack'
            AND report_id IN (
                SELECT id FROM reports
                WHERE client_version = 'Resolved fixture' OR build LIKE 'FixedOS · %'
            )",
    )
    .bind(serde_json::json!(RESOLVED_STACK))
    .execute(&mut *transaction)
    .await?;
    // The signal is part of the signature, and the issue's report has one, as reports linked to an issue do here.
    sqlx::query(
        "INSERT INTO report_fields
            (report_id, key, kind, value, recognized_at_submission)
         SELECT id, 'signal', 'text', '\"SIGABRT\"'::jsonb, true
         FROM reports
         WHERE build LIKE 'FixedOS · %'",
    )
    .execute(&mut *transaction)
    .await?;

    // Keep one older, exact-signature report in triage for the issue view. Historical reports are reviewed by a
    // maintainer rather than auto-linked.
    sqlx::query(
        "UPDATE reports
         SET auto_match_eligible = false
         WHERE build = 'Linux · x86_64 · Debug'",
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "INSERT INTO report_fields
            (report_id, key, kind, value, recognized_at_submission)
         SELECT id, 'signal', 'text', '\"SIGABRT\"'::jsonb, true
         FROM reports
         WHERE build = 'Linux · x86_64 · Debug'",
    )
    .execute(&mut *transaction)
    .await?;

    for index in 0..52 {
        insert_example_report(
            &mut transaction,
            ExampleReport {
                kind: if index % 2 == 0 {
                    ReportKind::Crash
                } else {
                    ReportKind::WebCompat
                },
                client_version: "Pagination fixture",
                build: "PaginationOS · x86_64 · Release",
                platform: "PaginationOS",
                architecture: "x86_64",
                hours_ago: 24 + index,
                issue_id: None,
                confirmed: false,
            },
        )
        .await?;
    }

    // Two crashes and two web compatibility reports for the bulk actions, rejected so that the default list doesn't
    // count them.
    for index in 0..4 {
        insert_example_report(
            &mut transaction,
            ExampleReport {
                kind: if index % 2 == 0 {
                    ReportKind::Crash
                } else {
                    ReportKind::WebCompat
                },
                client_version: "Bulk fixture",
                build: "BulkOS · x86_64 · Release",
                platform: "BulkOS",
                architecture: "x86_64",
                hours_ago: 2 + index,
                issue_id: None,
                confirmed: false,
            },
        )
        .await?;
    }
    sqlx::query("UPDATE reports SET state = 'rejected' WHERE client_version = 'Bulk fixture'")
        .execute(&mut *transaction)
        .await?;

    // The source of the newest pagination report sent it twice more, as a browser caught in a crash loop would. The
    // repeats and their submissions have version 7 IDs, as those a client is given: 01a0a536-0000-7000-8000-000000000001
    // and …002, and …011 and …012.
    sqlx::query(
        "WITH repeats AS (
            INSERT INTO report_repeats (id, report_id, submission_id, manifest_digest, received_at)
            SELECT
                format('01a0a536-0000-7000-8000-%s', lpad(repeat::text, 12, '0'))::uuid,
                newest.id,
                format('01a0a536-0000-7000-8000-%s', lpad((repeat + 10)::text, 12, '0'))::uuid,
                newest.manifest_digest,
                newest.created_at + make_interval(mins => repeat)
            FROM (
                SELECT id, manifest_digest, created_at
                FROM reports
                WHERE client_version = 'Pagination fixture'
                ORDER BY created_at DESC
                LIMIT 1
            ) AS newest, generate_series(1, 2) AS repeat
            RETURNING id, report_id, submission_id, manifest_digest, received_at
         )
         INSERT INTO audit_events (action, entity_id, details, created_at)
         SELECT
            $1,
            report_id,
            jsonb_build_object('report_id', id, 'submission_id', submission_id, 'manifest_digest', manifest_digest),
            received_at
         FROM repeats",
    )
    .bind(AuditAction::ReportResubmitted)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    // Exercise the same backfill used for reports submitted before deployment.
    let database = AdminDatabase::from_pool(pool);
    database.drain_pending_stack_traces(std::time::Duration::ZERO).await?;
    let attachments = FileAttachmentStore::open(required_environment("ATTACHMENT_ROOT")?).await?;
    while backfill_failure_reasons(&database, &attachments).await? == FAILURE_REASON_BATCH_SIZE {}

    println!("{session_token}");
    Ok(())
}

#[derive(Clone, Copy)]
struct ExampleReport<'a> {
    kind: ReportKind,
    client_version: &'a str,
    build: &'a str,
    platform: &'a str,
    architecture: &'a str,
    hours_ago: i32,
    issue_id: Option<IssueId>,
    confirmed: bool,
}

async fn insert_example_report(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    report: ExampleReport<'_>,
) -> Result<()> {
    let report_id = ReportId::new();
    let submission_id = SubmissionId::new();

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
            state,
            created_at,
            updated_at
         )
         VALUES (
            $1,
            $2,
            repeat('c', 64),
            $3,
            $4,
            $5,
            'ready',
            $6,
            repeat('d', 64),
            $7,
            CASE WHEN $7::uuid IS NOT NULL OR $9 THEN 'confirmed' ELSE 'triage' END,
            now() - make_interval(hours => $8),
            now() - make_interval(hours => $8)
         )",
    )
    .bind(report_id)
    .bind(submission_id)
    .bind(report.kind)
    .bind(report.client_version)
    .bind(report.build)
    .bind(UploadId::new())
    .bind(report.issue_id)
    .bind(report.hours_ago)
    .bind(report.confirmed)
    .execute(&mut **transaction)
    .await?;

    sqlx::query(
        "INSERT INTO report_fields (
            report_id,
            key,
            kind,
            value,
            recognized_at_submission
         )
         VALUES
            ($1, 'platform', 'text', $2, true),
            ($1, 'architecture', 'text', $3, true),
            ($1, 'stack', 'multiline', $4, true)",
    )
    .bind(report_id)
    .bind(serde_json::json!(report.platform))
    .bind(serde_json::json!(report.architecture))
    .bind(serde_json::json!(WEB_CONTENT_STACK.trim()))
    .execute(&mut **transaction)
    .await?;

    if report.issue_id.is_some() {
        sqlx::query(
            "INSERT INTO report_fields
                (report_id, key, kind, value, recognized_at_submission)
             VALUES ($1, 'signal', 'text', $2, true)",
        )
        .bind(report_id)
        .bind(serde_json::json!("SIGABRT"))
        .execute(&mut **transaction)
        .await?;
    }

    sqlx::query(
        "INSERT INTO audit_events (action, entity_id, details, created_at)
         VALUES (
            $4,
            $1,
            jsonb_build_object('kind', $2::text),
            now() - make_interval(hours => $3)
         )",
    )
    .bind(report_id)
    .bind(report.kind)
    .bind(report.hours_ago)
    .bind(AuditAction::ReportSubmitted)
    .execute(&mut **transaction)
    .await?;

    Ok(())
}

/// A PNG of 1200 by 3000 pixels, as a page that scrolls a long way would give.
fn tall_screenshot_png() -> Result<Vec<u8>> {
    const WIDTH: u32 = 1200;
    const HEIGHT: u32 = 3000;

    let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 3) as usize);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            pixels.extend([(x * 255 / WIDTH) as u8, (y * 255 / HEIGHT) as u8, 128]);
        }
    }

    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, WIDTH, HEIGHT);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&pixels))
        .map_err(ladybird_reports::error::AppError::internal)?;
    Ok(bytes)
}
