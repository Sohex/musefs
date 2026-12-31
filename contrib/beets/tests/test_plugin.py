import json
import os

import pytest

pytest.importorskip("beets")

from beets.library import Item
from conftest import FakeItem, insert_track
from musefs_common import (
    MAX_TAG_VALUE_LEN,
    ScanResult,
    connect,
    merge_tags,
    path_value,
)

from beetsplug import _core
from beetsplug._core import map_fields
from beetsplug.musefs import MusefsPlugin


def test_map_fields_handles_real_beets_multivalue():
    """Verify map_fields expands multi-valued beets fields."""
    # Regression: beets 2.x stores genre/composer as multi-valued genres/
    # composers (lists), not scalars. FakeItem hid this; a real Item exposes it.
    it = Item()
    it.title = "Song"
    it.genres = ["Rock", "Indie"]
    it.composers = ["J.S. Bach"]
    grouped = {}
    for key, value in map_fields(it):
        grouped.setdefault(key, []).append(value)
    assert grouped["title"] == ["Song"]
    assert grouped["genre"] == ["Rock", "Indie"]  # expanded, not "['Rock', ...]"
    assert grouped["composer"] == ["J.S. Bach"]


class FakeConfigView:
    def __init__(self, data):
        """Store fake config data."""
        self._data = data

    def __getitem__(self, key):
        """Return a nested FakeConfigView."""
        return FakeConfigView(self._data.get(key))

    def get(self, template=None):
        """Return the raw data dict."""
        return self._data

    def as_filename(self):
        """Expand home directory in the data string."""
        return os.path.expanduser(self._data)


class FakeLib:
    def __init__(self, items, directory=b"/music"):
        """Store fake items and directory."""
        self._items = items
        self.directory = directory  # beets stores the music dir as bytes

    def items(self, query):
        """Return the stored items regardless of query."""
        return self._items


def _real_track(tmp_path, make_track, fake_item, name="a.flac", **fields):
    """Create a real file + its track row + a matching fake item. A real path
    is needed so sync can resolve the item's realpath to its track row."""
    p = tmp_path / name
    p.write_bytes(b"x")
    real = os.path.realpath(str(p))
    tid = make_track(real)
    return real, tid, fake_item(os.fsencode(real), **fields)


def _autoscan_plugin(db_path, monkeypatch):
    """Plugin with autoscan on, config -> db_path, and _run_scan replaced by a
    recorder (so tests don't need the real musefs binary)."""
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin,
        "config",
        FakeConfigView({"db": db_path, "fields": {}, "autoscan": True, "write_path": True}),
        raising=False,
    )
    calls = []
    monkeypatch.setattr(
        plugin,
        "_run_scan",
        lambda db, targets, *, revalidate=False, force=False, prune=False: (
            calls.append((list(targets), revalidate, force, prune)) if targets else None
        ),
    )
    return plugin, calls


def _musefs_cmd(plugin, argv):
    """Parse args for the musefs subcommand and return (cmd, opts, args)."""
    cmd = next(c for c in plugin.commands() if c.name == "musefs")
    opts, args = cmd.parser.parse_args(argv)
    return cmd, opts, args


def test_commands_exposes_musefs_subcommand():
    """Verify the plugin registers a musefs command."""
    plugin = MusefsPlugin()
    assert "musefs" in [c.name for c in plugin.commands()]


def test_command_strips_leading_sync_verb():
    """Verify leading 'sync' verb is stripped from query."""
    plugin = MusefsPlugin()
    assert plugin._query_from_args(["sync", "artist:Band"]) == ["artist:Band"]
    assert plugin._query_from_args(["artist:Band"]) == ["artist:Band"]
    assert plugin._query_from_args([]) == []
    # A tuple must not leak through the sync branch as a tuple slice.
    result = plugin._query_from_args(("sync", "artist:Band"))
    assert result == ["artist:Band"]
    assert type(result) is list


