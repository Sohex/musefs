use crate::error::check_field_bytes;
use crate::limits::MAX_BACKING_PATH_BYTES;
use crate::models::{ChecksumWrite, Format, NewTrack, Track, TrackBounds};
use crate::{Db, DbError, ReadWrite, Result};
use rusqlite::{Row, Transaction, TransactionBehavior, params};

/// The two `backing_path` columns every reader of the path projects (#758).
///
/// `sqlite3_step` materializes every column a statement selects before the row
/// reaches a guard, so the bound has to be in the SQL. The path comes back NULL,
/// which is nothing to load, unless it is a BLOB within
/// `limits::MAX_BACKING_PATH_BYTES`. Its length is taken only from a BLOB, and
/// reads -1 for anything else: `length()` on TEXT walks the value to count it,
/// and a NUL-truncated TEXT path counted 1 and passed. `check_backing_path_len`
/// then refuses the row from that length alone. The literal is pinned to the
/// constant by `the_projection_withholds_an_over_cap_or_non_blob_path`.
macro_rules! backing_path_cols {
    () => {
        "CASE WHEN typeof(backing_path) = 'blob' THEN length(backing_path) ELSE -1 END \
         AS backing_path_len, \
         CASE WHEN typeof(backing_path) = 'blob' AND length(backing_path) <= 65536 \
         THEN backing_path END AS backing_path"
    };
}

/// Build a `SELECT <track columns> FROM tracks <tail>` as a compile-time string
/// literal, so every track read shares one column list (kept in lockstep with
/// `row_to_track`) and can be served via `prepare_cached` — no per-call `format!`
/// allocation and no SQL recompilation on the `getattr`/`read` hot path.
/// The `tracks` projection every reader shares.
///
/// `backing_path` is a `BLOB` (#680) and the model is a `PathBuf`, so it is read
/// as the bytes it is — no cast either way. The cast this used to carry was
/// sound only while every stored path had come from a Rust `String`; a path is
/// an arbitrary byte string on Unix, and the whole point of the byte-typed
/// model is that such a path round-trips instead of being mangled. Its two
/// columns are `backing_path_cols!`'s.
macro_rules! track_select {
    ($tail:literal) => {
        concat!(
            "SELECT id, ",
            backing_path_cols!(),
            ", format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, backing_ctime_ns, backing_ino, \
             content_version, updated_at, \
             fingerprint, content_hash \
             FROM tracks ",
            $tail
        )
    };
}

/// What the path of a served file is made from, besides the tags: `(id, content_version,
/// extension)`.
pub type RenderKey = (i64, i64, &'static str);

/// The columns of [`row_to_render_key`]. The last is whether the original is called `.m4b`,
/// in any case. A path over the cap is not loaded to find out, as in `backing_path_cols!`.
macro_rules! render_key_cols {
    () => {
        "id, content_version, format, \
         CASE WHEN format = 'm4a' AND typeof(backing_path) = 'blob' \
         AND length(backing_path) <= 65536 \
         THEN lower(CAST(substr(backing_path, -4) AS TEXT)) = '.m4b' ELSE 0 END"
    };
}

fn row_to_render_key(r: &Row<'_>) -> rusqlite::Result<RenderKey> {
    let format = parse_format_col(&r.get::<_, String>(2)?)?;
    Ok((r.get(0)?, r.get(1)?, format.extension(r.get(3)?)))
}

/// Parse a `format` column value, mapping an unknown name to the rusqlite
/// conversion error every row-mapper needs (single source — three readers).
fn parse_format_col(fmt: &str) -> rusqlite::Result<Format> {
    fmt.parse::<Format>().ok().ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            usize::MAX,
            rusqlite::types::Type::Text,
            format!("unknown format {fmt}").into(),
        )
    })
}

/// What `backing_path_cols!` reads as the length of a value that is not a BLOB.
const NOT_A_BLOB: i64 = -1;

/// Refuse a `backing_path` from its projected length, before the value is read
/// (#758): a BLOB over the cap, or a value that is not a BLOB at all. Every
/// reader of the column materializes it — into a `PathBuf`, on `getattr` among
/// others — so without this a crafted store chose the size of that allocation;
/// the V4 `CHECK` cannot protect a store written with its constraints off.
fn check_backing_path_len(len: i64) -> Result<()> {
    if len == NOT_A_BLOB {
        return Err(DbError::WrongStorageClass {
            table: "tracks",
            field: "backing_path",
            expected: "BLOB",
        });
    }
    check_field_bytes("tracks", "backing_path", len, MAX_BACKING_PATH_BYTES)
}

/// Drain a `track_select!` result, guarding each row as `row_to_track` does.
fn collect_tracks(mut rows: rusqlite::Rows) -> Result<Vec<Track>> {
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push(row_to_track(r)?);
    }
    Ok(out)
}

fn row_to_track(r: &Row) -> Result<Track> {
    check_backing_path_len(r.get("backing_path_len")?)?;
    let fmt: String = r.get("format")?;
    let format = parse_format_col(&fmt)?;
    let audio_offset: u64 = r.get("audio_offset")?;
    let audio_length: u64 = r.get("audio_length")?;
    let backing_size: u64 = r.get("backing_size")?;
    let bounds = TrackBounds::new(audio_offset, audio_length, backing_size).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            usize::MAX,
            rusqlite::types::Type::Integer,
            e.to_string().into(),
        )
    })?;
    Ok(Track {
        id: r.get("id")?,
        backing_path: crate::models::path_from_col(r.get("backing_path")?),
        format,
        bounds,
        backing_size,
        backing_mtime_ns: r.get("backing_mtime_ns")?,
        backing_ctime_ns: r.get("backing_ctime_ns")?,
        backing_ino: crate::models::ino_from_col(r.get("backing_ino")?),
        content_version: r.get("content_version")?,
        updated_at: r.get("updated_at")?,
        fingerprint: r.get("fingerprint")?,
        content_hash: r.get("content_hash")?,
    })
}

