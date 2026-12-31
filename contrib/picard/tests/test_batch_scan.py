from types import SimpleNamespace

import pytest

pytest.importorskip("picard")

import musefs as plugin_mod


def test_autoscan_batches_into_one_scan_and_one_revalidate(monkeypatch, db_path):
    calls = []

    def fake_run_scan(binary, db, targets, *, revalidate, timeout=None):
        calls.append((targets, revalidate, timeout))

    monkeypatch.setattr(plugin_mod, "run_scan", fake_run_scan)
    monkeypatch.setattr(plugin_mod, "check_schema_version", lambda conn: None)
    monkeypatch.setattr(plugin_mod, "sync_files", lambda conn, records: SimpleNamespace())
    monkeypatch.setattr(plugin_mod, "map_fields", lambda md, fields: [])
    monkeypatch.setattr(plugin_mod, "images", lambda md: [])

    opts = SimpleNamespace(db=db_path, bin="musefs", autoscan=True, fields={})
    files = {
        "/music/a.flac": SimpleNamespace(filename="/music/a.flac", metadata=object()),
        "/music/b.flac": SimpleNamespace(filename="/music/b.flac", metadata=object()),
    }
    plugin_mod._do_sync(opts, files)

    # `scan` adds what is missing and leaves the rest; `revalidate` then re-probes
    # a file Picard saved since.
    assert [revalidate for _, revalidate, _ in calls] == [False, True]
    for targets, _, timeout in calls:
        assert sorted(targets) == ["/music/a.flac", "/music/b.flac"]
        assert timeout == plugin_mod.SCAN_TIMEOUT_SECONDS == 600


@pytest.mark.parametrize("when", ["before", "between"])
def test_a_folder_in_the_place_of_a_file_is_not_given_to_musefs(
    monkeypatch, db_path, tmp_path, when
):
    """It would take in all that is in there."""
    calls, warnings = [], []
    song, other = tmp_path / "a.flac", tmp_path / "b.flac"
    song.touch()
    other.touch()

    def swap():
        if other.is_file():
            other.unlink()
            other.symlink_to(tmp_path)

    def fake_run_scan(binary, db, targets, *, revalidate, timeout=None):
        calls.append(sorted(targets))
        swap()

    monkeypatch.setattr(plugin_mod, "run_scan", fake_run_scan)
    monkeypatch.setattr(plugin_mod, "log", SimpleNamespace(warning=lambda *a: warnings.append(a)))
    monkeypatch.setattr(plugin_mod, "sync_files", lambda conn, records: SimpleNamespace())
    monkeypatch.setattr(plugin_mod, "map_fields", lambda md, fields: [])
    monkeypatch.setattr(plugin_mod, "images", lambda md: [])
    if when == "before":
        swap()
    opts = SimpleNamespace(db=db_path, bin="musefs", autoscan=True, fields={})
    files = {str(p): SimpleNamespace(filename=str(p), metadata=object()) for p in (song, other)}
    plugin_mod._do_sync(opts, files)
    both = [str(song), str(other)]
    assert calls == [[str(song)] if when == "before" else both, [str(song)]]
    assert str(other) in warnings[0]

    calls.clear()
    del files[str(song)]
    with pytest.raises(plugin_mod.MusefsError, match="folders are in the place"):
        plugin_mod._do_sync(opts, files)
    assert calls == []


def test_a_failed_revalidate_names_the_command(monkeypatch, db_path):
    from musefs._common import ScanError

    def fake_run_scan(binary, db, targets, *, revalidate, timeout=None):
        if revalidate:
            raise ScanError("failed", binary=binary, target="t", returncode=1, stderr="boom")

    monkeypatch.setattr(plugin_mod, "run_scan", fake_run_scan)
    opts = SimpleNamespace(db=db_path, bin="musefs", autoscan=True, fields={})
    files = {"/music/a.flac": SimpleNamespace(filename="/music/a.flac", metadata=object())}
    with pytest.raises(plugin_mod.MusefsError, match="`musefs revalidate` failed for t"):
        plugin_mod._do_sync(opts, files)


def test_partial_scan_warns_and_still_syncs(monkeypatch, db_path):
    """`musefs scan` exits 2 when the batch committed but some file could not be
    ingested. Syncing everything else beats dropping every file's tags (#647)."""
    from musefs._common import ScanResult

    warnings = []
    synced = []
    partial = ScanResult(
        binary="musefs",
        target="2 target(s)",
        returncode=2,
        partial=True,
        stderr="skipping /music/b.flac: no parseable audio metadata",
    )

    def fake_sync_files(conn, records):
        synced.append(records)
        return SimpleNamespace()

    monkeypatch.setattr(
        plugin_mod, "run_scan", lambda *a, revalidate, **kw: None if revalidate else partial
    )
    monkeypatch.setattr(plugin_mod, "log", SimpleNamespace(warning=lambda *a: warnings.append(a)))
    monkeypatch.setattr(plugin_mod, "check_schema_version", lambda conn: None)
    monkeypatch.setattr(plugin_mod, "sync_files", fake_sync_files)
    monkeypatch.setattr(plugin_mod, "map_fields", lambda md, fields: [])
    monkeypatch.setattr(plugin_mod, "images", lambda md: [])

    opts = SimpleNamespace(db=db_path, bin="musefs", autoscan=True, fields={})
    files = {
        "/music/a.flac": SimpleNamespace(filename="/music/a.flac", metadata=object()),
        "/music/b.flac": SimpleNamespace(filename="/music/b.flac", metadata=object()),
    }
    plugin_mod._do_sync(opts, files)  # must NOT raise

    assert len(synced) == 1
    assert len(warnings) == 1
    assert "no parseable audio metadata" in warnings[0][1]


@pytest.mark.parametrize(
    ("options", "argv"),
    [
        ({"force": True}, ["scan", "--db=/db.sqlite", "--force", "--", "/only.flac"]),
        (
            {"revalidate": True, "prune": True},
            ["revalidate", "--db=/db.sqlite", "--prune", "--", "/only.flac"],
        ),
    ],
)
def test_run_scan_passes_its_options_on(monkeypatch, options, argv):
    import musefs._common.scan as scan

    ran = []
    monkeypatch.setattr(scan, "_run", lambda argv, timeout: ran.append(argv) or (0, ""))
    scan.run_scan("musefs", "/db.sqlite", "/only.flac", **options)
    assert ran == [["musefs", *argv]]
