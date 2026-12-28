//! The gated store upgrade, held open for its pre-flight (#705).
//!
//! A gated migration is one nobody should get as a side effect of `mount` or
//! `scan`: it rewrites data the user did not ask to have rewritten, transiently
//! needs the store's size again in free disk, and ends compatibility with every
//! older musefs build. `musefs migrate` is where that happens deliberately, and
//! this module is what the command inspects the store through before it commits
//! to anything.

use std::cell::RefCell;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};

use crate::side_files::{self, SIDE_FILES, side_file};
use crate::{Db, Result, maintenance, schema};

/// The present participle every refusal raised through this module reports.
const OP: &str = "migrating";

/// How many rows of one rebuilt table the migrated schema would refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TableRejections {
    /// The table as the store names it.
    pub table: &'static str,
    /// Rows that would not survive the rebuild.
    pub rejected: u64,
}

/// Two `tracks` rows naming one backing path, once as TEXT and once as a BLOB.
///
/// Before 2.0.0 the column was TEXT, and `UNIQUE` never compares a TEXT value
/// equal to a BLOB, so a tool binding the path as bytes could add a second row
/// for a file musefs already had. The upgrade stores every path as bytes, which
/// makes the two one path, and only one row can keep it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DuplicatePath {
    /// The path both rows name, as the upgrade stores it.
    pub path: PathBuf,
    /// The row that keeps the path: the one carrying tags or art links, or the
    /// older one when neither does.
    pub kept: i64,
    /// The row refused for sharing it, which the `tracks` count includes.
    pub refused: i64,
    /// Both rows carry tags or art links, so [`PendingMigration::repair`] will
    /// not choose between them.
    pub ambiguous: bool,
}

/// What the migrated schema would refuse, per table. Empty is the normal case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rejections {
    tables: Vec<TableRejections>,
    duplicates: Vec<DuplicatePath>,
    relinked: u64,
    refiled: u64,
    deleted: u64,
    mislabelled: u64,
}

impl Rejections {
    /// Every table with at least one refused row.
    pub fn tables(&self) -> &[TableRejections] {
        &self.tables
    }

    /// Every path two `tracks` rows share. Each refused row is also counted
    /// under `tracks`.
    pub fn duplicates(&self) -> &[DuplicatePath] {
        &self.duplicates
    }

    /// Picture links a repair moves onto a correctly filed `art` row holding the
    /// same bytes as the refused row they point at, instead of deleting them. Each
    /// keeps its own type and size. They are not counted as refused.
    pub fn relinked(&self) -> u64 {
        self.relinked
    }

    /// The `art` rows that a repair gives the digest and the length their bytes have,
    /// instead of deleting them. No other row holds the same bytes.
    pub fn refiled(&self) -> u64 {
        self.refiled
    }

    /// Refused rows across every table.
    pub fn total(&self) -> u64 {
        self.tables.iter().map(|t| t.rejected).sum()
    }

    /// The rows a repair deletes: the refused ones but [`Rejections::refiled`], and those
    /// of [`Rejections::mislabelled`] whose picture another row has.
    pub fn deleted(&self) -> u64 {
        self.deleted
    }

    /// The `art` rows with a digest that is not that of their bytes, which the new schema
    /// takes all the same: it cannot tell. A repair puts them right too. They are not
    /// counted as refused.
    pub fn mislabelled(&self) -> u64 {
        self.mislabelled
    }

    /// Whether a repair would change anything.
    pub fn needs_repair(&self) -> bool {
        !self.is_empty() || self.mislabelled > 0
    }

    /// Whether the store migrates as it stands.
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }
}

/// What one pass of the probe found, and what a repair does about it.
#[derive(Debug, Default)]
struct Findings {
    /// Rowids each rebuilt table refuses, in the order a repair deletes them.
    refused: Vec<(&'static str, Vec<i64>)>,
    /// `art` rows with nothing wrong but how their bytes are filed. Not in `refused`.
    misfiled: Vec<Misfiled>,
    /// How many of those the new schema takes as they are.
    mislabelled: u64,
    /// How many links move from one of those to the row that has the bytes already.
    relinked: u64,
    duplicates: Vec<DuplicatePath>,
}

/// An `art` row whose bytes are sound and whose digest or length is not theirs.
#[derive(Debug)]
struct Misfiled {
    id: i64,
    /// A digest that no row has, for while the digests change places.
    stand_in: String,
    /// The digest it goes through the upgrade with: that of its bytes, or if another row
    /// has that, the one that only stands in for it.
    digest: String,
    /// The row that holds the same bytes, if there is one.
    twin: Option<i64>,
}

impl Findings {
    fn report(&self) -> Rejections {
        let mislabelled = usize::try_from(self.mislabelled).expect("a count of rows held here");
        let misfiled = |table| match table {
            "art" => self.misfiled.len() - mislabelled,
            _ => 0,
        };
        let refiled = self.misfiled.iter().filter(|m| m.twin.is_none()).count();
        let refused: usize = self.refused.iter().map(|(_, rowids)| rowids.len()).sum();
        Rejections {
            tables: self
                .refused
                .iter()
                .map(|(table, rowids)| TableRejections {
                    table,
                    rejected: (rowids.len() + misfiled(*table)) as u64,
                })
                .filter(|t| t.rejected > 0)
                .collect(),
            duplicates: self.duplicates.clone(),
            relinked: self.relinked,
            refiled: refiled as u64,
            deleted: (refused + self.misfiled.len() - refiled) as u64,
            mislabelled: self.mislabelled,
        }
    }

    /// The part of a repair that comes before the first step: the deletes, table by
    /// table in the order the probe named them, and then the digests.
    fn before(&self, conn: &Connection) -> Result<()> {
        for (table, rowids) in &self.refused {
            let mut delete = conn.prepare(&format!("DELETE FROM {table} WHERE rowid = ?1"))?;
            for rowid in rowids {
                delete.execute([rowid])?;
            }
        }
        if self.misfiled.is_empty() {
            return Ok(());
        }
        // No writer may do this, but the bytes stay as they are, and the last step
        // makes the table and its triggers anew.
        conn.execute_batch("DROP TRIGGER IF EXISTS art_reject_content_update")?;
        let mut refile =
            conn.prepare("UPDATE art SET sha256 = ?2, byte_len = length(data) WHERE id = ?1")?;
        // One of them can have the digest that another is to get, so all give theirs up
        // first.
        for row in &self.misfiled {
            refile.execute(rusqlite::params![row.id, row.stand_in])?;
        }
        for row in &self.misfiled {
            refile.execute(rusqlite::params![row.id, row.digest])?;
        }
        Ok(())
    }

    /// The part that comes after the last step. A link has the type and the size of its
    /// picture with it by then, so moving it to another row does not change them (#852).
    fn after(&self, conn: &Connection) -> Result<()> {
        let mut relink = conn.prepare("UPDATE track_art SET art_id = ?2 WHERE art_id = ?1")?;
        let mut delete = conn.prepare("DELETE FROM art WHERE id = ?1")?;
        for row in &self.misfiled {
            if let Some(twin) = row.twin {
                relink.execute([row.id, twin])?;
                delete.execute([row.id])?;
            }
        }
        Ok(())
    }
}

/// A store opened for a gated schema upgrade, before the upgrade runs.
///
/// Deliberately not a [`Db`]: the schema on disk is by definition not the one
/// this build expects, so every row reader and writer in the crate would be
/// pointed at a shape it does not know. What is exposed instead is only what a
/// pre-flight needs — the versions, the steps, whether anyone else has the
/// store open, and a snapshot — plus [`PendingMigration::apply`], which runs
/// the migration and hands back an ordinary `Db`.
///
/// The connection carries no length limit (`crate::bound_lengths`) until the
/// upgrade has run, since the store's rows are not yet bounded by anything.
#[derive(Debug)]
pub struct PendingMigration {
    conn: Connection,
    path: PathBuf,
    /// Where that is, which SQLite puts its files beside.
    database: PathBuf,
    current: i64,
    /// The repair [`PendingMigration::repair`] worked out, for
    /// [`PendingMigration::apply`] to carry out inside the migration.
    repair: RefCell<Option<Findings>>,
}

impl PendingMigration {
    /// Open the store at `path` **without** migrating it.
    ///
    /// The identity check every other open performs is skipped for the same
    /// reason the migration is: the schema is not yet the one this build
    /// validates against. A store from a *newer* build is still refused, since
    /// no amount of migrating fixes that direction.
    ///
    /// Opened without `SQLITE_OPEN_CREATE`, which is the one way these flags
    /// differ from the default every other constructor in this crate takes.
    /// There is nothing to migrate about a store that does not exist, and
    /// creating one here would turn a typo'd `--db` into a brand new empty
    /// library reported as a successful upgrade.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        use rusqlite::OpenFlags;

        let path = path.as_ref().to_path_buf();
        let database = side_files::check(&path)?;
        // Spelled as the default minus one flag rather than as a list, so this
        // says the same thing the paragraph above does and cannot drift if
        // rusqlite's default gains a flag.
        let conn = Connection::open_with_flags(
            &database,
            OpenFlags::default().difference(OpenFlags::SQLITE_OPEN_CREATE),
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if current > schema::LATEST_VERSION {
            return Err(crate::DbError::StoreTooNew {
                found: current,
                supported: schema::LATEST_VERSION,
            });
        }
        Ok(Self {
            conn,
            path,
            database,
            current,
            repair: RefCell::new(None),
        })
    }

    /// The `user_version` the store carries now.
    pub fn current_version(&self) -> i64 {
        self.current
    }

    /// The `user_version` it carries once [`PendingMigration::apply`] returns.
    pub fn target_version(&self) -> i64 {
        schema::LATEST_VERSION
    }

    /// Refuse a store with something in it that is not musefs's, with
    /// [`crate::DbError::SchemaMismatch`]. The upgrade would lose it, or a repair would set
    /// it off. [`PendingMigration::apply`] asks again before it changes anything.
    pub fn check_ours(&self) -> Result<()> {
        schema::check_ours(&self.conn, self.current)
    }

    /// Every step this store has yet to receive, in the order they run.
    pub fn pending(&self) -> Vec<schema::PendingStep> {
        schema::pending(self.current)
    }

    /// Whether there is nothing to do.
    pub fn is_current(&self) -> bool {
        self.pending().is_empty()
    }

    /// The store file this was opened from.
    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Take the store for this handle alone, refusing with
    /// [`crate::DbError::StoreInUse`] if any other connection — a mount, a
    /// scan, another `musefs migrate` — has it open, idle or not.
    ///
    /// The claim is held until the handle is dropped, which for `musefs
    /// migrate` means through the snapshot and the migration. Nothing can
    /// attach to the store in between, and the connection
    /// [`PendingMigration::apply`] hands on carries the claim with it, so the
    /// command holds the store until it exits.
    pub fn claim_exclusive(&self) -> Result<()> {
        maintenance::claim_exclusive(&self.conn, OP)
    }

    /// Write a compacted, consistent copy of the store to `dest`, which must
    /// not already exist.
    ///
    /// This is the remedy that makes the upgrade reversible: one `VACUUM INTO`
    /// against a read transaction, which on a reference-shaped library measures
    /// under two seconds.
    ///
    /// The copy is written under a temporary name beside `dest`, synced, and
    /// only then given `dest`'s name, with the directory synced after it. So
    /// `dest` only ever names a complete snapshot. A run killed part-way through
    /// leaves the temporary file instead, which [`PendingMigration::partial_snapshots`]
    /// lists, rather than a torn file that looks like a snapshot to anyone restoring
    /// from it and blocks the rerun from writing a real one.
    ///
    /// The name is given by an operation that refuses an existing `dest`: a hard
    /// link, or on a filesystem without hard links, a rename that checks and moves
    /// in one step (`renameat2` with `RENAME_NOREPLACE` on Linux, `renameatx_np`
    /// with `RENAME_EXCL` on Apple platforms). Where neither is available the
    /// snapshot is refused with [`crate::DbError::Snapshot`] carrying an
    /// [`std::io::ErrorKind::Unsupported`] error, and nothing is left under
    /// `dest` or beside it.
    pub fn snapshot_to(&self, dest: &Path) -> Result<()> {
        self.snapshot_via(dest, PUBLISH, |_| Ok(()))
    }