/// Upsert a track by `backing_path`, returning its id (via `RETURNING`, so the
/// insert and id-read are one statement). Runs on `conn` so `Db<ReadWrite>` and
/// `BulkWriter` share one body.
///
/// `updated_at` is not touched on a row that exists: the triggers move it along with
/// `content_version`. A synthesized file's served second follows it, so stamping it on
/// a re-probe that found nothing new made a revalidate look like a change to every
/// size-plus-mtime consumer (#757).
///
/// The checksums are written by the same statement, under the same
/// [`ChecksumWrite`] intents as [`set_track_checksums_in`], and that is not a
/// convenience. `tracks_geometry_au` bumps `content_version` for a changed
/// `backing_ctime_ns` unless a checksum proves the bytes unchanged, and a
/// trigger sees only the statement that fired it: a stamp written by one
/// statement and its checksums by the next leave neither able to see the other.
/// `Keep`, which is what a new row takes and what [`Db::upsert_track`] passes,
/// is the claim that the recorded bytes did not change.
pub(crate) fn upsert_track_in(
    conn: &rusqlite::Connection,
    t: &NewTrack,
    fingerprint: ChecksumWrite<'_>,
    content_hash: ChecksumWrite<'_>,
) -> Result<i64> {
    let (fp_set, fp_val) = fingerprint.params();
    let (ch_set, ch_val) = content_hash.params();
    Ok(conn
        .prepare_cached(
            "INSERT INTO tracks
            (backing_path, format, audio_offset, audio_length, backing_size, backing_mtime_ns,
             backing_ctime_ns, backing_ino, updated_at, fingerprint, content_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, CAST(strftime('%s','now') AS INTEGER),
                 CASE WHEN ?9 THEN ?10 END, CASE WHEN ?11 THEN ?12 END)
         ON CONFLICT(backing_path) DO UPDATE SET
            format=excluded.format, audio_offset=excluded.audio_offset,
            audio_length=excluded.audio_length, backing_size=excluded.backing_size,
            backing_mtime_ns=excluded.backing_mtime_ns,
            backing_ctime_ns=excluded.backing_ctime_ns,
            backing_ino=excluded.backing_ino,
            fingerprint  = CASE WHEN ?9  THEN ?10 ELSE fingerprint  END,
            content_hash = CASE WHEN ?11 THEN ?12 ELSE content_hash END
         RETURNING id",
        )?
        .query_row(
            params![
                crate::models::path_to_col(&t.backing_path),
                t.format.as_str(),
                t.audio_offset,
                t.audio_length,
                t.backing_size,
                t.backing_mtime_ns,
                t.backing_ctime_ns,
                crate::models::ino_to_col(t.backing_ino),
                fp_set,
                fp_val,
                ch_set,
                ch_val,
            ],
            |r| r.get(0),
        )?)
}

pub(crate) fn get_track_by_path_in(
    conn: &rusqlite::Connection,
    path: &std::path::Path,
) -> Result<Option<Track>> {
    crate::query_optional(
        conn,
        track_select!("WHERE backing_path = ?1"),
        params![crate::models::path_to_col(path)],
        row_to_track,
    )
}

pub(crate) fn tracks_by_fingerprint_in(
    conn: &rusqlite::Connection,
    fp: &str,
) -> Result<Vec<Track>> {
    let mut stmt = conn.prepare_cached(track_select!("WHERE fingerprint = ?1 ORDER BY id"))?;
    collect_tracks(stmt.query(params![fp])?)
}

/// Both checksum writers below take each column as a `(overwrite?, value)`
/// pair, which is what makes all three [`ChecksumWrite`] intents expressible:
/// `Keep` leaves the column alone, `Set` and `Clear` write the value, and that
/// value is NULL for `Clear`. The `COALESCE(?, col)` these replaced could only
/// express two of them, and read `Clear` as `Keep` (#689).
pub(crate) fn set_track_checksums_in(
    conn: &rusqlite::Connection,
    id: i64,
    fingerprint: ChecksumWrite<'_>,
    content_hash: ChecksumWrite<'_>,
) -> Result<()> {
    let (fp_set, fp_val) = fingerprint.params();
    let (ch_set, ch_val) = content_hash.params();
    conn.prepare_cached(
        "UPDATE tracks SET
            fingerprint  = CASE WHEN ?2 THEN ?3 ELSE fingerprint  END,
            content_hash = CASE WHEN ?4 THEN ?5 ELSE content_hash END
         WHERE id = ?1",
    )?
    .execute(params![id, fp_set, fp_val, ch_set, ch_val])?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn retarget_track_in(
    conn: &rusqlite::Connection,
    id: i64,
    new_backing_path: &std::path::Path,
    backing_size: u64,
    backing_mtime_ns: i64,
    backing_ctime_ns: i64,
    backing_ino: Option<u64>,
    audio_offset: u64,
    audio_length: u64,
    fingerprint: ChecksumWrite<'_>,
    content_hash: ChecksumWrite<'_>,
) -> Result<()> {
    let (fp_set, fp_val) = fingerprint.params();
    let (ch_set, ch_val) = content_hash.params();
    conn.prepare_cached(
        "UPDATE tracks SET
            backing_path     = ?2,
            backing_size     = ?3,
            backing_mtime_ns = ?4,
            backing_ctime_ns = ?5,
            backing_ino      = ?6,
            audio_offset     = ?7,
            audio_length     = ?8,
            fingerprint      = CASE WHEN ?9  THEN ?10 ELSE fingerprint  END,
            content_hash     = CASE WHEN ?11 THEN ?12 ELSE content_hash END
         WHERE id = ?1",
    )?
    .execute(params![
        id,
        crate::models::path_to_col(new_backing_path),
        backing_size,
        backing_mtime_ns,
        backing_ctime_ns,
        crate::models::ino_to_col(backing_ino),
        audio_offset,
        audio_length,
        fp_set,
        fp_val,
        ch_set,
        ch_val,
    ])?;
    Ok(())
}

/// One read of the changelog ring past `last_seq`: the distinct changed track
/// ids (ascending) plus the table's retained seq bounds (0/0 when empty). The
/// caller derives gap detection from `min_seq` (see musefs-core's refresh).
#[derive(Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangelogRead {
    pub changed_ids: Vec<i64>,
    pub min_seq: i64,
    pub max_seq: i64,
    /// A row past `last_seq` whose `track_id` is not an integer (#760). V4's
    /// `CHECK` refuses one, so only a store written with its constraints off
    /// holds it. It names no track the caller can act on, so it is left out of
    /// `changed_ids` rather than failing the read, and the caller treats the
    /// window as a gap: an error would advance no watermark, and every later
    /// read would meet the same row.
    pub malformed: bool,
}