def test_command_run_syncs(db_path, make_track, fake_item, tmp_path, monkeypatch):
    """Verify the musefs command syncs tags to the DB."""
    real, tid, item = _real_track(tmp_path, make_track, fake_item, title="Song")
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin, "config", FakeConfigView({"db": db_path, "fields": {}}), raising=False
    )
    cmd, opts, args = _musefs_cmd(plugin, [])
    cmd.func(FakeLib([item]), opts, args)

    conn = connect(db_path)
    try:
        assert (
            conn.execute(
                "SELECT value FROM tags WHERE track_id=? AND key='title'", (tid,)
            ).fetchone()[0]
            == "Song"
        )
    finally:
        conn.close()


def test_command_autoscan_scans_matched_files(
    db_path,
    make_track,
    fake_item,
    tmp_path,
    monkeypatch,
):
    """Verify autoscan scans matched files not the dir."""
    real, tid, item = _real_track(tmp_path, make_track, fake_item, title="Song")
    plugin, calls = _autoscan_plugin(db_path, monkeypatch)
    cmd, opts, args = _musefs_cmd(plugin, ["title:Song"])  # a query -> matched files
    cmd.func(FakeLib([item]), opts, args)

    # The matched file, not the directory; without --force, which wipes others' tags (#844).
    assert calls == [([real], False, False, False), ([real], True, False, False)]
    conn = connect(db_path)
    try:
        assert conn.execute("SELECT value FROM tags WHERE key='title'").fetchone()[0] == "Song"
    finally:
        conn.close()


def test_command_full_sync_scans_only_the_files_without_a_track(
    db_path, make_track, fake_item, tmp_path, monkeypatch
):
    """Not the folder, which can have files in it that beets does not know (#989)."""
    _, _, known = _real_track(tmp_path, make_track, fake_item, "known.flac")
    new = tmp_path / "new.flac"
    new.write_bytes(b"x")
    items = [known, fake_item(os.fsencode(new)), fake_item(b"/gone/b.flac")]
    plugin, calls = _autoscan_plugin(db_path, monkeypatch)
    cmd, opts, args = _musefs_cmd(plugin, [])  # no query == full sync
    cmd.func(FakeLib(items, directory=os.fsencode(tmp_path)), opts, args)

    folder = [str(tmp_path)]
    assert calls == [([str(new)], False, False, False), (folder, True, False, False)]


def test_only_restore_backing_forces_and_only_the_files_it_syncs(
    db_path, make_track, fake_item, tmp_path, monkeypatch
):
    real, _tid, item = _real_track(tmp_path, make_track, fake_item, title="Song")
    gone = fake_item(b"/gone/b.flac")
    plugin, calls = _autoscan_plugin(db_path, monkeypatch)
    lib = FakeLib([item, gone], directory=os.fsencode(tmp_path))
    revalidated, forced = ([str(tmp_path)], True, False, False), ([real], False, True, False)
    for argv, expected in (
        ([], [revalidated, forced]),
        (["title:Song"], [([real], False, False, False), ([real], True, False, False), forced]),
    ):
        calls.clear()
        cmd, opts, args = _musefs_cmd(plugin, ["--restore-backing", *argv])
        cmd.func(lib, opts, args)
        assert calls == expected


def test_a_folder_in_the_place_of_a_file_is_not_a_file(
    db_path, make_track, fake_item, tmp_path, monkeypatch
):
    """`musefs` takes in all that is in a folder, which with `--force` resets it."""
    real, _tid, item = _real_track(tmp_path, make_track, fake_item, title="Song")
    folder, link = tmp_path / "folder.flac", tmp_path / "link.flac"
    folder.mkdir()
    link.symlink_to(folder)
    items = [item, *(fake_item(os.fsencode(path)) for path in (folder, link))]
    plugin, calls = _autoscan_plugin(db_path, monkeypatch)
    for argv in (["--restore-backing"], ["--restore-backing", "--revalidate"], ["--revalidate"]):
        cmd, opts, args = _musefs_cmd(plugin, [*argv, "title:Song"])
        cmd.func(FakeLib(items), opts, args)
    plugin._pending = items
    plugin.config._data["restore_backing"] = True
    plugin._reconcile_pending()
    assert calls and all(call[0] == [real] for call in calls)


