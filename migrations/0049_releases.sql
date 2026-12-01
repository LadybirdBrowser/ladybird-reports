-- The Ladybird releases that maintainers have listed, and when each was published. A version is whatever text a release
-- reports, so it is kept as written.

CREATE TABLE public.releases (
    version text PRIMARY KEY CHECK (length(version) BETWEEN 1 AND 256),
    published_at timestamptz NOT NULL
);