    /// [`PendingMigration::snapshot_to`], naming the copy with `ops` and running
    /// `before_publish` in the window between the finished, synced copy and its
    /// move into place — the window a kill has to land in for the promise above
    /// to matter.
    fn snapshot_via(
        &self,
        dest: &Path,
        ops: PublishOps,
        before_publish: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> Result<()> {
        let refuse = |source| crate::DbError::Snapshot {
            path: dest.to_path_buf(),
            source,
        };
        // Checked here, against the name the caller gave, rather than left to
        // the copy: the temporary name is the caller's plus a suffix, so it would
        // be refused just the same, but the refusal would name a file the caller
        // never asked for.
        if dest.to_str().is_none() {
            return Err(crate::DbError::Sqlite(rusqlite::Error::InvalidPath(
                dest.to_path_buf(),
            )));
        }
        // Checked before the copy rather than left to the rename, so a
        // destination that is taken costs nothing to refuse.
        self.check_snapshot_destination(dest)?;
        let partial = partial_snapshot_path(dest);
        let written = maintenance::snapshot_into(&self.conn, &partial, OP).and_then(|()| {
            // Again after the copy, which can take a while.
            self.check_snapshot_destination(dest)?;
            publish_snapshot(&partial, dest, ops, before_publish).map_err(refuse)
        });
        if written.is_err() {
            // Whatever there is of it can never become a snapshot, and the name is one
            // that only this call has used. Best effort.
            let _ = std::fs::remove_file(&partial);
            let _ = std::fs::remove_file(side_file(&partial, "-journal"));
        }
        written
    }

    /// Refuse a name that a snapshot cannot have, or would not be safe under (#850).
    ///
    /// That is one that exists, and any that SQLite would use beside a database, this store
    /// or another: it deletes a journal by its name. A name with such files beside it is refused as well. They are
    /// from some other store, and SQLite would take them for the snapshot's and replay
    /// them into it.
    pub fn check_snapshot_destination(&self, dest: &Path) -> Result<()> {
        let refuse = |source| crate::DbError::Snapshot {
            path: dest.to_path_buf(),
            source,
        };
        if std::fs::symlink_metadata(dest).is_ok() {
            return Err(refuse(snapshot_exists()));
        }
        let invalid = |why| refuse(std::io::Error::new(std::io::ErrorKind::InvalidInput, why));
        if self.is_own_file(dest) {
            return Err(invalid(
                "that is a name SQLite uses for files of the store itself; choose another"
                    .to_owned(),
            ));
        }
        // Whether or not that database is there yet.
        let name = dest.to_string_lossy().to_lowercase();
        if let Some(suffix) = SIDE_FILES.iter().find(|suffix| name.ends_with(**suffix)) {
            return Err(invalid(format!(
                "a name that ends in {suffix} is one SQLite uses for a file of the database \
                 without that ending, and may delete; choose another"
            )));
        }
        for suffix in SIDE_FILES {
            let beside = side_file(dest, suffix);
            if std::fs::symlink_metadata(&beside).is_ok() {
                return Err(invalid(format!(
                    "{} is there, left by some other store, and SQLite would take it for part \
                     of the snapshot. Choose another name, or move that file away if you know \
                     that nothing needs it",
                    beside.display()
                )));
            }
        }
        Ok(())
    }

    /// Whether `path` is the store or a file SQLite keeps beside it. Upper and lower case
    /// are taken for the same, which on some filesystems they are.
    fn is_own_file(&self, path: &Path) -> bool {
        let resolved = |path: &Path| {
            let dir = std::fs::canonicalize(parent_dir(path)).ok()?;
            Some(dir.join(path.file_name()?).to_string_lossy().to_lowercase())
        };
        // SQLite keeps them beside the file itself, not beside a link to it.
        let store = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let Some(path) = resolved(path) else {
            return false;
        };
        [&store, &self.path].into_iter().any(|store| {
            std::iter::once("")
                .chain(SIDE_FILES)
                .any(|suffix| resolved(&side_file(store, suffix)).as_ref() == Some(&path))
        })
    }

    /// The files beside `dest` that look like what an interrupted snapshot to it left.
    ///
    /// They are only listed. The name is all there is to go by, and other files can have
    /// such a name, among them a snapshot that is still being written (#849). The store
    /// itself and its side files are left out.
    pub fn partial_snapshots(&self, dest: &Path) -> std::io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        let Some(name) = dest.file_name().and_then(|n| n.to_str()) else {
            return Ok(found);
        };
        let prefix = format!("{name}{PARTIAL_SNAPSHOT}");
        let entries = match std::fs::read_dir(parent_dir(dest)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let is_partial = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix(&prefix))
                .is_some_and(|tag| is_partial_tag(tag.strip_suffix("-journal").unwrap_or(tag)));
            if is_partial && !self.is_own_file(&entry.path()) {
                found.push(entry.path());
            }
        }
        found.sort();
        Ok(found)
    }

