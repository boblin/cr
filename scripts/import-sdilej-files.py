#!/usr/bin/env python3
"""Import sdilej.cz uploads into `film_sdilej_files` (issue #799).

Input is the state file of the standalone `sdilejcz` uploader
(`state/uploaded.json`). Each entry in `uploads` carries the production film
id and slug it was exported from plus the resulting sdilej.cz URL:

    {"cr_film_id": 49, "cr_slug": "lvi-kral",
     "sdilej_url": "https://sdilej.cz/34635485/lvi-kral-1994-cz-dabing.mp4",
     "sdilej_name": "Lví král (1994) CZ Dabing.mp4", "size_bytes": 556867246,
     "uploaded_at": "2026-07-10T10:53:59Z", "status": "uploaded"}

Matching is strict: a row is attached to a film only when both the id and the
slug still match, falling back to a unique slug match. Entries the uploader
detected as missing on the account (`missing_on_account`) are skipped.

Usage:
  DATABASE_URL=postgres://... python3 scripts/import-sdilej-files.py uploaded.json
  python3 scripts/import-sdilej-files.py uploaded.json --dry-run
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys

FILE_URL_RE = re.compile(r"^https://sdilej\.cz/(\d+)/")


def parse_uploads(state: dict) -> list[dict]:
    """Return importable rows, one per sdilej.cz file id."""
    rows: dict[int, dict] = {}
    for item in state.get("uploads", []):
        if item.get("status") != "uploaded":
            continue
        match = FILE_URL_RE.match(item.get("sdilej_url") or "")
        film_id = item.get("cr_film_id")
        slug = item.get("cr_slug")
        name = (item.get("sdilej_name") or "").strip()
        if not match or not isinstance(film_id, int) or not slug or not name:
            continue
        file_id = int(match.group(1))
        rows[file_id] = {
            "file_id": file_id,
            "film_id": film_id,
            "slug": slug,
            "file_name": name,
            "size_bytes": item.get("size_bytes"),
            "uploaded_at": item.get("uploaded_at"),
        }
    return list(rows.values())


UPSERT_SQL = """
WITH input AS (
    SELECT * FROM jsonb_to_recordset(%s::jsonb) AS t(
        file_id INTEGER, film_id INTEGER, slug TEXT, file_name TEXT,
        size_bytes BIGINT, uploaded_at TIMESTAMPTZ)
), slug_unique AS (
    SELECT slug, MIN(id) AS id FROM films GROUP BY slug HAVING COUNT(*) = 1
), matched AS (
    SELECT i.file_id,
           COALESCE(exact.id, by_slug.id) AS film_id,
           i.file_name, i.size_bytes, i.uploaded_at
      FROM input i
      LEFT JOIN films exact ON exact.id = i.film_id AND exact.slug = i.slug
      LEFT JOIN slug_unique by_slug ON by_slug.slug = i.slug
)
INSERT INTO film_sdilej_files (file_id, film_id, file_name, size_bytes, uploaded_at)
SELECT file_id, film_id, file_name, size_bytes, uploaded_at
  FROM matched
 WHERE film_id IS NOT NULL
ON CONFLICT (file_id) DO UPDATE
   SET film_id = EXCLUDED.film_id,
       file_name = EXCLUDED.file_name,
       size_bytes = EXCLUDED.size_bytes,
       uploaded_at = EXCLUDED.uploaded_at,
       updated_at = NOW()
"""


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("state_file", help="sdilejcz state/uploaded.json")
    parser.add_argument("--dry-run", action="store_true", help="parse only")
    args = parser.parse_args()

    with open(args.state_file, encoding="utf-8") as handle:
        rows = parse_uploads(json.load(handle))
    print(f"importable uploads: {len(rows)}")
    if args.dry_run:
        return 0

    database_url = os.environ.get("DATABASE_URL")
    if not database_url:
        print("DATABASE_URL is not set", file=sys.stderr)
        return 2

    import psycopg2

    with psycopg2.connect(database_url) as conn, conn.cursor() as cur:
        cur.execute(UPSERT_SQL, (json.dumps(rows),))
        print(f"upserted: {cur.rowcount}, unmatched: {len(rows) - cur.rowcount}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
