-- The first listed release with an issue's fix, after which every later release has it too. Crash reports with the
-- issue's stack signature from a release published before it are linked to the issue, and ones from it or a later
-- release are shown as possible regressions.

ALTER TABLE public.issues ADD COLUMN fixed_in_version text REFERENCES public.releases (version);

-- A report a maintainer unlinked from an issue isn't linked to one automatically again. Unlinking marks it from now on,
-- and the reports unlinked before are marked from the audit event of their unlink. Rejecting an issue sends its reports
-- back to triage with the same event, but leaves them to be linked again, so those aren't marked. A rejection records
-- them in the same transaction as the issue's own event, and so at the same time, which an unlink never does.
UPDATE public.reports
SET auto_match_eligible = false
WHERE reports.issue_id IS NULL
    AND reports.auto_match_eligible
    AND EXISTS (
        SELECT 1
        FROM public.audit_events AS unlinked
        WHERE unlinked.entity_id = reports.id
            AND unlinked.action = 'report.update_issue'
            AND unlinked.details->'to' = 'null'::jsonb
            AND NOT EXISTS (
                SELECT 1
                FROM public.audit_events AS rejected
                WHERE rejected.entity_id = (unlinked.details->>'from')::uuid
                    AND rejected.created_at = unlinked.created_at
            )
    );
