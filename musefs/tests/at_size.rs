//! The commands that the docs tell people to run, on a library and on one eight times as
//! large. Each may take as many times as long and some more, but not the square of it: that
//! is what makes one that is quick on ten albums take hours on a real library.
//!
//! It prints what each took. `MUSEFS_AT_SIZE=100000` sets the smaller library's size.
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Mounted, make_flac, musefs, walk};
use rusqlite::Connection;

const TIMES: u32 = 8;
/// How many times as long as in proportion a command may take on the larger library.
const LEEWAY: u32 = 3;
/// What takes less than this on the smaller library counts as this: starting up has its
/// share in it, and other work on the machine.
const LEAST: Duration = Duration::from_millis(60);

/// `n` files: one half in albums of ten, a quarter in one folder and by one artist, and a
/// quarter without any tag, which all get the same name in the mount.
fn library(dir: &Path, n: usize) -> PathBuf {
    let library = dir.canonicalize().unwrap().join("music");
    for i in 0..n {
        let title = format!("TITLE=Song {i}");
        let audio = [&i.to_le_bytes()[..], &[7; 3000]].concat();
        let (folder, file) = match i % 4 {
            0 | 1 => {
                let [artist, album] = [i / 100, i / 20].map(|n| format!("{n}"));
                let tags = [
                    format!("ARTIST=Artist {artist}"),
                    format!("ALBUM=Album {album}"),
                ];
                let tags = [&tags[0], &tags[1], &title];
                (
                    format!("{artist}/{album}"),
                    make_flac(&tags.map(String::as_str), &audio),
                )
            }
            2 => {
                let tags = ["ARTIST=Everything", "ALBUM=At once", &title];
                ("wide".to_owned(), make_flac(&tags, &audio))
            }
            _ => ("untagged".to_owned(), make_flac(&[], &audio)),
        };
        let folder = library.join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{i}.flac")), file).unwrap();
    }
    library
}