@pytest.mark.parametrize("how", ["command", "hook"])
def test_only_what_was_restored_forgets_what_is_to_be_deleted(
    how, db_path, make_track, fake_item, tmp_path, monkeypatch
):
    """A file that is gone, or that the forced scan could not read, still has the tag that
    beets dropped, and nothing brought back the file's own."""
    tracks = [
        _real_track(tmp_path, make_track, fake_item, f"{name}.flac", title="Song")
        for name in ("a", "b", "bad", "c", "gone")
    ]
    conn = connect(db_path)
    for _, tid, item in tracks:
        merge_tags(conn, tid, [("comment", "from beets")], [])
        item["musefs_managed_keys"] = '["comment", "title"]'
    conn.commit()
    conn.close()
    (tmp_path / "gone.flac").unlink()
    plugin, _ = _autoscan_plugin(db_path, monkeypatch)
    plugin.config._data.update(restore_backing=True, write_path=False)
    forced = []

    def scan(binary, db, targets, *, force=False, **kwargs):
        forced.extend(targets if force else [])
        partial = force and any("bad" in target for target in targets)
        return ScanResult(binary, "", partial=partial, returncode=2 if partial else 0)

    monkeypatch.setattr(plugin, "_run_scan", MusefsPlugin._run_scan.__get__(plugin))
    monkeypatch.setattr("beetsplug.musefs.run_scan", scan)
    items = [item for *_, item in tracks]
    if how == "command":
        cmd, opts, args = _musefs_cmd(plugin, [])
        cmd.func(FakeLib(items, directory=os.fsencode(tmp_path)), opts, args)
    else:
        plugin._pending = items
        plugin._reconcile_pending()
    assert not [path for path in forced if "gone" in path]
    managed = {os.path.basename(real)[:-5]: _core.read_managed(i)[0] for real, _, i in tracks}
    kept, forgotten = ["comment", "title"], ["title"]
    assert managed == {"a": forgotten, "b": forgotten, "bad": kept, "c": forgotten, "gone": kept}
    conn = connect(db_path)
    left = {os.path.basename(r)[:-5] for r, tid, _ in tracks if "comment" in _keys(conn, tid)}
    conn.close()
    assert left == {"a", "b", "c"}, "the others' tag is deleted, as beets dropped it"


def _keys(conn, tid):
    return {key for (key,) in conn.execute("SELECT key FROM tags WHERE track_id = ?", (tid,))}


def test_command_dry_run_skips_autoscan(db_path, fake_item, monkeypatch):
    """Verify dry-run does not trigger autoscan."""
    plugin, calls = _autoscan_plugin(db_path, monkeypatch)
    cmd, opts, args = _musefs_cmd(plugin, ["-n"])
    cmd.func(FakeLib([fake_item(os.fsencode("/music/a.flac"))]), opts, args)

    assert calls == []  # dry-run must not mutate the DB via scan


def test_command_plain_sync_never_prunes(
    db_path,
    make_track,
    fake_item,
    tmp_path,
    monkeypatch,
):
    """Without --revalidate, `beet musefs` only syncs — it never prunes, so a
    stale row whose backing file is gone survives (pruning belongs solely to
    `musefs revalidate --prune`)."""
    make_track("/gone/x.flac")  # a stale row: its backing file does not exist
    real, _tid, item = _real_track(tmp_path, make_track, fake_item, title="Song")
    plugin, _ = _autoscan_plugin(db_path, monkeypatch)
    cmd, opts, args = _musefs_cmd(plugin, [])  # full sync, no --revalidate
    cmd.func(FakeLib([item], directory=os.fsencode(tmp_path)), opts, args)

    conn = connect(db_path)
    try:
        paths = [path_value(r[0]) for r in conn.execute("SELECT backing_path FROM tracks")]
        assert "/gone/x.flac" in paths  # NOT pruned — plain sync never prunes
        assert real in paths
    finally:
        conn.close()


def test_command_revalidate_forwards_to_scan(db_path, fake_item, monkeypatch):
    """`beet musefs --revalidate` forwards to the pruning revalidate pass, where
    the Rust scanner owns dropping gone backing files + GCing orphaned art."""
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin,
        "config",
        FakeConfigView({"db": db_path, "fields": {}, "autoscan": True, "write_path": True}),
        raising=False,
    )
    calls = []
    monkeypatch.setattr(
        plugin,
        "_run_scan",
        lambda db, targets, *, revalidate=False, force=False, prune=False: calls.append((
            list(targets),
            revalidate,
            force,
            prune,
        )),
    )
    cmd, opts, args = _musefs_cmd(plugin, ["--revalidate"])
    cmd.func(FakeLib([fake_item(os.fsencode("/music/a.flac"))], directory=b"/music"), opts, args)

    assert calls == [(["/music"], True, False, True)]  # revalidate forwarded + prune


