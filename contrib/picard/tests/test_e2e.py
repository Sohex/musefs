"""The plugin in the real Picard application, installed as the guide says.

Every other test here imports ``musefs`` from the path, which no Picard does: that is
how the plugin went from its first release to 2.0.0 without loading in one. This one
copies the folder where ``docs/src/integrations/picard.md`` says, starts Picard, picks
the menu action, and reads the result from a real mount. Opt-in (marker ``e2e``):
needs Picard, the built ``musefs`` binary, ffmpeg, and ``/dev/fuse`` + fusermount.

Run with: `python -m pytest -m e2e`
"""

import hashlib
import os
import shutil
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path

import pytest

pytestmark = pytest.mark.e2e

REPO_ROOT = Path(__file__).resolve().parents[3]
PLUGIN = Path(__file__).resolve().parents[1] / "musefs"
DRIVER = Path(__file__).with_name("picard_driver.py")
INSTALL_DIR = {
    2: ".config/MusicBrainz/Picard/plugins",
    3: ".local/share/MusicBrainz/Picard/plugins3",
}


def _musefs():
    named = os.environ.get("MUSEFS_BIN")
    candidates = [Path(named)] if named else []
    candidates += [REPO_ROOT / "target" / kind / "musefs" for kind in ("debug", "release")]
    # Absolute, because Picard is started in another folder.
    return next((str(c.resolve()) for c in candidates if c.exists()), None)


def _fusermount():
    return shutil.which("fusermount3") or shutil.which("fusermount")


def _missing():
    try:
        import picard  # noqa: F401
    except ImportError:
        return "Picard not installed"
    if _musefs() is None:
        return "musefs binary not built"
    if not (os.path.exists("/dev/fuse") and _fusermount()):
        return "no /dev/fuse, or no fusermount3/fusermount helper"
    if not shutil.which("ffmpeg"):
        return "ffmpeg not available"
    return None


@pytest.fixture(autouse=True)
def _require_tools():
    missing = _missing()
    if missing is None:
        return
    if os.environ.get("MUSEFS_REQUIRE_BIN") or os.environ.get("MUSEFS_REQUIRE_PICARD"):
        pytest.fail(missing)
    pytest.skip(missing)


def _ffmpeg(*args):
    cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *map(str, args)]
    return subprocess.run(cmd, check=True, capture_output=True).stdout


def _audio_md5(path):
    return _ffmpeg("-i", path, "-map", "0:a", "-f", "md5", "-")


@contextmanager
def _mounted(db, mountpoint):
    mountpoint.mkdir()
    cmd = [_musefs(), "mount", str(mountpoint), "--db", str(db), "--template", "$title"]
    process = subprocess.Popen(cmd)
    try:
        deadline = time.monotonic() + 15
        while not os.path.ismount(mountpoint):
            assert process.poll() is None, "musefs mount exited"
            assert time.monotonic() < deadline, "not mounted in time"
            time.sleep(0.05)
        yield mountpoint
    finally:
        subprocess.run([_fusermount(), "-u", str(mountpoint)], check=False)
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


@pytest.mark.parametrize("select", ["file", "cluster"])
def test_a_file_synced_from_picard_is_served_with_its_tags(tmp_path, select):
    from mutagen.flac import FLAC
    from picard import PICARD_VERSION

    home = tmp_path / "home"
    shutil.copytree(
        PLUGIN,
        home / INSTALL_DIR[PICARD_VERSION[0]] / "musefs",
        ignore=shutil.ignore_patterns("__pycache__"),
    )
    song = tmp_path / "music" / "song.flac"
    song.parent.mkdir()
    _ffmpeg("-f", "lavfi", "-i", "sine=duration=1", "-metadata", "title=Before", song)
    cover = tmp_path / "cover.png"
    _ffmpeg("-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1", cover)
    before = hashlib.sha256(song.read_bytes()).hexdigest()
    db = tmp_path / "musefs.db"

    # Only what Picard needs: a variable that names a folder, a store or a binary would
    # stand in for what the test is about.
    drop = ("XDG_", "PICARD_", "MUSEFS_", "PYTEST_")
    env = {k: v for k, v in os.environ.items() if not k.startswith(drop)}
    # The suite's own path has the plugin on it as `musefs`, which no Picard does.
    env["PYTHONPATH"] = os.pathsep.join(
        p for p in env.get("PYTHONPATH", "").split(os.pathsep) if p and Path(p) != PLUGIN.parent
    )
    env.update(HOME=str(home), QT_QPA_PLATFORM="offscreen", PYTHONSAFEPATH="1")
    try:
        run = subprocess.run(
            [sys.executable, str(DRIVER), str(song), str(db), _musefs(), str(cover), select],
            cwd=str(home),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=90,
        )
    except subprocess.TimeoutExpired as e:
        pytest.fail("Picard hangs:\n" + (e.stdout or b"").decode(errors="replace"))
    output = run.stdout.decode(errors="replace")
    assert run.returncode == 0, output
    assert "DRIVER: musefs: synced=1 skipped=0 art_linked=1" in output, output

    # Picard was never asked to save, so the file is as it was.
    assert hashlib.sha256(song.read_bytes()).hexdigest() == before
    with _mounted(db, tmp_path / "mnt") as mnt:
        served = mnt / "Retagged.flac"
        tags = FLAC(str(served))
        assert tags["title"] == ["Retagged"]
        assert tags["musicbrainz_trackid"] == ["11111111-1111-4111-8111-111111111111"]
        assert [(p.type, p.desc, p.data) for p in tags.pictures] == [
            (3, "cover", cover.read_bytes())
        ]
        assert _audio_md5(served) == _audio_md5(song)
