"""``prune_missing`` against the table that ``musefs revalidate --prune`` is held to
(``musefs-core/src/scan/second_writer_tests.rs``), so that the two cannot come to
differ."""

import json
import os
import shutil
from pathlib import Path

import pytest
from conftest import insert_track

from musefs_common import LibraryMissing, connect, path_param, path_value, prune_missing
from musefs_common import store as store_module

TABLE = Path(__file__).parents[3] / "musefs-core/tests/data/prune_cases.json"
CASES = json.loads(TABLE.read_text())["cases"]


@pytest.mark.parametrize("case", CASES, ids=lambda case: case["name"])
def test_prune_missing_deletes_what_the_shared_table_says(case, db_path, tmp_path, monkeypatch):
    root = tmp_path / "music"

    def write(name):
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_bytes(b"audio")

    conn = connect(db_path)
    locked = [root / name for name in case.get("locked", [])]
    try:
        for name in case["files"]:
            write(name)
            insert_track(conn, str(root / name))
        conn.commit()
        for name in case.get("remove", []):
            if (root / name).is_dir():
                shutil.rmtree(root / name)
            else:
                (root / name).unlink()
        for name in case.get("empty", []):
            shutil.rmtree(root / name)
            (root / name).mkdir()
        for name in case.get("replaced", []):
            (root / name).unlink()
            (root / name).mkdir()
        for name in case.get("dead_link", []):
            (root / name).unlink()
            (root / name).symlink_to("/nowhere/at/all")
        for name in case.get("linked", []):
            (root / name).rename(tmp_path / "away")
            (root / name).symlink_to(tmp_path / "away")
        for name in case.get("leftover", []):
            write(name)

        for folder in locked:
            folder.chmod(0o000)
            if os.access(folder, os.R_OK):
                pytest.skip("root reads everything")

        def another_program():
            other = connect(db_path)
            for change, arg in case.get("between", {}).items():
                name = arg[0] if isinstance(arg, list) else arg
                key = path_param(str(root / name))
                if change == "restore":
                    write(name)
                    continue
                if change == "link":
                    (root / name).rename(tmp_path / "put away")
                    (root / name).symlink_to(tmp_path / "put away")
                    continue
                if change == "move":
                    write(arg[1])
                statement = {
                    "retag": "INSERT INTO tags (track_id, key, value, ordinal) "
                    "SELECT id, 'title', 'curated', 0 FROM tracks WHERE backing_path = :key",
                    "restamp": "UPDATE tracks SET backing_ino = backing_ino + 1 "
                    "WHERE backing_path = :key",
                    "move": "UPDATE tracks SET backing_path = :to WHERE backing_path = :key",
                }[change]
                to = path_param(str(root / arg[1])) if change == "move" else None
                values = {"key": key, "to": to} if change == "move" else {"key": key}
                assert other.execute(statement, values).rowcount == 1
            other.commit()
            other.close()

        # The files have been looked at by then, and no row is deleted yet.
        savepoint = store_module._savepoint

        def between(conn, name):
            assert name == "musefs_prune_missing"
            another_program()
            return savepoint(conn, name)

        monkeypatch.setattr(store_module, "_savepoint", between)
        flags = {flag: case.get(flag, False) for flag in ("recursive", "confirm")}
        if case.get("refused"):
            with pytest.raises(LibraryMissing):
                prune_missing(conn, **flags)
        else:
            assert prune_missing(conn, **flags) == len(case["files"]) - len(case["left"])
        conn.commit()
        rows = conn.execute("SELECT backing_path FROM tracks")
        left = sorted(str(Path(path_value(raw)).relative_to(root)) for (raw,) in rows)
        assert left == case["left"]
    finally:
        for folder in locked:
            folder.chmod(0o700)
        conn.close()