def test_command_revalidate_with_a_query_says_what_it_keeps(
    db_path, make_track, fake_item, tmp_path, monkeypatch
):
    """A prune goes by what is under its target, and a file that is gone is not one."""
    real, _tid, item = _real_track(tmp_path, make_track, fake_item, title="Song")
    plugin, calls = _autoscan_plugin(db_path, monkeypatch)
    said = []
    monkeypatch.setattr("beetsplug.musefs.ui.print_", said.append)
    cmd, opts, args = _musefs_cmd(plugin, ["--revalidate", "title:Song"])
    cmd.func(FakeLib([item]), opts, args)
    assert not [line for line in said if "missing" in line]
    cmd.func(FakeLib([item, fake_item(b"/gone/b.flac")]), opts, args)
    assert calls == [([real], True, False, True)] * 2
    assert "musefs: 1 file(s) are missing and were not read" in said
    assert [line for line in said if "without a query" in line]


def test_command_revalidate_dry_run_skips_scan(db_path, fake_item, monkeypatch):
    """--revalidate is destructive (it prunes via the scanner), so dry-run must
    not run the scan at all."""
    plugin, calls = _autoscan_plugin(db_path, monkeypatch)
    cmd, opts, args = _musefs_cmd(plugin, ["--revalidate", "-n"])
    cmd.func(FakeLib([fake_item(os.fsencode("/music/a.flac"))]), opts, args)

    assert calls == []  # no scan on dry-run, even with --revalidate


def test_reconcile_at_cli_exit_syncs_recorded_items(
    db_path,
    make_track,
    fake_item,
    tmp_path,
    monkeypatch,
):
    """Verify cli_exit reconcile syncs recorded items."""
    real, tid, item = _real_track(tmp_path, make_track, fake_item, title="Song")
    plugin, calls = _autoscan_plugin(db_path, monkeypatch)
    plugin._record(item=item)  # an import/write hook fired during the command
    plugin._reconcile_pending()  # cli_exit

    assert calls == [([real], False, False, False), ([real], True, False, False)]
    conn = connect(db_path)
    try:
        assert (
            conn.execute(
                "SELECT value FROM tags WHERE track_id=? AND key='title'", (tid,)
            ).fetchone()[0]
            == "Song"
        )
    finally:
        conn.close()


def test_reconcile_does_not_prune_only_syncs(db_path, make_track, fake_item, tmp_path, monkeypatch):
    """Pruning is a deliberate act (#538): the passive cli_exit reconcile syncs
    touched items but never prunes, so a transient backing-storage loss can no
    longer mass-delete plugin metadata. Stale rows are left for the explicit
    ``beet musefs`` command / ``musefs scan``."""
    make_track("/old/moved-away.flac")  # stale: backing file gone
    real, tid, item = _real_track(tmp_path, make_track, fake_item, title="Now")
    plugin, _ = _autoscan_plugin(db_path, monkeypatch)
    plugin._record(item=item)
    plugin._reconcile_pending()

    conn = connect(db_path)
    try:
        paths = [path_value(r[0]) for r in conn.execute("SELECT backing_path FROM tracks")]
        assert "/old/moved-away.flac" in paths  # NOT pruned — reconcile never prunes
        assert real in paths  # new path kept + synced
        assert (
            conn.execute(
                "SELECT value FROM tags WHERE track_id=? AND key='title'", (tid,)
            ).fetchone()[0]
            == "Now"
        )
    finally:
        conn.close()


def test_reconcile_without_db_skips_gracefully(fake_item, fake_album, monkeypatch):
    """Verify reconcile skips gracefully with no DB."""
    # Regression: reconcile must not pass a None db path downstream. With no db
    # configured it should warn + skip, never raise (which would abort beets).
    plugin = MusefsPlugin()
    monkeypatch.setattr(plugin, "config", FakeConfigView({"db": None, "fields": {}}), raising=False)
    plugin._record_album(album=fake_album(items=[fake_item(os.fsencode("/music/a.flac"))]))
    plugin._reconcile_pending()  # must not raise
    plugin._record_album(album=None)  # records nothing
    plugin._reconcile_pending()  # no-op


