import hashlib

from conftest import JPEG, PNG, insert_track, text_tags
from test_image_dimensions import APP0, jpeg, png, sof

from musefs_common import ArtImage, Record, SyncStats, connect, sync_files, sync_one
from musefs_common.constants import MAX_ART_BYTES, MAX_TAG_VALUE_LEN
from musefs_common.store import replace_tags


def _seed(db_path, path="/m/a.flac"):
    conn = connect(db_path)
    tid = insert_track(conn, path)
    conn.commit()
    return conn, tid


def test_sync_one_skips_unmatched_path(db_path):
    conn = connect(db_path)
    try:
        stats = SyncStats()
        sync_one(conn, Record(key="/nope.flac", pairs=[("title", "T")], art=None), stats)
        assert stats.skipped == 1
        assert stats.synced == 0
    finally:
        conn.close()


def test_sync_one_states_the_dimensions_each_image_header_gives(db_path):
    """Each picture's width and height come from its own header (musefs #737);
    one whose header gives none links with them unset."""
    conn, _ = _seed(db_path)
    try:
        art = [
            ArtImage(png(640, 480), "image/png"),
            ArtImage(jpeg(APP0, sof(0xC0, 300, 200)), "image/jpeg", 4),
            ArtImage(JPEG, "image/jpeg", 5),
        ]
        stats = SyncStats()
        sync_one(conn, Record(key="/m/a.flac", pairs=[("title", "T")], art=art), stats)
        conn.commit()
        rows = conn.execute(
            "SELECT picture_type, width, height FROM track_art ORDER BY ordinal"
        ).fetchall()
        assert rows == [(3, 640, 480), (4, 300, 200), (5, None, None)]
    finally:
        conn.close()


def test_sync_one_writes_tags_and_art(db_path):
    conn, _ = _seed(db_path)
    try:
        stats = SyncStats()
        sync_one(
            conn,
            Record(key="/m/a.flac", pairs=[("title", "T")], art=[ArtImage(JPEG, "image/jpeg")]),
            stats,
        )
        conn.commit()
        assert stats.synced == 1
        assert stats.art_linked == 1
        assert conn.execute("SELECT value FROM tags WHERE key='title'").fetchone()[0] == "T"
        # The link, not just its existence: the mime `sync_one` passes is what
        # synthesis writes into the picture block (#716).
        rows = conn.execute(
            "SELECT a.data, ta.mime, ta.picture_type, ta.description FROM track_art ta "
            "JOIN art a ON a.id = ta.art_id"
        ).fetchall()
        assert rows == [(JPEG, "image/jpeg", 3, "")]
    finally:
        conn.close()


def test_sync_one_over_cap_art_skipped_not_linked(db_path):
    conn, _ = _seed(db_path)
    try:
        big = b"\xff\xd8\xff" + b"\x00" * (MAX_ART_BYTES + 1)
        stats = SyncStats()
        sync_one(conn, Record(key="/m/a.flac", pairs=[], art=[ArtImage(big, "image/jpeg")]), stats)
        conn.commit()
        assert stats.synced == 1
        assert stats.skipped_art == 1
        assert stats.art_linked == 0
        assert conn.execute("SELECT COUNT(*) FROM track_art").fetchone()[0] == 0
    finally:
        conn.close()


def test_sync_one_dry_run_counts_without_writing(db_path):
    conn, _ = _seed(db_path)
    try:
        stats = SyncStats()
        sync_one(
            conn,
            Record(key="/m/a.flac", pairs=[("title", "T")], art=[ArtImage(JPEG, "image/jpeg")]),
            stats,
            dry_run=True,
        )
        assert stats.synced == 1
        assert stats.art_linked == 1
        assert conn.execute("SELECT COUNT(*) FROM tags").fetchone()[0] == 0
        assert conn.execute("SELECT COUNT(*) FROM track_art").fetchone()[0] == 0
    finally:
        conn.close()


def test_a_dry_run_reports_what_the_store_would_reject(db_path):
    records = [
        Record(key="/m/a.flac", pairs=[("title", "x" * (MAX_TAG_VALUE_LEN + 1))], art=None),
        Record(key="/m/a.flac", pairs=[("title", "T")], art=[ArtImage(JPEG, "image/jpeg")]),
    ]
    conn, _ = _seed(db_path)
    try:
        conn.commit()
        dry = sync_files(conn, records, dry_run=True)
        conn.rollback()
        for table in ("tags", "art", "track_art"):
            assert conn.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0] == 0
        real = sync_files(conn, records)
        assert dry == real
        assert (real.synced, real.skipped_invalid) == (1, 1)
    finally:
        conn.close()


