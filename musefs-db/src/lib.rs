//! The SQLite store behind musefs: the schema and its migrations, and checked
//! reads and writes of tracks, tags, content-addressed art and structural blocks.
//!
//! The store is the source of truth for a mount's tags and art, and the contract
//! external tools write to: <https://sohex.github.io/musefs/architecture/store.html>.

mod art;
mod bulk;
pub mod convert;
mod error;
pub mod limits;
mod maintenance;
mod migrate;
mod models;
mod schema;
pub use migrate::{DuplicatePath, PendingMigration, Rejections, TableRejections};
#[cfg(any(test, feature = "test-support"))]
pub use schema::seed_store_at_version;
pub use schema::{LATEST_VERSION, PendingStep};
mod side_files;
mod structural;
mod tags;
mod tracks;

pub use bulk::BulkWriter;
pub use error::{DbError, Result};
#[cfg(any(test, feature = "test-support"))]
pub use models::Art;
pub use models::{
    ArtMeta, BinaryTag, BinaryTagRow, ChecksumWrite, EmbeddedArt, Format, NewArt, NewTrack,
    StructuralBlock, Tag, Track, TrackArt, TrackBounds, TrackIdentity,
};
pub use tracks::{ChangelogRead, RenderKey};

use rusqlite::Connection;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Run a single-row query, mapping the row with `map` if present. The shared
/// shape behind every `Result<Option<T>>` point read (`get_art`,
/// `track_identity`, the `Track` readers, …): prepare-cached, step once,
/// map-or-`None`.
pub(crate) fn query_optional<T>(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl FnOnce(&rusqlite::Row) -> Result<T>,
) -> Result<Option<T>> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params)?;
    match rows.next()? {
        Some(r) => Ok(Some(map(r)?)),
        None => Ok(None),
    }
}

/// Run an `IN (?,?,…)` query over `items` split into chunks within SQLite's bound
/// variable limit. `make_sql` receives the comma-joined placeholder list for the
/// chunk; `consume` drains the resulting rows (a chunk's items bind positionally
/// in order).
pub(crate) fn query_in_chunks<T: rusqlite::ToSql>(
    conn: &Connection,
    items: &[T],
    make_sql: impl Fn(&str) -> String,
    mut consume: impl FnMut(&mut rusqlite::Rows) -> Result<()>,
) -> Result<()> {
    const CHUNK: usize = 900;
    // Full chunks share one placeholder list (and thus one cached statement);
    // only the trailing partial chunk allocates its own.
    let mut full_placeholders: Option<String> = None;
    for chunk in items.chunks(CHUNK) {
        let sql = if chunk.len() == CHUNK {
            let ph = full_placeholders.get_or_insert_with(|| vec!["?"; CHUNK].join(","));
            make_sql(ph)
        } else {
            make_sql(&vec!["?"; chunk.len()].join(","))
        };
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        consume(&mut rows)?;
    }
    Ok(())
}

/// Install [`limits::MAX_ROW_BYTES`] as `conn`'s `SQLITE_LIMIT_LENGTH`, the most
/// SQLite will build or load as one string, blob or row. A hostile value past it
/// is refused with `SQLITE_TOOBIG` as its row is stepped, rather than loaded;
/// the constant says why the reader guards alone cannot bound that.
///
/// Every connection that serves reads carries it. The one that does not is a
/// [`PendingMigration`]'s until the upgrade has run: the pre-V4 schema bounds no
/// row — `backing_path` has no cap, and its text caps stop counting at a NUL —
/// so a legacy row can be wider than any conforming one, and the pre-flight has
/// to report such a row rather than fail on it.
pub(crate) fn bound_lengths(conn: &Connection) -> Result<()> {
    let max = i32::try_from(limits::MAX_ROW_BYTES).expect("the row cap fits SQLite's limit");
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, max)?;
    Ok(())
}

/// How many compiled statements a writing connection keeps. A scan runs more
/// different ones for each file than rusqlite's default of 16, and as they come in
/// the same order every time, one too many would have each push out the next (#957).
const WRITE_CONN_STATEMENTS: usize = 64;

