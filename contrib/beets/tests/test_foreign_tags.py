"""The plugin changes and removes only what it wrote (#844, #847, #848).

A random run of what happens to a library: beets edits and syncs, another tool tags the
same tracks and one that beets does not know, files change and go. After each step every
tag that the plugin did not write is as it was. With the real ``musefs`` and real beets
items. ``MUSEFS_FOREIGN_SEED`` runs one seed."""

import json
import os
import random

import pytest

pytest.importorskip("beets")

from beets.library import Item, Library
from musefs_common import connect, merge_tags, path_param, run_scan, tags_for_track
from mutagen.flac import FLAC
from test_path_gate import MUSEFS_BIN, require_binary  # noqa: F401 (used by itself)
from test_plugin import FakeConfigView

from beetsplug.musefs import MusefsPlugin

pytestmark = pytest.mark.musefs_bin

STREAMINFO = bytes.fromhex("10001000000000000000" + "0ac442f000000000") + bytes(16)
SEEDS = (
    [int(os.environ["MUSEFS_FOREIGN_SEED"])] if "MUSEFS_FOREIGN_SEED" in os.environ else range(24)
)
KNOWN, UNKNOWN = ["a.flac", "b.flac"], "others/of-no-concern-to-beets.flac"
# What the other tool writes. The last three are what a comma makes of the keys `x,manual`
# and `x,year`.
FOREIGN = ["mood", "musefs_lidarr_managed", "x", "manual", "year"]
MAPPINGS = [{}, {"mapped": "x,manual"}, {"mapped": "x,year"}, {"mapped": "Title"}]


class World:
    def __init__(self, tmp_path, rng):
        self.rng = rng
        self.music = tmp_path / "music"
        (self.music / "others").mkdir(parents=True)
        self.db = str(tmp_path / "musefs.db")
        self.lib = Library(str(tmp_path / "beets.db"), str(self.music))
        for name in [*KNOWN, UNKNOWN]:
            self.write_file(name, f"embedded in {name}")
        self.items = [Item.from_path(os.fsencode(self.music / name)) for name in KNOWN]
        for item in self.items:
            item["mapped"] = "beets"
            self.lib.add(item)
        self.config = {
            "db": self.db,
            "fields": {},
            "bin": str(MUSEFS_BIN),
            "autoscan": True,
            "write_path": True,
            "restore_backing": False,
        }
        self.plugin = MusefsPlugin()
        self.plugin.config = FakeConfigView(self.config)
        # Tracks that a folder has taken the place of: a link to that of the unknown one.
        self.replaced = set()
        # What every track has to hold that is not the plugin's.
        self.foreign = {name: {} for name in KNOWN}
        self.sync()
        assert not self.tags(UNKNOWN), "a sync adds only what beets knows (#989)"
        run_scan(str(MUSEFS_BIN), self.db, str(self.music))
        self.unknown = self.tags(UNKNOWN)
        assert self.unknown, "a scan of the folder stores it"

    def write_file(self, name, title):
        path = self.music / name
        path.write_bytes(b"fLaC\x80\x00\x00\x22" + STREAMINFO + self.rng.randbytes(50))
        file = FLAC(path)
        file["title"] = title
        file["embedded"] = "stays"
        file.save()

    def tags(self, name):
        conn = connect(self.db)
        try:
            row = conn.execute(
                "SELECT id FROM tracks WHERE backing_path = ?",
                (path_param(str(self.music / name)),),
            ).fetchone()
            return row and sorted((tag.key, tag.value) for tag in tags_for_track(conn, row[0]))
        finally:
            conn.close()

    # --- what can happen ---

    def other_tool(self):
        name = self.rng.choice([*KNOWN, UNKNOWN])
        key = self.rng.choice([*FOREIGN, "title"] if name == UNKNOWN else FOREIGN)
        value = f"curated {self.rng.random()}"
        conn = connect(self.db)
        (track,) = conn.execute(
            "SELECT id FROM tracks WHERE backing_path = ?", (path_param(str(self.music / name)),)
        ).fetchone()
        merge_tags(conn, track, [(key, value)], [])
        conn.commit()
        conn.close()
        if name == UNKNOWN:
            self.unknown = self.tags(UNKNOWN)
        else:
            self.foreign[name][key] = value

    def beets_edit(self):
        item = self.rng.choice(self.items)
        field = self.rng.choice(["title", "comments", "mapped"])
        item[field] = self.rng.choice(["", *[f"beets {self.rng.random()}"] * 2])
        item.store()

    def mapping(self):
        self.config["fields"] = self.rng.choice(MAPPINGS)

    def old_list(self):
        """The plugin's list of its keys as the releases before 2.0.0 wrote it."""
        for item in self.items:
            keys = json.loads(item.get("musefs_managed_keys") or "[]")
            if keys:
                item["musefs_managed"] = ",".join(sorted(keys))
                item["musefs_managed_keys"] = ""
                item.store()

    def a_folder_in_its_place(self):
        name = KNOWN[0]  # the one that a query is for
        if self.rng.random() < 0.5 and not self.replaced:
            (self.music / name).unlink()
            (self.music / name).symlink_to(self.music / "others")
            self.replaced.add(name)

    def file_changes(self):
        name = self.rng.choice([*KNOWN, UNKNOWN])
        if (self.music / name).is_file():
            self.write_file(name, f"embedded again {self.rng.random()}")

    def file_goes(self):
        if self.rng.random() < 0.3:
            (self.music / UNKNOWN).unlink(missing_ok=True)

    def sync(self):
        how = self.rng.choice(["library", "query", "hook"]) if hasattr(self, "unknown") else ""
        if how == "hook":
            self.plugin._pending = self.items[:1]
            self.plugin._reconcile_pending()
            return
        query = ["path::a.flac"] if how == "query" else []
        # Only with a query, which is for this one file.
        if query and (self.replaced or self.rng.random() < 0.5):
            query.append("--restore-backing")
            if "a.flac" not in self.replaced:
                self.foreign["a.flac"] = {}  # as the option says
        command = self.plugin.commands()[0]
        options, args = command.parser.parse_args(query)
        command.func(self.lib, options, args)
        self.items = list(self.lib.items())

    def check(self, step):
        assert self.tags(UNKNOWN) == self.unknown, step
        for item, name in zip(self.items, KNOWN):
            found = self.tags(name)
            for key, value in self.foreign[name].items():
                assert (key, value) in found, f"{step}: {name} lost {key}"
            assert ("embedded", "stays") in [(key.lower(), value) for key, value in found], step
            titles = [value for key, value in found if key.lower() == "title"]
            assert len(titles) <= 1, f"{step}: {name} has two titles"


@pytest.mark.parametrize("forced", [False, True], ids=["", "forced-by-the-environment"])
@pytest.mark.parametrize("seed", SEEDS)
def test_a_sync_leaves_what_others_wrote(seed, forced, tmp_path, monkeypatch):
    if forced:
        monkeypatch.setenv("MUSEFS_FORCE", "1")
        monkeypatch.setenv("MUSEFS_PRUNE", "1")
    rng = random.Random(seed)
    world = World(tmp_path, rng)
    done = []
    for _ in range(30):
        step = rng.choice([
            world.other_tool,
            world.other_tool,
            world.beets_edit,
            world.mapping,
            world.old_list,
            world.a_folder_in_its_place,
            world.file_changes,
            world.file_goes,
            world.sync,
            world.sync,
            world.sync,
        ])
        step()
        done.append(step.__name__)
        world.check(f"seed {seed}: {done}")