def test_sync_files_returns_aggregated_stats(db_path):
    conn = connect(db_path)
    try:
        insert_track(conn, "/m/a.flac")
        conn.commit()
        records = [
            Record(key="/m/a.flac", pairs=[("title", "A")], art=None),
            Record(key="/m/missing.flac", pairs=[("title", "B")], art=None),
        ]
        stats = sync_files(conn, records)
        conn.commit()
        assert stats.synced == 1
        assert stats.skipped == 1
    finally:
        conn.close()


def test_sync_files_reuses_caller_seeded_stats(db_path):
    conn = connect(db_path)
    try:
        insert_track(conn, "/m/a.flac")
        conn.commit()
        seeded = SyncStats(skipped_art=2)  # e.g. beets pre-counted unreadable art
        out = sync_files(conn, [Record(key="/m/a.flac", pairs=[], art=None)], stats=seeded)
        assert out is seeded
        assert out.skipped_art == 2
        assert out.synced == 1
    finally:
        conn.close()


def test_tags_fully_replaced(db_path):
    conn, tid = _seed(db_path)
    try:
        sync_one(
            conn,
            Record(key="/m/a.flac", pairs=[("title", "Old"), ("genre", "Rock")]),
            SyncStats(),
        )
        sync_one(conn, Record(key="/m/a.flac", pairs=[("title", "New")]), SyncStats())
        conn.commit()
        rows = dict(conn.execute("SELECT key, value FROM tags WHERE track_id=?", (tid,)))
        assert rows == {"title": "New"}  # genre gone after replace
    finally:
        conn.close()


def test_no_art_leaves_existing_track_art_untouched(db_path):
    conn, tid = _seed(db_path)
    try:
        sha = "deadbeef" * 8  # 64-char hex to satisfy the length(sha256)=64 CHECK
        conn.execute(
            "INSERT INTO art (sha256, byte_len, data) VALUES (?, 3, X'aabbcc')",
            (sha,),
        )
        art_id = conn.execute("SELECT id FROM art WHERE sha256=?", (sha,)).fetchone()[0]
        conn.execute("INSERT INTO track_art (track_id, art_id) VALUES (?, ?)", (tid, art_id))
        conn.commit()
        stats = SyncStats()
        sync_one(conn, Record(key="/m/a.flac", pairs=[("title", "T")], art=None), stats)
        conn.commit()
        assert stats.art_linked == 0
        row = conn.execute("SELECT art_id FROM track_art WHERE track_id=?", (tid,)).fetchone()
        assert row == (art_id,)  # scan-seeded art untouched when Record has no art
    finally:
        conn.close()


def test_tags_write_bumps_content_version(db_path):
    conn, tid = _seed(db_path)
    try:
        before = conn.execute("SELECT content_version FROM tracks WHERE id=?", (tid,)).fetchone()[0]
        sync_one(conn, Record(key="/m/a.flac", pairs=[("title", "T")]), SyncStats())
        conn.commit()
        after = conn.execute("SELECT content_version FROM tracks WHERE id=?", (tid,)).fetchone()[0]
        assert after > before
    finally:
        conn.close()


def test_skip_mid_batch_does_not_abort_others(db_path):
    conn = connect(db_path)
    try:
        a = insert_track(conn, "/m/a.flac")
        b = insert_track(conn, "/m/b.flac")
        conn.commit()
        records = [
            Record(key="/m/a.flac", pairs=[("title", "T")]),
            Record(key="/m/missing.flac", pairs=[("title", "T")]),
            Record(key="/m/b.flac", pairs=[("title", "T")]),
        ]
        stats = sync_files(conn, records)
        conn.commit()
        assert stats.synced == 2
        assert stats.skipped == 1
        for tid in (a, b):
            assert (
                conn.execute(
                    "SELECT value FROM tags WHERE track_id=? AND key='title'", (tid,)
                ).fetchone()[0]
                == "T"
            )
    finally:
        conn.close()


