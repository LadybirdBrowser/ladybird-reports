-- A repeat is kept in a table of its own, beside the `report.resubmitted` event of the report it repeats, so that it
-- lasts as long as that report rather than as long as the audit log keeps events. The event stays for the report's
-- activity. Repeats recorded so far are copied from their events, for the reports that still exist.

CREATE TABLE public.report_repeats (
    id uuid PRIMARY KEY,
    report_id uuid NOT NULL REFERENCES public.reports(id) ON DELETE CASCADE,
    submission_id uuid NOT NULL,
    manifest_digest text NOT NULL,
    received_at timestamp with time zone NOT NULL,
    CONSTRAINT report_repeats_id_check CHECK (public.is_uuid_v7(id)),
    CONSTRAINT report_repeats_submission_id_check CHECK (public.is_uuid(submission_id)),
    CONSTRAINT report_repeats_manifest_digest_check CHECK (manifest_digest ~ '^[0-9a-f]{64}$')
);

CREATE INDEX report_repeats_report_id_idx ON public.report_repeats (report_id, received_at);
-- Not unique: a submission sent again while its first copy was uploading is accepted a second time once the first is
-- folded, and the second copy is folded too.
CREATE INDEX report_repeats_submission_id_idx ON public.report_repeats (submission_id);

-- A report folded at startup could have repeats of its own, whose events stayed on it once it was deleted. They are
-- copied to the report it was folded into, found through the event of that fold, which keeps the folded report's ID.
-- Every fold went to an earlier report, so following them ends at the one that remains. `UNION` drops a link it has
-- followed already, so the search would end even if the events ever formed a loop.
WITH RECURSIVE
    repeats AS (
        SELECT
            (details->>'report_id')::uuid AS id,
            entity_id AS report_id,
            (details->>'submission_id')::uuid AS submission_id,
            details->>'manifest_digest' AS manifest_digest,
            created_at AS received_at
        FROM public.audit_events
        WHERE action = 'report.resubmitted'
    ),
    folded_into (id, report_id) AS (
        SELECT id, report_id FROM repeats
        UNION
        SELECT folded_into.id, repeats.report_id
        FROM folded_into
        JOIN repeats ON repeats.id = folded_into.report_id
    )
INSERT INTO public.report_repeats (id, report_id, submission_id, manifest_digest, received_at)
SELECT DISTINCT ON (repeats.id)
    repeats.id,
    folded_into.report_id,
    repeats.submission_id,
    repeats.manifest_digest,
    repeats.received_at
FROM repeats
JOIN folded_into ON folded_into.id = repeats.id
JOIN public.reports ON reports.id = folded_into.report_id
ORDER BY repeats.id, folded_into.report_id
ON CONFLICT DO NOTHING;

UPDATE public.audit_events
SET entity_id = report_repeats.report_id
FROM public.report_repeats
WHERE audit_events.action = 'report.resubmitted'
    AND (audit_events.details->>'report_id')::uuid = report_repeats.id
    AND audit_events.entity_id <> report_repeats.report_id;

DROP INDEX public.audit_events_repeated_submissions;

-- A submission that repeated a report has no row of its own. Its receipt is the one it was given, and its files are
-- those of the report it repeats. Of several copies of a submission, a retry is given the first with its manifest.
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
                report_repeats.id,
                report_repeats.manifest_digest = digest,
                reports.storage_state,
                reports.staging_id
            )::report_receipt
        FROM report_repeats
        JOIN reports ON reports.id = report_repeats.report_id
        WHERE report_repeats.submission_id = submission
    ) AS receipts
    ORDER BY (receipt).digest_matches DESC, (receipt).report_id
    LIMIT 1;
$$;