/// Page-cache cap for [`Db::open_readonly`] connections, in KiB (negative
/// `PRAGMA cache_size` form). See the comment at the pragma site.
const READ_CONN_CACHE_KIB: i64 = 512;

/// Bytes SQLite currently holds through its C allocator, summed across every
/// connection in the process (`sqlite3_memory_used`).
///
/// This memory is invisible to the Rust global allocator: on a jemalloc build
/// the `musefs_alloc_*` gauges exclude it entirely, which made the metrics
/// surface under-report a metadata-walk's growth by hundreds of MB (#631).
/// Exposed so the telemetry layer can report it as its own gauge.
pub fn sqlite_memory_used() -> u64 {
    #[expect(
        unsafe_code,
        reason = "sqlite3_memory_used FFI; rusqlite has no safe wrapper"
    )]
    let used = unsafe { rusqlite::ffi::sqlite3_memory_used() };
    // Never negative in practice; clamp rather than wrap if SQLite misbehaves.
    u64::try_from(used.max(0)).expect("non-negative i64 fits u64")
}

/// TEST ONLY (`test-support`). The most SQLite has held through its C allocator
/// at once (`sqlite3_memory_highwater`), after resetting the mark to current
/// usage when `reset` is set. Process-wide like [`sqlite_memory_used`], so only
/// a test binary that runs nothing beside it can read it meaningfully.
#[cfg(any(test, feature = "test-support"))]
pub fn sqlite_memory_highwater_for_test(reset: bool) -> u64 {
    #[expect(
        unsafe_code,
        reason = "sqlite3_memory_highwater FFI; rusqlite has no safe wrapper"
    )]
    let high = unsafe { rusqlite::ffi::sqlite3_memory_highwater(i32::from(reset)) };
    u64::try_from(high.max(0)).expect("non-negative i64 fits u64")
}

/// Type-state markers for [`Db`]: the connection's write capability, at the
/// type level. Write APIs exist only on `Db<ReadWrite>`.
#[derive(Debug)]
pub struct ReadOnly;
#[derive(Debug)]
pub struct ReadWrite;

/// A SQLite connection whose mode parameter says whether write APIs resolve.
///
/// Read methods are available in both modes; write methods only on
/// `Db<ReadWrite>` (the default, so `Db` spelled bare means writable):
///
/// ```
/// let db = musefs_db::Db::open_in_memory().unwrap().into_read_only();
/// db.data_version().unwrap();
/// ```
///
/// ```compile_fail
/// let db = musefs_db::Db::open_in_memory().unwrap().into_read_only();
/// db.upsert_track(unimplemented!());
/// ```
#[derive(Debug)]
pub struct Db<M = ReadWrite> {
    conn: Connection,
    path: Option<PathBuf>,
    _mode: PhantomData<M>,
}

/// `path` as SQLite takes for a path, whatever it is: `:memory:` or `file:x.db` would be
/// something else to it.
pub(crate) fn literal(path: &Path) -> PathBuf {
    Path::new(".").join(path)
}