impl<M> Db<M> {
    pub fn get_track(&self, id: i64) -> Result<Option<Track>> {
        self.query_optional_track(track_select!("WHERE id = ?1"), params![id])
    }

    pub fn get_track_by_path(&self, path: &std::path::Path) -> Result<Option<Track>> {
        get_track_by_path_in(&self.conn, path)
    }

    pub fn list_tracks(&self) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare_cached(track_select!("ORDER BY id"))?;
        collect_tracks(stmt.query([])?)
    }

    /// Just the `backing_path` column for every track: the projection a scan's
    /// "already present" set needs, without materializing a `Track` (and its
    /// `fingerprint`/`content_hash` strings) per row — ~40 MB of transient
    /// allocation on a 200k-track store, on a path already holding a connection.
    /// Unordered by design; the caller collects into a set.
    pub fn list_backing_paths(&self) -> Result<Vec<std::path::PathBuf>> {
        let mut stmt =
            self.conn
                .prepare_cached(concat!("SELECT ", backing_path_cols!(), " FROM tracks"))?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            check_backing_path_len(r.get("backing_path_len")?)?;
            out.push(crate::models::path_from_col(r.get("backing_path")?));
        }
        Ok(out)
    }

    /// How many tracks no probe has visited since the store was upgraded: no
    /// `fingerprint` and no recorded inode. That is every row the 2.0.0
    /// migration leaves, and none a default-tier scan or revalidate writes.
    ///
    /// `musefs migrate` reports it after an upgrade, and `mount`, `scan` and
    /// `revalidate` warn while it is non-zero (#705). A
    /// `--checksum none` scan on a filesystem whose inode numbers are not
    /// recorded — FAT and exFAT, SMB shares, FUSE mounts, overlayfs, anything
    /// not known to keep them — writes neither and lands a row here too. A
    /// default-tier `revalidate` clears it the same way: it re-probes a row with
    /// no fingerprint, and the re-probe writes one.
    pub fn count_tracks_awaiting_revalidate(&self) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM tracks WHERE fingerprint IS NULL AND backing_ino = 0",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn track_content_version(&self, id: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT content_version FROM tracks WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )?)
    }

    /// The identity columns `getattr` needs to validate cached attrs — the
    /// content stamp (`content_version`) plus the backing-source identity (the
    /// path to re-stat and the stamp recorded for it) — without materializing a
    /// full `Track` on the hottest metadata op. `None` if the id is unknown.
    pub fn track_identity(&self, id: i64) -> Result<Option<crate::TrackIdentity>> {
        crate::query_optional(
            &self.conn,
            concat!(
                "SELECT ",
                backing_path_cols!(),
                ", content_version, backing_size, backing_mtime_ns, backing_ctime_ns, \
                 backing_ino FROM tracks WHERE id = ?1"
            ),
            params![id],
            |r| {
                check_backing_path_len(r.get("backing_path_len")?)?;
                Ok(crate::TrackIdentity {
                    content_version: r.get("content_version")?,
                    backing_path: crate::models::path_from_col(r.get("backing_path")?),
                    backing_size: r.get("backing_size")?,
                    backing_mtime_ns: r.get("backing_mtime_ns")?,
                    backing_ctime_ns: r.get("backing_ctime_ns")?,
                    backing_ino: crate::models::ino_from_col(r.get("backing_ino")?),
                })
            },
        )
    }

    /// The first track with the fingerprint `fp` that is `wanted`. It reads no further than
    /// that one: many tracks can have the same fingerprint, and a pass that asks this for each
    /// of them is not to read them all each time.
    pub fn track_with_fingerprint(
        &self,
        fp: &str,
        wanted: impl Fn(&Track) -> bool,
    ) -> Result<Option<Track>> {
        let mut stmt = self
            .conn
            .prepare_cached(track_select!("WHERE fingerprint = ?1 ORDER BY id"))?;
        let mut rows = stmt.query(params![fp])?;
        while let Some(r) = rows.next()? {
            let track = row_to_track(r)?;
            if wanted(&track) {
                return Ok(Some(track));
            }
        }
        Ok(None)
    }

    /// Begin a deferred (read) transaction: subsequent reads on this connection see
    /// a single consistent snapshot until `end_read`. Used to make a binary-tag
    /// read's content_version check and its blob reads mutually consistent.
    pub fn begin_read(&self) -> Result<()> {
        // Defense-in-depth: if a prior snapshot leaked — its `end_read` ROLLBACK
        // failed and the error was swallowed (the core callers do `let _ =
        // db.end_read()`), or a future caller forgot the pairing — the connection
        // is still mid-transaction and a raw BEGIN would fail with rusqlite's
        // opaque "cannot start a transaction within a transaction", pointing at
        // the symptom rather than the leak. Self-heal by rolling the stale
        // snapshot back first, with a diagnostic naming the actual cause (#549).
        if !self.conn.is_autocommit() {
            log::warn!(
                "begin_read found a leaked read transaction on this connection; \
                 rolling it back (a prior end_read likely failed to release the snapshot)"
            );
            self.conn.execute_batch("ROLLBACK")?;
        }
        self.conn.execute_batch("BEGIN DEFERRED")?;
        Ok(())
    }

    /// End the read transaction opened by `begin_read` (rollback — it is read-only).
    pub fn end_read(&self) -> Result<()> {
        self.conn.execute_batch("ROLLBACK")?;
        Ok(())
    }

    fn query_optional_track(&self, sql: &str, p: impl rusqlite::Params) -> Result<Option<Track>> {
        crate::query_optional(&self.conn, sql, p, row_to_track)
    }

    /// Cheap render-key identity scan for incremental refresh: `(id, content_version,
    /// extension)` for every track, ordered by id. No tags, no whole paths — just the
    /// two track-level inputs that determine a rendered path. See SP2 Component 1.
    pub fn list_render_keys(&self) -> Result<Vec<RenderKey>> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT ",
            render_key_cols!(),
            " FROM tracks ORDER BY id"
        ))?;
        let rows = stmt.query_map([], row_to_render_key)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// One read of the changelog ring past `last_seq`: the distinct changed track
    /// ids (ascending) plus the table's retained seq bounds (0/0 when empty). The
    /// caller derives gap detection from `min_seq` (see musefs-core's refresh).
    pub fn changelog_since(&self, last_seq: i64) -> Result<ChangelogRead> {
        // One deferred read transaction pins a single WAL snapshot for both
        // queries: under separate implicit snapshots a concurrent write burst
        // (with track_changes_prune trimming the old end) could pair fresh ids
        // with stale bounds — masking a prune gap while advancing the watermark.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let (min_seq, max_seq): (i64, i64) = tx.query_row(
            "SELECT COALESCE(MIN(seq),0), COALESCE(MAX(seq),0) FROM track_changes",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let changed_ids = {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT track_id FROM track_changes \
                 WHERE seq > ?1 AND typeof(track_id) = 'integer' ORDER BY track_id",
            )?;
            stmt.query_map([last_seq], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?
        };
        let malformed: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM track_changes \
             WHERE seq > ?1 AND typeof(track_id) <> 'integer')",
            [last_seq],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(ChangelogRead {
            changed_ids,
            min_seq,
            max_seq,
            malformed,
        })
    }

    /// Render keys for a specific id set (the changelog ids); ids no longer in
    /// `tracks` are simply absent from the result. Chunked like `tags_for_tracks`.
    pub fn render_keys_for(&self, ids: &[i64]) -> Result<Vec<RenderKey>> {
        let mut out = Vec::with_capacity(ids.len());
        crate::query_in_chunks(
            &self.conn,
            ids,
            |ph| {
                format!(
                    concat!(
                        "SELECT ",
                        render_key_cols!(),
                        " FROM tracks WHERE id IN ({ph}) ORDER BY id"
                    ),
                    ph = ph
                )
            },
            |rows| {
                while let Some(r) = rows.next()? {
                    out.push(row_to_render_key(r)?);
                }
                Ok(())
            },
        )?;
        Ok(out)
    }
}

