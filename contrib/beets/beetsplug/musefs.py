"""beets plugin: sync canonical beets metadata into the musefs SQLite store."""

import os
import sqlite3
import subprocess

from beets import ui
from beets.plugins import BeetsPlugin
from beets.util import displayable_path
from musefs_common import (
    SCAN_TIMEOUT_SECONDS,
    ScanError,
    SchemaMismatch,
    SyncStats,
    check_schema_version,
    connect,
    run_scan,
    sync_one,
)

from beetsplug import _core


class MusefsPlugin(BeetsPlugin):
    def __init__(self):
        super().__init__()
        self.config.add({
            "db": None,
            "fields": {},
            "bin": "musefs",  # musefs executable (PATH name or full path)
            "autoscan": True,  # run `musefs scan` automatically before syncing
            "write_path": True,  # emit a beets_path tag for $!{beets_path} mounts
            "restore_backing": False,  # on delete, let the backing tag value reappear
        })
        # beets has no file-move event, and `after_write` fires *before* a move
        # (at the old path). So imports/writes are recorded and reconciled once
        # at cli_exit, when each item's path is final. Reconcile only syncs; it
        # never prunes. Pruning is a deliberate act owned by `musefs revalidate
        # --prune` (reachable via `beet musefs --revalidate`).
        self._pending = []
        self.register_listener("after_write", self._record)
        self.register_listener("item_imported", self._record)
        self.register_listener("album_imported", self._record_album)
        self.register_listener("cli_exit", self._reconcile_pending)

    # --- command ---------------------------------------------------------

    def commands(self):
        cmd = ui.Subcommand("musefs", help="sync beets metadata into the musefs DB")
        cmd.parser.add_option(
            "--db",
            dest="db",
            default=None,
            help="path to the musefs SQLite store (overrides config)",
        )
        cmd.parser.add_option(
            "-n",
            "--dry-run",
            dest="dry_run",
            action="store_true",
            default=False,
            help="report what would change without writing",
        )
        cmd.parser.add_option(
            "--restore-backing",
            dest="restore_backing",
            action="store_true",
            default=False,
            help="when a tag is removed in beets, let the backing file's value reappear",
        )
        cmd.parser.add_option(
            "--revalidate",
            dest="revalidate",
            action="store_true",
            default=False,
            help="forward to the `musefs revalidate` subcommand, pruning rows "
            "whose backing file is gone and GCing orphaned art (the only way "
            "this plugin prunes)",
        )
        cmd.func = self._command
        return [cmd]

    @staticmethod
    def _query_from_args(args):
        """Drop an optional leading `sync` verb so `beet musefs sync QUERY`
        and `beet musefs QUERY` both work."""
        if args and args[0] == "sync":
            return list(args[1:])
        return list(args)

    def _command(self, lib, opts, args):
        db_path = opts.db or self._db_path()
        if not db_path:
            raise ui.UserError("musefs: set `musefs.db` in config or pass --db")
        try:
            self._sync_command(lib, opts, args, db_path)
        except sqlite3.Error as exc:  # not a store, damaged, locked, or not to be written
            raise ui.UserError(f"musefs: cannot use the store {db_path}: {exc}")

    def _sync_command(self, lib, opts, args, db_path):
        query = self._query_from_args(args)
        items = list(lib.items(query))
        revalidate = bool(opts.revalidate)
        # A scan runs when autoscan is on, or whenever --revalidate is requested:
        # revalidation is the pruning maintenance pass (`musefs revalidate
        # --prune`). The plugin never prunes on its own; this is the only path
        # that removes rows.
        restore_backing = bool(opts.restore_backing) or self._restore_backing()
        if (self._autoscan() or revalidate) and not opts.dry_run:
            folder = os.fsdecode(lib.directory)
            whole = not query
            if whole and not revalidate:
                self._check_folder(folder)  # before anything is written, wherever the files are
            prune_only = whole and revalidate and not restore_backing
            files = [] if prune_only else self._files(items)
            if not revalidate and not files and not self._has_store(db_path):
                self._check_folder(folder)
                ui.print_(f"musefs: nothing to sync, and there is no store at {db_path} yet")
                return
            if query and revalidate and len(files) < len(items):
                # `musefs` prunes under a folder or a file, and these are neither now.
                ui.print_(
                    "musefs: the tracks of missing files are kept; to drop them, run "
                    "`beet musefs --revalidate` without a query"
                )
            if revalidate:
                targets = [folder] if whole else self._still_files(files)
                self._run_scan(db_path, targets, revalidate=True, prune=True)
            elif whole:
                self._refresh_library(db_path, files, folder)
            else:
                self._refresh(db_path, files)
            restored = self._reseed(db_path, files) if restore_backing else ()
        else:
            restored = self._files(items) if restore_backing else ()
        stats = self._sync(db_path, items, dry_run=opts.dry_run, restored=restored)
        # ui.print_ (not self._log) so the summary always shows, not only at -v.
        ui.print_(f"musefs: {stats.summary()}")

    # --- event listeners -------------------------------------------------

    def _record(self, item=None, **kwargs):
        if item is not None:
            self._pending.append(item)

    def _record_album(self, album=None, **kwargs):
        if album is not None:
            self._pending.extend(album.items())

    def _reconcile_pending(self, lib=None, **kwargs):
        """End-of-command reconcile: sync every touched item at its final path.
        Best-effort — a passive hook must never abort the beets operation, so
        errors become warnings.

        It never prunes. Pruning is a deliberate act (#538): an unscoped
        existence-based prune at every ``cli_exit`` would mass-delete plugin
        metadata on a transient backing-storage loss (an unmounted share or a
        momentary realpath divergence). Removing rows for moved-away/deleted
        files is left to the explicit ``beet musefs`` command (and ``musefs
        scan``)."""
        pending, self._pending = self._pending, []
        # Dedup by final on-disk path (an item may fire several events).
        items = list({os.fsdecode(i.path): i for i in pending if i is not None}.values())
        if not items:
            return
        db_path = self._db_path()
        if not db_path:
            self._log.warning("musefs: no `musefs.db` configured; skipping sync")
            return
        try:
            restore_backing = self._restore_backing()
            files = self._files(items) if self._autoscan() or restore_backing else []
            restored = files if restore_backing else ()
            if self._autoscan():
                self._refresh(db_path, files)
                if restore_backing:
                    restored = self._reseed(db_path, files)
            self._sync(db_path, items, restored=restored)
        except (ui.UserError, sqlite3.Error, OSError, subprocess.SubprocessError) as exc:
            # A passive cli_exit hook must never abort the beets operation for an
            # environmental failure (locked DB, vanished file, wedged scan); those
            # degrade to a warning. An unexpected exception still propagates so a
            # real bug surfaces instead of hiding behind a one-line warning.
            if self._is_permission_error(exc):
                # A persistent setup failure (read-only DB / permission denied)
                # would otherwise be a silent no-op: beets hides plugin WARNINGs
                # at default verbosity, so the user gets no sign the sync did
                # nothing. Surface it via ui.print_ — but still don't abort.
                ui.print_(
                    f"musefs: cannot write {db_path} (read-only/permission denied) "
                    f"— metadata not synced"
                )
            else:
                self._log.warning("musefs: {}", exc)

    @staticmethod
    def _is_permission_error(exc):
        """True if ``exc`` is a persistent permission/read-only DB failure (worth
        surfacing loudly), as opposed to a transient lock or a vanished file."""
        if isinstance(exc, PermissionError):
            return True
        if isinstance(exc, sqlite3.OperationalError):
            msg = str(exc).lower()
            return "readonly database" in msg or "unable to open database file" in msg
        return False

    # --- helpers ---------------------------------------------------------

    def _db_path(self):
        # `.get()` returns the raw config value (None if unset); only call
        # as_filename() when set, so a genuine bad-type value still raises.
        if self.config["db"].get() is None:
            return None
        return self.config["db"].as_filename()

    def _fields(self):
        return self.config["fields"].get(dict) or {}

    def _autoscan(self):
        return bool(self.config["autoscan"].get(bool))

    def _write_path(self):
        return bool(self.config["write_path"].get(bool))

    def _restore_backing(self):
        return bool(self.config["restore_backing"].get(bool))

    def _bin(self):
        # Not as_filename(), which makes a plain name a path, and it is to be found on $PATH.
        return os.path.expanduser(self.config["bin"].get(str) or "musefs")

    def _refresh(self, db_path, files):
        """Bring the store up to date with the files, and leave every tag in it: a scan
        adds the files it does not have, and a revalidate, which deletes nothing without
        ``prune``, takes in how the others have changed."""
        self._run_scan(db_path, self._still_files(files))
        self._run_scan(db_path, self._still_files(files), revalidate=True)

    def _refresh_library(self, db_path, files, folder):
        """As `_refresh` for ``files``, which are those of the whole library, without giving
        each of them to musefs, which takes long. A scan gets only those that have no track,
        and not the folder, where files can be that beets does not know (#989). A revalidate
        adds none, so it gets the folder, and what has changed outside."""
        new, changed = files, []
        if self._has_store(db_path):
            conn = connect(db_path)
            try:
                check_schema_version(conn)
                new, changed = _core.new_and_changed(conn, files, folder)
            except SchemaMismatch as exc:
                raise ui.UserError(f"musefs: {exc}")
            finally:
                conn.close()
        self._run_scan(db_path, self._still_files(new))
        self._run_scan(db_path, [folder], revalidate=True)
        self._run_scan(db_path, self._still_files(changed), revalidate=True)

    @staticmethod
    def _check_folder(folder):
        """Stop if beets' folder is not there, as with a drive that is offline."""
        try:
            with os.scandir(folder):
                pass
        except OSError as exc:
            raise ui.UserError(
                f"musefs: cannot read beets' directory {folder}: {exc.strerror}; nothing was synced"
            )

    @staticmethod
    def _has_store(db_path):
        """Whether there is a store. An empty file is none yet: a scan makes it one."""
        try:
            return os.stat(db_path).st_size > 0
        except FileNotFoundError:
            return False
        except OSError as exc:
            raise ui.UserError(f"musefs: cannot access {db_path}: {exc.strerror}")

    def _reseed(self, db_path, files):
        """Replace the tags and pictures of ``files`` with what is embedded in them, for a
        sync that is to bring those back. No other track is touched (#844).

        Returns those it was done for. A scan says how many files it could not read, and not
        in a form to go by which, so one with such a file is done again in halves."""
        files = self._still_files(files)
        result = self._run_scan(db_path, files, force=True)
        if result is None or not result.partial:
            return files
        done, again = [], [files]
        while again:
            half = again.pop()
            if len(half) == 1:
                continue
            middle = len(half) // 2
            for part in map(self._still_files, (half[:middle], half[middle:])):
                result = self._run_scan(db_path, part, force=True, quiet=True)
                if result is not None and result.partial:
                    again.append(part)
                else:
                    done.extend(part)
        return done

    @staticmethod
    def _files(items):
        """The files of ``items`` that are there. ``musefs`` stops at one that is not, and
        would leave the rest undone. Of a folder it takes all that is in it, which are not the
        tracks that were asked for."""
        paths = [os.fsdecode(item.path) for item in items]
        there = [path for path in paths if os.path.isfile(path)]
        if len(there) < len(paths):
            ui.print_(f"musefs: {len(paths) - len(there)} file(s) are missing and were not read")
        return there

    @staticmethod
    def _still_files(files):
        """Those of ``files`` that no folder has taken the place of since `_files`. The steps
        before can take long, and of a folder musefs takes all that is in it. One that turns
        into a folder after this is not noticed, also if `run_scan` splits the files over
        several runs of musefs and has not come to it yet."""
        return [path for path in files if os.path.isfile(path)]

    def _run_scan(
        self, db_path, targets, *, revalidate=False, force=False, prune=False, quiet=False
    ):
        """Run musefs once for ``targets``.

        ``force`` re-seeds existing tracks from their backing files. ``revalidate``
        forwards to that subcommand; ``prune`` deletes gone rows and GCs
        orphaned art. ``quiet`` does not report a partial scan.

        A partial scan (some file unparseable, the batch still committed) is not
        an error: it is reported and the sync goes on, so one bad file can't cost
        the whole library its tags (#647)."""
        if not targets:
            return None
        binary = self._bin()
        try:
            result = run_scan(
                binary,
                db_path,
                targets,
                revalidate=revalidate,
                force=force,
                prune=prune,
                timeout=SCAN_TIMEOUT_SECONDS,
            )
        except ScanError as exc:
            raise self._scan_user_error(exc)
        if result is not None and result.partial and not quiet:
            # ui.print_ (not self._log): beets hides plugin WARNINGs at default
            # verbosity, and files missing from the store is worth seeing.
            ui.print_(f"musefs: {result.warning()}")
        return result

    @staticmethod
    def _scan_user_error(exc):
        """Translate a python-musefs ScanError to beets' ui.UserError, preserving
        the plugin's historical message text."""
        if exc.kind == "not_found":
            return ui.UserError(
                f"musefs: binary '{exc.binary}' not found; set `musefs.bin` to "
                f"the musefs executable path"
            )
        if exc.kind == "timeout":
            return ui.UserError(f"musefs: {exc}; the disk may be stuck")
        return ui.UserError(
            f"musefs: `{exc.binary} scan` failed for {exc.target} "
            f"(exit {exc.returncode}):\n{exc.stderr}"
        )

    def _sync(self, db_path, items, dry_run=False, restored=()):
        if not os.path.exists(db_path):
            raise ui.UserError(
                f"musefs: DB not found at {db_path}; enable `musefs.autoscan` "
                f"or run `musefs scan` first"
            )
        conn = connect(db_path)
        try:
            check_schema_version(conn)
            stats = SyncStats()
            skipped_covers = {}
            records, managed_writes = _core.build_records(
                items,
                fields=self._fields(),
                stats=stats,
                write_path=self._write_path(),
                restored=set(restored),
                log=self._log,
                skipped_covers=skipped_covers,
            )
            for cover, reason in sorted(skipped_covers.items()):
                # ui.print_ (not self._log), so that it shows whatever the log level is.
                name = displayable_path(os.fsencode(cover))
                ui.print_(f"musefs: {name} {reason}")
            # Only a record that was written makes its keys ours to delete later. One
            # the store rejected, or has no track for, leaves the file's own tags there.
            written = []
            for record, managed_write in zip(records, managed_writes):
                before = stats.synced
                sync_one(conn, record, stats, dry_run=dry_run, merge=True)
                if stats.synced > before:
                    written.append(managed_write)
            if dry_run:
                conn.rollback()
            else:
                conn.commit()
                _core.persist_managed(written)
            return stats
        except SchemaMismatch as exc:
            conn.rollback()
            raise ui.UserError(f"musefs: {exc}")
        finally:
            conn.close()