impl Db<ReadWrite> {
    /// Open the store at `path`, and make one there if there is none.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Db> {
        Self::open_with(path.as_ref(), rusqlite::OpenFlags::default())
    }

    /// Open the store at `path`, for what has no use for a new one. A database without
    /// anything in it is refused with [`DbError::EmptyStore`], and left as it is.
    pub fn open_existing<P: AsRef<Path>>(path: P) -> Result<Db> {
        let create = rusqlite::OpenFlags::SQLITE_OPEN_CREATE;
        Self::open_with(
            path.as_ref(),
            rusqlite::OpenFlags::default().difference(create),
        )
    }

    fn open_with(path: &Path, flags: rusqlite::OpenFlags) -> Result<Db> {
        let p = path.to_path_buf();
        let mut conn = Connection::open_with_flags(side_files::check(&p)?, flags)?;
        if !flags.contains(rusqlite::OpenFlags::SQLITE_OPEN_CREATE) {
            conn.busy_timeout(Duration::from_secs(5))?;
            schema::check_not_empty(&conn)?;
        }
        Self::configure(&mut conn, true)?;
        Ok(Db {
            conn,
            path: Some(p),
            _mode: PhantomData,
        })
    }

    pub fn open_in_memory() -> Result<Db> {
        let mut conn = Connection::open_in_memory()?;
        Self::configure(&mut conn, false)?;
        Ok(Db {
            conn,
            path: None,
            _mode: PhantomData,
        })
    }

    /// Apply shared connection pragmas, then migrate. `wal` enables write-ahead
    /// logging (file-backed DBs only) so a reader (the FUSE mount) and a writer
    /// (e.g. a beets-plugin sync) don't block each other; the busy timeout lets
    /// brief lock contention retry instead of failing immediately with
    /// SQLITE_BUSY. A gated migration is refused rather than applied here; the
    /// only door that applies one is [`crate::PendingMigration`]. The length limit
    /// ([`bound_lengths`]) comes first, so no statement runs without it: the only
    /// migrations an open applies run on a store being created, or on one
    /// already past the gate, whose rows V4's constraints bound.
    fn configure(conn: &mut Connection, wal: bool) -> Result<()> {
        conn.busy_timeout(Duration::from_secs(5))?;
        bound_lengths(conn)?;
        conn.set_prepared_statement_cache_capacity(WRITE_CONN_STATEMENTS);
        conn.pragma_update(None, "foreign_keys", true)?;
        let mut unchecked = true;
        if wal {
            // The journal mode stays with the file, so not in one that is refused.
            unchecked = schema::check_before_open(conn)?;
            // journal_mode returns the resulting mode; query_row consumes it
            // (pragma_update would error on a result-returning pragma).
            let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        }
        schema::migrate(conn)?;
        // Once is enough: it reads the whole store.
        if unchecked {
            schema::validate_identity(conn)?;
        }
        Ok(())
    }

    /// Degrade to the read-only surface, keeping the same connection. The
    /// change is type-level only — runtime behavior is unchanged. The only
    /// intended caller is `musefs_core`'s `DbPool::new`, which strips write
    /// access from the mount connection before the serve path can see it.
    pub fn into_read_only(self) -> Db<ReadOnly> {
        Db {
            conn: self.conn,
            path: self.path,
            _mode: PhantomData,
        }
    }
}

impl Db<ReadOnly> {
    /// Open an additional read-only connection to an existing file-backed DB.
    /// WAL (set by the writer) lets these run concurrently without blocking.
    /// No migration is run — the schema already exists and the connection is RO.
    /// Note: even with `SQLITE_OPEN_READ_ONLY`, SQLite needs write access to the
    /// directory (to create/use the `-shm` wal-index) when the DB is in WAL mode;
    /// a strictly read-only DB directory will make this fail.
    pub fn open_readonly<P: AsRef<Path>>(path: P) -> Result<Db<ReadOnly>> {
        let p = path.as_ref().to_path_buf();
        let conn = Connection::open_with_flags(
            side_files::check(&p)?,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        // No configure()/migrate and no foreign_keys pragma: the schema already
        // exists and no writes are possible on a read-only connection.
        conn.busy_timeout(Duration::from_secs(5))?;
        bound_lengths(&conn)?;
        // Cap this connection's page cache well below SQLite's ~2 MiB default.
        // The serve path opens one of these per worker thread (up to 2×CPUs),
        // so the default multiplies into hundreds of MB of process RSS on a
        // full-library walk, while the queries are point lookups over indexes
        // that stay hot in the OS page cache anyway — a 200k-track enumeration
        // measured ~110 MB smaller with no walk-latency change (#631).
        conn.pragma_update(None, "cache_size", -READ_CONN_CACHE_KIB)?;
        schema::check_version(&conn)?;
        schema::validate_identity(&conn)?;
        Ok(Db {
            conn,
            path: Some(p),
            _mode: PhantomData,
        })
    }
}

impl<M> Db<M> {
    /// The store's `user_version`. Test scaffolding (#710): every production
    /// reader of the version goes through the migration code.
    #[cfg(any(test, feature = "test-support"))]
    pub fn user_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "data_version", |r| r.get(0))?)
    }

    /// The backing file path, or `None` for an in-memory database.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// TEST/FUZZ ONLY (the `fuzzing` feature). Hands the raw rusqlite connection
    /// to `f` so fuzz harnesses can plant rows the validating public API cannot
    /// produce — e.g. negative geometry under `PRAGMA ignore_check_constraints`,
    /// or orphaned `track_art` under `PRAGMA foreign_keys = OFF`. Never compiled
    /// in production: the `fuzzing` feature is enabled only by the out-of-workspace
    /// fuzz crate.
    #[cfg(feature = "fuzzing")]
    pub fn with_raw_conn<R>(&self, f: impl FnOnce(&rusqlite::Connection) -> R) -> R {
        f(&self.conn)
    }
}