    /// The tables V4 refills, **in the order a repair must delete from them**,
    /// with the projection the migration's own refill uses.
    ///
    /// The order is not cosmetic. `tracks` goes first so its cascade takes the
    /// children it owns. `art` goes last because `track_art.art_id` references
    /// it with no `ON DELETE` clause, so deleting a refused `art` row while a
    /// link to it survives fails outright.
    ///
    /// `tracks` selects no checksum column: the refill nulls both (#691,
    /// #689), so a V1 store, which has no such columns, needs no special case.
    ///
    /// `tracks` goes in with the rows carrying tags or art links first, then by
    /// rowid. Where the refill's CAST gives a TEXT path and a BLOB one the same
    /// bytes, `UNIQUE` refuses whichever arrives second, so that ordering is
    /// what decides which row keeps the path: the one with something a user
    /// wrote on it, or the older one when neither has.
    fn probe_projections() -> [(&'static str, String); 5] {
        [
            (
                "tracks",
                "(rowid, id, backing_path, format, audio_offset, audio_length, \
                  backing_size, backing_mtime_ns, content_version, updated_at, \
                  backing_ctime_ns, fingerprint, content_hash, backing_ino) \
                 SELECT rowid, id, CAST(backing_path AS BLOB), format, audio_offset, \
                  audio_length, backing_size, backing_mtime_ns, content_version, \
                  updated_at, backing_ctime_ns, NULL, NULL, 0 \
                 FROM main.tracks t \
                 ORDER BY EXISTS (SELECT 1 FROM main.tags WHERE track_id = t.id) \
                       OR EXISTS (SELECT 1 FROM main.track_art WHERE track_id = t.id) DESC, \
                          rowid"
                    .to_string(),
            ),
            (
                "tags",
                "(rowid, track_id, key, value, ordinal, value_blob) \
                 SELECT rowid, track_id, key, value, ordinal, value_blob \
                 FROM main.tags"
                    .to_string(),
            ),
            (
                "track_art",
                "(rowid, track_id, art_id, picture_type, description, \
                  mime, width, height, depth, colors, ordinal) \
                 SELECT h.rowid, h.track_id, h.art_id, h.picture_type, h.description, \
                  a.mime, a.width, a.height, 0, 0, h.ordinal \
                 FROM main.track_art h LEFT JOIN main.art a ON a.id = h.art_id"
                    .to_string(),
            ),
            (
                // Rebuilt like the rest (#732), and probed for the same reason:
                // a row the new storage-class checks refuse -- or one an older
                // writer smuggled past the checks this table always had --
                // fails the refill. Omitting it would let that row miss the
                // report, miss
                // --repair, and then fail the upgrade after the snapshot.
                "structural_blocks",
                "(rowid, track_id, kind, ordinal, body) \
                 SELECT rowid, track_id, kind, ordinal, body \
                 FROM main.structural_blocks"
                    .to_string(),
            ),
            (
                "art",
                // The probe table is the *new* shape and `main.art` is the old
                // one, so this is where the three relocated columns stop being
                // selected (#716). The `track_art` projection above still reads
                // them from `main.art`, which is correct: the store being
                // probed has not been migrated yet, so that is where they are.
                "(rowid, id, sha256, byte_len, data) \
                 SELECT rowid, id, sha256, byte_len, data \
                 FROM main.art"
                    .to_string(),
            ),
        ]
    }

    /// Child rows whose parent will not be there when the migration refills
    /// them, keyed by child table.
    ///
    /// The probe above runs with foreign keys off and so cannot see this: an
    /// orphan — a child an older foreign-keys-off writer left pointing at a row
    /// that is not there — satisfies every `CHECK` in its own table and fails
    /// only when the refill puts it back with enforcement on. `INSERT OR
    /// IGNORE` is no help either: conflict resolution does not apply to foreign
    /// keys, so a violation there aborts the statement rather than skipping the
    /// row (verified).
    ///
    /// "Will not be there" covers both shapes at once, because the probe tables
    /// hold exactly the rows that survive: a parent that never existed and a
    /// parent this repair is about to delete are the same question to a child.
    fn orphans(&self) -> Result<Vec<(&'static str, Vec<i64>)>> {
        let checks: [(&'static str, &'static str); 4] = [
            (
                "tags",
                "SELECT rowid FROM main.tags \
                 WHERE track_id NOT IN (SELECT id FROM probe.tracks)",
            ),
            (
                "track_art",
                "SELECT rowid FROM main.track_art \
                 WHERE track_id NOT IN (SELECT id FROM probe.tracks) \
                    OR art_id NOT IN (SELECT id FROM probe.art)",
            ),
            (
                "structural_blocks",
                "SELECT rowid FROM main.structural_blocks \
                 WHERE track_id NOT IN (SELECT id FROM probe.tracks)",
            ),
            // `art` has no parent; listed nowhere rather than as an empty case.
            ("", ""),
        ];
        let mut out = Vec::new();
        for (table, sql) in checks.iter().filter(|(t, _)| !t.is_empty()) {
            let mut stmt = self.conn.prepare(sql)?;
            let rowids: Vec<i64> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            out.push((*table, rowids));
        }
        Ok(out)
    }

    /// Build the target shapes in an attached scratch database and run the
    /// store's rows at them, returning the rowids each table would refuse.
    ///
    /// The reference schema is produced by the migration itself rather than
    /// described a second time here — a scratch store migrated to the target is
    /// exactly what this one is about to become — so there is no second copy of
    /// the constraints to drift. `INSERT OR IGNORE` then skips precisely the
    /// rows a `CHECK`, `NOT NULL` or `UNIQUE` would refuse, and what did not
    /// arrive is the answer.
    ///
    /// Only the tables are built, so a `UNIQUE` written inside `CREATE TABLE` is
    /// checked and one made by `CREATE UNIQUE INDEX` is not. V4 has one of those,
    /// `tags_ordinal_idx`, and no row can fail it: the primary key it replaces was
    /// stricter. An index that a stored row could fail has to be built here too,
    /// or the migration aborts on that row after this reported none.
    ///
    /// Foreign keys are off for the pass. The question is per row and per table
    /// — a child whose parent is refused would otherwise be counted for a
    /// reason of its own that it does not have.
    fn probe(&self) -> Result<Findings> {
        let reference = {
            let mut scratch = Connection::open_in_memory()?;
            schema::migrate_all(&mut scratch)?;
            let mut stmt = scratch.prepare(
                "SELECT name, sql FROM sqlite_master \
                 WHERE type = 'table' \
                   AND name IN ('tracks','tags','track_art','art','structural_blocks')",
            )?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        self.conn.pragma_update(None, "foreign_keys", false)?;
        let out = self.probe_inner(&reference);
        // Restore the pragma whatever happened: the caller's next move may be
        // the migration, which relies on enforcement being on.
        let restored = self.conn.pragma_update(None, "foreign_keys", true);
        let out = out?;
        restored?;
        Ok(out)
    }

    /// Two `tracks` rows the refill would give one path: each refused row with
    /// the row that kept the path, and whether both carry tags or art links.
    fn duplicates(&self) -> Result<Vec<DuplicatePath>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.id, m.id, \
                    (EXISTS (SELECT 1 FROM main.tags WHERE track_id = m.id) \
                     OR EXISTS (SELECT 1 FROM main.track_art WHERE track_id = m.id)) \
                    AND (EXISTS (SELECT 1 FROM main.tags WHERE track_id = p.id) \
                     OR EXISTS (SELECT 1 FROM main.track_art WHERE track_id = p.id)), \
                    p.backing_path \
             FROM main.tracks m \
             JOIN probe.tracks p ON p.backing_path = CAST(m.backing_path AS BLOB) \
             WHERE m.rowid NOT IN (SELECT rowid FROM probe.tracks)",
        )?;
        let found = stmt
            .query_map([], |r| {
                Ok(DuplicatePath {
                    path: crate::models::path_from_col(r.get(3)?),
                    kept: r.get(0)?,
                    refused: r.get(1)?,
                    ambiguous: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(found)
    }

    /// The `art` rows that the new schema takes with a digest that is not that of their
    /// bytes. They are taken out of the probe's table, for [`Self::misfiled`] to file them
    /// again: what is left there under a digest are the bytes it is of.
    fn mislabelled(&self) -> Result<Vec<i64>> {
        let mut found = Vec::new();
        let mut rows = self
            .conn
            .prepare("SELECT id, sha256, data FROM probe.art")?;
        let mut rows = rows.query([])?;
        while let Some(row) = rows.next()? {
            let own = crate::art::sha256_hex(row.get_ref(2)?.as_blob().map_err(from_sql(2))?);
            if own != row.get_ref(1)?.as_str().map_err(from_sql(1))? {
                found.push(row.get(0)?);
            }
        }
        let mut take_out = self.conn.prepare("DELETE FROM probe.art WHERE id = ?1")?;
        for id in &found {
            take_out.execute([id])?;
        }
        Ok(found)
    }

    /// Those of `candidates`, rows of `art`, that only their digest or their length is wrong
    /// with. They are put in the probe's table, so that their links are no orphans.
    fn misfiled(&self, candidates: &[i64]) -> Result<Vec<Misfiled>> {
        let mut keep = self.conn.prepare(
            "INSERT OR IGNORE INTO probe.art (rowid, id, sha256, byte_len, data) \
             SELECT rowid, id, ?2, length(data), data FROM main.art WHERE rowid = ?1",
        )?;
        // Each row there is under the digest of its bytes, or under a stand-in.
        let mut holder = self
            .conn
            .prepare("SELECT id FROM probe.art WHERE sha256 = ?1")?;
        let mut found: Vec<Misfiled> = Vec::new();
        for &id in candidates {
            let stand_in = self.free_digest(id)?;
            if keep.execute(rusqlite::params![id, stand_in])? == 0 {
                continue;
            }
            let digest =
                self.conn
                    .query_row("SELECT data FROM probe.art WHERE id = ?1", [id], |r| {
                        Ok(crate::art::sha256_hex(r.get_ref(0)?.as_blob()?))
                    })?;
            let twin: Option<i64> = holder.query_row([&digest], |r| r.get(0)).optional()?;
            if twin.is_none() {
                self.conn.execute(
                    "UPDATE probe.art SET sha256 = ?2 WHERE id = ?1",
                    rusqlite::params![id, digest],
                )?;
            }
            found.push(Misfiled {
                id,
                digest: match twin {
                    Some(_) => stand_in.clone(),
                    None => digest,
                },
                stand_in,
                twin,
            });
        }
        Ok(found)
    }

    /// A digest that no picture in the store is filed under, and that no other row is given.
    fn free_digest(&self, id: i64) -> Result<String> {
        let mut held = (self.conn).prepare("SELECT 1 FROM main.art WHERE sha256 = ?1")?;
        let rows: u64 = (self.conn).query_row("SELECT count(*) FROM main.art", [], |r| r.get(0))?;
        for n in 0..=rows {
            let digest = format!("{n:048x}{id:016x}");
            if !held.exists([&digest])? {
                return Ok(digest);
            }
        }
        unreachable!("{rows} rows have {} digests", rows + 1)
    }

    /// How many links survive that point at the `art` row `id`.
    fn links_to(&self, id: i64) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM main.track_art h WHERE h.art_id = ?1 \
               AND h.rowid IN (SELECT rowid FROM probe.track_art) \
               AND h.track_id IN (SELECT id FROM probe.tracks)",
            [id],
            |r| r.get(0),
        )?)
    }

    fn probe_inner(&self, reference: &[(String, String)]) -> Result<Findings> {
        // An empty filename is SQLite's temporary on-disk database: it lives
        // beside the store's own temp files and is deleted on DETACH, so a
        // store far too large to probe in memory still works.
        self.conn.execute_batch("ATTACH DATABASE '' AS probe")?;
        let result = (|| -> Result<Findings> {
            for (name, sql) in reference {
                self.conn
                    .execute_batch(&sql.replacen("CREATE TABLE ", "CREATE TABLE probe.", 1))
                    .map_err(|e| {
                        crate::DbError::Sqlite(rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(1),
                            Some(format!("building the probe shape for {name}: {e}")),
                        ))
                    })?;
            }
            let mut out: Vec<(&'static str, Vec<i64>)> = Vec::new();
            for (table, projection) in Self::probe_projections() {
                self.conn
                    .execute_batch(&format!("INSERT OR IGNORE INTO probe.{table} {projection}"))?;
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT rowid FROM main.{table} \
                     WHERE rowid NOT IN (SELECT rowid FROM probe.{table})"
                ))?;
                let rowids: Vec<i64> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                out.push((table, rowids));
            }
            // Second pass, once every probe table is populated: a child whose
            // parent did not survive. Merged into the same per-table answer,
            // because to the user it is one question -- what will not be there
            // afterwards -- and a row can fail both ways at once. The pictures that
            // a repair keeps come first: a link to one of those is not lost.
            let (_, art) = out
                .iter_mut()
                .find(|(table, _)| *table == "art")
                .expect("art is probed");
            let mislabelled = self.mislabelled()?;
            let misfiled = self.misfiled(&[&art[..], &mislabelled].concat())?;
            let kept: HashSet<i64> = misfiled.iter().map(|row| row.id).collect();
            art.retain(|id| !kept.contains(id));
            let mut relinked = 0;
            for row in misfiled.iter().filter(|row| row.twin.is_some()) {
                relinked += self.links_to(row.id)?;
            }
            for (table, orphaned) in self.orphans()? {
                let slot = out
                    .iter_mut()
                    .find(|(t, _)| *t == table)
                    .expect("every orphan-checked table is probed");
                // A set beside the list, so a large orphan set is not quadratic,
                // and the list keeps the order the report and the repair use.
                let mut named: HashSet<i64> = slot.1.iter().copied().collect();
                for rowid in orphaned {
                    if named.insert(rowid) {
                        slot.1.push(rowid);
                    }
                }
            }
            Ok(Findings {
                refused: out,
                misfiled,
                mislabelled: mislabelled.len() as u64,
                relinked,
                duplicates: self.duplicates()?,
            })
        })();
        let detached = self.conn.execute_batch("DETACH DATABASE probe");
        let out = result?;
        detached?;
        Ok(out)
    }

    /// Report the rows the migrated schema would refuse, without changing
    /// anything.
    ///
    /// A row reaches this state by being written before the constraint that
    /// now refuses it, or by a writer that turned the constraints off. The
    /// migration would abort on the first one it met — atomically, so nothing
    /// would be half-applied — but aborting part-way through a long upgrade
    /// with a raw `CHECK constraint failed` is a poor way to learn that.
    pub fn inspect_rejections(&self) -> Result<Rejections> {
        Ok(self.probe()?.report())
    }

    /// Go through the whole upgrade, with the repair [`PendingMigration::repair`] holds,
    /// on a throwaway copy of the store, and fail as the upgrade would.
    ///
    /// The check of the rows asks what the last schema refuses. This finds the rest: a row
    /// that a step on the way there refuses, a repair that breaks another row, a table or
    /// an index that is not musefs's (#851, #853).
    ///
    /// The copy is a temporary database without the bytes of the pictures. No step looks
    /// at them other than the check of the rows does.
    pub fn rehearse(&self) -> Result<()> {
        let mut copy = Connection::open("")?;
        copy.execute_batch(
            "PRAGMA synchronous = OFF; PRAGMA foreign_keys = OFF; \
             PRAGMA ignore_check_constraints = ON; BEGIN",
        )?;
        let objects = |tables: bool| -> Result<Vec<String>> {
            let sql = "SELECT sql FROM main.sqlite_master \
                       WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*' \
                         AND (type = 'table') = ?1";
            let mut stmt = self.conn.prepare(sql)?;
            let found = stmt.query_map([tables], |r| r.get(0))?;
            Ok(found.collect::<rusqlite::Result<_>>()?)
        };
        for sql in objects(true)? {
            copy.execute_batch(&sql)?;
        }
        for table in [
            "tracks",
            "art",
            "tags",
            "track_art",
            "structural_blocks",
            "track_changes",
        ] {
            copy_rows(&self.conn, &copy, table)?;
        }
        copy.execute("DELETE FROM sqlite_sequence", [])?;
        copy_rows(&self.conn, &copy, "sqlite_sequence")?;
        for sql in objects(false)? {
            copy.execute_batch(&sql)?;
        }
        copy.pragma_update(None, "user_version", self.current)?;
        copy.execute_batch(
            "COMMIT; PRAGMA foreign_keys = ON; PRAGMA ignore_check_constraints = OFF",
        )?;
        migrate_with(&mut copy, self.repair.borrow().as_ref(), true)
    }

    /// The most a [`PendingMigration::rehearse`] writes to the temporary directory: its
    /// copy, which the upgrade then makes three times as large.
    pub fn rehearsal_size(&self) -> Result<u64> {
        let pictures: i64 = self.conn.query_row(
            "SELECT coalesce(sum(length(data)), 0) FROM main.art",
            [],
            |r| r.get(0),
        )?;
        let (pages, size): (i64, i64) = self.conn.query_row(
            "SELECT page_count, page_size FROM pragma_page_count, pragma_page_size",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let rest = pages.saturating_mul(size).saturating_sub(pictures);
        Ok(u64::try_from(rest).unwrap_or(0).saturating_mul(3))
    }

    /// Work out how to repair every row the migrated schema would refuse, hold
    /// it for [`PendingMigration::apply`], and report what the upgrade will do.
    ///
    /// Dropping a row an external writer chose is exactly the class of thing
    /// that must not happen without being asked for, so nothing calls this
    /// except a command the user has told to repair.
    ///
    /// Nothing is deleted here. The repair runs inside the migration's own
    /// transaction, before its first step, so an upgrade that fails part-way —
    /// on a full disk, say — rolls the repair back with everything else and
    /// leaves the store as it was, rather than at its old version short the
    /// rows the repair took.
    ///
    /// Deletes run parent-first, so a refused `tracks` row takes its tags and
    /// art links with it through the cascade rather than leaving them to be
    /// deleted for a reason they do not have. The counts reported are the rows
    /// named by the probe; the cascade may take more.
    ///
    /// Two cases are decided rather than deleted wholesale. A picture whose bytes are
    /// sound and whose digest or length is wrong gets the right ones, also where the schema
    /// cannot tell ([`Rejections::mislabelled`]). If another row holds
    /// the same bytes already, its links move there, and keep their own type and size.
    /// And where two `tracks` rows share a path ([`DuplicatePath`]), the one
    /// carrying tags or art links keeps it; if both carry some, this refuses
    /// with [`crate::DbError::AmbiguousDuplicatePath`] and holds nothing.
    ///
    /// The store is claimed first ([`PendingMigration::claim_exclusive`]). What is held
    /// names rows by their rowids, and must still mean the same ones in `apply`.
    pub fn repair(&self) -> Result<Rejections> {
        self.claim_exclusive()?;
        let found = self.probe()?;
        if let Some(both) = found.duplicates.iter().find(|d| d.ambiguous) {
            return Err(crate::DbError::AmbiguousDuplicatePath {
                path: both.path.clone(),
                first: both.kept,
                second: both.refused,
            });
        }
        let report = found.report();
        self.repair.replace(Some(found));
        Ok(report)
    }

    /// Run every pending step, gated ones included, and hand back the migrated
    /// store. The identity check is part of the transaction, so a store that has
    /// something in it that is not musefs's is left as it was. A repair
    /// [`PendingMigration::repair`] held is part of it too.
    ///
    /// The rebuild runs under a rollback journal, not the write-ahead log the
    /// store otherwise uses, because of what each has to hold until the one
    /// transaction commits (#705). The upgrade copies every table twice, so the
    /// log would carry every page written — about twice the store — on top of
    /// the file growing by a copy of its tables, and a checkpoint then copies it
    /// all back in. A rollback journal holds only the original content of the
    /// pages the transaction overwrites, at most the store once. Measured on a
    /// library-shaped store, the store's own filesystem peaks at three times
    /// the store instead of four. Both commit atomically: a run killed part-way
    /// leaves a hot journal, which the next open of the store by any SQLite
    /// rolls back before reading, leaving the store — the repair included — as
    /// it was.
    ///
    /// This is also where the connection stops being a migration handle and
    /// becomes an ordinary [`Db`], so it picks up what [`Db::open`] sets that the
    /// pre-flight had no use for. Write-ahead logging, which is what keeps a
    /// reader and a writer off each other's backs: the mode every musefs store
    /// is in. A refused upgrade leaves the store in the mode it found it in. And the length limit,
    /// which a store past V4's constraints can carry.
    ///
    /// Whatever was asked of the user since the store was opened, another program can have put
    /// a link to a song where SQLite writes next. So each such name is taken first, right
    /// before the statement that needs it.
    pub fn apply(mut self) -> Result<Db> {
        side_files::check(&self.database)?;
        side_files::reserve(&self.database, "-journal")?;
        let before: String = (self.conn).query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        let _: String = self
            .conn
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
        let plan = self.repair.take();
        let migrated = side_files::reserve(&self.database, "-journal")
            .and_then(|()| migrate_with(&mut self.conn, plan.as_ref(), false));
        if migrated.is_ok() || before == "wal" {
            let restored = ["-journal", "-wal"]
                .into_iter()
                .try_for_each(|suffix| side_files::reserve(&self.database, suffix))
                .and_then(|()| {
                    let set = |r: &rusqlite::Row| r.get::<_, String>(0);
                    Ok(self.conn.query_row("PRAGMA journal_mode = WAL", [], set)?)
                });
            migrated?;
            restored?;
        } else {
            migrated?;
        }
        schema::validate_identity(&self.conn)?;
        crate::bound_lengths(&self.conn)?;
        Ok(Db::from_migrated(self.conn, self.path))
    }
}

