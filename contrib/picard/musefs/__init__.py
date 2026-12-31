"""musefs Picard plugin: sync Picard metadata into the musefs SQLite store.

Right-click selected files/albums/clusters → "Sync to musefs". The plugin
runs `musefs scan` and `musefs revalidate` on the files (autoscan) to create or
refresh their track rows, then writes Picard's tags + cover images into the
store keyed by realpath. The
audio file is never saved by Picard, preserving musefs's no-rewrite invariant.

One package serves Picard 2 and Picard 3. Picard 2 imports this module and lets it
register itself; Picard 3 reads ``MANIFEST.toml`` and calls ``enable(api)``. Both load
it as ``picard.plugins.musefs``, so the plugin's own files are imported relatively:
there is no top-level ``musefs`` inside Picard.

All logic lives in ``_core``; this module is a thin Picard adapter. ``tests/test_e2e.py``
runs it in the real application.
"""

from __future__ import annotations

import os
from functools import partial

from ._common import (
    SCAN_TIMEOUT_SECONDS,
    Record,
    ScanError,
    SchemaMismatch,
    check_schema_version,
    connect,
    realpath_key,
    run_scan,
    sync_files,
)
from ._core import (
    MusefsError,
    images,
    map_fields,
    oversized,
    resolve_config,
)

PLUGIN_NAME = "musefs sync"
PLUGIN_AUTHOR = "musefs contributors"
PLUGIN_DESCRIPTION = (
    "Right-click a file/album → 'Sync to musefs' to push Picard's tags and "
    "cover images into a musefs SQLite store, without rewriting the audio file."
)
PLUGIN_VERSION = "2.0.0"
# Floor: 2.0 — all required APIs (BaseAction, register_*_action, OptionsPage,
# register_options_page, config.TextOption/BoolOption, thread.run_task,
# iterfiles, metadata.images, is_front_image) are present since Picard 2.0.0.
# The loader intersects this list with picard.api_versions, which every 2.x
# release keeps back-filled to "2.0", so declaring the floor alone loads on
# all Picard 2.x without per-release edits. Picard 3 reads MANIFEST.toml instead.
PLUGIN_API_VERSIONS = ["2.0"]
PLUGIN_LICENSE = "MIT"
PLUGIN_LICENSE_URL = "https://opensource.org/licenses/MIT"

try:
    from picard import PICARD_VERSION
except ImportError:  # Running the unit tests without Picard installed.
    _PICARD = None
else:
    # Only the import above may fail quietly: one that fails below means a Picard
    # this plugin does not know, and Picard has to report that.
    _PICARD = PICARD_VERSION[0]

if _PICARD == 2:
    from picard import config, log
    from picard.ui.itemviews import (
        BaseAction,
        register_album_action,
        register_cluster_action,
        register_file_action,
        register_track_action,
    )
    from picard.ui.options import OptionsPage, register_options_page
    from picard.util import thread
    from PyQt5 import QtWidgets
elif _PICARD == 3:
    from picard import log
    from picard.plugin3.api import BaseAction, OptionsPage
    from picard.util import thread
    from PyQt6 import QtWidgets
elif _PICARD is not None:
    raise ImportError(f"musefs sync supports Picard 2 and 3, not {_PICARD}")


