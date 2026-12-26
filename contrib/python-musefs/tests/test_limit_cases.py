"""What ``sync_one`` accepts, the mount can open: the table that the mount itself is held
to (``musefs-core/tests/writer_limits.rs``)."""

import json
from pathlib import Path

import pytest
from conftest import insert_track

from musefs_common import ArtImage, Record, SyncStats, connect, sync_one

TABLE = Path(__file__).parents[3] / "musefs-core/tests/data/limit_cases.json"
CASES = json.loads(TABLE.read_text(encoding="utf-8"))["cases"]


@pytest.mark.parametrize("merge", [False, True], ids=["replace", "merge"])
@pytest.mark.parametrize("case", CASES, ids=lambda case: case["name"])
def test_a_sync_accepts_what_the_shared_table_says_opens(case, merge, db_path):
    conn = connect(db_path)
    try:
        track = insert_track(conn, "/m/a", case["format"])
        for key, size, count in case.get("binary", []):
            conn.executemany(
                "INSERT INTO tags (track_id, key, value, value_blob, ordinal) "
                "VALUES (?, ?, '', zeroblob(?), ?)",
                [(track, key, size, n) for n in range(count)],
            )
        text = case.get("text", [])
        if merge and text:
            # All but the last are in the store already, and stay.
            for key, size, count in text[:-1]:
                conn.executemany(
                    "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?, ?, ?, ?)",
                    [(track, key, "v" * size, n) for n in range(count)],
                )
            text = text[-1:]
        conn.commit()
        before = conn.execute("SELECT count(*), total(ordinal) FROM tags").fetchone()
        record = Record(
            key="/m/a",
            pairs=[(key, "v" * size) for key, size, count in text for _ in range(count)],
            art=[
                ArtImage(b"\0" * size, "image/png", description="d" * described)
                for size, described, count in case.get("art", [])
                for _ in range(count)
            ],
        )
        stats = SyncStats()
        sync_one(conn, record, stats, merge=merge)
        conn.commit()
        assert (stats.synced, stats.skipped_invalid) == ((1, 0) if case["opens"] else (0, 1))
        if not case["opens"]:
            assert stats.invalid[0][0] == "/m/a"
            after = conn.execute("SELECT count(*), total(ordinal) FROM tags").fetchone()
            assert after == before
            assert conn.execute("SELECT count(*) FROM track_art").fetchone() == (0,)
    finally:
        conn.close()