/// A value that is not of the type its column is to have.
fn from_sql(column: usize) -> impl Fn(rusqlite::types::FromSqlError) -> rusqlite::Error {
    move |e| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Null, Box::new(e))
    }
}

/// Copy the rows of `table` as they are, rowids included, but for the bytes of pictures.
fn copy_rows(from: &Connection, to: &Connection, table: &str) -> Result<()> {
    let mut select = from.prepare(&format!("SELECT * FROM main.{table} LIMIT 0"))?;
    let columns: Vec<String> = (select.column_names())
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect();
    drop(select.query([])?);
    let read: Vec<&str> = (columns.iter())
        .map(|column| match (table, column.as_str()) {
            ("art", "\"data\"") => "x''",
            ("art", "\"byte_len\"") => "0",
            (_, column) => column,
        })
        .collect();
    let mut select = from.prepare(&format!(
        "SELECT rowid, {} FROM main.{table}",
        read.join(", ")
    ))?;
    let mut insert = to.prepare(&format!(
        "INSERT INTO {table} (rowid, {}) VALUES (?{})",
        columns.join(", "),
        ", ?".repeat(columns.len())
    ))?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        for at in 0..=columns.len() {
            // By reference: text is not always UTF-8 here, and a `Value` has to be.
            insert.raw_bind_parameter(at + 1, row.get_ref(at)?)?;
        }
        insert.raw_execute()?;
    }
    Ok(())
}

/// Every pending step, with a repair around them.
fn migrate_with(conn: &mut Connection, plan: Option<&Findings>, rehearsal: bool) -> Result<()> {
    let plan = plan.map(|plan| {
        (
            move |tx: &Connection| plan.before(tx),
            move |tx: &Connection| plan.after(tx),
        )
    });
    schema::migrate_all_around(
        conn,
        &schema::Around {
            before: plan.as_ref().map(|(before, _)| before as schema::Work<'_>),
            after: plan.as_ref().map(|(_, after)| after as schema::Work<'_>),
            rehearsal,
        },
    )
}

/// What a snapshot being written carries after its destination's file name, then
/// a unique tag, `<pid>-<seq>-<nanos>`. Unique because `VACUUM INTO` refuses a
/// destination that exists; recognisable so the next run can name one a kill
/// left behind.
const PARTIAL_SNAPSHOT: &str = ".partial-";

/// Whether `tag` is one `partial_snapshot_path` writes: exactly three non-empty
/// runs of decimal digits joined by `-`, and nothing else.
fn is_partial_tag(tag: &str) -> bool {
    let fields: Vec<&str> = tag.split('-').collect();
    fields.len() == 3
        && fields
            .iter()
            .all(|field| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
}

/// The directory `path` sits in, `.` for a bare file name.
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// A name beside `dest` that no other snapshot in progress uses.
fn partial_snapshot_path(dest: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut p = dest.as_os_str().to_os_string();
    p.push(format!(
        "{PARTIAL_SNAPSHOT}{}-{}-{nanos}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    PathBuf::from(p)
}

fn snapshot_exists() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "the snapshot destination already exists",
    )
}

/// The operations that give a finished copy its name. A test substitutes them to
/// fail one, or to act just before one runs.
#[derive(Clone, Copy)]
struct PublishOps {
    link: fn(&Path, &Path) -> std::io::Result<()>,
    rename: fn(&Path, &Path) -> std::io::Result<()>,
}

const PUBLISH: PublishOps = PublishOps {
    link: |from, to| std::fs::hard_link(from, to),
    rename: rename_no_replace,
};

/// Move `from` to `to` in one step that fails with `AlreadyExists` if `to`
/// exists: `renameat2` with `RENAME_NOREPLACE` on Linux, `renameatx_np` with
/// `RENAME_EXCL` on Apple platforms. `Unsupported` where the kernel or the
/// filesystem lacks it.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(|errno| {
        // Linux answers EINVAL where the filesystem does not implement the flag
        // and ENOSYS before 3.15; Apple answers ENOTSUP where the volume lacks it
        // and ENOSYS before 10.12.
        if [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP].contains(&errno) {
            std::io::Error::new(std::io::ErrorKind::Unsupported, errno)
        } else {
            errno.into()
        }
    })
}

/// No rename here refuses an existing name in the same step. FreeBSD's
/// `renameat2` checks `AT_RENAME_NOREPLACE` before a filesystem's own rename,
/// which may relock and reopen the window, so it is not atomic everywhere.
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn no_replacing_rename_here(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
use no_replacing_rename_here as rename_no_replace;

/// The snapshot cannot be named without risking a file someone else creates
/// under its name, since neither operation that refuses one is available.
fn no_safe_publish(link: &std::io::Error, rename: &std::io::Error) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!(
            "this filesystem refused a hard link ({link}) and has no rename that refuses \
             an existing file ({rename}), so the snapshot cannot be given its name without \
             risking replacing a file created there meanwhile; write it to a filesystem \
             that supports hard links with `musefs migrate --snapshot PATH`, or skip it \
             with `--no-snapshot`"
        ),
    )
}

/// Give the finished copy at `partial` the name `dest`, never replacing a file
/// already there, and make the name durable.
fn publish_snapshot(
    partial: &Path,
    dest: &Path,
    ops: PublishOps,
    before_publish: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // `VACUUM INTO` does not sync what it writes. Without this, a crash after
    // the rename could leave the name pointing at pages that never reached disk.
    std::fs::File::open(partial)?.sync_all()?;
    before_publish(partial)?;
    // A hard link is the portable rename that refuses to replace: it fails when
    // `dest` exists, where `rename` would silently overwrite it.
    match (ops.link)(partial, dest) {
        Ok(()) => {
            // The snapshot is in place under both names. A temporary name this
            // could not remove is only a second link to a complete copy, and the
            // next run names it.
            let _ = std::fs::remove_file(partial);
        }
        // Taken: refused there and then, with nothing else tried.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(snapshot_exists()),
        // A filesystem without hard links (FAT, exFAT, some network shares). The
        // fallback checks that `dest` is free in the same step that moves the
        // copy, so a file created there in the meantime is refused, not replaced.
        // Without such a step the snapshot is not published at all.
        Err(link) => match (ops.rename)(partial, dest) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(snapshot_exists());
            }
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                return Err(no_safe_publish(&link, &e));
            }
            Err(e) => return Err(e),
        },
    }
    sync_dir(parent_dir(dest))
}

/// Make the names in `dir` durable, so a snapshot just given its name keeps it
/// through a crash.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::File::open(dir).and_then(|d| d.sync_all()) {
        // Some filesystems cannot sync a directory and say so. The complete copy
        // is under its name either way; only the name's durability is at stake.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        synced => synced,
    }
}

impl Db {
    /// Adopt the connection a completed [`PendingMigration`] leaves behind.
    /// Private to the crate: every other route to a `Db` goes through an open
    /// that migrates and validates.
    pub(crate) fn from_migrated(conn: Connection, path: PathBuf) -> Db {
        Db {
            conn,
            path: Some(path),
            _mode: PhantomData,
        }
    }
}

#[cfg(test)]
mod snapshot_tests {
    use std::path::{Path, PathBuf};

    use super::{PARTIAL_SNAPSHOT, PendingMigration};

    fn store_at_v3(dir: &Path) -> PathBuf {
        let path = dir.join("s.db");
        crate::schema::seed_store_at_version(&path, 3).unwrap();
        path
    }

    fn user_version(path: &Path) -> i64 {
        rusqlite::Connection::open(path)
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    }