impl Db<ReadWrite> {
    /// Upsert a track by path, leaving its checksums as they are. That is a claim
    /// that the recorded bytes did not change: a re-probe that computed checksums,
    /// or cannot vouch for the old ones, writes through
    /// [`Db::upsert_track_with_checksums`] instead.
    pub fn upsert_track(&self, t: &NewTrack) -> Result<i64> {
        upsert_track_in(&self.conn, t, ChecksumWrite::Keep, ChecksumWrite::Keep)
    }

    /// Upsert a track and write its checksums in one statement, which is what
    /// lets a restamp that changed only `backing_ctime_ns` bump `content_version`
    /// exactly when neither checksum proves the bytes unchanged. A scanner
    /// re-probing a file writes through this rather than `upsert_track` followed
    /// by [`Db::set_track_checksums`].
    pub fn upsert_track_with_checksums(
        &self,
        t: &NewTrack,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> Result<i64> {
        upsert_track_in(&self.conn, t, fingerprint, content_hash)
    }

    /// Delete a track row. Foreign keys cascade to its `tags` and `track_art`
    /// rows; the referenced `art` rows are left for `gc_orphan_art`.
    ///
    /// Test scaffolding, behind `test-support` (#710): a prune has looked at the
    /// file since it read the row, and goes through [`Self::delete_track_if`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn delete_track(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM tracks WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Delete the row `track` was read from, and what cascades from it, if `still` says
    /// so and the row is as it was read. Returns whether it went.
    ///
    /// `still` is asked with the write lock held: it is the place to look at the file
    /// again, whose absence was the reason to delete. The row must be unchanged because
    /// something else may have been at it since. A scan can have found the moved file and
    /// pointed the row at it, or a person tagged it, which moves `content_version`.
    pub fn delete_track_if(&self, track: &Track, still: impl FnOnce() -> bool) -> Result<bool> {
        let tx = self.write_tx()?;
        if !still() {
            return Ok(false);
        }
        let deleted = tx.execute(
            "DELETE FROM tracks WHERE id = ?1 AND backing_path = ?2
                AND backing_size = ?3 AND backing_mtime_ns = ?4 AND backing_ctime_ns = ?5
                AND backing_ino = ?6 AND content_version = ?7",
            params![
                track.id,
                crate::models::path_to_col(&track.backing_path),
                track.backing_size,
                track.backing_mtime_ns,
                track.backing_ctime_ns,
                crate::models::ino_to_col(track.backing_ino),
                track.content_version
            ],
        )?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    /// All tracks whose stored fingerprint equals `fp` (rows with NULL
    /// fingerprint never match). Used by the scan refind to find move candidates.
    pub fn tracks_by_fingerprint(&self, fp: &str) -> Result<Vec<Track>> {
        tracks_by_fingerprint_in(&self.conn, fp)
    }

    /// Set the scanner-owned checksums for a track. Each column is written
    /// under its own [`ChecksumWrite`] intent: `Keep` leaves the stored value
    /// intact, so a lower-tier pass never clears a higher tier's value, while
    /// `Clear` nulls a value the pass knows no longer describes the file.
    pub fn set_track_checksums(
        &self,
        id: i64,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> Result<()> {
        set_track_checksums_in(&self.conn, id, fingerprint, content_hash)
    }

    /// Point an existing track at a relocated backing file: update its path,
    /// validation stamp, and audio bounds in place, preserving its `id` (and
    /// thus its tags/art/structural blocks). Checksum args carry the same
    /// [`ChecksumWrite`] intent as `set_track_checksums`: a retarget that could
    /// not confirm the new file's full hash passes `Clear`, never `Keep`, so
    /// the row cannot keep the departed file's hash. `content_version` and
    /// `updated_at` are left to the geometry trigger, which moves them only if
    /// something the served bytes depend on changed. A rename within a
    /// filesystem preserves both mtime and inode, so it does not bump; a move
    /// that was really a copy gets a fresh inode and does, which is the case
    /// #674 added the column for.
    #[allow(clippy::too_many_arguments)]
    pub fn retarget_track(
        &self,
        id: i64,
        new_backing_path: &std::path::Path,
        backing_size: u64,
        backing_mtime_ns: i64,
        backing_ctime_ns: i64,
        backing_ino: Option<u64>,
        audio_offset: u64,
        audio_length: u64,
        fingerprint: ChecksumWrite<'_>,
        content_hash: ChecksumWrite<'_>,
    ) -> Result<()> {
        retarget_track_in(
            &self.conn,
            id,
            new_backing_path,
            backing_size,
            backing_mtime_ns,
            backing_ctime_ns,
            backing_ino,
            audio_offset,
            audio_length,
            fingerprint,
            content_hash,
        )
    }

    /// Test-only: force a track's format column directly (no rescan), bumping
    /// data_version. The only way to exercise a format-only change — production
    /// never mutates format without a rescan. As of V5 this also bumps
    /// content_version (the `tracks_geometry_au` format guard); it is no longer a
    /// content_version-neutral edit.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_format_for_test(&self, id: i64, fmt: Format) -> Result<()> {
        self.conn.execute(
            "UPDATE tracks SET format = ?1 WHERE id = ?2",
            params![fmt.as_str(), id],
        )?;
        Ok(())
    }

    /// Test-only: delete changelog rows up to and including `seq`, simulating the
    /// ring having pruned past a sleeping mount (gap-path coverage). Follows the
    /// `set_format_for_test` precedent.
    #[cfg(any(test, feature = "test-support"))]
    pub fn delete_changelog_through_for_test(&self, seq: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM track_changes WHERE seq <= ?1", [seq])?;
        Ok(())
    }
}

#[cfg(test)]
mod negative_audio_bounds_tests {
    use crate::{Db, Format, NewTrack};

    #[test]
    fn negative_audio_bounds_error_at_row_read() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 1,
                backing_size: 1,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        // Simulate a malformed external write to a contract column. The V4
        // `audio_offset >= 0` CHECK would reject this on a normal connection, so
        // bypass CHECK enforcement to plant the bad row — the row-reader defensive
        // path (not the CHECK) is what this test pins.
        db.conn
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        db.conn
            .execute("UPDATE tracks SET audio_offset = -1 WHERE id = ?1", [id])
            .unwrap();
        db.conn
            .pragma_update(None, "ignore_check_constraints", false)
            .unwrap();
        assert!(
            db.get_track(id).is_err(),
            "negative audio_offset must fail row-read, not wrap"
        );
    }

    #[test]
    fn out_of_range_bounds_error_at_row_read() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 1,
                backing_size: 1,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        // Plant offset+length > backing_size past the V4 CHECK (layer 1) so we can
        // prove TrackBounds (layer 2) rejects it at row read.
        db.conn
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        db.conn
            .execute("UPDATE tracks SET audio_length = 5 WHERE id = ?1", [id])
            .unwrap();
        db.conn
            .pragma_update(None, "ignore_check_constraints", false)
            .unwrap();
        assert!(
            db.get_track(id).is_err(),
            "audio_offset + audio_length > backing_size must fail row-read"
        );
    }
}

