//! `musefs migrate`, killed at any moment: what is left is the store as it was, or the
//! upgraded one, and a snapshot that is whole if there is one under its name.

mod common;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::musefs;
use rusqlite::Connection;

const PICTURES: i64 = 60;

/// A store of 3 MB, so that every phase of the upgrade takes a moment.
fn seed(path: &Path) {
    let version = musefs_db::LATEST_VERSION - 1;
    musefs_db::seed_store_at_version(path, version).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("BEGIN").unwrap();
    for n in 1..=PICTURES {
        conn.execute(
            "INSERT INTO tracks (id, backing_path, format, audio_offset, audio_length,
                                 backing_size, backing_mtime_ns, updated_at)
             VALUES (?1, '/lib/' || ?1, 'flac', 0, 9, 9, 5, 5)",
            [n],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO art (id, sha256, mime, byte_len, data)
             VALUES (?1, printf('%064x', ?1), 'image/png', 50000, randomblob(50000))",
            [n],
        )
        .unwrap();
        let link = "INSERT INTO track_art (track_id, art_id) VALUES (?1, ?1)";
        conn.execute(link, [n]).unwrap();
        for ordinal in 0..100 {
            conn.execute(
                "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?1, 'k', ?1 * ?2, ?2)",
                [n, ordinal],
            )
            .unwrap();
        }
    }
    conn.execute_batch("COMMIT").unwrap();
}

/// A track, its path, the sum of its tags and its picture.
type Row = (i64, String, i64, Vec<u8>);

/// The version, and what is in the store in a form that all versions share.
fn content(path: &Path) -> (i64, Vec<Row>) {
    let conn = Connection::open(path).unwrap();
    let version = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    let mut rows = conn
        .prepare(
            "SELECT t.id, CAST(t.backing_path AS TEXT),
                    (SELECT sum(value) FROM tags WHERE track_id = t.id), data
             FROM tracks t JOIN track_art l ON l.track_id = t.id JOIN art ON art.id = l.art_id
             ORDER BY t.id",
        )
        .unwrap();
    let rows = rows
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    (version, rows)
}

fn migrate(db: &Path, snapshot: &Path) -> std::process::Child {
    musefs()
        .args(["migrate", "--yes", "--vacuum=false", "--revalidate=false"])
        .arg("--db")
        .arg(db)
        .arg("--snapshot")
        .arg(snapshot)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn a_kill_leaves_a_store_or_a_snapshot_that_is_whole() {
    const KILLS: u32 = 40;
    let dir = tempfile::tempdir().unwrap();
    let pristine = dir.path().join("pristine.db");
    seed(&pristine);
    let (old, expected) = content(&pristine);
    assert_eq!(expected.len(), usize::try_from(PICTURES).unwrap());

    let copy = |name: String| -> (PathBuf, PathBuf) {
        let folder = dir.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        let db = folder.join("s.db");
        std::fs::copy(&pristine, &db).unwrap();
        (db, folder.join("snap"))
    };
    let (db, snapshot) = copy("whole".into());
    let started = Instant::now();
    assert!(migrate(&db, &snapshot).wait().unwrap().success());
    let whole = started.elapsed().max(Duration::from_millis(1));

    // Whether the store was still the old one, for one kill after the other.
    let one = |kill: u32| -> bool {
        let (db, snapshot) = copy(kill.to_string());
        let mut child = migrate(&db, &snapshot);
        std::thread::sleep(whole * kill / (KILLS - 4));
        let _ = child.kill();
        child.wait().unwrap();

        // The snapshot first: opening the store would roll back what was cut off.
        if snapshot.exists() {
            assert_eq!(content(&snapshot), (old, expected.clone()), "kill {kill}");
        }
        let (version, found) = content(&db);
        assert!(found == expected, "kill {kill}: version {version}");
        assert!([old, musefs_db::LATEST_VERSION].contains(&version));
        // It can be run again, with only the snapshot's name to change.
        let again = db.with_file_name("snap2");
        assert!(migrate(&db, &again).wait().unwrap().success(), "{kill}");
        musefs_db::Db::open(&db).unwrap();
        assert_eq!(content(&db), (musefs_db::LATEST_VERSION, expected.clone()));
        version == old
    };
    let one = &one;
    let unchanged: usize = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4)
            .map(|n| scope.spawn(move || (n..KILLS).step_by(4).filter(|&k| one(k)).count()))
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    });
    // At the first one there was no time to do anything.
    assert!(unchanged > 0);
}
