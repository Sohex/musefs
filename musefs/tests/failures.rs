//! What goes wrong is said, with an exit code that is not 0. And the other way round: a
//! command that exits with 0 has done all of its work, however little room the disk has.
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{make_flac, musefs};
use rusqlite::Connection;

const FILES: usize = 60;

fn library(dir: &Path) -> PathBuf {
    let library = dir.canonicalize().unwrap().join("music");
    std::fs::create_dir(&library).unwrap();
    for n in 0..FILES {
        let tags = [format!("TITLE=Song {n}"), format!("COMMENT={n:01000}")];
        let audio = [&n.to_le_bytes()[..], &[7; 500]].concat();
        let file = make_flac(&tags.each_ref().map(String::as_str), &audio);
        std::fs::write(library.join(format!("{n}.flac")), file).unwrap();
    }
    library
}

/// `musefs` with `args`, on a disk where no file can grow past `kib`.
fn cramped(kib: u64, args: &[&str]) -> Output {
    Command::new("bash")
        .env_clear()
        // Ignored, so that the write fails, as it does on a full disk.
        .args(["-c", "trap '' XFSZ; ulimit -f $0; exec \"$@\""])
        .arg(kib.to_string())
        .arg(env!("CARGO_BIN_EXE_musefs"))
        .args(args)
        .output()
        .unwrap()
}

/// How the command ended. It has to have said so if anything was wrong.
fn succeeded(what: &str, out: &Output) -> bool {
    let said = String::from_utf8_lossy(&out.stderr);
    match out.status.code() {
        Some(0) => true,
        Some(1) => {
            assert!(
                said.contains("musefs: "),
                "{what}: exit 1 without a reason: {said}"
            );
            false
        }
        Some(2) => {
            assert!(!said.trim().is_empty(), "{what}: exit 2 without a reason");
            false
        }
        _ => panic!("{what}: {:?}: {said}", out.status),
    }
}

fn number(db: &Path, sql: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn sound(db: &Path) -> bool {
    let conn = Connection::open(db).unwrap();
    let check = "PRAGMA integrity_check";
    let said: String = conn.query_row(check, [], |row| row.get(0)).unwrap();
    said == "ok"
}

#[test]
fn success_on_a_disk_that_fills_up_means_that_all_was_done() {
    let dir = tempfile::tempdir().unwrap();
    let library = library(dir.path());
    let library = library.to_str().unwrap();
    let whole = dir.path().join("whole.db");
    let whole_name = whole.to_str().unwrap();
    assert!(
        musefs()
            .args(["scan", library, "--db", whole_name])
            .status()
            .unwrap()
            .success()
    );
    let all = i64::try_from(FILES).unwrap();
    let tracks = "SELECT count(*) FROM tracks";
    let unscanned = "SELECT count(*) FROM tags WHERE value = 'edited'";
    // Something for a prune to find under another name.
    let renamed = dir.path().join("renamed.db");
    std::fs::copy(&whole, &renamed).unwrap();
    let conn = Connection::open(&renamed).unwrap();
    conn.execute_batch(
        "UPDATE tracks SET backing_path = CAST(backing_path || '.gone' AS BLOB) WHERE id > 30;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    drop(conn);
    let astray = "SELECT count(*) FROM tracks WHERE CAST(backing_path AS TEXT) LIKE '%.gone'";
    // Something for a scan to put back, for a prune to delete, and for a vacuum to free.
    let edited = dir.path().join("edited.db");
    std::fs::copy(&whole, &edited).unwrap();
    let conn = Connection::open(&edited).unwrap();
    conn.execute_batch(
        "UPDATE tags SET value = 'edited' WHERE key = 'title';
         UPDATE tracks SET backing_path = CAST(backing_path || '.gone' AS BLOB),
             fingerprint = NULL, backing_ino = 0 WHERE id > 30;
         CREATE TABLE t (x); INSERT INTO t VALUES (zeroblob(400000)); DROP TABLE t;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    drop(conn);
    let old = dir.path().join("old.db");
    musefs_db::seed_store_at_version(&old, musefs_db::LATEST_VERSION - 1).unwrap();
    let conn = Connection::open(&old).unwrap();
    for n in 0..FILES {
        let path = format!("{library}/{n}.flac");
        conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
             VALUES (?1, 'flac', 0, 0, 0, 0, 0, 0)",
            [path],
        )
        .unwrap();
    }
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(conn);

    type Done<'a> = &'a dyn Fn(&Path) -> bool;
    let pages = "SELECT freelist_count FROM pragma_freelist_count";
    let version = "SELECT user_version FROM pragma_user_version";
    let owed = "SELECT count(*) FROM tracks WHERE backing_size = 0";
    let commands: [(&str, Option<&Path>, Vec<&str>, Done); 6] = [
        ("scan", None, vec!["scan", library], &|db| {
            number(db, tracks) == all
        }),
        (
            "scan --force",
            Some(&whole),
            vec!["scan", "--force", library],
            &|db| number(db, tracks) == all && number(db, unscanned) == 0,
        ),
        (
            "prune",
            Some(&edited),
            vec!["revalidate", "--prune", "--confirm", library],
            &|db| number(db, tracks) == 30,
        ),
        (
            "move",
            Some(&renamed),
            vec!["revalidate", "--prune", library],
            &|db| number(db, tracks) == all && number(db, astray) == 0,
        ),
        ("vacuum", Some(&edited), vec!["vacuum"], &|db| {
            number(db, tracks) == all && number(db, pages) == 0
        }),
        (
            "migrate",
            Some(&old),
            vec!["migrate", "--yes", "--vacuum=true", "--revalidate=true"],
            &|db| {
                number(db, tracks) == all
                    && number(db, version) == musefs_db::LATEST_VERSION
                    && number(db, owed) == 0
                    && number(db, pages) == 0
            },
        ),
    ];
    for (what, from, args, done) in commands {
        let (mut good, mut bad) = (0, 0);
        let mut last = None;
        // The last of them has 72 MiB, which is room for anything here.
        for kib in (0..=96).map(|n| 8 * n * n) {
            let db = dir
                .path()
                .join(format!("{}-{kib}.db", what.replace(' ', "")));
            if let Some(from) = from {
                std::fs::copy(from, &db).unwrap();
            }
            if what == "scan --force" {
                let conn = Connection::open(&db).unwrap();
                conn.execute("UPDATE tags SET value = 'edited' WHERE key = 'title'", [])
                    .unwrap();
            }
            let mut args = args.clone();
            args.extend(["--db", db.to_str().unwrap()]);
            let what = format!("{what} with {kib} KiB");
            let out = cramped(kib, &args);
            if succeeded(&what, &out) {
                assert!(done(&db), "{what}: exit 0, and not all was done");
                good += 1;
            } else {
                bad += 1;
                last = Some(out);
            }
            if from.is_some() || db.exists() {
                assert!(db.exists(), "{what}: the store is gone");
                assert!(sound(&db), "{what}: the store is damaged");
            }
            if from.is_some() {
                // A prune can have got to some of those whose files are gone, and no others.
                let (kept, of) = if what.starts_with("prune") {
                    ("SELECT count(*) FROM tracks WHERE id <= 30", 30)
                } else {
                    (tracks, all)
                };
                assert_eq!(number(&db, kept), of, "{what}: tracks are gone");
            }
            if good == 3 {
                break;
            }
        }
        println!("{what}: {bad} failed, {good} did it all");
        assert_eq!(good, 3, "{what}: {bad} failed, the last with {last:?}");
        assert!(bad > 0, "{what}: there was always room");
    }
}