#[cfg(test)]
mod backing_path_projection_tests {
    use crate::Db;
    use crate::limits::MAX_BACKING_PATH_BYTES;
    use rusqlite::types::Type;

    /// #758 in the SQL itself, where the bound has to be: `sqlite3_step` loads
    /// every column it selects before the row reaches a guard. The path column
    /// comes back NULL, which is nothing to load, for a BLOB over the cap and for
    /// anything that is not a BLOB. A non-BLOB's length reads -1 rather than
    /// `length()`, because `length()` on TEXT walks the value to count it, and a
    /// NUL-truncated one would read 1 and pass the guard.
    #[test]
    fn the_projection_withholds_an_over_cap_or_non_blob_path() {
        let db = Db::open_in_memory().unwrap();
        let cap = MAX_BACKING_PATH_BYTES;
        db.conn
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        for value in [
            "zeroblob(?1)",
            "zeroblob(?1 + 1)",
            "'/' || char(0) || substr(replace(hex(zeroblob(?1)), '0', 'a'), 1, ?1)",
        ] {
            db.conn
                .execute(
                    &format!(
                        "INSERT INTO tracks (backing_path, format, audio_offset, \
                         audio_length, backing_size, backing_mtime_ns, updated_at) \
                         VALUES ({value}, 'flac', 0, 0, 0, 0, 0)"
                    ),
                    [cap],
                )
                .unwrap();
        }
        let seen: Vec<(i64, Type)> = (1..=3)
            .map(|id: i64| {
                db.conn
                    .query_row(track_select!("WHERE id = ?1"), [id], |r| {
                        Ok((
                            r.get("backing_path_len")?,
                            r.get_ref("backing_path")?.data_type(),
                        ))
                    })
                    .unwrap()
            })
            .collect();
        assert_eq!(
            seen,
            vec![(cap, Type::Blob), (cap + 1, Type::Null), (-1, Type::Null)]
        );
    }
}

#[cfg(test)]
mod render_key_tests {
    use super::*;
    use crate::{Format, NewTrack, Tag};

    fn open_mem() -> Db {
        Db::open_in_memory().unwrap()
    }

    fn new_track(path: &str, fmt: Format) -> NewTrack {
        NewTrack {
            backing_path: std::path::PathBuf::from(path),
            format: fmt,
            audio_offset: 0,
            audio_length: 1,
            backing_size: 1,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        }
    }

