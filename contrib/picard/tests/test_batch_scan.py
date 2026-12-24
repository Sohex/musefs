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
        assert timeout == plugin_mod.SCAN_TIMEOUT_SECONDS == 120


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


def test_run_scan_force_appends_force(monkeypatch):
    import subprocess

    import musefs._common.scan as scan

    captured = {}

    class FakeResult:
        returncode = 0
        stderr = b""

    def fake_run(argv, **kw):
        captured["argv"] = argv
        return FakeResult()

    monkeypatch.setattr(subprocess, "run", fake_run)
    scan.run_scan("musefs", "/db.sqlite", "/only.flac", force=True)
    assert captured["argv"] == ["musefs", "scan", "/only.flac", "--db", "/db.sqlite", "--force"]


def test_run_scan_revalidate_uses_subcommand_and_prune(monkeypatch):
    import subprocess

    import musefs._common.scan as scan

    captured = {}

    class FakeResult:
        returncode = 0
        stderr = b""

    def fake_run(argv, **kw):
        captured["argv"] = argv
        return FakeResult()

    monkeypatch.setattr(subprocess, "run", fake_run)
    scan.run_scan("musefs", "/db.sqlite", "/only.flac", revalidate=True, prune=True)
    assert captured["argv"] == [
        "musefs",
        "revalidate",
        "/only.flac",
        "--db",
        "/db.sqlite",
        "--prune",
    ]