    fn partials(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(PARTIAL_SNAPSHOT))
            .collect()
    }

    /// A run cut off after the copy is written but before it is named leaves the
    /// snapshot's name free: nothing under it is ever a partial copy. The copy is
    /// cleaned up, and the rerun writes a complete snapshot.
    #[test]
    fn a_snapshot_interrupted_before_it_is_named_leaves_the_name_free() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("s.db.v3.bak");
        let pending = PendingMigration::open(&store).unwrap();

        let err = pending
            .snapshot_via(&dest, super::PUBLISH, |partial| {
                assert!(
                    !dest.exists(),
                    "the snapshot's name must stay free until the copy is complete"
                );
                assert_eq!(user_version(partial), 3, "the copy itself is complete");
                Err(std::io::Error::other("killed"))
            })
            .unwrap_err();
        assert!(matches!(err, crate::DbError::Snapshot { .. }), "{err:?}");
        assert!(!dest.exists(), "an interrupted snapshot is never named");
        assert!(partials(dir.path()).is_empty(), "nor left behind");

        pending.snapshot_to(&dest).unwrap();
        assert_eq!(user_version(&dest), 3);
        assert!(partials(dir.path()).is_empty());
    }

    /// A kill during `VACUUM INTO` itself leaves a torn file under the temporary name, and
    /// SQLite's journal of it. They are named, left where they are, and in nobody's way.
    #[test]
    fn a_torn_partial_is_listed_and_the_rerun_completes() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("s.db.v3.bak");
        let torn = dir
            .path()
            .join(format!("s.db.v3.bak{PARTIAL_SNAPSHOT}4242-0-17"));
        let journal = super::side_file(&torn, "-journal");
        for file in [&torn, &journal] {
            std::fs::write(file, b"half a database").unwrap();
        }

        let pending = PendingMigration::open(&store).unwrap();
        assert_eq!(
            pending.partial_snapshots(&dest).unwrap(),
            [torn.clone(), journal.clone()]
        );
        pending.snapshot_to(&dest).unwrap();
        assert_eq!(user_version(&dest), 3);
        for file in [&torn, &journal] {
            assert_eq!(std::fs::read(file).unwrap(), b"half a database");
        }
    }

    /// Only a name `partial_snapshot_path` could have made is listed: the destination's
    /// name, the marker, then exactly three non-empty decimal fields.
    #[test]
    fn only_a_name_the_snapshot_itself_makes_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("library.db.v2.bak");
        let generated = super::partial_snapshot_path(&dest);
        std::fs::write(&generated, b"torn").unwrap();
        for tag in [
            "partial-2026",
            "partial-1-2",
            "partial-1-2-3-4",
            "partial--1-2",
            "partial-1--2",
            "partial-1-2-",
            "partial-1-2-x",
            "partial-+1-2-3",
            "partial-1-2-3-wal",
        ] {
            let name = format!("library.db.v2.bak.{tag}");
            std::fs::write(dir.path().join(name), b"not musefs's").unwrap();
        }
        let pending = PendingMigration::open(&store).unwrap();
        assert_eq!(pending.partial_snapshots(&dest).unwrap(), [generated]);
    }

    /// The store itself can have such a name (#849).
    #[test]
    fn the_store_is_never_taken_for_a_partial_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("fail.partial-2026-12-24");
        crate::schema::seed_store_at_version(&store, 3).unwrap();
        let pending = PendingMigration::open(&store).unwrap();
        std::fs::write(super::side_file(&store, "-journal"), b"").unwrap();
        let dest = dir.path().join("fail");
        assert!(pending.partial_snapshots(&dest).unwrap().is_empty());
    }

    /// No name of the store's own is one a snapshot may have, however it is spelled, and
    /// none that would share its files with another store (#850).
    #[test]
    fn a_snapshot_does_not_get_a_name_that_is_not_safe() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let (away, link) = (dir.path().join("away"), dir.path().join("link.db"));
        std::fs::create_dir(&away).unwrap();
        std::os::unix::fs::symlink(&store, &link).unwrap();
        std::os::unix::fs::symlink(dir.path(), away.join("back")).unwrap();
        // Through a link, and so without the files that are only there while it is open.
        let pending = PendingMigration::open(&link).unwrap();
        let refused = |dest: &Path| match pending.snapshot_to(dest) {
            Err(crate::DbError::Snapshot { source, .. }) => source.kind(),
            other => panic!("{}: {other:?}", dest.display()),
        };
        use std::io::ErrorKind::{AlreadyExists, InvalidInput};
        for name in [
            "s.db-journal",
            "S.DB-Journal",
            "link.db-wal",
            "away/back/s.db-journal",
        ] {
            assert_eq!(refused(&dir.path().join(name)), InvalidInput, "{name}");
        }
        std::os::unix::fs::symlink("nowhere", dir.path().join("dangling")).unwrap();
        for name in ["s.db", "link.db", "dangling"] {
            assert_eq!(refused(&dir.path().join(name)), AlreadyExists, "{name}");
        }
        for suffix in super::SIDE_FILES {
            let dest = away.join(format!("snap{}", suffix.len()));
            let beside = super::side_file(&dest, suffix);
            std::fs::write(&beside, b"another store's").unwrap();
            assert_eq!(refused(&dest), InvalidInput, "{suffix}");
            assert_eq!(std::fs::read(&beside).unwrap(), b"another store's");
        }
        // A side file that turns up while the copy is made is seen as well.
        let dest = away.join("late");
        pending.snapshot_to(&dest).unwrap();
        assert_eq!(user_version(&dest), 3);
    }

    /// The destination is still never replaced, and refusing it leaves no copy.
    #[test]
    fn an_existing_snapshot_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("s.db.v3.bak");
        std::fs::write(&dest, b"an older snapshot").unwrap();

        let pending = PendingMigration::open(&store).unwrap();
        pending.snapshot_to(&dest).unwrap_err();
        assert_eq!(std::fs::read(&dest).unwrap(), b"an older snapshot");
        // Taken between the check and the rename, it is refused there too.
        std::fs::remove_file(&dest).unwrap();
        let err = pending
            .snapshot_via(&dest, super::PUBLISH, |_| {
                std::fs::write(&dest, b"a racing writer")
            })
            .unwrap_err();
        assert!(matches!(err, crate::DbError::Snapshot { .. }), "{err:?}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"a racing writer");
        assert!(partials(dir.path()).is_empty());
    }

    /// A hard link the filesystem refuses, as FAT does, with `EPERM`.
    fn no_hard_links(_: &Path, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "no hard links here",
        ))
    }

    /// Where the hard link is refused, a file another party creates under the
    /// name in the last moment before the fallback runs is still never replaced:
    /// the fallback refuses an existing name in the same step that moves the copy.
    #[test]
    fn a_name_taken_just_before_the_fallback_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("s.db.v3.bak");
        let racing = super::PublishOps {
            link: no_hard_links,
            rename: |from, to| {
                std::fs::write(to, b"a racing writer")?;
                (super::PUBLISH.rename)(from, to)
            },
        };

        let err = PendingMigration::open(&store)
            .unwrap()
            .snapshot_via(&dest, racing, |_| Ok(()))
            .unwrap_err();
        let crate::DbError::Snapshot { source, .. } = &err else {
            panic!("{err:?}");
        };
        // On Linux and Apple platforms the rename itself finds the name taken, and
        // the refusal says so in the same words as the hard link's.
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        assert_eq!(source.to_string(), super::snapshot_exists().to_string());
        #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
        assert_eq!(source.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(std::fs::read(&dest).unwrap(), b"a racing writer");
        assert!(partials(dir.path()).is_empty());
    }

    /// A fallback that fails for a reason of its own, here a full disk, reports
    /// that reason, not that the filesystem has no safe way to name the copy.
    #[test]
    fn a_fallback_that_fails_reports_its_own_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("s.db.v3.bak");
        let ops = super::PublishOps {
            link: no_hard_links,
            rename: |_, _| Err(std::io::ErrorKind::StorageFull.into()),
        };

        let err = PendingMigration::open(&store)
            .unwrap()
            .snapshot_via(&dest, ops, |_| Ok(()))
            .unwrap_err();
        assert!(
            matches!(&err, crate::DbError::Snapshot { source, .. }
                if source.kind() == std::io::ErrorKind::StorageFull),
            "{err:?}"
        );
        assert!(!dest.exists(), "nothing is published");
        assert!(partials(dir.path()).is_empty(), "nor left beside it");
    }

    /// A name the hard link finds taken is refused there and then. Nothing else
    /// is tried, so no fallback can reach the file that took it.
    #[test]
    fn a_name_the_hard_link_finds_taken_goes_no_further() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("s.db.v3.bak");
        let ops = super::PublishOps {
            link: super::PUBLISH.link,
            rename: |_, _| panic!("a name the hard link found taken reached the fallback"),
        };

        let err = PendingMigration::open(&store)
            .unwrap()
            .snapshot_via(&dest, ops, |_| std::fs::write(&dest, b"a racing writer"))
            .unwrap_err();
        assert!(
            matches!(&err, crate::DbError::Snapshot { source, .. }
                if source.kind() == std::io::ErrorKind::AlreadyExists),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"a racing writer");
        assert!(partials(dir.path()).is_empty());
    }

    /// Where the hard link is refused and the name is free, the fallback gives the
    /// copy its name.
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn without_hard_links_the_fallback_names_a_free_destination() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("s.db.v3.bak");
        let ops = super::PublishOps {
            link: no_hard_links,
            rename: super::PUBLISH.rename,
        };

        PendingMigration::open(&store)
            .unwrap()
            .snapshot_via(&dest, ops, |_| Ok(()))
            .unwrap();
        assert_eq!(user_version(&dest), 3);
        assert!(partials(dir.path()).is_empty());
    }

    /// With neither a hard link nor a rename that refuses an existing name, the
    /// snapshot is not published: nothing is left under its name or beside it,
    /// and the error says what to do instead.
    #[test]
    fn with_no_safe_way_to_name_it_nothing_is_published() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_at_v3(dir.path());
        let dest = dir.path().join("s.db.v3.bak");
        let ops = super::PublishOps {
            link: no_hard_links,
            rename: |_, _| Err(std::io::ErrorKind::Unsupported.into()),
        };

        let err = PendingMigration::open(&store)
            .unwrap()
            .snapshot_via(&dest, ops, |_| Ok(()))
            .unwrap_err();
        let crate::DbError::Snapshot { source, .. } = &err else {
            panic!("{err:?}");
        };
        assert_eq!(source.kind(), std::io::ErrorKind::Unsupported);
        let message = source.to_string();
        assert!(
            message.contains("--snapshot PATH") && message.contains("--no-snapshot"),
            "the refusal must name both ways forward: {message}"
        );
        assert!(!dest.exists(), "nothing is published");
        assert!(partials(dir.path()).is_empty(), "nor left beside it");
    }

    /// The fallback itself moves a file onto a free name and refuses a taken one,
    /// leaving both files as they were. Where no such rename exists it reports
    /// that, and never falls back to one that replaces.
    #[test]
    fn the_no_replace_rename_refuses_a_taken_name() {
        let supported = cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_vendor = "apple"
        ));
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::write(&from, b"copy").unwrap();
        std::fs::write(&to, b"theirs").unwrap();

        let taken = super::rename_no_replace(&from, &to).unwrap_err();
        let expected = if supported {
            std::io::ErrorKind::AlreadyExists
        } else {
            std::io::ErrorKind::Unsupported
        };
        assert_eq!(taken.kind(), expected, "{taken}");
        assert_eq!(std::fs::read(&from).unwrap(), b"copy");
        assert_eq!(std::fs::read(&to).unwrap(), b"theirs");

        std::fs::remove_file(&to).unwrap();
        if supported {
            super::rename_no_replace(&from, &to).unwrap();
            assert_eq!(std::fs::read(&to).unwrap(), b"copy");
            assert!(!from.exists());
        } else {
            super::rename_no_replace(&from, &to).unwrap_err();
            assert!(!to.exists());
        }
    }

    /// Beside a directory that is not there, there is nothing to list. One that cannot
    /// be listed is an error, not a quiet "nothing found".
    #[test]
    fn listing_partials_needs_a_directory_it_can_list() {
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingMigration::open(store_at_v3(dir.path())).unwrap();
        let missing = dir.path().join("absent").join("s.db.v3.bak");
        assert_eq!(
            pending.partial_snapshots(&missing).unwrap(),
            Vec::<PathBuf>::new()
        );
        let file = dir.path().join("not-a-directory");
        std::fs::write(&file, b"").unwrap();
        pending
            .partial_snapshots(&file.join("s.db.v3.bak"))
            .unwrap_err();
    }

    /// A filesystem that cannot sync a directory at all is tolerated: the copy is
    /// already complete under its name. Any other failure is not.
    #[test]
    fn syncing_the_directory_tolerates_only_a_filesystem_that_cannot() {
        let dir = tempfile::tempdir().unwrap();
        super::sync_dir(dir.path()).unwrap();
        super::sync_dir(&dir.path().join("absent")).unwrap_err();
        // procfs has no fsync, so syncing a directory there is EINVAL.
        #[cfg(target_os = "linux")]
        super::sync_dir(Path::new("/proc")).unwrap();
    }
}

#[cfg(test)]
mod apply_tests {
    use std::path::Path;

    use super::PendingMigration;

    fn store_at_v3_with_art(path: &Path, bytes: usize) {
        crate::schema::seed_store_at_version(path, 3).unwrap();
        rusqlite::Connection::open(path)
            .unwrap()
            .execute(
                "INSERT INTO art (sha256, mime, width, height, byte_len, data) \
                 VALUES (?1, 'image/png', 1, 1, ?2, ?3)",
                rusqlite::params!["b".repeat(64), bytes, vec![7u8; bytes]],
            )
            .unwrap();
    }

    fn journal_mode(path: &Path) -> String {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap()
    }

    /// The rebuild writes every table twice in one transaction. Logged through
    /// the WAL, every one of those pages would sit in `-wal` beside the store,
    /// on top of the file's own growth; journalled, the log stays empty (#705).
    /// The store is back in write-ahead logging afterwards.
    #[test]
    fn the_upgrade_is_journalled_rather_than_logged_through_the_wal() {
        const ART: usize = 2 * 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        store_at_v3_with_art(&path, ART);

        let db = PendingMigration::open(&path).unwrap().apply().unwrap();
        let mut wal = path.as_os_str().to_os_string();
        wal.push("-wal");
        let logged = std::fs::metadata(&wal).map_or(0, |m| m.len());
        assert!(
            logged < (ART / 4) as u64,
            "the upgrade must not stage its rewrite in the WAL: {logged} bytes"
        );
        drop(db);
        assert_eq!(journal_mode(&path), "wal");
    }

    /// The user is asked in between, for as long as they like. Here another program takes one
    /// of SQLite's names meanwhile, for a song of its own.
    #[test]
    fn what_is_put_beside_the_store_after_it_was_opened_is_seen() {
        use crate::side_files::{SIDE_FILES, side_file};
        for mode in ["wal", "delete"] {
            for suffix in SIDE_FILES {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("s.db");
                store_at_v3_with_art(&path, 16);
                rusqlite::Connection::open(&path)
                    .unwrap()
                    .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |_| Ok(()))
                    .unwrap();
                let pending = PendingMigration::open(&path).unwrap();
                pending.claim_exclusive().unwrap();
                let (song, side) = (dir.path().join("a.flac"), side_file(&path, suffix));
                std::fs::write(&song, "fLaC".repeat(1000)).unwrap();
                if std::fs::hard_link(&song, &side).is_err() {
                    continue; // SQLite has its own there.
                }
                let err = pending.apply().unwrap_err();
                assert!(
                    matches!(&err, crate::DbError::ForeignSideFile { path } if path.ends_with(side.file_name().unwrap())),
                    "{mode} {suffix}: {err:?}"
                );
                assert_eq!(
                    std::fs::read(&song).unwrap(),
                    "fLaC".repeat(1000).as_bytes()
                );
                assert_eq!(
                    std::fs::read(&side).unwrap(),
                    "fLaC".repeat(1000).as_bytes()
                );
                std::fs::remove_file(&side).unwrap();
                PendingMigration::open(&path).unwrap().apply().unwrap();
                assert_eq!(journal_mode(&path), "wal", "{mode} {suffix}");
            }
        }
    }

    /// Of the names it takes itself, none is left.
    #[test]
    fn an_upgrade_leaves_nothing_of_its_own_beside_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        store_at_v3_with_art(&path, 16);
        for claimed in [false, true] {
            let pending = PendingMigration::open(&path).unwrap();
            if claimed {
                pending.claim_exclusive().unwrap();
            }
            drop(pending.apply().unwrap());
            let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
            assert_eq!(left.len(), 1, "{left:?}");
        }
    }

    /// An upgrade that fails part-way leaves the store in the journal mode it was found in.
    #[test]
    fn a_failed_upgrade_leaves_the_store_in_its_journal_mode() {
        for mode in ["wal", "delete"] {
            a_failed_upgrade_keeps(mode);
        }
    }

    fn a_failed_upgrade_keeps(mode: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        store_at_v3_with_art(&path, 16);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        // Filed under a digest that is not lowercase hex, which V4 refuses.
        conn.execute(
            "INSERT INTO art (sha256, mime, width, height, byte_len, data) \
             VALUES (?1, 'image/png', 1, 1, 1, X'00')",
            [&"B".repeat(64)],
        )
        .unwrap();
        conn.query_row(&format!("PRAGMA journal_mode = {mode}"), [], |_| Ok(()))
            .unwrap();
        drop(conn);

        PendingMigration::open(&path).unwrap().apply().unwrap_err();
        assert_eq!(journal_mode(&path), mode);
    }
}