    #[test]
    fn list_render_keys_returns_id_version_format_sorted_by_id() {
        let db = open_mem();
        let a = db
            .upsert_track(&new_track("/a.flac", Format::Flac))
            .unwrap();
        let b = db.upsert_track(&new_track("/b.mp3", Format::Mp3)).unwrap();
        // Bump a's content_version via a tag write (trigger).
        db.replace_tags(a, &[Tag::new("TITLE", "x", 0)]).unwrap();

        let keys = db.list_render_keys().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].0, a);
        assert_eq!(keys[1].0, b);
        assert!(keys[0].1 >= 1, "a content_version should have risen");
        assert_eq!(keys[1].1, 0, "b content_version untouched");
        assert_eq!(keys[0].2, "flac");
        assert_eq!(keys[1].2, "mp3");
    }

    /// The name of the original says whether an M4A is an audiobook, and nothing else (#929).
    #[test]
    fn render_keys_tell_an_m4b_by_the_name_of_the_original() {
        let db = open_mem();
        let cases = [
            ("/a.m4b", Format::M4a, "m4b"),
            ("/B.M4B", Format::M4a, "m4b"),
            ("/c.m4a", Format::M4a, "m4a"),
            ("/d.m4b/e.m4a", Format::M4a, "m4a"),
            ("/f.m4b", Format::Flac, "flac"),
        ];
        let ids = cases.map(|(path, format, _)| db.upsert_track(&new_track(path, format)).unwrap());
        for keys in [db.list_render_keys(), db.render_keys_for(&ids)] {
            let found = keys.unwrap().into_iter().map(|(.., extension)| extension);
            assert!(found.eq(cases.map(|(.., extension)| extension)));
        }
    }

    /// A row is owed a revalidate only while it lacks both values a probe
    /// writes. Either one is proof a 2.0.0 probe has visited it.
    #[test]
    fn count_tracks_awaiting_revalidate_needs_both_values_missing() {
        use crate::models::ChecksumWrite;
        let db = open_mem();
        let a = db
            .upsert_track(&new_track("/a.flac", Format::Flac))
            .unwrap();
        db.upsert_track(&new_track("/b.mp3", Format::Mp3)).unwrap();
        assert_eq!(db.count_tracks_awaiting_revalidate().unwrap(), 2);

        db.set_track_checksums(a, ChecksumWrite::Set(&"a".repeat(64)), ChecksumWrite::Keep)
            .unwrap();
        assert_eq!(db.count_tracks_awaiting_revalidate().unwrap(), 1);

        let mut b = new_track("/b.mp3", Format::Mp3);
        b.backing_ino = Some(7);
        db.upsert_track(&b).unwrap();
        assert_eq!(db.count_tracks_awaiting_revalidate().unwrap(), 0);
    }

    #[test]
    fn list_backing_paths_returns_every_stored_path() {
        let db = open_mem();
        db.upsert_track(&new_track("/a.flac", Format::Flac))
            .unwrap();
        db.upsert_track(&new_track("/b.mp3", Format::Mp3)).unwrap();

        let mut paths = db.list_backing_paths().unwrap();
        paths.sort();
        assert_eq!(paths, vec!["/a.flac".to_string(), "/b.mp3".to_string()]);
    }

    #[test]
    fn set_format_for_test_persists_the_new_format() {
        let db = open_mem();
        let id = db
            .upsert_track(&new_track("/a.flac", Format::Flac))
            .unwrap();
        db.set_format_for_test(id, Format::Mp3).unwrap();
        let keys = db.list_render_keys().unwrap();
        assert_eq!(keys[0].0, id);
        assert_eq!(
            keys[0].2, "mp3",
            "set_format_for_test must actually UPDATE the format column"
        );
    }

    /// `begin_read`/`end_read` bracket a single WAL read snapshot on a connection,
    /// so a write by another connection that bumps `content_version` (or reuses a
    /// freed binary-tag rowid) is invisible until the snapshot ends. The
    /// `read` fast path's BinaryTag guard depends on this consistency: it pins the
    /// version + the blob reads to one snapshot so a reused rowid can't be served.
    #[test]
    fn begin_read_pins_a_single_wal_snapshot_against_external_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let writer = Db::open(&path).unwrap();
        let id = writer
            .upsert_track(&new_track("/a.mp3", Format::Mp3))
            .unwrap();
        assert_eq!(writer.track_content_version(id).unwrap(), 0);

        // The reader opens a second connection; the two share the WAL.
        let reader = Db::open(&path).unwrap();
        assert_eq!(reader.track_content_version(id).unwrap(), 0);

        reader.begin_read().unwrap();
        // Within the snapshot: the version is 0.
        assert_eq!(reader.track_content_version(id).unwrap(), 0);

        // An external write bumps the version. The reader's snapshot must NOT see it.
        writer
            .replace_tags(id, &[Tag::new("artist", "Alice", 0)])
            .unwrap();
        assert_eq!(
            reader.track_content_version(id).unwrap(),
            0,
            "snapshot must pin to the pre-write content_version"
        );
        // Latest version (visible without the snapshot) is bumped.
        assert_eq!(writer.track_content_version(id).unwrap(), 1);

        reader.end_read().unwrap();
        // After the snapshot ends, the reader sees the new version.
        assert_eq!(reader.track_content_version(id).unwrap(), 1);
    }

    /// A leaked read snapshot — a `begin_read` whose `end_read` ROLLBACK never
    /// ran (the core callers swallow `end_read`'s error) — leaves the connection
    /// mid-transaction. The next `begin_read` must self-heal rather than fail
    /// with rusqlite's opaque "cannot start a transaction within a transaction"
    /// (#549).
    #[test]
    fn begin_read_self_heals_a_leaked_prior_snapshot() {
        let db = open_mem();
        db.begin_read().unwrap();
        // Leak it: no end_read.
        assert!(
            db.begin_read().is_ok(),
            "a leaked read snapshot must self-heal, not surface an opaque error"
        );
        db.end_read().unwrap();
    }
}

#[cfg(test)]
mod checksum_tests {
    use crate::{ChecksumWrite, Db, NewTrack, models::Format};
    use std::path::Path;

    fn new_track(path: &str) -> NewTrack {
        NewTrack {
            backing_path: std::path::PathBuf::from(path),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 10,
            backing_size: 10,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        }
    }

    #[test]
    fn set_and_read_back_checksums() {
        let db = Db::open_in_memory().unwrap();
        let id = db.upsert_track(&new_track("/a.flac")).unwrap();
        db.set_track_checksums(
            id,
            ChecksumWrite::Set(&"a".repeat(64)),
            ChecksumWrite::Set(&"d".repeat(64)),
        )
        .unwrap();
        let t = db.get_track(id).unwrap().unwrap();
        assert_eq!(t.fingerprint.as_deref(), Some(&"a".repeat(64)[..]));
        assert_eq!(t.content_hash.as_deref(), Some(&"d".repeat(64)[..]));
    }

