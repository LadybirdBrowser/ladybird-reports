-- The first listed release with an issue's fix, after which every later release has it too. Crash reports with the
-- issue's stack signature from a release published before it are linked to the issue, and ones from it or a later
-- release are shown as possible regressions.

ALTER TABLE public.issues ADD COLUMN fixed_in_version text REFERENCES public.releases (version);