if _PICARD:
    # Option keys (also the names registered on the options page).
    OPT_DB = "musefs_db"
    OPT_BIN = "musefs_bin"
    OPT_AUTOSCAN = "musefs_autoscan"
    OPT_FIELDS = "musefs_fields"
    DEFAULTS = {OPT_DB: "", OPT_BIN: "musefs", OPT_AUTOSCAN: True, OPT_FIELDS: ""}

    def _settings(extension):
        """Where the options live. Picard 3 gives each plugin a section of its own,
        through the ``api`` it sets on the classes the plugin registers."""
        return config.setting if _PICARD == 2 else extension.api.plugin_config

    def _resolved_files(objs):
        """Resolve a selection (File/Track/Album/Cluster) to a dict of
        realpath-key -> File, de-duplicated (first wins, drops logged at
        debug level). Picard items all implement iterfiles(); a File yields
        itself; a matched Track with no on-disk file yields nothing."""
        seen = {}
        for obj in objs:
            for f in obj.iterfiles():
                if not f.filename:  # unsaved/virtual file: no path to key on
                    continue
                key = realpath_key(f.filename)
                kept = seen.setdefault(key, f)
                if kept is not f:
                    log.debug(
                        "musefs: duplicate file for %s: %r dropped in favor of %r",
                        key,
                        f.filename,
                        kept.filename,
                    )
        return seen

    def _scan_error(exc, verb="scan"):
        """Translate a python-musefs ScanError to MusefsError, preserving the
        plugin's historical message text."""
        if exc.kind == "not_found":
            return MusefsError(
                f"musefs binary '{exc.binary}' not found; set the binary path in the musefs options"
            )
        if exc.kind == "timeout":
            return MusefsError(
                f"`{exc.binary} {verb}` for {exc.target} gave no sign of life for "
                f"{SCAN_TIMEOUT_SECONDS}s; the scan may be stuck — check the "
                f"binary and DB."
            )
        return MusefsError(
            f"`{exc.binary} {verb}` failed for {exc.target} (exit {exc.returncode}): {exc.stderr}"
        )

    def _do_sync(opts, files):
        """Background-thread worker: autoscan each file, then write tags/art.
        Returns SyncStats. Raises MusefsError / SchemaMismatch on hard failure;
        a partial scan is logged, not raised."""
        if not opts.db:
            raise MusefsError("no musefs DB configured; set the DB path in Options → musefs sync")
        if opts.autoscan:
            # `scan` adds the files the store does not have and leaves the rest
            # alone, so one Picard has saved since would fail to open in the
            # mount; `revalidate` re-probes those.
            for revalidate in (False, True):
                # Of a folder, musefs takes all that is in it. Looked at before the scan
                # and before the revalidate, since one can take the place of a file meanwhile.
                targets = []
                for f in files.values():
                    if os.path.isdir(f.filename):
                        log.warning("musefs: %s is a folder and was not read", f.filename)
                    else:
                        targets.append(f.filename)
                if not targets:
                    raise MusefsError("folders are in the place of all the selected files")
                try:
                    result = run_scan(
                        opts.bin,
                        opts.db,
                        targets,
                        revalidate=revalidate,
                        timeout=SCAN_TIMEOUT_SECONDS,
                    )
                except ScanError as exc:
                    raise _scan_error(exc, "revalidate" if revalidate else "scan")
                # A partial scan (exit 2) means some file could not be ingested
                # while the batch still committed. Warn and sync the rest rather
                # than dropping every file's tags and art over one bad file (#647).
                if result is not None and result.partial:
                    log.warning("musefs: %s", result.warning())
        elif not os.path.exists(opts.db):
            raise MusefsError(
                f"musefs DB not found at {opts.db}; enable autoscan or run `musefs scan` first"
            )

        conn = connect(opts.db)
        try:
            check_schema_version(conn)
            records = []
            for key, f in files.items():
                pairs = map_fields(f.metadata, opts.fields)
                art = images(f.metadata)
                records.append(Record(key=key, pairs=pairs, art=art))
            for message in oversized(records):
                log.warning("musefs: %s", message)
            stats = sync_files(conn, records)
            conn.commit()
            return stats
        except SchemaMismatch as exc:
            # Translate the library exception to the plugin's host-native error,
            # mirroring the ScanError wrapping (and the beets adapter).
            raise MusefsError(str(exc))
        finally:
            conn.close()

    class MusefsSync(BaseAction):
        NAME = TITLE = "Sync to musefs"  # Picard 2 reads NAME, Picard 3 TITLE

        def callback(self, objs):
            files = _resolved_files(objs)
            if not files:
                self._status("musefs: nothing to sync (no on-disk files selected)")
                return
            # A plain dict, so resolve_config does not depend on Picard's config API.
            stored = _settings(self)
            settings = {key: stored[key] for key in DEFAULTS}
            opts = resolve_config(settings, os.environ)
            thread.run_task(
                partial(_do_sync, opts, files),
                partial(self._done, len(files)),
            )

        def _done(self, n_files, result=None, error=None):
            if error is not None:
                log.error("musefs: sync failed: %s", error)
                self._status(f"musefs: sync failed: {error}")
                return
            stats = result
            log.info("musefs: %s (files=%d)", stats.summary(), n_files)
            self._status(f"musefs: {stats.summary()}")

        @staticmethod
        def _status(message):
            # Logging is the reliable cross-version channel. Picard's status-bar
            # API varies by version (e.g. tagger.window.set_statusbar_message);
            # a future change could also surface this on-screen.
            log.info("%s", message)

    class MusefsOptionsPage(OptionsPage):
        NAME = "musefs_sync"
        TITLE = "musefs sync"
        PARENT = "plugins"

        def __init__(self, parent=None):
            super().__init__(parent)
            layout = QtWidgets.QFormLayout(self)
            self._db = QtWidgets.QLineEdit(self)
            self._bin = QtWidgets.QLineEdit(self)
            self._autoscan = QtWidgets.QCheckBox(
                "Run `musefs scan` and `musefs revalidate` before syncing", self
            )
            self._fields = QtWidgets.QPlainTextEdit(self)
            self._fields.setTabChangesFocus(True)
            # Room for four lines. The fifth is slack: Qt lays lines out a little taller than
            # this spacing, by an amount that depends on the font.
            lines = 5 * self._fields.fontMetrics().lineSpacing()
            margins = 2 * (self._fields.frameWidth() + self._fields.document().documentMargin())
            self._fields.setFixedHeight(int(lines + margins))
            self._fields.setPlaceholderText("extra map, one per line, e.g. comment=comment")
            layout.addRow("musefs DB path", self._db)
            layout.addRow("musefs binary", self._bin)
            layout.addRow("", self._autoscan)
            layout.addRow("Extra field map", self._fields)

        def load(self):
            stored = _settings(self)
            self._db.setText(stored[OPT_DB])
            self._bin.setText(stored[OPT_BIN])
            self._autoscan.setChecked(stored[OPT_AUTOSCAN])
            self._fields.setPlainText(stored[OPT_FIELDS])

        def save(self):
            stored = _settings(self)
            stored[OPT_DB] = self._db.text().strip()
            stored[OPT_BIN] = self._bin.text().strip() or "musefs"
            stored[OPT_AUTOSCAN] = self._autoscan.isChecked()
            # Not toPlainText(), which makes a non-breaking space an ordinary one. The raw
            # text has U+2029 between lines.
            fields = self._fields.document().toRawText().replace("\u2029", "\n")
            stored[OPT_FIELDS] = fields.strip()


if _PICARD == 2:
    MusefsOptionsPage.options = [
        config.TextOption("setting", OPT_DB, DEFAULTS[OPT_DB]),
        config.TextOption("setting", OPT_BIN, DEFAULTS[OPT_BIN]),
        config.BoolOption("setting", OPT_AUTOSCAN, DEFAULTS[OPT_AUTOSCAN]),
        config.TextOption("setting", OPT_FIELDS, DEFAULTS[OPT_FIELDS]),
    ]
    _action = MusefsSync()
    register_file_action(_action)
    register_track_action(_action)
    register_album_action(_action)
    register_cluster_action(_action)
    register_options_page(MusefsOptionsPage)
    log.warning(
        "musefs: support for Picard 2 is deprecated and will be removed; please move to Picard 3"
    )


def enable(api):
    """Register with Picard 3, which calls this when the plugin is enabled."""
    for key, default in DEFAULTS.items():
        api.plugin_config.register_option(key, default)
    api.register_file_action(MusefsSync)
    api.register_track_action(MusefsSync)
    api.register_album_action(MusefsSync)
    api.register_cluster_action(MusefsSync)
    api.register_options_page(MusefsOptionsPage)