/// A store as the last version left it, of the same files.
fn old_store(path: &Path, files: &[PathBuf]) {
    musefs_db::seed_store_at_version(path, musefs_db::LATEST_VERSION - 1).unwrap();
    let mut conn = Connection::open(path).unwrap();
    let tx = conn.transaction().unwrap();
    for (id, file) in (1..).zip(files) {
        tx.execute(
            "INSERT INTO tracks (id, backing_path, format, audio_offset, audio_length, \
             backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
             VALUES (?1, ?2, 'flac', 0, 0, 0, 0, 0, 0)",
            (id, file.to_str().unwrap()),
        )
        .unwrap();
        tx.execute(
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?1, 'title', ?1, 0)",
            [id],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

/// The title of the `i`th track, for all to clash: they differ only in case, or in what is
/// cut off to make room for a rank. Of the long ones, two each are the same, as otherwise
/// every one of them would get its name as it is.
fn clashing_name(kind: &str, i: usize) -> String {
    if kind == "long" {
        return format!("{}{:05x}", "x".repeat(245), i / 2);
    }
    let letters = "abcdefghijklmnopqrst".chars().enumerate();
    let letter = |(bit, c): (usize, char)| match i >> bit & 1 {
        1 => c.to_ascii_uppercase(),
        _ => c,
    };
    letters.map(letter).collect()
}

fn clash(conn: &mut Connection, kind: &str, shift: usize) {
    let tx = conn.transaction().unwrap();
    let ids: Vec<i64> = tx
        .prepare("SELECT id FROM tracks ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    tx.execute("DELETE FROM tags WHERE key = 'title'", [])
        .unwrap();
    for (i, id) in ids.iter().enumerate() {
        tx.execute(
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?1, 'title', ?2, 0)",
            (id, clashing_name(kind, i + shift)),
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

/// What each step took, on a library of `n` files.
fn times(n: usize) -> Vec<(&'static str, Duration)> {
    let dir = tempfile::tempdir().unwrap();
    let library = library(dir.path(), n);
    let store = dir.path().join("library.db");
    let mut times = Vec::new();
    let mut step = |what, code: i32, args: &[&str], on: Option<&Path>, db: &Path| {
        let mut command = musefs();
        command.args(args).args(on).arg("--db").arg(db);
        let start = Instant::now();
        let out = command.output().unwrap();
        times.push((what, start.elapsed()));
        let said = String::from_utf8_lossy(&out.stderr);
        let said = &said[said.len().saturating_sub(500)..];
        assert_eq!(out.status.code(), Some(code), "{what}: {said}");
    };
    let all = Some(library.as_path());
    step("scan", 0, &["scan"], all, &store);
    step("scan again", 0, &["scan"], all, &store);
    step("scan --force", 0, &["scan", "--force"], all, &store);
    step("revalidate", 0, &["revalidate"], all, &store);
    let full = ["revalidate", "--checksum", "full"];
    step("revalidate, full hashes", 0, &full, all, &store);

    // Every folder gets another name, and then all files but one that of the next.
    let rename = |from: &Path, to: &Path| std::fs::rename(from, to).unwrap();
    let moved = library.with_file_name("moved");
    std::fs::create_dir(&moved).unwrap();
    for entry in std::fs::read_dir(&library).unwrap() {
        let entry = entry.unwrap();
        rename(&entry.path(), &moved.join(entry.file_name()));
    }
    rename(&moved, &library.join("moved"));
    let prune = ["revalidate", "--prune", "--recursive"];
    step("revalidate, renamed folders", 0, &prune, all, &store);
    let mut files: Vec<_> = walk(&library).into_iter().filter(|p| p.is_file()).collect();
    files.sort();
    let spare = library.join("spare.flac");
    rename(files.last().unwrap(), &spare);
    for pair in files.windows(2).rev() {
        rename(&pair[0], &pair[1]);
    }
    rename(&spare, &files[0]);
    step("revalidate, renumbered", 0, &["revalidate"], all, &store);

    let nowhere = tempfile::tempdir().unwrap();
    step(
        "mount --dry-run",
        0,
        &["mount", "--dry-run"],
        Some(nowhere.path()),
        &store,
    );
    let start = Instant::now();
    let flags = [
        "--template",
        "All (2020)/$artist/$album/$title",
        "--poll-interval-ms",
        "0",
    ];
    let mount = Mounted::new(&store, &flags);
    let mounted = start.elapsed();
    let start = Instant::now();
    let served = walk(mount.path()).into_iter().filter(|path| path.is_file());
    assert_eq!(served.count(), n);
    let walked = start.elapsed();
    // A plugin's sync: every track gets new tags, and the mount new names.
    let start = Instant::now();
    let conn = Connection::open(&store).unwrap();
    conn.execute_batch("UPDATE tags SET value = 'New ' || value WHERE key = 'title'")
        .unwrap();
    let renamed = mount
        .path()
        .join("All (2020)/Artist 0/Album 0/New Song 0.flac");
    while !renamed.exists() {
        assert!(start.elapsed() < Duration::from_secs(300), "no refresh");
        std::thread::sleep(Duration::from_millis(2));
    }
    let refreshed = start.elapsed();
    drop((mount, conn));

    // Names that are not the same, but get in each other's way all the same.
    let clashing = [
        ("mount, names by case", "--case-insensitive=true", "case"),
        ("mount, long names", "--case-insensitive=false", "long"),
    ];
    for (what, flag, kind) in clashing {
        let mut conn = Connection::open(&store).unwrap();
        clash(&mut conn, kind, 0);
        drop(conn);
        let args = ["mount", "--dry-run", flag, "--template", "$title"];
        step(what, 0, &args, None, &store);
    }
    let mount = Mounted::new(&store, &["--template", "$title", "--poll-interval-ms", "0"]);
    // The last one gets a name that none had.
    let renamed = format!("{}.flac", clashing_name("long", n + 1));
    assert!(renamed.len() <= 255, "it would be cut short");
    let renamed = mount.path().join(renamed);
    assert!(!renamed.exists());
    let start = Instant::now();
    clash(&mut Connection::open(&store).unwrap(), "long", 2);
    while !renamed.exists() {
        assert!(start.elapsed() < Duration::from_secs(300), "no refresh");
        std::thread::sleep(Duration::from_millis(2));
    }
    let clashed = start.elapsed();
    drop(mount);

    // Moved, every file of it, and found again.
    let moved = library.with_file_name("moved");
    std::fs::rename(&library, &moved).unwrap();
    step("scan of moved files", 0, &["scan"], Some(&moved), &store);
    std::fs::rename(&moved, &library).unwrap();
    std::fs::create_dir(&moved).unwrap();
    std::fs::write(moved.join("left"), "").unwrap();
    let moved = Some(moved.as_path());
    let prune = ["revalidate", "--prune", "--recursive", "--confirm"];
    let dry = [&prune[..], &["--dry-run"]].concat();
    step("prune --dry-run", 0, &dry, moved, &store);
    step("prune", 0, &prune, moved, &store);
    let left: usize = Connection::open(&store)
        .unwrap()
        .query_row("SELECT count(*) FROM tracks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
    step("vacuum", 0, &["vacuum"], None, &store);

    let old = dir.path().join("old.db");
    let files: Vec<PathBuf> = walk(&library).into_iter().filter(|p| p.is_file()).collect();
    assert_eq!(files.len(), n);
    old_store(&old, &files);
    let migrate = ["migrate", "--yes", "--vacuum=true", "--revalidate=true"];
    step("migrate", 0, &migrate, None, &old);
    times.extend([
        ("mount", mounted),
        ("list it all", walked),
        ("refresh", refreshed),
        ("refresh, long names", clashed),
    ]);
    times
}

#[test]
#[ignore = "requires /dev/fuse + fusermount3, and takes a while; run with: cargo test -p musefs -- --ignored"]
fn no_command_takes_out_of_proportion_long_on_a_larger_library() {
    let n = std::env::var("MUSEFS_AT_SIZE").map_or(1000, |n| n.parse().unwrap());
    let few = times(n);
    let many = times(n * TIMES as usize);
    let mut slow = Vec::new();
    println!("{:24} {n:>10} {:>10} files", "", n * TIMES as usize);
    for ((what, few), (_, many)) in few.iter().zip(&many) {
        println!("{what:24} {few:>10.0?} {many:>10.0?}");
        if *many > *few.max(&LEAST) * TIMES * LEEWAY {
            slow.push(format!(
                "{what}: {few:.0?}, and {many:.0?} for {TIMES} times as many"
            ));
        }
    }
    assert!(slow.is_empty(), "{slow:#?}");
}