def test_reconcile_best_effort_on_scan_failure(db_path, fake_item, monkeypatch):
    """Verify reconcile swallows scan errors."""
    from beets import ui

    plugin, _ = _autoscan_plugin(db_path, monkeypatch)

    def boom(db, targets, **kwargs):
        """Raise a UserError to simulate scan failure."""
        raise ui.UserError("scan blew up")

    monkeypatch.setattr(plugin, "_run_scan", boom)
    plugin._record(item=fake_item(os.fsencode("/music/a.flac")))
    # A passive hook must swallow the error (warn), never abort the beets op.
    plugin._reconcile_pending()


def test_sync_writes_beets_path_when_enabled(db_path, make_track, fake_item, tmp_path, monkeypatch):
    real, tid, item = _real_track(
        tmp_path,
        make_track,
        fake_item,
        title="Song",
        destination=b"Artist/Album/01 Song.flac",
    )
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin,
        "config",
        FakeConfigView({"db": db_path, "fields": {}, "write_path": True}),
        raising=False,
    )
    plugin._sync(db_path, [item])

    conn = connect(db_path)
    try:
        assert (
            conn.execute(
                "SELECT value FROM tags WHERE track_id=? AND key='beets_path'", (tid,)
            ).fetchone()[0]
            == "Artist/Album/01 Song"
        )
    finally:
        conn.close()


def test_sync_omits_beets_path_when_disabled(db_path, make_track, fake_item, tmp_path, monkeypatch):
    real, tid, item = _real_track(
        tmp_path,
        make_track,
        fake_item,
        title="Song",
        destination=b"Artist/Album/01 Song.flac",
    )
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin,
        "config",
        FakeConfigView({"db": db_path, "fields": {}, "write_path": False}),
        raising=False,
    )
    plugin._sync(db_path, [item])

    conn = connect(db_path)
    try:
        assert (
            conn.execute(
                "SELECT value FROM tags WHERE track_id=? AND key='beets_path'", (tid,)
            ).fetchone()
            is None
        )
    finally:
        conn.close()


# --- restore_backing tests ------------------------------------------------


def _seed_track_with_tag(db_path, real_path, key, value):
    conn = connect(db_path)
    tid = insert_track(conn, real_path)
    conn.execute(
        "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?,?,?,0)", (tid, key, value)
    )
    conn.commit()
    conn.close()
    return tid


def _text_tags(db_path, tid):
    conn = connect(db_path)
    rows = dict(
        conn.execute("SELECT key, value FROM tags WHERE track_id=? AND value_blob IS NULL", (tid,))
    )
    conn.close()
    return rows


@pytest.mark.parametrize("why", ["rejected", "no track"])
def test_a_record_that_was_not_written_claims_no_keys(db_path, tmp_path, monkeypatch, why):
    """Keys recorded for it would have the next sync delete the file's own tags."""
    p = tmp_path / "a.flac"
    p.write_bytes(b"")
    real = os.path.realpath(str(p))
    if why == "rejected":
        tid = _seed_track_with_tag(db_path, real, "composer", "keep")
    item = FakeItem(str(p).encode(), artist="A", composer="x" * (MAX_TAG_VALUE_LEN + 1))
    if why == "no track":
        item["composer"] = "fine"
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin,
        "config",
        FakeConfigView({"db": db_path, "fields": {}, "write_path": False}),
        raising=False,
    )
    assert plugin._sync(db_path, [item]).synced == 0
    assert not getattr(item, "musefs_managed_keys", "")

    if why == "no track":
        tid = _seed_track_with_tag(db_path, real, "composer", "keep")
    item["composer"] = ""
    assert plugin._sync(db_path, [item]).synced == 1
    assert _text_tags(db_path, tid)["composer"] == "keep"
    assert "composer" not in json.loads(item.musefs_managed_keys)


