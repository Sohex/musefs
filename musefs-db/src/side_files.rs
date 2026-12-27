//! The files SQLite keeps beside a database. It goes by their names alone: it writes over
//! whatever is called `library.db-shm`, and deletes it on the last close. If that is a hard
//! link to a song, the song is gone. So the store is not opened beside a file with such a
//! name that is not SQLite's.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::{DbError, Result};

/// What SQLite adds to a database's name for the files it keeps beside it.
pub(crate) const SIDE_FILES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// How a write-ahead log begins, in either byte order of its checksums.
const WAL_MAGIC: [[u8; 4]; 2] = [[0x37, 0x7f, 0x06, 0x82], [0x37, 0x7f, 0x06, 0x83]];
/// How a rollback journal begins.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// How a database begins.
const DATABASE_MAGIC: &[u8] = b"SQLite format 3\0";

pub(crate) fn side_file(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

/// Refuse to open the store at `path` beside a file that opening it would destroy. Returns
/// where it is, which is the path to open.
///
/// `path` itself is not. SQLite takes `library.db/` and `no such folder/../library.db` for
/// `library.db`, and the system takes them for nothing, so that whatever is asked of a name
/// made from one of those is asked of no file.
pub(crate) fn check(path: &Path) -> Result<PathBuf> {
    let database = resolve(path).map_err(|source| DbError::StorePath {
        path: path.to_path_buf(),
        source,
    })?;
    for suffix in SIDE_FILES {
        let path = side_file(&database, suffix);
        if !may_be_sqlites(&path, suffix) {
            return Err(DbError::ForeignSideFile { path });
        }
    }
    Ok(database)
}

/// Where the database is that `path` leads to, or would be. SQLite puts its files beside
/// that, and not beside a link to it.
fn resolve(path: &Path) -> std::io::Result<PathBuf> {
    let mut path = path.to_path_buf();
    // As many links as Linux follows.
    for _ in 0..=40 {
        let name = path.file_name().ok_or(std::io::ErrorKind::IsADirectory)?;
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder,
            _ => Path::new("."),
        };
        let found = folder.canonicalize()?.join(name);
        match std::fs::read_link(&found) {
            Ok(target) => path = found.with_file_name("").join(target),
            // There, and no link; or not there yet.
            Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::NotFound) => {
                return Ok(found);
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many links"))
}

/// Have the name of a side file taken by one of SQLite's, or by an empty one that SQLite then
/// takes for its own, so that nobody can give it to another file before SQLite writes there.
pub(crate) fn reserve(database: &Path, suffix: &str) -> Result<()> {
    let path = side_file(database, suffix);
    let made = File::options().write(true).create_new(true).open(&path);
    match made {
        Ok(file) => {
            // As SQLite makes them, for all who may open the store to be able to open it. It
            // does not mind either if it may not, or if the filesystem has no such thing.
            if let Ok(like) = std::fs::metadata(database) {
                let _ = std::os::unix::fs::fchown(&file, Some(like.uid()), Some(like.gid()));
                let _ = file.set_permissions(like.permissions());
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            if may_be_sqlites(&path, suffix) {
                Ok(())
            } else {
                Err(DbError::ForeignSideFile { path })
            }
        }
        Err(source) => Err(DbError::StorePath { path, source }),
    }
}

/// The files that are not closed again, each once, and whether it may be SQLite's. While one is
/// open, no other file gets its inode.
static LEFT_OPEN: Mutex<BTreeMap<(u64, u64), (File, bool)>> = Mutex::new(BTreeMap::new());

/// Whether the file at `path`, if there is one, is what SQLite left or keeps there.
fn may_be_sqlites(path: &Path, suffix: &str) -> bool {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        // Any other error leaves open what is there.
        Err(e) => return e.kind() == ErrorKind::NotFound,
    };
    // Under another name too it is somebody's copy, or no file of SQLite's at all. And it is
    // not opened to see which: this process may have locks on it, as it would on a store, and
    // closing it again would drop them.
    if !meta.is_file() || meta.nlink() > 1 {
        return false;
    }
    if suffix == "-shm" {
        // Not opened either, as this is where SQLite has its locks. It grows by 4096 bytes at a time, from the 3 it begins with.
        return meta.len() == 3 || meta.len().is_multiple_of(4096);
    }
    if meta.len() == 0 {
        // Not written to yet. Nor opened, as it could be a new database, with locks on it.
        return true;
    }
    let mut left_open = LEFT_OPEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let inode = (meta.dev(), meta.ino());
    if let Some((_, may_be)) = left_open.get(&inode) {
        return *may_be;
    }
    let Ok(mut file) = File::open(path) else {
        // SQLite cannot open it either, and says so.
        return true;
    };
    let mut head = Vec::new();
    let read = file.by_ref().take(32).read_to_end(&mut head);
    // A database, whatever its name, or what may be one. This process may have locks on it, as
    // above, so it stays open. Nothing else has any that closing it could drop.
    if read.is_err() || head.starts_with(DATABASE_MAGIC) {
        let may_be = read.is_err();
        left_open.insert(inode, (file, may_be));
        return may_be;
    }
    // Zeros: reset, or lost in a power cut. A journal gets its first 12 bytes last, once the
    // rest is on the disk.
    let (is_ours, blank) = if suffix == "-wal" {
        let is_ours = WAL_MAGIC.iter().any(|magic| head.starts_with(magic));
        (is_ours, 32)
    } else {
        (head.starts_with(&JOURNAL_MAGIC), 12)
    };
    is_ours || head.iter().take(blank).all(|b| *b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Db, PendingMigration};
    use rusqlite::Connection;

    /// Puts something that is the first file, or like it, where the second is.
    type Put<'a> = &'a dyn Fn(&Path, &Path);

    /// Every way to open the store at `path`, with what it says of a file that is in the way.
    fn refusals(path: &Path) -> Vec<Option<PathBuf>> {
        let refusal = |e: DbError| match e {
            DbError::ForeignSideFile { path } => Some(path),
            _ => None,
        };
        vec![
            Db::open(path).err().and_then(refusal),
            Db::open_readonly(path).err().and_then(refusal),
            PendingMigration::open(path).err().and_then(refusal),
        ]
    }

    #[test]
    fn a_store_is_found_from_the_current_folder_or_not_at_all() {
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(resolve(Path::new("s.db")).unwrap(), here.join("s.db"));
        // There is no telling what is at a name that nobody may ask about.
        let err = check(&here.join("s".repeat(5000))).unwrap_err();
        assert!(matches!(err, DbError::StorePath { .. }), "{err:?}");
    }

    /// SQLite makes `s.db` of each of these. The system does not, so that a look at what is
    /// beside them found nothing.
    #[test]
    fn however_the_path_is_written_what_is_beside_the_store_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let store = dir.join("s.db");
        let song = dir.join("a.flac");
        std::fs::write(&song, "fLaC".repeat(1000)).unwrap();
        std::fs::create_dir(dir.join("folder")).unwrap();
        std::os::unix::fs::symlink("folder/../s.db", dir.join("linked.db")).unwrap();
        std::os::unix::fs::symlink("s.db/", dir.join("slash.db")).unwrap();
        let root = dir.to_str().unwrap();
        let ways = [
            "s.db/",
            "s.db//",
            "s.db/.",
            "s.db/./",
            ".//s.db",
            "folder/../s.db",
            "folder/../s.db/",
            "gone/../s.db",
            "a.flac/../s.db",
            "s.db/../s.db",
            "linked.db",
            "linked.db/",
            "slash.db",
        ];
        for suffix in SIDE_FILES {
            drop(Db::open(&store).unwrap());
            let side = side_file(&store, suffix);
            std::fs::hard_link(&song, &side).unwrap();
            for way in ways {
                let path = PathBuf::from(format!("{root}/{way}"));
                assert!(Db::open(&path).is_err(), "{way}");
                assert!(Db::open_readonly(&path).is_err(), "{way}");
                assert!(PendingMigration::open(&path).is_err(), "{way}");
                assert_eq!(
                    std::fs::read(&song).unwrap(),
                    "fLaC".repeat(1000).as_bytes()
                );
            }
            std::fs::remove_file(side).unwrap();
        }
        // With nothing in the way, a path that leads there opens it, and one that does not is
        // named.
        drop(Db::open(dir.join("s.db/")).unwrap());
        for way in ["gone/../s.db", "s.db/../s.db", "..", "/", ""] {
            let path = dir.join("folder").join(way);
            let path = if way.is_empty() { PathBuf::new() } else { path };
            match Db::open(&path) {
                Err(DbError::StorePath { path: named, .. }) => assert_eq!(named, path),
                other => panic!("{way}: {other:?}"),
            }
        }
        std::os::unix::fs::symlink("round.db", dir.join("round.db")).unwrap();
        assert!(Db::open(dir.join("round.db")).is_err());
    }

    #[test]
    fn a_reserved_name_is_sqlites_or_nobodys() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.db");
        drop(Db::open(&store).unwrap());
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&store, PermissionsExt::from_mode(0o660)).unwrap();
        let journal = side_file(&store, "-journal");
        for _ in 0..2 {
            reserve(&store, "-journal").unwrap();
            assert_eq!(std::fs::read(&journal).unwrap(), b"");
            assert_eq!(mode(&journal), 0o660);
        }
        std::fs::write(&journal, "fLaC").unwrap();
        assert!(matches!(
            reserve(&store, "-journal"),
            Err(DbError::ForeignSideFile { path }) if path == journal
        ));
        assert_eq!(std::fs::read(&journal).unwrap(), b"fLaC");
        assert!(matches!(
            reserve(&dir.path().join("gone/s.db"), "-wal"),
            Err(DbError::StorePath { .. })
        ));
    }

    /// Whoever made the link has a copy, and SQLite would write over it. Nor can it be opened
    /// to see: it may be a file on which this process has locks, which closing it would drop.
    #[test]
    fn one_of_sqlites_that_has_another_name_is_not_opened() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path().canonicalize().unwrap();
        let [store, other] = ["s.db", "other.db"].map(|name| dir.join(name));
        drop(Db::open(&store).unwrap());
        for (suffix, magic) in [("-wal", &WAL_MAGIC[0][..]), ("-journal", &JOURNAL_MAGIC)] {
            let side = side_file(&store, suffix);
            std::fs::write(&side, [magic, &[0; 64]].concat()).unwrap();
            assert!(may_be_sqlites(&side, suffix));
            std::fs::hard_link(&side, dir.join("copy")).unwrap();
            assert_eq!(refusals(&store), vec![Some(side.clone()); 3], "{suffix}");
            std::fs::remove_file(dir.join("copy")).unwrap();
            std::fs::remove_file(side).unwrap();
        }

        let holder = Connection::open(&other).unwrap();
        holder
            .execute_batch("CREATE TABLE t (x); BEGIN IMMEDIATE; INSERT INTO t VALUES (1)")
            .unwrap();
        std::fs::hard_link(&other, side_file(&store, "-wal")).unwrap();
        assert!(refusals(&store).iter().all(Option::is_some));
        assert_locked(&other);
        drop(holder);
    }

    /// The log of a run that was cut off has its latest changes, also if a backup made a hard
    /// link to it. Moved away, as the refusal said to do with any file, they were lost. A copy
    /// in its place keeps them, and the backup as it was.
    #[test]
    fn a_store_whose_log_is_a_hard_link_opens_with_all_in_it_as_the_refusal_says() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path().canonicalize().unwrap();
        let live = dir.join("live.db");
        let writer = Db::open(&live).unwrap();
        writer
            .conn
            .execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO art (sha256, byte_len, data)
                 VALUES (printf('%064d', 1), 1, x'00')",
            )
            .unwrap();
        // As a power cut leaves it.
        let store = dir.join("s.db");
        let log = side_file(&store, "-wal");
        std::fs::copy(&live, &store).unwrap();
        std::fs::copy(side_file(&live, "-wal"), &log).unwrap();
        let backup = dir.join("backup");
        std::fs::hard_link(&log, &backup).unwrap();
        let before = std::fs::read(&backup).unwrap();

        let said = Db::open(&store).unwrap_err().to_string();
        assert!(said.contains(log.to_str().unwrap()), "{said}");
        assert!(said.contains("may hold its latest changes"), "{said}");
        assert!(said.contains("put a copy of it in its place"), "{said}");

        let copy = dir.join("copy");
        std::fs::copy(&log, &copy).unwrap();
        std::fs::rename(&copy, &log).unwrap();
        let opened = Db::open(&store).unwrap();
        let arts: i64 = (opened.conn)
            .query_row("SELECT count(*) FROM art", [], |r| r.get(0))
            .unwrap();
        assert_eq!(arts, 1);
        drop(opened);
        assert_eq!(std::fs::read(&backup).unwrap(), before);
    }

    /// Whether this process still has SQLite's locks on the file, where that can be seen.
    fn assert_locked(path: &Path) {
        if let Ok(locks) = std::fs::read_to_string("/proc/locks") {
            let held = format!(":{} ", std::fs::metadata(path).unwrap().ino());
            assert!(locks.lines().any(|line| line.contains(&held)), "{locks}");
        }
    }

    #[test]
    fn a_database_that_is_called_like_a_side_file_keeps_its_locks() {
        for suffix in SIDE_FILES {
            let folder = tempfile::tempdir().unwrap();
            let dir = folder.path().canonicalize().unwrap();
            let store = dir.join("s.db");
            let other = side_file(&store, suffix);
            let holder = Connection::open(&other).unwrap();
            holder.execute_batch("CREATE TABLE t (x)").unwrap();
            holder
                .execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (1)")
                .unwrap();
            assert_locked(&other);
            let _ = may_be_sqlites(&other, suffix);
            assert_locked(&other);
            if suffix != "-shm" {
                assert!(!may_be_sqlites(&other, suffix), "{suffix}");
                assert_eq!(refusals(&store), vec![Some(other.clone()); 3], "{suffix}");
                assert_locked(&other);
            }
        }
    }

    /// How often this process has the file open.
    fn times_open(path: &Path) -> Option<usize> {
        let open = std::fs::read_dir("/proc/self/fd").ok()?;
        let target =
            |fd: std::io::Result<std::fs::DirEntry>| std::fs::read_link(fd.ok()?.path()).ok();
        Some(open.filter_map(target).filter(|to| to == path).count())
    }

    #[test]
    fn a_database_is_left_open_once_however_often_it_is_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        for name in ["a.db-wal", "b.db-wal"] {
            let other = dir.join(name);
            Connection::open(&other)
                .unwrap()
                .execute_batch("CREATE TABLE t (x)")
                .unwrap();
            for _ in 0..5 {
                assert!(!may_be_sqlites(&other, "-wal"), "{name}");
            }
            assert!(times_open(&other).is_none_or(|times| times == 1), "{name}");
        }
        // Another file in its place is looked at anew.
        let other = dir.join("a.db-wal");
        std::fs::remove_file(&other).unwrap();
        std::fs::write(&other, [0; 64]).unwrap();
        assert!(may_be_sqlites(&other, "-wal"));
    }

    /// Before its first commit there is nothing in it, and so nothing to tell it by.
    #[test]
    fn a_new_database_that_is_called_like_a_side_file_keeps_its_locks() {
        for suffix in ["-wal", "-journal"] {
            let dir = tempfile::tempdir().unwrap();
            let other = side_file(&dir.path().join("s.db"), suffix);
            let holder = Connection::open(&other).unwrap();
            holder.execute_batch("BEGIN IMMEDIATE").unwrap();
            assert_eq!(std::fs::metadata(&other).unwrap().len(), 0);
            assert_locked(&other);
            assert!(may_be_sqlites(&other, suffix));
            assert_locked(&other);
        }
    }

    #[test]
    fn a_store_beside_a_file_that_is_not_sqlites_is_not_opened() {
        let song = [b"fLaC\0\0\0\x22".to_vec(), vec![7; 20_000]].concat();
        // Of a size that the file could have, and beginning like one that was not written to.
        let zeros = vec![0; 8192];
        let link = |from: &Path, to: &Path| std::fs::hard_link(from, to).unwrap();
        let symlink = |from: &Path, to: &Path| std::os::unix::fs::symlink(from, to).unwrap();
        let copy = |from: &Path, to: &Path| assert!(std::fs::copy(from, to).is_ok());
        let ways: [(&str, &[u8], Put); 5] = [
            ("link", &song, &link),
            ("link to zeros", &zeros, &link),
            ("link to nothing", &[], &link),
            ("symlink", &song, &symlink),
            ("copy", &song, &copy),
        ];
        for suffix in SIDE_FILES {
            for (way, content, put) in ways {
                let folder = tempfile::tempdir().unwrap();
                let dir = folder.path().canonicalize().unwrap();
                let (store, original) = (dir.join("s.db"), dir.join("a.flac"));
                drop(Db::open(&store).unwrap());
                std::fs::write(&original, content).unwrap();
                let side = side_file(&store, suffix);
                put(&original, &side);
                let linked = dir.join("linked.db");
                std::os::unix::fs::symlink("s.db", &linked).unwrap();
                for path in [&store, &linked] {
                    let wanted = vec![Some(side.clone()); 3];
                    assert_eq!(refusals(path), wanted, "{suffix} {way}");
                }
                assert_eq!(std::fs::read(&original).unwrap(), content, "{suffix} {way}");
                assert_eq!(std::fs::read(&side).unwrap(), content, "{suffix} {way}");
                std::fs::remove_file(&side).unwrap();
                drop(Db::open(&linked).unwrap());
            }
        }
    }

    #[test]
    fn what_sqlite_leaves_beside_a_store_does_not_keep_it_shut() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.db");
        let _db = Db::open(&store).unwrap();
        for suffix in ["-wal", "-shm"] {
            assert!(std::fs::metadata(side_file(&store, suffix)).unwrap().len() > 0);
        }
        // Beside connections that are open, and after a crash.
        drop(Db::open(&store).unwrap());
        drop(Db::open_readonly(&store).unwrap());
        let crashed = dir.path().join("crashed.db");
        let ways: [&dyn Fn() -> Result<()>; 3] = [
            &|| Db::open(&crashed).map(drop),
            &|| Db::open_readonly(&crashed).map(drop),
            &|| PendingMigration::open(&crashed).map(drop),
        ];
        for open in ways {
            // The one before has put it in order.
            for suffix in ["", "-wal", "-shm"] {
                std::fs::copy(side_file(&store, suffix), side_file(&crashed, suffix)).unwrap();
            }
            open().unwrap();
        }

        // A rollback journal of a transaction that never ended.
        let old = dir.path().join("old.db");
        let conn = rusqlite::Connection::open(&old).unwrap();
        conn.execute_batch(
            "PRAGMA cache_size = 1; CREATE TABLE t (x); INSERT INTO t VALUES (zeroblob(100000)); \
             BEGIN; UPDATE t SET x = zeroblob(200000);",
        )
        .unwrap();
        let journal = side_file(&old, "-journal");
        assert!(std::fs::metadata(&journal).unwrap().len() > 0);
        assert!(may_be_sqlites(&journal, "-journal"));
        // One that was cut off before its first bytes were written.
        let mut bytes = std::fs::read(&journal).unwrap();
        bytes[..12].fill(0);
        assert!(bytes[12..32].iter().any(|b| *b != 0));
        let cut_off = side_file(&dir.path().join("cut off"), "-journal");
        std::fs::write(&cut_off, bytes).unwrap();
        assert!(may_be_sqlites(&cut_off, "-journal"));
        for (suffix, size) in [("-shm", 0), ("-shm", 3), ("-wal", 0), ("-journal", 512)] {
            let path = side_file(&dir.path().join("zeros"), suffix);
            std::fs::write(&path, vec![0; size]).unwrap();
            assert!(may_be_sqlites(&path, suffix), "{suffix} {size}");
        }
    }
}