def test_art_deduped_across_records(db_path):
    conn = connect(db_path)
    try:
        insert_track(conn, "/m/a.flac")
        insert_track(conn, "/m/b.flac")
        conn.commit()
        records = [
            Record(key="/m/a.flac", pairs=[], art=[ArtImage(JPEG, "image/jpeg")]),
            Record(key="/m/b.flac", pairs=[], art=[ArtImage(JPEG, "image/jpeg")]),
        ]
        sync_files(conn, records)
        conn.commit()
        assert conn.execute("SELECT COUNT(*) FROM art").fetchone()[0] == 1
        assert conn.execute("SELECT COUNT(*) FROM track_art").fetchone()[0] == 2
        # Both links name the one deduped row, not two rows that happen to count 1.
        art_id = conn.execute("SELECT id FROM art").fetchone()[0]
        assert conn.execute("SELECT DISTINCT art_id FROM track_art").fetchall() == [(art_id,)]
    finally:
        conn.close()


def test_summary_format():
    s = SyncStats(synced=3, skipped=1, art_linked=2, skipped_art=1, skipped_invalid=4)
    assert s.summary() == "synced=3 skipped=1 art_linked=2 skipped_art=1 skipped_invalid=4"


def test_sync_one_multiple_images_written_in_order(db_path):
    conn, tid = _seed(db_path)
    try:
        stats = SyncStats()
        sync_one(
            conn,
            Record(
                key="/m/a.flac",
                pairs=[],
                art=[ArtImage(JPEG, "image/jpeg"), ArtImage(PNG, "image/png", 4, "back")],
            ),
            stats,
        )
        conn.commit()
        assert stats.art_linked == 1  # track count, not image count
        rows = conn.execute(
            "SELECT ta.picture_type, ta.description, ta.mime, a.data, ta.ordinal "
            "FROM track_art ta JOIN art a ON a.id = ta.art_id "
            "WHERE ta.track_id=? ORDER BY ta.ordinal",
            (tid,),
        ).fetchall()
        assert rows == [(3, "", "image/jpeg", JPEG, 0), (4, "back", "image/png", PNG, 1)]
    finally:
        conn.close()


def test_sync_one_per_image_cap_keeps_survivors(db_path):
    conn, tid = _seed(db_path)
    try:
        big = b"x" * (MAX_ART_BYTES + 1)
        stats = SyncStats()
        sync_one(
            conn,
            Record(
                key="/m/a.flac",
                pairs=[],
                art=[ArtImage(big, "image/jpeg"), ArtImage(JPEG, "image/jpeg")],
            ),
            stats,
        )
        conn.commit()
        assert stats.skipped_art == 1
        assert stats.art_linked == 1
        rows = conn.execute(
            "SELECT ta.ordinal, a.data FROM track_art ta JOIN art a ON a.id = ta.art_id "
            "WHERE ta.track_id=?",
            (tid,),
        ).fetchall()
        assert rows == [(0, JPEG)]  # only the survivor, ordinals re-packed from 0
    finally:
        conn.close()


def test_sync_one_all_images_over_cap_leaves_existing_art(db_path):
    conn, tid = _seed(db_path)
    try:
        sha = "deadbeef" * 8  # 64-char hex to satisfy the length(sha256)=64 CHECK
        conn.execute(
            "INSERT INTO art (sha256, byte_len, data) VALUES (?, 3, X'aabbcc')",
            (sha,),
        )
        art_id = conn.execute("SELECT id FROM art WHERE sha256=?", (sha,)).fetchone()[0]
        conn.execute("INSERT INTO track_art (track_id, art_id) VALUES (?, ?)", (tid, art_id))
        conn.commit()
        big = b"x" * (MAX_ART_BYTES + 1)
        stats = SyncStats()
        sync_one(
            conn,
            Record(
                key="/m/a.flac",
                pairs=[],
                art=[ArtImage(big, "image/jpeg"), ArtImage(big + b"y", "image/png")],
            ),
            stats,
        )
        conn.commit()
        assert stats.skipped_art == 2
        assert stats.art_linked == 0
        row = conn.execute("SELECT art_id FROM track_art WHERE track_id=?", (tid,)).fetchone()
        assert row == (art_id,)  # scan-seeded art untouched
    finally:
        conn.close()


def test_sync_files_merge_keeps_unmanaged_and_deletes(db_path):
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/a.flac")
        replace_tags(conn, tid, [("artist", "Old"), ("comment", "keep"), ("grouping", "gone")])
        conn.commit()
        rec = Record(key="/m/a.flac", pairs=[("artist", "New")], delete_keys=["grouping"])
        sync_files(conn, [rec], merge=True, stats=SyncStats())
        conn.commit()
        tags = text_tags(conn, tid)
        assert tags["artist"] == ["New"]  # merged
        assert tags["comment"] == ["keep"]  # untouched
        assert "grouping" not in tags  # deleted
    finally:
        conn.close()