    #[test]
    fn set_checksums_keep_does_not_clobber_existing() {
        let db = Db::open_in_memory().unwrap();
        let id = db.upsert_track(&new_track("/a.flac")).unwrap();
        db.set_track_checksums(
            id,
            ChecksumWrite::Set(&"a".repeat(64)),
            ChecksumWrite::Set(&"d".repeat(64)),
        )
        .unwrap();
        // A later pass with nothing new to say must preserve both.
        db.set_track_checksums(id, ChecksumWrite::Keep, ChecksumWrite::Keep)
            .unwrap();
        let t = db.get_track(id).unwrap().unwrap();
        assert_eq!(t.fingerprint.as_deref(), Some(&"a".repeat(64)[..]));
        assert_eq!(t.content_hash.as_deref(), Some(&"d".repeat(64)[..]));
    }

    /// The #689 distinction: `Clear` nulls a column `Keep` would have left
    /// standing, and does so per column.
    #[test]
    fn set_checksums_clear_nulls_only_the_cleared_column() {
        let db = Db::open_in_memory().unwrap();
        let id = db.upsert_track(&new_track("/a.flac")).unwrap();
        db.set_track_checksums(
            id,
            ChecksumWrite::Set(&"a".repeat(64)),
            ChecksumWrite::Set(&"d".repeat(64)),
        )
        .unwrap();
        db.set_track_checksums(id, ChecksumWrite::Keep, ChecksumWrite::Clear)
            .unwrap();
        let t = db.get_track(id).unwrap().unwrap();
        assert_eq!(t.fingerprint.as_deref(), Some(&"a".repeat(64)[..]));
        assert_eq!(t.content_hash, None, "Clear must null, not preserve");

        db.set_track_checksums(id, ChecksumWrite::Clear, ChecksumWrite::Keep)
            .unwrap();
        assert_eq!(db.get_track(id).unwrap().unwrap().fingerprint, None);
    }

    #[test]
    fn track_with_fingerprint_is_the_first_that_is_wanted() {
        let db = Db::open_in_memory().unwrap();
        let [fp, other] = ["b".repeat(64), "c".repeat(64)];
        let ids = ["/a.flac", "/b.flac", "/c.flac"].map(|path| {
            let id = db.upsert_track(&new_track(path)).unwrap();
            db.set_track_checksums(id, ChecksumWrite::Set(&fp), ChecksumWrite::Keep)
                .unwrap();
            id
        });
        let find = |fp: &str, wanted: &dyn Fn(&crate::Track) -> bool| {
            let found = db.track_with_fingerprint(fp, wanted).unwrap();
            found.map(|track| track.id)
        };
        assert_eq!(find(&fp, &|_| true), Some(ids[0]));
        assert_eq!(find(&fp, &|t| t.id != ids[0]), Some(ids[1]));
        assert_eq!(find(&fp, &|t| t.id == ids[2]), Some(ids[2]));
        assert_eq!(find(&fp, &|_| false), None);
        assert_eq!(find(&other, &|_| true), None);
    }