def test_sync_merges_keeps_unmanaged_and_persists(db_path, tmp_path, monkeypatch):
    """Command path: B persists, M wins, managed flexattr written via store()."""
    p = tmp_path / "a.flac"
    p.write_bytes(b"")
    real = os.path.realpath(str(p))
    tid = _seed_track_with_tag(db_path, real, "comment", "keep")

    item = FakeItem(str(p).encode(), artist="New")
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin,
        "config",
        FakeConfigView({
            "db": db_path,
            "fields": {},
            "write_path": False,
            "restore_backing": False,
        }),
        raising=False,
    )
    plugin._sync(db_path, [item], dry_run=False)

    tags = _text_tags(db_path, tid)
    assert tags["artist"] == "New"  # M wins
    assert tags["comment"] == "keep"  # unmanaged B persists (merge, not replace)
    # Managed set persisted via store().
    assert json.loads(item.musefs_managed_keys) == ["artist"]


def test_reconcile_path_merges_and_sticky_deletes(db_path, tmp_path, monkeypatch):
    """Passive cli_exit path runs the same merge + managed-state cycle, and a key
    dropped from a prior managed set is deleted (tombstone)."""
    p = tmp_path / "b.flac"
    p.write_bytes(b"")
    real = os.path.realpath(str(p))
    tid = _seed_track_with_tag(db_path, real, "grouping", "old")

    item = FakeItem(str(p).encode(), title="T")
    item["musefs_managed_keys"] = json.dumps([
        "grouping",
        "title",
    ])  # grouping managed before; now dropped
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin,
        "config",
        FakeConfigView({
            "db": db_path,
            "fields": {},
            "write_path": False,
            "autoscan": False,
            "restore_backing": False,
        }),
        raising=False,
    )
    monkeypatch.setattr(plugin, "_run_scan", lambda db, targets, **kwargs: None)
    plugin._pending = [item]
    plugin._reconcile_pending(lib=None)

    tags = _text_tags(db_path, tid)
    assert tags.get("title") == "T"  # merged on the reconcile path
    assert "grouping" not in tags  # tombstoned delete applied on the reconcile path


def test_restore_backing_skips_deletes(db_path, tmp_path, monkeypatch):
    """With restore_backing, a previously-managed-now-dropped key is NOT deleted."""
    p = tmp_path / "c.flac"
    p.write_bytes(b"")
    real = os.path.realpath(str(p))
    tid = _seed_track_with_tag(db_path, real, "grouping", "frombacking")

    item = FakeItem(str(p).encode(), title="T")
    item["musefs_managed_keys"] = json.dumps(["grouping", "title"])
    plugin = MusefsPlugin()
    monkeypatch.setattr(
        plugin,
        "config",
        FakeConfigView({"db": db_path, "fields": {}, "write_path": False, "restore_backing": True}),
        raising=False,
    )
    plugin._sync(db_path, [item], dry_run=False, restored={os.fsdecode(item.path)})

    tags = _text_tags(db_path, tid)
    assert tags["grouping"] == "frombacking"  # backing value left in place
    assert json.loads(item.musefs_managed_keys) == ["title"]  # tombstones cleared


@pytest.mark.parametrize("configured", ["~/tools/musefs", "musefs"])
def test_bin_is_found_in_the_home_folder_and_on_path(tmp_path, monkeypatch, configured):
    """`~` in `bin` is the home folder, as it is in `db`, and a plain name is still looked
    up on `$PATH` (#992)."""
    home, on_path = tmp_path / "home" / "tools", tmp_path / "on_path"
    for folder in (home, on_path):
        folder.mkdir(parents=True)
        program = folder / "musefs"
        program.write_text('#!/bin/sh\necho "$0" > "$RAN"\n')
        program.chmod(0o755)
    ran = tmp_path / "ran"
    monkeypatch.setenv("RAN", str(ran))
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    monkeypatch.setenv("PATH", str(on_path), prepend=os.pathsep)
    plugin = MusefsPlugin()
    monkeypatch.setattr(plugin, "config", FakeConfigView({"bin": configured}), raising=False)

    plugin._run_scan(str(tmp_path / "store.db"), [str(tmp_path)])

    expected = home if configured.startswith("~") else on_path
    assert ran.read_text().strip() == str(expected / "musefs")