#[cfg(test)]
mod rejection_tests {
    use super::PendingMigration;
    use rusqlite::Connection;

    /// A V3 store with one clean track, one tag, one art row and one link.
    fn store_at_v3(path: &std::path::Path) -> Connection {
        crate::schema::seed_store_at_version(path, 3).unwrap();
        let conn = Connection::open(path).unwrap();
        conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
             VALUES ('/lib/a.flac', 'flac', 0, 0, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO art (sha256, mime, width, height, byte_len, data) \
             VALUES (?1, 'image/png', 1, 1, 1, X'00')",
            [crate::art::sha256_hex(&[0])],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (1, 'artist', 'A', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO track_art (track_id, art_id, picture_type, description, ordinal) \
             VALUES (1, 1, 3, 'cover', 0)",
            [],
        )
        .unwrap();
        conn
    }

    /// Write a row the pre-V4 schema accepts and V4 does not.
    fn plant_hostile(conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) {
        conn.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        conn.execute(sql, params).unwrap();
        conn.pragma_update(None, "ignore_check_constraints", false)
            .unwrap();
    }

    #[test]
    fn a_clean_store_has_nothing_to_report() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        drop(store_at_v3(&path));
        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(found.total(), 0);
        // And it still migrates, which is the claim the report is making.
        pending.apply().unwrap();
    }

    #[test]
    fn a_nul_bearing_tag_key_is_reported_then_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        plant_hostile(
            &conn,
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (1, ?1, 'v', 1)",
            &[&format!("k{}junk", '\0')],
        );
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        assert!(!found.is_empty(), "a store with a refused row is not empty");
        assert_eq!(found.total(), 1);
        assert_eq!(found.tables()[0].table, "tags");

        // Without repair the migration is exactly as bad as the report says.
        let err = pending.apply().unwrap_err().to_string();
        assert!(err.contains("CHECK constraint failed"), "{err}");