    #[test]
    fn tracks_by_fingerprint_returns_matches() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_track(&new_track("/a.flac")).unwrap();
        let b = db.upsert_track(&new_track("/b.flac")).unwrap();
        db.set_track_checksums(a, ChecksumWrite::Set(&"b".repeat(64)), ChecksumWrite::Keep)
            .unwrap();
        db.set_track_checksums(b, ChecksumWrite::Set(&"b".repeat(64)), ChecksumWrite::Keep)
            .unwrap();
        db.upsert_track(&new_track("/c.flac")).unwrap(); // fingerprint NULL
        let mut ids: Vec<i64> = db
            .tracks_by_fingerprint(&"b".repeat(64))
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![a, b]);
        assert!(
            db.tracks_by_fingerprint(&"c".repeat(64))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn retarget_updates_path_stamp_and_bounds_keeping_id() {
        let db = Db::open_in_memory().unwrap();
        let id = db.upsert_track(&new_track("/old.flac")).unwrap();
        db.set_track_checksums(id, ChecksumWrite::Set(&"a".repeat(64)), ChecksumWrite::Keep)
            .unwrap();
        db.retarget_track(
            id,
            Path::new("/new.flac"),
            99,
            1234,
            5678,
            Some(7),
            42,
            50,
            ChecksumWrite::Keep,
            ChecksumWrite::Set(&"e".repeat(64)),
        )
        .unwrap();
        let t = db.get_track(id).unwrap().unwrap();
        assert_eq!(t.id, id);
        assert_eq!(t.backing_path, Path::new("/new.flac"));
        assert_eq!(t.backing_size, 99);
        assert_eq!(t.backing_mtime_ns, 1234);
        assert_eq!(t.backing_ctime_ns, 5678);
        assert_eq!(t.backing_ino, Some(7));
        assert_eq!(t.bounds.audio_offset(), 42);
        assert_eq!(t.bounds.audio_length(), 50);
        assert_eq!(t.fingerprint.as_deref(), Some(&"a".repeat(64)[..])); // Keep preserves
        assert_eq!(t.content_hash.as_deref(), Some(&"e".repeat(64)[..]));
        assert!(
            db.get_track_by_path(Path::new("/old.flac"))
                .unwrap()
                .is_none()
        );
    }

    /// `tracks.backing_ino` is NOT NULL with a 0 sentinel and the model is
    /// `Option<u64>` (#674), so the translation has to survive a round trip in
    /// both directions — and the sentinel has to read back as "not recorded"
    /// rather than as inode zero.
    #[test]
    fn backing_ino_round_trips_through_the_sentinel() {
        let db = Db::open_in_memory().unwrap();

        let known = db
            .upsert_track(&NewTrack {
                backing_ino: Some(4242),
                ..new_track("/known.flac")
            })
            .unwrap();
        assert_eq!(
            db.get_track(known).unwrap().unwrap().backing_ino,
            Some(4242)
        );
        assert_eq!(
            db.track_identity(known).unwrap().unwrap().backing_ino,
            Some(4242),
            "the identity read `getattr` uses must carry it too"
        );

        let unknown = db.upsert_track(&new_track("/unknown.flac")).unwrap();
        assert_eq!(db.get_track(unknown).unwrap().unwrap().backing_ino, None);
        // Stored as the sentinel, not as NULL: the column is NOT NULL and the
        // invalidation trigger compares it with `<>`.
        let raw: i64 = db
            .conn
            .query_row(
                "SELECT backing_ino FROM tracks WHERE id = ?1",
                [unknown],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw, 0);
    }

    /// An inode above `i64::MAX` must reach the store. `st_ino` is a full
    /// `u64` and FUSE and network filesystems synthesize inode numbers freely,
    /// so this is a range real backing filesystems reach — and rusqlite's `u64`
    /// binding refuses it outright (`ToSqlConversionFailure(PosOverflow)`).
    /// Worse than losing the guard: a bind failure is not a constraint
    /// violation, so the scanner treats it as fatal and the whole run aborts.
    #[test]
    fn an_inode_past_i64_max_is_stored_and_read_back() {
        let db = Db::open_in_memory().unwrap();
        let huge = u64::try_from(i64::MAX).unwrap() + 1;
        let id = db
            .upsert_track(&NewTrack {
                backing_ino: Some(huge),
                ..new_track("/huge.flac")
            })
            .expect("an inode past i64::MAX must not fail the write");
        assert_eq!(db.get_track(id).unwrap().unwrap().backing_ino, Some(huge));
        assert_eq!(
            db.track_identity(id).unwrap().unwrap().backing_ino,
            Some(huge)
        );
        // Stored negative, which is what the dropped `>= 0` CHECK was in the
        // way of: the column holds the bit pattern, not the magnitude.
        let raw: i64 = db
            .conn
            .query_row("SELECT backing_ino FROM tracks WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(raw < 0, "expected a negative bit pattern, got {raw}");

        // And `u64::MAX` — the value whose bit pattern is -1 — is still not the
        // sentinel, so the busiest edge case does not read back as unrecorded.
        let max = db
            .upsert_track(&NewTrack {
                backing_ino: Some(u64::MAX),
                ..new_track("/max.flac")
            })
            .unwrap();
        assert_eq!(
            db.get_track(max).unwrap().unwrap().backing_ino,
            Some(u64::MAX)
        );
    }

    /// The upsert half of the same round trip: a re-scan that now knows the
    /// inode must overwrite the sentinel rather than leave the row unrecorded.
    #[test]
    fn upsert_fills_in_an_inode_the_row_did_not_have() {
        let db = Db::open_in_memory().unwrap();
        let id = db.upsert_track(&new_track("/a.flac")).unwrap();
        assert_eq!(db.get_track(id).unwrap().unwrap().backing_ino, None);

        let again = db
            .upsert_track(&NewTrack {
                backing_ino: Some(77),
                ..new_track("/a.flac")
            })
            .unwrap();
        assert_eq!(again, id, "same path, same row");
        assert_eq!(db.get_track(id).unwrap().unwrap().backing_ino, Some(77));
    }

    /// A retarget that could not confirm the new file must not carry the
    /// departed file's `content_hash` forward (#689).
    #[test]
    fn retarget_clear_drops_the_previous_content_hash() {
        let db = Db::open_in_memory().unwrap();
        let id = db.upsert_track(&new_track("/old.flac")).unwrap();
        db.set_track_checksums(
            id,
            ChecksumWrite::Set(&"a".repeat(64)),
            ChecksumWrite::Set(&"d".repeat(64)),
        )
        .unwrap();
        db.retarget_track(
            id,
            Path::new("/new.flac"),
            10,
            1,
            2,
            None,
            0,
            10,
            ChecksumWrite::Set(&"b".repeat(64)),
            ChecksumWrite::Clear,
        )
        .unwrap();
        let t = db.get_track(id).unwrap().unwrap();
        assert_eq!(t.fingerprint.as_deref(), Some(&"b".repeat(64)[..]));
        assert_eq!(t.content_hash, None);
    }

    // Direct coverage of the BulkWriter read accessors used by ingest_unit's
    // retarget path: a mutated empty/None return makes these asserts fail. Kills
    // bulk.rs `tracks_by_fingerprint -> Ok(vec![])` and `get_track_by_path -> Ok(None)`.
    #[test]
    fn bulk_writer_reads_back_fingerprint_and_path() {
        let db = Db::open_in_memory().unwrap();
        let fp = "f".repeat(64);
        let mut bw = db.bulk_writer().unwrap();
        let id = bw.upsert_track(&new_track("/x.flac")).unwrap();
        bw.set_track_checksums(id, ChecksumWrite::Set(&fp), ChecksumWrite::Keep)
            .unwrap();

        let by_fp = bw.tracks_by_fingerprint(&fp).unwrap();
        assert_eq!(by_fp.len(), 1, "fingerprint match must be returned");
        assert_eq!(by_fp[0].id, id);

        let by_path = bw.get_track_by_path(Path::new("/x.flac")).unwrap();
        assert_eq!(by_path.map(|t| t.id), Some(id), "path lookup must hit");

        bw.commit().unwrap();
    }

    #[test]
    fn bulk_writer_retarget_and_checksums_match_db() {
        let db = Db::open_in_memory().unwrap();
        let id = {
            let mut bw = db.bulk_writer().unwrap();
            let id = bw.upsert_track(&new_track("/old.flac")).unwrap();
            bw.set_track_checksums(id, ChecksumWrite::Set(&"a".repeat(64)), ChecksumWrite::Keep)
                .unwrap();
            bw.retarget_track(
                id,
                Path::new("/new.flac"),
                10,
                1,
                2,
                Some(9),
                0,
                10,
                ChecksumWrite::Keep,
                ChecksumWrite::Keep,
            )
            .unwrap();
            bw.commit().unwrap();
            id
        };
        let t = db.get_track(id).unwrap().unwrap();
        assert_eq!(t.backing_path, Path::new("/new.flac"));
        assert_eq!(t.fingerprint.as_deref(), Some(&"a".repeat(64)[..]));
    }
}
