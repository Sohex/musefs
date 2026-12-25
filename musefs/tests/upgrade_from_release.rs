//! The upgrade of a store that the released 1.3.0 made, checked with that binary: what it
//! leaves is one that this build opens, or one that 1.3.0 still does.
//!
//! `MUSEFS_1_3_0` names the binary. CI fetches it from the release. Without it the test
//! says that it did nothing, except in CI, where it fails.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{make_flac, musefs};
use rusqlite::Connection;

const FILES: usize = 40;

fn run(command: &mut Command) -> Output {
    let out = command.output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{command:?}: {said}");
    out
}

/// The tags of each file, by its path, with what every version stores.
fn tags(db: &Path) -> Vec<(String, String, String)> {
    let conn = Connection::open(db).unwrap();
    let sql = "SELECT CAST(backing_path AS TEXT), lower(key), value
               FROM tags JOIN tracks ON tracks.id = track_id ORDER BY 1, 2, 3";
    let mut rows = conn.prepare(sql).unwrap();
    rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
#[ignore = "needs the released 1.3.0; run with: MUSEFS_1_3_0=path cargo test -p musefs -- --ignored"]
fn a_store_of_the_last_release_is_upgraded_or_still_opens_with_it() {
    let Some(old) = std::env::var_os("MUSEFS_1_3_0") else {
        assert!(std::env::var_os("CI").is_none(), "MUSEFS_1_3_0 is not set");
        eprintln!("skipped: MUSEFS_1_3_0 is not set");
        return;
    };
    let old = || {
        let mut command = Command::new(&old);
        command.env_clear();
        command
    };
    assert_eq!(run(old().arg("--version")).stdout, b"musefs 1.3.0\n");

    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().canonicalize().unwrap().join("music");
    std::fs::create_dir(&library).unwrap();
    for n in 0..FILES {
        let title = format!("TITLE=song {n}");
        let audio = vec![u8::try_from(n).unwrap(); 5000];
        let name = library.join(format!("{n}.flac"));
        std::fs::write(name, make_flac(&["ARTIST=A", &title], &audio)).unwrap();
    }
    let pristine = dir.path().join("pristine.db");
    let scan = |mut musefs: Command, db: &Path| {
        let scan = musefs.arg("scan").arg(&library).arg("--db").arg(db);
        scan.output().unwrap()
    };
    assert!(scan(old(), &pristine).status.success());
    // What a user or a plugin put there, which no scan would find again.
    let conn = Connection::open(&pristine).unwrap();
    conn.execute("UPDATE tags SET value = 'curated ' || value", [])
        .unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(conn);
    let expected = tags(&pristine);
    assert_eq!(expected.len(), 2 * FILES);

    let start = |db: &Path, revalidate: &str| {
        let mut command = musefs();
        command.args(["migrate", "--yes", "--vacuum=false", revalidate, "--db"]);
        command.arg(db).stdout(Stdio::null()).stderr(Stdio::null());
        command.spawn().unwrap()
    };
    let copy = |name: &str| -> PathBuf {
        let db = dir.path().join(name);
        std::fs::copy(&pristine, &db).unwrap();
        db
    };

    let db = copy("whole.db");
    let started = Instant::now();
    assert!(start(&db, "--revalidate").wait().unwrap().success());
    let whole = started.elapsed();
    assert_eq!(tags(&db), expected);
    assert!(scan(musefs(), &db).status.success());
    assert!(!scan(old(), &db).status.success(), "1.3.0 must refuse it");
    // The way back.
    let snapshot = PathBuf::from(format!("{}.v2.bak", db.display()));
    assert!(scan(old(), &snapshot).status.success());
    assert_eq!(tags(&snapshot), expected);

    for kill in 0..20u32 {
        let db = copy(&format!("{kill}.db"));
        let mut child = start(&db, "--revalidate=false");
        std::thread::sleep((whole * kill / 18).max(Duration::from_micros(100)));
        let _ = child.kill();
        child.wait().unwrap();
        let opened = scan(old(), &db).status.success() || scan(musefs(), &db).status.success();
        assert!(opened, "kill {kill}: neither version opens the store");
        assert_eq!(tags(&db), expected, "kill {kill}");
        let snapshot = PathBuf::from(format!("{}.v2.bak", db.display()));
        if snapshot.exists() {
            assert!(scan(old(), &snapshot).status.success(), "kill {kill}");
            assert_eq!(tags(&snapshot), expected, "kill {kill}");
        }
    }
}
