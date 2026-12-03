use std::time::Duration;

use crate::{
    error::Result,
    infrastructure::{
        attachments::FileAttachmentStore,
        database::{AdminDatabase, RepeatCheck},
    },
};

const BACKLOG_PAUSE: Duration = Duration::from_millis(100);
const RETRY_DELAY: Duration = Duration::from_secs(30);

/// Keeps stack trace signatures current for as long as the process runs. Before that, it checks each report whose files
/// were stored for whether its source sent it before, as nothing shows, indexes or announces a report until then.
///
/// It waits for the database to announce work instead of polling for it. On start, and again whenever its connection or
/// an indexing run fails, it first scans for traces that were never indexed, so a report that became ready while the
/// service was down or disconnected is not left behind.
pub async fn run_stack_indexer(database: AdminDatabase, attachments: FileAttachmentStore) {
    // TODO: Remove this fold, with `AdminDatabase::fold_earlier_repeats`, its test and its paragraph in
    // docs/architecture.md, in a release made once the release that introduced it has been deployed for 48 hours. By
    // then every report from before it has lost its source identifier, so it can no longer find anything to fold.
    if let Err(error) = fold_earlier_repeats(&database, &attachments).await {
        tracing::warn!(event = "report.fold_earlier_repeats_failed", ?error);
    }

    loop {
        if let Err(error) = index_until_it_fails(&database, &attachments).await {
            tracing::warn!(event = "stack_index.failed", ?error);
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }
}

async fn index_until_it_fails(database: &AdminDatabase, attachments: &FileAttachmentStore) -> Result<()> {
    // Subscribe before scanning, so nothing that arrives during the scan is missed.
    let mut listener = database.listen_for_stack_index_work().await?;

    check_stored_reports(database, attachments).await?;
    let count = database.drain_pending_stack_traces(BACKLOG_PAUSE).await?;
    tracing::info!(event = "stack_index.startup_check_complete", count);

    loop {
        // `None` means the connection dropped and was re-established, so announcements may have been lost; scanning
        // again covers them.
        if listener.try_recv().await?.is_none() {
            tracing::warn!(event = "stack_index.listener_reconnected");
        }

        // Announcements already queued need no scans of their own: the scan that follows sees everything they refer to.
        while let Ok(Ok(Some(_))) = tokio::time::timeout(Duration::ZERO, listener.try_recv()).await {}

        check_stored_reports(database, attachments).await?;
        let count = database.drain_pending_stack_traces(BACKLOG_PAUSE).await?;
        if count > 0 {
            tracing::info!(event = "stack_index.batch_complete", count);
        }
    }
}

/// Checks the reports whose files were stored, oldest first, and returns how many it checked.
pub async fn check_stored_reports(database: &AdminDatabase, attachments: &FileAttachmentStore) -> Result<usize> {
    let mut count = 0;

    while let Some(outcome) = database.check_next_stored_report().await? {
        count += 1;
        remove_repeat_files(attachments, outcome).await;
    }

    Ok(count)
}

/// Folds the reports that repeated an earlier one before reports were checked on arrival, and returns how many.
pub async fn fold_earlier_repeats(database: &AdminDatabase, attachments: &FileAttachmentStore) -> Result<usize> {
    let repeats = database.fold_earlier_repeats().await?;
    let count = repeats.len();

    for repeat in repeats {
        remove_repeat_files(attachments, repeat).await;
    }

    Ok(count)
}

async fn remove_repeat_files(attachments: &FileAttachmentStore, outcome: RepeatCheck) {
    if let RepeatCheck::Repeated { report_id, original } = outcome {
        tracing::info!(event = "report.repeated", %report_id, %original);
        // Should this fail, the files stay behind, as those of a failed purge do.
        if let Err(error) = attachments.remove_report(report_id).await {
            tracing::warn!(event = "report.repeated_files_failed", %report_id, ?error);
        }
    }
}