def test_sync_files_default_is_full_replace(db_path):
    """merge defaults off -> Picard's behavior is unchanged (full replace)."""
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/b.flac")
        replace_tags(conn, tid, [("artist", "Old"), ("comment", "wiped")])
        conn.commit()
        rec = Record(key="/m/b.flac", pairs=[("artist", "New")])
        sync_files(conn, [rec], stats=SyncStats())  # no merge=
        conn.commit()
        tags = text_tags(conn, tid)
        assert tags["artist"] == ["New"]
        assert "comment" not in tags  # full replace wiped it
    finally:
        conn.close()


def test_sync_one_skips_record_with_invalid_tag_key(db_path):
    """A tag key with a control char violates the store CHECK; the record is
    skipped and recorded, not raised (#420)."""
    conn, tid = _seed(db_path)
    try:
        stats = SyncStats()
        sync_one(conn, Record(key="/m/a.flac", pairs=[("ti\x01tle", "T")]), stats)
        conn.commit()
        assert stats.synced == 0
        assert stats.skipped_invalid == 1
        assert len(stats.invalid) == 1
        key, reason = stats.invalid[0]
        assert key == "/m/a.flac"
        assert "CHECK" in reason
        assert conn.execute("SELECT COUNT(*) FROM tags WHERE track_id=?", (tid,)).fetchone()[0] == 0
    finally:
        conn.close()


def test_sync_one_skips_record_with_invalid_art_rolls_back_tags(db_path):
    """An out-of-range picture_type aborts the art INSERT; the whole record's
    write (tags included) rolls back and the record is skipped, not raised."""
    conn, tid = _seed(db_path)
    try:
        stats = SyncStats()
        sync_one(
            conn,
            Record(
                key="/m/a.flac",
                pairs=[("title", "T")],
                art=[ArtImage(JPEG, "image/jpeg", picture_type=99)],
            ),
            stats,
        )
        conn.commit()
        assert stats.synced == 0
        assert stats.art_linked == 0
        assert stats.skipped_invalid == 1
        assert conn.execute("SELECT COUNT(*) FROM tags WHERE track_id=?", (tid,)).fetchone()[0] == 0
        assert (
            conn.execute("SELECT COUNT(*) FROM track_art WHERE track_id=?", (tid,)).fetchone()[0]
            == 0
        )
    finally:
        conn.close()


def test_invalid_record_mid_batch_does_not_abort_others(db_path):
    conn = connect(db_path)
    try:
        a = insert_track(conn, "/m/a.flac")
        b = insert_track(conn, "/m/b.flac")
        conn.commit()
        records = [
            Record(key="/m/a.flac", pairs=[("title", "T")]),
            Record(key="/m/b.flac", pairs=[("ti\x01tle", "T")]),  # invalid key
        ]
        stats = sync_files(conn, records)
        conn.commit()
        assert stats.synced == 1
        assert stats.skipped_invalid == 1
        assert (
            conn.execute(
                "SELECT value FROM tags WHERE track_id=? AND key='title'", (a,)
            ).fetchone()[0]
            == "T"
        )
        assert conn.execute("SELECT COUNT(*) FROM tags WHERE track_id=?", (b,)).fetchone()[0] == 0
    finally:
        conn.close()


def test_sync_one_skips_record_whose_art_dedups_onto_a_poisoned_row(db_path):
    """musefs #724: the store holds a row filed under this image's digest with
    other bytes. The record is skipped and recorded like a constraint violation,
    its tags roll back with it, and nothing is linked to the poisoned row."""
    conn, tid = _seed(db_path)
    try:
        conn.execute(
            "INSERT INTO art (sha256, byte_len, data) VALUES (?, 3, ?)",
            (hashlib.sha256(JPEG).hexdigest(), b"YYY"),
        )
        conn.commit()
        stats = SyncStats()
        sync_one(
            conn,
            Record(
                key="/m/a.flac",
                pairs=[("title", "T")],
                art=[ArtImage(JPEG, "image/jpeg")],
            ),
            stats,
        )
        conn.commit()
        assert stats.synced == 0
        assert stats.art_linked == 0
        assert stats.skipped_invalid == 1
        key, reason = stats.invalid[0]
        assert key == "/m/a.flac"
        assert "holds different bytes" in reason
        assert conn.execute("SELECT COUNT(*) FROM tags WHERE track_id=?", (tid,)).fetchone()[0] == 0
        assert (
            conn.execute("SELECT COUNT(*) FROM track_art WHERE track_id=?", (tid,)).fetchone()[0]
            == 0
        )
    finally:
        conn.close()