        // With it, the row goes and the upgrade runs. The repair is held for the
        // upgrade to carry out, so until then the row is still there.
        let pending = PendingMigration::open(&path).unwrap();
        let removed = pending.repair().unwrap();
        assert_eq!(removed.total(), 1);
        assert_eq!(pending.inspect_rejections().unwrap().total(), 1);
        let db = pending.apply().unwrap();
        assert_eq!(db.get_tags(1).unwrap().len(), 1, "the clean tag survived");
    }

    /// A child whose parent will not survive is reported too.
    ///
    /// The first cut of this counted only the parent, on the grounds that a tag
    /// under a refused track has nothing wrong with it of its own. That is true
    /// and beside the point: the number exists to tell the user how many rows
    /// they are about to lose, and the cascade loses that one. Counting only
    /// the parent under-reported, and left the same query unable to see a
    /// genuine orphan -- a child pointing at a track that is not there at all,
    /// which fails the refill for the same reason and is invisible to a probe
    /// that runs with foreign keys off.
    #[test]
    fn a_child_of_a_refused_track_is_reported_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        plant_hostile(
            &conn,
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
             VALUES ('', 'flac', 0, 0, 0, 0, 0, 0)",
            &[],
        );
        let bad = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?1, 'artist', 'B', 0)",
            [bad],
        )
        .unwrap();
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        let named: Vec<(&str, u64)> = found
            .tables()
            .iter()
            .map(|t| (t.table, t.rejected))
            .collect();
        assert_eq!(
            named,
            vec![("tracks", 1), ("tags", 1)],
            "the track and the tag that goes with it: {found:?}"
        );

        let removed = pending.repair().unwrap();
        assert_eq!(removed.total(), 2);
        let db = pending.apply().unwrap();
        assert_eq!(db.list_tracks().unwrap().len(), 1);
        assert_eq!(db.get_tags(1).unwrap().len(), 1);
    }

    /// A genuine orphan: a child pointing at a parent that is not there at all.
    ///
    /// It satisfies every `CHECK` in its own table, and the probe runs with
    /// foreign keys off, so nothing about the row itself gives it away —
    /// `INSERT OR IGNORE` cannot help either, since conflict resolution does
    /// not apply to foreign keys and a violation aborts the statement rather
    /// than skipping the row. Without the second pass this reached `apply()`
    /// and failed the refill *after* the snapshot had been written.
    #[test]
    fn an_orphan_left_by_a_foreign_keys_off_writer_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        conn.execute(
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (99, 'artist', 'ghost', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO structural_blocks (track_id, kind, ordinal, body) \
             VALUES (99, 'STREAMINFO', 0, X'00')",
            [],
        )
        .unwrap();
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        let named: Vec<(&str, u64)> = found
            .tables()
            .iter()
            .map(|t| (t.table, t.rejected))
            .collect();
        assert_eq!(
            named,
            vec![("tags", 1), ("structural_blocks", 1)],
            "{found:?}"
        );

        pending.repair().unwrap();
        let db = pending.apply().unwrap();
        assert_eq!(db.get_tags(1).unwrap().len(), 1, "the real tag survived");
    }

    /// `structural_blocks` keeps its shape across V4, but the migration still
    /// copies it out and back — so a row smuggled past its own constraints
    /// fails the refill like any other, and has to be in the report.
    #[test]
    fn a_structural_block_the_refill_would_refuse_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        plant_hostile(
            &conn,
            "INSERT INTO structural_blocks (track_id, kind, ordinal, body) \
             VALUES (1, 'NOT_A_KIND', 0, X'00')",
            &[],
        );
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        assert_eq!(found.total(), 1, "{found:?}");
        assert_eq!(found.tables()[0].table, "structural_blocks");
        pending.repair().unwrap();
        pending.apply().unwrap();
    }

    /// Two tables refusing the same planted row, and the order the report and
    /// the repair have to use.
    ///
    /// The geometry half is #718's bound reached through the link's backfill:
    /// the value still lives on `art` in the store being probed but the
    /// constraint that refuses it is on `track_art`, so the probe has to run the
    /// refill's own join to see it at all. The blob half is a storage class
    /// `art` keeps for itself. Together they pin the delete order, which the
    /// foreign key makes load-bearing rather than cosmetic.
    #[test]
    fn a_refused_blob_and_its_link_are_reported_link_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        // One planted row, refused twice over and in two different tables. Its
        // `data` is text, which is V4's storage-class check on `art` itself;
        // its width is past `u32::MAX`, which V4 checks on `track_art` now that
        // the geometry lives there (#716) and the probe reads it across the
        // join. That is what makes the delete order observable at all.
        //
        // Inserted rather than updated: `art_reject_content_update` is a
        // trigger, and `ignore_check_constraints` does not bypass triggers --
        // which is the immutability guard doing its job.
        plant_hostile(
            &conn,
            "INSERT INTO art (sha256, mime, width, height, byte_len, data) \
             VALUES (?1, 'image/png', 1099511627776, 1, 1, 'x')",
            &[&"b".repeat(64)],
        );
        conn.execute(
            "INSERT INTO track_art (track_id, art_id, picture_type, description, ordinal) \
             VALUES (1, 2, 3, 'back', 1)",
            [],
        )
        .unwrap();
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        let named: Vec<&str> = found.tables().iter().map(|t| t.table).collect();
        assert_eq!(
            named,
            vec!["track_art", "art"],
            "reported -- and deleted -- link before blob: `track_art.art_id` \
             references `art(id)` with no ON DELETE clause, so the other order \
             fails on the foreign key: {found:?}"
        );
        // Which is the half that was never exercised before: repair it.
        let removed = pending.repair().unwrap();
        assert_eq!(removed.total(), 2);
        pending.apply().unwrap();
    }

    fn add_picture(conn: &Connection, art: (&str, &str, Option<i64>), data: &[u8]) -> i64 {
        let (sha, mime, width) = art;
        conn.execute(
            "INSERT INTO art (sha256, mime, width, byte_len, data) \
             VALUES (?1, ?2, ?3, length(?4), ?4)",
            rusqlite::params![sha, mime, width, data],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn link_picture(conn: &Connection, art: i64, description: &str) {
        conn.execute(
            "INSERT INTO track_art (track_id, art_id, description, ordinal) \
             SELECT 1, ?1, ?2, 1 + max(ordinal) FROM track_art",
            rusqlite::params![art, description],
        )
        .unwrap();
    }

    /// Description, digest, bytes, type and width.
    type Picture = (String, String, Vec<u8>, String, Option<i64>);

    /// Every picture of track 1 but its first.
    fn pictures(db: &crate::Db) -> Vec<Picture> {
        let sql = "SELECT description, sha256, data, mime, width \
                   FROM track_art JOIN art ON art.id = art_id \
                   WHERE track_id = 1 AND ordinal > 0 ORDER BY ordinal";
        let mut stmt = db.conn.prepare(sql).unwrap();
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    /// An art digest that is not lowercase hex (#761). 1.3.0 accepted any 64 characters,
    /// so this takes no hostile writer, only one that uppercased. The right digest follows
    /// from the bytes, so nothing is deleted for it (#852).
    #[test]
    fn a_picture_filed_under_a_wrong_digest_gets_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        let art = add_picture(&conn, (&"A".repeat(64), "image/png", Some(9)), b"picture");
        link_picture(&conn, art, "back");
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        let named: Vec<_> = (found.tables().iter())
            .map(|t| (t.table, t.rejected))
            .collect();
        assert_eq!(named, [("art", 1)], "the link is not lost: {found:?}");
        let counts = |r: &super::Rejections| (r.refiled(), r.relinked(), r.deleted());
        assert_eq!(counts(&found), (1, 0, 0));
        assert!(found.needs_repair());
        assert_eq!(counts(&pending.repair().unwrap()), (1, 0, 0));
        let db = pending.apply().unwrap();
        let own = crate::art::sha256_hex(b"picture");
        let kept = (
            "back".into(),
            own,
            b"picture".into(),
            "image/png".into(),
            Some(9),
        );
        assert_eq!(pictures(&db), [kept]);
    }

    /// A `backing_path` past the 64 KiB ceiling (#758). 1.3.0 set none, so a
    /// store can hold one, and the pre-flight sees it only because its reference
    /// tables come from the migration itself. One exactly at the ceiling is not
    /// refused.
    #[test]
    fn a_backing_path_over_the_ceiling_is_reported_and_one_at_it_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        let cap = usize::try_from(crate::limits::MAX_BACKING_PATH_BYTES).unwrap();
        for (dir_name, len) in [("at", cap), ("over", cap + 1)] {
            let stored = format!("/{dir_name}/{}", "a".repeat(len - dir_name.len() - 2));
            assert_eq!(stored.len(), len);
            plant_hostile(
                &conn,
                "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
                 backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
                 VALUES (?1, 'flac', 0, 0, 0, 0, 0, 0)",
                &[&stored],
            );
        }
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        let named: Vec<(&str, u64)> = found
            .tables()
            .iter()
            .map(|t| (t.table, t.rejected))
            .collect();
        assert_eq!(named, vec![("tracks", 1)], "only the one over: {found:?}");

        let removed = pending.repair().unwrap();
        assert_eq!(removed.total(), 1);
        let db = pending.apply().unwrap();
        let mut lens: Vec<usize> = db
            .list_backing_paths()
            .unwrap()
            .iter()
            .map(|(p, _)| p.as_os_str().len())
            .collect();
        lens.sort_unstable();
        assert_eq!(
            lens,
            vec!["/lib/a.flac".len(), cap],
            "the clean row and the one at the cap"
        );
    }

    /// A row refused on its own and orphaned by a refused parent as well is one
    /// row the user loses, so it is counted once.
    #[test]
    fn a_row_refused_twice_over_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        plant_hostile(
            &conn,
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
             VALUES ('', 'flac', 0, 0, 0, 0, 0, 0)",
            &[],
        );
        let bad = conn.last_insert_rowid();
        plant_hostile(
            &conn,
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?1, ?2, 'v', 0)",
            &[&bad, &format!("k{}junk", '\0')],
        );
        drop(conn);

        let found = PendingMigration::open(&path)
            .unwrap()
            .inspect_rejections()
            .unwrap();
        let named: Vec<(&str, u64)> = found
            .tables()
            .iter()
            .map(|t| (t.table, t.rejected))
            .collect();
        assert_eq!(named, vec![("tracks", 1), ("tags", 1)], "{found:?}");
    }

    /// Where a correctly filed row already holds the same bytes, the link moves onto that,
    /// and still says of its picture what it said before (#852).
    #[test]
    fn a_picture_filed_twice_is_relinked_with_its_own_type_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        let own = crate::art::sha256_hex(b"picture");
        // Too wide for V4, which concerns only what links to it by itself.
        add_picture(&conn, (&own, "image/jpeg", Some(5_000_000_000)), b"picture");
        for (sha, description) in [("A", "back"), ("B", "leaflet")] {
            let art = add_picture(&conn, (&sha.repeat(64), "image/png", Some(9)), b"picture");
            link_picture(&conn, art, description);
        }
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        let named: Vec<_> = (found.tables().iter())
            .map(|t| (t.table, t.rejected))
            .collect();
        assert_eq!(
            named,
            [("art", 2)],
            "the rows go, their links stay: {found:?}"
        );
        assert_eq!((found.refiled(), found.relinked()), (0, 2));
        assert_eq!(pending.repair().unwrap().relinked(), 2);
        pending.rehearse().unwrap();
        let db = pending.apply().unwrap();
        let kept = |description: &str| {
            let (mime, data) = ("image/png".to_owned(), b"picture".to_vec());
            (description.to_owned(), own.clone(), data, mime, Some(9))
        };
        assert_eq!(pictures(&db), [kept("back"), kept("leaflet")]);
        let rows = "SELECT count(*) FROM art WHERE data = CAST('picture' AS BLOB)";
        let rows: i64 = db.conn.query_row(rows, [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1);
    }

    /// The digest a picture should have can be on a row with other bytes. That one gets its
    /// own as well, although the new schema would take it as it is, and nothing is deleted.
    #[test]
    fn a_picture_whose_digest_is_taken_gets_it_and_the_other_its_own() {
        for has_twin in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.db");
            let conn = store_at_v3(&path);
            let own = crate::art::sha256_hex(b"picture");
            let other = add_picture(&conn, (&own, "image/jpeg", None), b"another");
            link_picture(&conn, other, "another");
            if has_twin {
                add_picture(&conn, (&"c".repeat(64), "image/jpeg", None), b"picture");
            }
            for (sha, description) in [("A", "back"), ("B", "leaflet")] {
                let art = add_picture(&conn, (&sha.repeat(64), "image/png", None), b"picture");
                link_picture(&conn, art, description);
            }
            drop(conn);

            let pending = PendingMigration::open(&path).unwrap();
            // Unrepaired, these rows stop the upgrade, and so its rehearsal.
            pending.rehearse().unwrap_err();
            let plan = pending.repair().unwrap();
            // The one that comes first gets the digest, and the rest go to it.
            let more = u64::from(has_twin);
            assert_eq!(plan.mislabelled(), 1 + more);
            assert_eq!(plan.total(), 2);
            assert_eq!((plan.refiled(), plan.relinked()), (2, 1));
            assert_eq!(plan.deleted(), 1 + more);
            pending.rehearse().unwrap();
            let kept = pictures(&pending.apply().unwrap());
            let kept: Vec<_> = (kept.iter())
                .map(|p| (p.0.as_str(), p.1.clone(), &p.2[..]))
                .collect();
            let another = crate::art::sha256_hex(b"another");
            assert_eq!(
                kept,
                [
                    ("another", another, &b"another"[..]),
                    ("back", own.clone(), b"picture"),
                    ("leaflet", own, b"picture"),
                ]
            );
        }
    }

    /// A digest that looks right and is that of another picture. The new schema cannot
    /// tell, so it does not stop the upgrade, but it is said, and a repair corrects it.
    #[test]
    fn a_digest_of_other_bytes_is_told_and_repaired() {
        for repair in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.db");
            let conn = store_at_v3(&path);
            let wrong = crate::art::sha256_hex(b"before it was resized");
            let art = add_picture(&conn, (&wrong, "image/png", None), b"picture");
            link_picture(&conn, art, "back");
            drop(conn);

            let pending = PendingMigration::open(&path).unwrap();
            let found = pending.inspect_rejections().unwrap();
            assert!(found.is_empty() && found.needs_repair(), "{found:?}");
            assert_eq!((found.mislabelled(), found.refiled()), (1, 1));
            assert_eq!((found.total(), found.deleted()), (0, 0));
            if repair {
                pending.repair().unwrap();
            }
            pending.rehearse().unwrap();
            let kept = pictures(&pending.apply().unwrap());
            let own = crate::art::sha256_hex(b"picture");
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].1, if repair { own } else { wrong });
            assert_eq!(kept[0].2, b"picture");
        }
    }

    /// While the digests change places, a row has one that stands in for its own. Whatever
    /// is in the store, that is not a digest that another row has.
    #[test]
    fn a_digest_that_stands_in_is_one_that_no_row_has() {
        for has_twin in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.db");
            let conn = store_at_v3(&path);
            let own = crate::art::sha256_hex(b"picture");
            if has_twin {
                add_picture(&conn, (&own, "image/png", None), b"picture");
            }
            let art = add_picture(&conn, (&"A".repeat(64), "image/png", None), b"picture");
            link_picture(&conn, art, "back");
            for n in 0..2 {
                let digest = format!("{n:048x}{art:016x}");
                add_picture(&conn, (&digest, "image/png", None), &[n + 1]);
            }
            drop(conn);

            let pending = PendingMigration::open(&path).unwrap();
            let plan = pending.repair().unwrap();
            // The two that have those digests are given their own.
            let expected = if has_twin { (2, 1, 1) } else { (3, 0, 0) };
            assert_eq!((plan.refiled(), plan.relinked(), plan.deleted()), expected);
            pending.rehearse().unwrap();
            let kept = pictures(&pending.apply().unwrap());
            assert_eq!(kept.len(), 1);
            assert_eq!((&kept[0].1, &kept[0].2), (&own, &b"picture".to_vec()));
        }
    }

    /// Two pictures that each have the digest of the other: neither can get its own while
    /// the other has it.
    #[test]
    fn pictures_with_each_others_digests_both_get_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        // Refused for their length, so that this is about how the two are filed.
        conn.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        for (data, other) in [(b"one", b"two"), (b"two", b"one")] {
            let digest = crate::art::sha256_hex(other);
            let art = add_picture(&conn, (&digest, "image/png", None), data);
            link_picture(&conn, art, "one of two");
            conn.execute("DROP TRIGGER IF EXISTS art_reject_content_update", [])
                .unwrap();
            conn.execute("UPDATE art SET byte_len = 99 WHERE id = ?1", [art])
                .unwrap();
        }
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let plan = pending.repair().unwrap();
        assert_eq!((plan.refiled(), plan.deleted()), (2, 0));
        pending.rehearse().unwrap();
        let kept = pictures(&pending.apply().unwrap());
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|p| p.1 == crate::art::sha256_hex(&p.2)));
    }

    /// What the check of the rows does not see, the rehearsal does, and the upgrade itself
    /// takes back: here a table that is not musefs's (#851).
    #[test]
    fn an_upgrade_to_a_schema_that_is_not_ours_is_not_committed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        conn.execute_batch("CREATE TABLE extra (a)").unwrap();
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        assert!(pending.inspect_rejections().unwrap().is_empty());
        for err in [
            pending.rehearse().unwrap_err(),
            pending.apply().unwrap_err(),
        ] {
            assert!(
                matches!(&err, crate::DbError::SchemaMismatch { object } if object.contains("extra")),
                "{err:?}"
            );
        }
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 3);
    }

    /// A trigger acts on what a repair does, and would go with its table afterwards, so that
    /// nothing showed it. It is refused by the upgrade itself, whoever asked first or not.
    #[test]
    fn a_trigger_that_is_not_ours_does_not_get_to_act_on_a_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        conn.execute_batch(
            "PRAGMA ignore_check_constraints = ON;
             DELETE FROM track_art; DELETE FROM art; DELETE FROM tracks;
             INSERT INTO tracks (id, backing_path, format, audio_offset, audio_length,
                 backing_size, backing_mtime_ns, updated_at)
             VALUES (1, '/a.flac', 'flac', 0, 0, 0, 0, 0);
             INSERT INTO art (id, sha256, mime, byte_len, data)
             VALUES (1, 'short', 'image/png', 3, x'010203');
             INSERT INTO track_art (track_id, art_id, description, ordinal)
             VALUES (1, 1, '', 0);
             CREATE TRIGGER mine AFTER UPDATE OF sha256 ON art
             BEGIN DELETE FROM track_art WHERE art_id = NEW.id; END;",
        )
        .unwrap();
        drop(conn);
        let pending = PendingMigration::open(&path).unwrap();
        assert_eq!(pending.repair().unwrap().refiled(), 1);
        for err in [
            pending.check_ours().unwrap_err(),
            pending.rehearse().unwrap_err(),
            pending.apply().unwrap_err(),
        ] {
            assert!(
                matches!(&err, crate::DbError::SchemaMismatch { object } if object.contains("mine")),
                "{err:?}"
            );
        }
        let conn = Connection::open(&path).unwrap();
        let links: i64 = conn
            .query_row("SELECT count(*) FROM track_art", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 1);
    }

    /// What a repair is to do names rows by number, so nothing may write between the two
    /// (#853).
    #[test]
    fn a_repair_claims_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        drop(store_at_v3(&path));
        let pending = PendingMigration::open(&path).unwrap();
        pending.repair().unwrap();
        let other = Connection::open(&path).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        other.execute("DELETE FROM tags", []).unwrap_err();
    }

    /// The room a rehearsal needs is without the pictures, which it does not copy.
    #[test]
    fn a_rehearsal_is_sized_without_the_pictures() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        let small = PendingMigration::open(&path)
            .unwrap()
            .rehearsal_size()
            .unwrap();
        let clean = PendingMigration::open(&path).unwrap();
        assert!(!clean.inspect_rejections().unwrap().needs_repair());
        drop(clean);
        add_picture(
            &conn,
            (&"c".repeat(64), "image/jpeg", None),
            &vec![1; 4_000_000],
        );
        drop(conn);
        let size = std::fs::metadata(&path).unwrap().len();
        let large = PendingMigration::open(&path)
            .unwrap()
            .rehearsal_size()
            .unwrap();
        assert!(small > 100_000 && small <= size * 3, "{small}");
        assert!(large.abs_diff(small) < 200_000, "{small} then {large}");
    }

    /// A V3 store holding `/lib/a.flac` twice: track 1 as TEXT, the way every
    /// pre-2.0 writer bound it, and track 2 as the bytes a byte-binding tool
    /// bound. V3's UNIQUE never compared the two spellings, and V4's refill casts
    /// both to one BLOB, so only one of them can survive. `curated` says which of
    /// the two carry a tag.
    fn store_with_one_path_twice(path: &std::path::Path, curated: [bool; 2]) {
        let conn = store_at_v3(path);
        conn.execute("DELETE FROM track_art", []).unwrap();
        conn.execute("DELETE FROM tags", []).unwrap();
        conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
             VALUES (CAST('/lib/a.flac' AS BLOB), 'flac', 0, 0, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
        for (id, tagged) in [1i64, 2].into_iter().zip(curated) {
            if tagged {
                conn.execute(
                    "INSERT INTO tags (track_id, key, value, ordinal) \
                     VALUES (?1, 'title', 'curated', 0)",
                    [id],
                )
                .unwrap();
            }
        }
    }

    /// Which of the two survives is decided, not left to rowid order: the one
    /// carrying tags or art links, since the other has nothing a user wrote on
    /// it to lose. With neither carrying any, nothing is lost either way, and
    /// the older row stays.
    #[test]
    fn a_path_stored_twice_keeps_the_row_carrying_curated_data() {
        for (curated, kept) in [([false, true], 2), ([true, false], 1), ([false, false], 1)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.db");
            store_with_one_path_twice(&path, curated);

            let pending = PendingMigration::open(&path).unwrap();
            let found = pending.inspect_rejections().unwrap();
            let named: Vec<(&str, u64)> = found
                .tables()
                .iter()
                .map(|t| (t.table, t.rejected))
                .collect();
            assert_eq!(named, vec![("tracks", 1)], "{curated:?}: {found:?}");
            let refused = 3 - kept;
            assert_eq!(
                found.duplicates(),
                [super::DuplicatePath {
                    path: std::path::PathBuf::from("/lib/a.flac"),
                    kept,
                    refused,
                    ambiguous: false,
                }],
                "{curated:?}"
            );

            pending.repair().unwrap();
            let db = pending.apply().unwrap();
            let ids: Vec<i64> = db.list_tracks().unwrap().iter().map(|t| t.id).collect();
            assert_eq!(ids, vec![kept], "{curated:?}");
            let tags = db.get_tags(kept).unwrap().len();
            assert_eq!(tags, usize::from(curated.contains(&true)), "{curated:?}");
        }
    }

    /// With tags on both rows there is no telling which the user wants, so the
    /// repair refuses rather than guess, and deletes nothing.
    #[test]
    fn a_path_stored_twice_with_curated_data_on_both_is_not_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        store_with_one_path_twice(&path, [true, true]);

        let pending = PendingMigration::open(&path).unwrap();
        let found = pending.inspect_rejections().unwrap();
        assert_eq!(
            found.duplicates(),
            [super::DuplicatePath {
                path: std::path::PathBuf::from("/lib/a.flac"),
                kept: 1,
                refused: 2,
                ambiguous: true,
            }],
            "reported, the path and both ids named"
        );
        let err = pending
            .repair()
            .expect_err("two curated rows are not the repair's to choose between");
        assert!(
            matches!(
                &err,
                crate::DbError::AmbiguousDuplicatePath {
                    path,
                    first: 1,
                    second: 2
                } if path == std::path::Path::new("/lib/a.flac")
            ),
            "{err:?}"
        );
        let message = err.to_string();
        assert!(
            message.starts_with("/lib/a.flac is stored twice, as tracks 1 and 2"),
            "{message}"
        );
        drop(pending);
        let tracks: i64 = Connection::open(&path)
            .unwrap()
            .query_row("SELECT count(*) FROM tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tracks, 2, "nothing was deleted");
    }

    /// The repair belongs to the migration's transaction, so an upgrade that
    /// fails after it puts the repaired rows back along with everything else.
    /// It used to commit on its own, and a failed upgrade left the store at its
    /// old version short the rows the repair took. The failure here is a store
    /// with no room to grow, which the rebuild's holding tables need.
    #[test]
    fn a_failed_upgrade_rolls_back_the_repair_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        plant_hostile(
            &conn,
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (1, ?1, 'v', 1)",
            &[&format!("k{}junk", '\0')],
        );
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        pending.repair().unwrap();
        let pages: i64 = pending
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        let _: i64 = pending
            .conn
            .query_row(&format!("PRAGMA max_page_count = {pages}"), [], |r| {
                r.get(0)
            })
            .unwrap();
        let err = pending.apply().unwrap_err().to_string();
        assert!(err.contains("full"), "{err}");

        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 3, "the upgrade did not happen");
        let tags: i64 = conn
            .query_row("SELECT count(*) FROM tags", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tags, 2, "and neither did the repair");
    }

    /// The pre-V4 schema bounds no row: `backing_path` has no cap, and the text
    /// caps stop counting at a NUL. So the migration handle carries no length
    /// limit, and a legacy row past it is reported and repaired like any other
    /// refused row instead of failing the pre-flight. The store it hands on has
    /// been through V4's constraints, and carries the limit.
    #[test]
    fn a_legacy_row_past_the_length_limit_is_reported_not_fatal() {
        use rusqlite::limits::Limit;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = store_at_v3(&path);
        let long = crate::limits::MAX_ROW_BYTES + 1;
        conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
             VALUES ('/' || substr(replace(hex(zeroblob(?1)), '0', 'a'), 1, ?1), \
                     'flac', 0, 0, 0, 0, 0, 0)",
            [long],
        )
        .unwrap();
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        let limit = |conn: &Connection| i64::from(conn.limit(Limit::SQLITE_LIMIT_LENGTH).unwrap());
        assert!(limit(&pending.conn) > long);
        let found = pending.inspect_rejections().unwrap();
        assert_eq!(found.total(), 1, "{found:?}");
        pending.repair().unwrap();
        let db = pending.apply().unwrap();
        assert_eq!(limit(&db.conn), crate::limits::MAX_ROW_BYTES);
        assert_eq!(db.list_tracks().unwrap().len(), 1);
    }

    /// A V1 store has no checksum columns at all, so the probe's `tracks`
    /// projection cannot name them. Upgrading from the oldest released shape is
    /// the arm that catches a projection written against the newest one.
    #[test]
    fn a_v1_store_probes_without_the_checksum_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(crate::schema::migration_sql()[0])
            .unwrap();
        conn.pragma_update(None, "user_version", 1i64).unwrap();
        conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, updated_at) \
             VALUES ('/lib/a.flac', 'flac', 0, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
        drop(conn);

        let pending = PendingMigration::open(&path).unwrap();
        assert!(pending.inspect_rejections().unwrap().is_empty());
        pending.apply().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::PendingMigration;
    use crate::{Db, DbError, LATEST_VERSION};

    /// A store at the version before the gated step — the state an older musefs
    /// build leaves behind. See [`crate::schema::seed_store_at_version`] for why
    /// it is built rather than stamped.
    fn gated_store(path: &std::path::Path) {
        crate::schema::seed_store_at_version(path, LATEST_VERSION - 1).unwrap();
    }

    /// The check before a migration builds the tables and not their indexes, so a row
    /// that a unique index refuses would pass it and abort the migration. A new name
    /// here needs a reason why no stored row can fail it, or a place in `probe`.
    #[test]
    fn every_unique_index_is_one_the_check_can_leave_out() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::migrate_all(&mut conn).unwrap();
        let names: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'index' AND sql LIKE 'CREATE UNIQUE INDEX%'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(names, ["tags_ordinal_idx"]);
    }

    #[test]
    fn opening_does_not_migrate_and_applying_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        gated_store(&path);

        let pending = PendingMigration::open(&path).unwrap();
        assert_eq!(pending.current_version(), LATEST_VERSION - 1);
        assert_eq!(pending.target_version(), LATEST_VERSION);
        assert!(!pending.is_current());
        assert_eq!(pending.path(), path);

        // Still unmigrated on disk: the pre-flight has to be able to report and
        // refuse before anything is written.
        let seen: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(seen, LATEST_VERSION - 1);

        let db = pending.apply().unwrap();
        assert_eq!(db.user_version().unwrap(), LATEST_VERSION);
    }

    /// The step list is what `musefs migrate` prints before asking to proceed,
    /// so it has to name the gated step as gated.
    #[test]
    fn pending_reports_the_gated_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        gated_store(&path);

        let pending = PendingMigration::open(&path).unwrap();
        let steps = pending.pending();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].version, LATEST_VERSION);
        assert!(steps[0].gated);
        assert!(!steps[0].summary.is_empty());
    }

    #[test]
    fn a_store_already_current_has_nothing_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        Db::open(&path).unwrap();

        let pending = PendingMigration::open(&path).unwrap();
        assert!(pending.is_current());
        assert!(pending.pending().is_empty());
        // Applying anyway is a no-op, not an error: the command reports
        // "nothing to do" rather than failing a scripted upgrade twice run.
        assert_eq!(
            pending.apply().unwrap().user_version().unwrap(),
            LATEST_VERSION
        );
    }

    /// Migrating cannot fix a store written by a newer build, so this direction
    /// is refused at open rather than after the user has agreed to an upgrade.
    #[test]
    fn a_store_from_a_newer_build_is_refused_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        Db::open(&path).unwrap();
        let future = LATEST_VERSION + 1;
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", future).unwrap();
        }

        let err = PendingMigration::open(&path).unwrap_err();
        assert!(
            matches!(err, DbError::StoreTooNew { found, .. } if found == future),
            "{err:?}"
        );
    }

    /// There is nothing to migrate about a store that does not exist, and a
    /// typo'd path must not become a brand new empty library that `apply` then
    /// reports as a successful upgrade.
    #[test]
    fn a_missing_store_is_refused_and_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.db");

        PendingMigration::open(&path).expect_err("there is no store here");

        assert!(!path.exists(), "opening must not create the store");
    }

    /// A lossy conversion would hand SQLite a path the caller never named, and
    /// the caller would then report that as the snapshot it can fall back on.
    #[cfg(unix)]
    #[test]
    fn a_snapshot_destination_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        gated_store(&path);

        let dest = dir
            .path()
            .join(std::ffi::OsStr::from_bytes(b"snap\xff\xfe.bak"));
        let pending = PendingMigration::open(&path).unwrap();
        let err = pending.snapshot_to(&dest).unwrap_err();

        assert!(
            matches!(
                err,
                DbError::Sqlite(rusqlite::Error::InvalidPath(ref p)) if *p == dest
            ),
            "{err:?}"
        );
        assert!(!dest.exists(), "nothing may be written under another name");
    }

    #[test]
    fn the_snapshot_is_a_usable_store_and_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        gated_store(&path);
        let backup = dir.path().join("library.db.bak");

        let pending = PendingMigration::open(&path).unwrap();
        pending.snapshot_to(&backup).unwrap();

        // A second snapshot to the same path must not clobber the first.
        pending
            .snapshot_to(&backup)
            .expect_err("VACUUM INTO must refuse an existing destination");

        // The copy is the pre-migration store, openable at the old version.
        let copy = PendingMigration::open(&backup).unwrap();
        assert_eq!(copy.current_version(), LATEST_VERSION - 1);
    }

    /// A mount, a scan, or a second `musefs migrate` holding the store means it
    /// is not ours to rewrite, and the pre-flight has to say so before the user
    /// is asked to agree to anything. Holding no lock is not enough to pass — a
    /// mount idle between reads is still a mount.
    ///
    /// Alone among these, this one builds its pending store by rewinding a
    /// current one's stamp rather than by running the earlier migrations: it
    /// never migrates.
    #[test]
    fn a_store_another_connection_has_open_is_refused() {
        fn gated_store(path: &std::path::Path) {
            Db::open(path).unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.pragma_update(None, "user_version", LATEST_VERSION - 1)
                .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        gated_store(&path);

        let other = rusqlite::Connection::open(&path).unwrap();
        other
            .busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        // One read, then idle: no transaction and no lock held, which is what a
        // mount looks like between serving two files. Caught all the same.
        other
            .query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
            .unwrap();

        let pending = PendingMigration::open(&path).unwrap();
        pending
            .conn
            .busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        let err = pending.claim_exclusive().unwrap_err();
        assert!(
            matches!(
                err,
                DbError::StoreInUse {
                    op: "migrating",
                    ..
                }
            ),
            "{err:?}"
        );

        drop(other);

        // The connections a mount actually holds most of are read-only, and a
        // WAL reader needs the same shared-memory index, so those are caught
        // too. This is the case the whole check exists for: rewriting the
        // schema under a mount that is serving from it.
        let read_only = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
        let reader = rusqlite::Connection::open_with_flags(&path, read_only).unwrap();
        reader
            .query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
            .unwrap();
        let err = pending.claim_exclusive().unwrap_err();
        assert!(
            matches!(
                err,
                DbError::StoreInUse {
                    op: "migrating",
                    ..
                }
            ),
            "{err:?}"
        );
        drop(reader);

        pending
            .claim_exclusive()
            .expect("nobody else has the store now");

        // And the claim is held, not released: nothing may attach while the
        // migration is in flight.
        let late = rusqlite::Connection::open(&path).unwrap();
        late.busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        late.query_row("SELECT count(*) FROM tracks", [], |r| r.get::<_, i64>(0))
            .expect_err("the claim must exclude a connection made after it");
    }

    /// The claim has to survive everything the command does under it, or it
    /// would have to be released and retaken at the worst possible moment.
    #[test]
    fn the_claim_survives_the_snapshot_and_the_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        gated_store(&path);

        let pending = PendingMigration::open(&path).unwrap();
        pending.claim_exclusive().unwrap();
        pending
            .snapshot_to(&dir.path().join("library.db.bak"))
            .unwrap();
        let db = pending.apply().unwrap();
        assert_eq!(db.user_version().unwrap(), LATEST_VERSION);
    }
}
