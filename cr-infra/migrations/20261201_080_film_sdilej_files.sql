-- Films we uploaded to sdilej.cz with the standalone `sdilejcz` uploader
-- (issue #799). Playback goes through our premium sdilej.cz account, so this
-- source is administrator-only for now.
--
-- Deliberately NOT stored in `video_sources`: rows there drive the public
-- "has a playable source" listing filter and the language roll-up triggers on
-- `films`. A film available only on sdilej.cz must not become public through
-- this table.

CREATE TABLE IF NOT EXISTS film_sdilej_files (
    -- sdilej.cz numeric file id, the first path segment of
    -- `https://sdilej.cz/<file_id>/<slug>`.
    file_id     INTEGER     PRIMARY KEY,
    film_id     INTEGER     NOT NULL REFERENCES films(id) ON DELETE CASCADE,
    -- Display file name on sdilej.cz, e.g. "Lví král (1994) CZ Dabing.mp4".
    file_name   TEXT        NOT NULL,
    size_bytes  BIGINT,
    is_alive    BOOLEAN     NOT NULL DEFAULT TRUE,
    uploaded_at TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_film_sdilej_files_film_alive
    ON film_sdilej_files (film_id) WHERE is_alive;