#[cfg(feature = "mutants")]
impl Default for Db {
    /// Test-only (the `mutants` feature). An in-memory, **unmigrated** connection
    /// (so `user_version == 0`, distinct from the always-migrated `1`). Sets the
    /// FK/busy-timeout pragmas like a real connection, but runs no migration, so it
    /// has **no schema**. Use only for the version-0 kill and to let
    /// `Ok(Default::default())` mutants compile; behavioral tests use
    /// `open_in_memory()`.
    fn default() -> Self {
        let conn = Connection::open_in_memory().expect("in-memory sqlite open");
        conn.busy_timeout(Duration::from_secs(5))
            .expect("set busy_timeout");
        conn.pragma_update(None, "foreign_keys", true)
            .expect("enable foreign_keys");
        Db {
            conn,
            path: None,
            _mode: PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Db, DbError, READ_CONN_CACHE_KIB, schema, sqlite_memory_used};

    #[test]
    fn open_uses_wal_and_busy_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("t.db")).unwrap();
        let mode: String = db
            .conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        let timeout: i64 = db
            .conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
    }

    #[test]
    fn in_memory_sets_busy_timeout_without_wal() {
        let db = Db::open_in_memory().unwrap();
        let timeout: i64 = db
            .conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
        let mode: String = db
            .conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_ne!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn open_readonly_can_read_a_file_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let w = Db::open(&path).unwrap();
            assert!(w.path().is_some());
        }
        let r = Db::open_readonly(&path).unwrap();
        // A read-only connection can run a read pragma without error.
        assert!(r.data_version().is_ok());
        assert_eq!(r.path().unwrap(), path.as_path());
    }

    /// What is no store of musefs's, or none that this build can use, is refused before
    /// anything about it changes, the journal mode included.
    #[test]
    fn open_leaves_a_database_it_refuses_as_it_was() {
        let ours = |version| {
            move |path: &std::path::Path| {
                schema::seed_store_at_version(path, version).unwrap();
                let conn = rusqlite::Connection::open(path).unwrap();
                let mode = conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0));
                assert_eq!(mode, Ok("delete".to_owned()));
            }
        };
        let other = |version: i64| {
            move |path: &std::path::Path| {
                let conn = rusqlite::Connection::open(path).unwrap();
                conn.execute_batch("CREATE TABLE sqliteThings (a)").unwrap();
                conn.pragma_update(None, "user_version", version).unwrap();
            }
        };
        type Make = Box<dyn Fn(&std::path::Path)>;
        let latest = schema::LATEST_VERSION;
        let mut cases: Vec<(String, Make)> = Vec::new();
        for version in 0..=latest + 1 {
            cases.push((format!("other at {version}"), Box::new(other(version))));
        }
        for version in 1..latest {
            cases.push((format!("ours at {version}"), Box::new(ours(version))));
        }
        // Whole by its tables, and with a row that belongs to nothing.
        let orphaned = move |path: &std::path::Path| {
            ours(latest)(path);
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.pragma_update(None, "foreign_keys", false).unwrap();
            conn.execute(
                "INSERT INTO tags (track_id, key, value) VALUES (999, 'a', 'b')",
                [],
            )
            .unwrap();
        };
        cases.push(("an orphan".to_owned(), Box::new(orphaned)));
        for (what, make) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.db");
            make(&path);
            let before = std::fs::read(&path).unwrap();
            let err = Db::open(&path).expect_err(&what);
            let named = matches!(
                err,
                DbError::SchemaMismatch { .. }
                    | DbError::StoreNeedsMigration { .. }
                    | DbError::StoreTooNew { .. }
            );
            assert!(named, "{what}: {err:?}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{what}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "{what}");
        }
    }

    /// An open for a store that is to be there makes none, not even out of an empty file.
    #[test]
    fn open_existing_makes_no_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        Db::open_existing(&path).unwrap_err();
        assert!(!path.exists());
        std::fs::write(&path, "").unwrap();
        for err in [
            Db::open_existing(&path).err(),
            Db::open_readonly(&path).err(),
        ] {
            assert!(matches!(err, Some(DbError::EmptyStore)), "{err:?}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        // Something else's is still said to be that.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE theirs (a)").unwrap();
        drop(conn);
        let err = Db::open_existing(&path).err();
        assert!(
            matches!(err, Some(DbError::SchemaMismatch { .. })),
            "{err:?}"
        );
        std::fs::remove_file(&path).unwrap();
        drop(Db::open(&path).unwrap());
        Db::open_existing(&path).unwrap();
    }

    /// By name, as an open that could migrate it does.
    #[test]
    fn open_readonly_refuses_a_store_of_another_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.db");
        Db::open(&path).unwrap();
        let open_at = |version: i64| {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            drop(conn);
            Db::open_readonly(&path).err()
        };
        let latest = schema::LATEST_VERSION;
        assert!(open_at(latest).is_none());
        for old in [1, latest - 1] {
            assert!(matches!(
                open_at(old),
                Some(DbError::StoreNeedsMigration { found, target }) if (found, target) == (old, latest)
            ));
        }
        assert!(matches!(
            open_at(latest + 1),
            Some(DbError::StoreTooNew { found, .. }) if found == latest + 1
        ));

        // An empty file is no store, and is left as it was.
        let empty = dir.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert!(matches!(
            Db::open_readonly(&empty),
            Err(DbError::EmptyStore)
        ));
        assert_eq!(std::fs::read(&empty).unwrap(), b"");
    }

    #[test]
    fn open_readonly_caps_page_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.db");
        Db::open(&path).unwrap();
        let r = Db::open_readonly(&path).unwrap();
        let cache: i64 = r
            .conn
            .pragma_query_value(None, "cache_size", |row| row.get(0))
            .unwrap();
        assert_eq!(
            cache, -READ_CONN_CACHE_KIB,
            "worker read connections must carry the reduced page cache (#631)"
        );
    }

    #[test]
    fn sqlite_memory_used_sees_live_connections() {
        // Any open connection holds at least the parsed schema plus page-cache
        // pages — tens of KB, never a token constant. The floor keeps the
        // counter honest without assuming a particular SQLite build's exact
        // footprint.
        let db = Db::open_in_memory().unwrap();
        db.data_version().unwrap();
        let used = sqlite_memory_used();
        assert!(
            used > 4096,
            "a live migrated connection must hold more than a page, got {used}"
        );
    }

    /// Every connection the crate opens carries the length limit, which is what
    /// bounds what `sqlite3_step` materializes from a hostile row.
    #[test]
    fn every_open_carries_the_length_limit() {
        fn limit<M>(db: &Db<M>) -> i64 {
            i64::from(
                db.conn
                    .limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH)
                    .unwrap(),
            )
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l.db");
        let want = crate::limits::MAX_ROW_BYTES;
        assert_eq!(limit(&Db::open(&path).unwrap()), want, "open");
        assert_eq!(
            limit(&Db::open_in_memory().unwrap()),
            want,
            "open_in_memory"
        );
        assert_eq!(
            limit(&Db::open_readonly(&path).unwrap()),
            want,
            "open_readonly"
        );
    }

    /// The backstop itself. A value one byte past the limit is refused by SQLite
    /// as the row is stepped, before any guard of ours runs and before the value
    /// is loaded; without it the tag reader loaded all of it to find it too big.
    #[test]
    fn a_value_past_the_length_limit_is_refused_as_too_big() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.db");
        let db = Db::open(&path).unwrap();
        let track = db
            .upsert_track(&crate::NewTrack {
                backing_path: std::path::PathBuf::from("/a.flac"),
                format: crate::Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        let over = crate::limits::MAX_ROW_BYTES + 1;
        {
            // A connection of its own, which carries no limit and ignores the
            // constraints: how a hostile writer leaves such a row.
            let raw = rusqlite::Connection::open(&path).unwrap();
            raw.pragma_update(None, "ignore_check_constraints", true)
                .unwrap();
            raw.execute(
                "INSERT INTO tags (track_id, key, value, ordinal) \
                 VALUES (?1, 'k', CAST(zeroblob(?2) AS TEXT), 0)",
                rusqlite::params![track, over],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO art (sha256, byte_len, data) VALUES (?1, 1, zeroblob(?2))",
                rusqlite::params!["d".repeat(64), over],
            )
            .unwrap();
        }
        let too_big = |what: &str, err: crate::DbError| {
            assert!(
                matches!(
                    &err,
                    crate::DbError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                        if e.code == rusqlite::ErrorCode::TooBig
                ),
                "{what}: {err:?}"
            );
        };
        too_big("get_tags", db.get_tags(track).unwrap_err());
        too_big("get_art", db.get_art(1).unwrap_err());
    }

    #[test]
    fn in_memory_has_no_path() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.path().is_none());
    }

    #[test]
    fn open_readonly_rejects_tampered_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        {
            let db = Db::open(&path).unwrap();
            db.conn.execute_batch("DROP TRIGGER tags_ai").unwrap();
        }
        let err = Db::open_readonly(&path).unwrap_err();
        assert!(
            matches!(err, crate::DbError::SchemaMismatch { .. }),
            "tampered RO open must be rejected, got {err:?}"
        );
    }

    #[test]
    fn open_readonly_accepts_honest_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Db::open(&path).unwrap();
        Db::open_readonly(&path).unwrap();
    }

    #[test]
    fn open_readonly_rejects_foreign_key_violation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        {
            let db = Db::open(&path).unwrap();
            db.conn
                .execute_batch(
                    "PRAGMA foreign_keys=OFF; \
                     INSERT INTO art (sha256, byte_len, data) \
                     VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 1, X'00'); \
                     INSERT INTO track_art (track_id, art_id, picture_type, ordinal) \
                     VALUES (999, 1, 3, 0);",
                )
                .unwrap();
        }
        let err = Db::open_readonly(&path).unwrap_err();
        match err {
            crate::DbError::SchemaMismatch { object } => assert!(object.contains("foreign key")),
            other => panic!("expected SchemaMismatch (fk) on RO open, got {other:?}"),
        }
    }
}

#[cfg(all(test, feature = "fuzzing"))]
mod fuzzing_accessor_tests {
    use super::*;
    use crate::models::NewTrack;

    #[test]
    fn with_raw_conn_plants_a_constraint_violating_row() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();

        db.with_raw_conn(|conn| {
            conn.execute_batch("PRAGMA ignore_check_constraints = ON")
                .unwrap();
            conn.execute(
                "UPDATE tracks SET audio_offset = -1 WHERE id = ?1",
                rusqlite::params![id],
            )
            .unwrap();
            conn.execute_batch("PRAGMA ignore_check_constraints = OFF")
                .unwrap();
        });

        let off: i64 = db.with_raw_conn(|conn| {
            conn.query_row(
                "SELECT audio_offset FROM tracks WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(
            off, -1,
            "ignore_check_constraints let the negative offset land"
        );
    }
}
