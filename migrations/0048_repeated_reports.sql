-- Once its files are, a report waits as `stored` until the admin service has checked whether its source sent it before.
-- A repeat is deleted and recorded as a `report.resubmitted` event of the report it repeats, which
-- `find_report_receipt` reads to answer retries of its submission. The failure reason the admin service derives from a
-- crash's diagnostics is marked, so that the comparison leaves it out; existing ones are the unrecognized
-- `failure_reason`s, as that field has been defined since the baseline.

ALTER TABLE public.report_fields ADD COLUMN derived boolean DEFAULT false NOT NULL;

UPDATE public.report_fields
SET derived = true
WHERE key = 'failure_reason'
    AND kind = 'text'
    AND NOT recognized_at_submission;

ALTER TABLE public.reports DROP CONSTRAINT reports_storage_state_check;
ALTER TABLE public.reports ADD CONSTRAINT reports_storage_state_check
    CHECK (storage_state = ANY (ARRAY['pending_files', 'stored', 'ready']));

CREATE INDEX reports_awaiting_repeat_check ON public.reports USING btree (created_at, id)
    WHERE storage_state = 'stored';

CREATE INDEX reports_by_source ON public.reports USING btree (source_client_key, created_at DESC)
    WHERE source_client_key IS NOT NULL AND storage_state = 'ready';

CREATE UNIQUE INDEX audit_events_repeated_submissions ON public.audit_events USING btree ((details->>'submission_id'))
    WHERE action = 'report.resubmitted';

CREATE OR REPLACE FUNCTION public.mark_report_storage_ready(report uuid, upload_staging_id uuid) RETURNS boolean
    LANGUAGE sql SECURITY DEFINER
    SET search_path TO 'public', 'pg_temp'
    AS $$
    WITH updated AS (
        UPDATE reports
        SET storage_state = 'stored', updated_at = now()
        WHERE id = report
            AND staging_id = upload_staging_id
            AND storage_state = 'pending_files'
        RETURNING 1
    )
    SELECT EXISTS(SELECT 1 FROM updated);
$$;

-- A submission that repeated a report has no row of its own. Its receipt is the one it was given, and its files are
-- those of the report it repeats.
CREATE OR REPLACE FUNCTION public.find_report_receipt(submission uuid, digest text) RETURNS public.report_receipt
    LANGUAGE sql SECURITY DEFINER
    SET search_path TO 'public', 'pg_temp'
    AS $$
    SELECT receipt
    FROM (
        SELECT
            ROW(
                reports.id,
                reports.manifest_digest = digest,
                reports.storage_state,
                reports.staging_id
            )::report_receipt AS receipt
        FROM reports
        WHERE reports.submission_id = submission
        UNION ALL
        SELECT
            ROW(
                (audit_events.details->>'report_id')::uuid,
                audit_events.details->>'manifest_digest' = digest,
                reports.storage_state,
                reports.staging_id
            )::report_receipt
        FROM audit_events
        JOIN reports ON reports.id = audit_events.entity_id
        WHERE audit_events.action = 'report.resubmitted'
            AND audit_events.details->>'submission_id' = submission::text
    ) AS receipts
    LIMIT 1;
$$;

-- The admin service checks stored reports before it indexes those that became ready, and waits for both on one channel.
CREATE TRIGGER notify_stack_index_after_storage_stored
    AFTER UPDATE OF storage_state ON public.reports
    FOR EACH ROW WHEN (old.storage_state <> 'stored' AND new.storage_state = 'stored')
    EXECUTE FUNCTION public.notify_report_ready_for_stack_index();
