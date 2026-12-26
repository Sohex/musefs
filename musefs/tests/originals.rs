//! The first thing musefs promises: whatever it is told to do, the files of the library stay
//! as they are. The judge is the filesystem: a file whose ctime has not moved has not been
//! written to, renamed, linked, or given another mode, owner, time or attribute.
#![cfg(target_os = "linux")]

mod common;

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Mounted, make_flac, musefs, walk};
use rusqlite::Connection;

/// What there is to know of a file or folder, but for when it was last read.
#[derive(Debug, PartialEq)]
struct State {
    /// Inode, mode, owner, group, links, size.
    meta: [u64; 6],
    /// Seconds and nanoseconds.
    mtime: (i64, i64),
    ctime: (i64, i64),
    bytes: Vec<u8>,
}

fn state(library: &Path) -> BTreeMap<PathBuf, State> {
    let mut paths = walk(library);
    paths.push(library.to_path_buf());
    let of = |path: PathBuf| {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let bytes = if meta.is_file() {
            std::fs::read(&path).unwrap()
        } else {
            vec![]
        };
        let state = State {
            meta: [
                meta.ino(),
                meta.mode().into(),
                meta.uid().into(),
                meta.gid().into(),
                meta.nlink(),
                meta.size(),
            ],
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            bytes,
        };
        (path, state)
    };
    paths.into_iter().map(of).collect()
}

/// A second of noise in every format, with a picture where ffmpeg can put one, a file that
/// is damaged, one that is no audio, and a link.
fn library(dir: &Path) -> PathBuf {
    let library = dir.canonicalize().unwrap().join("music");
    let album = library.join("Artist/Album");
    std::fs::create_dir_all(&album).unwrap();
    let encoders = [
        ("flac", "flac"),
        ("mp3", "libmp3lame"),
        ("m4a", "aac"),
        ("ogg", "libvorbis"),
        ("opus", "libopus"),
        ("oga", "flac"),
        ("wav", "pcm_s16le"),
    ];
    for (n, (ext, codec)) in encoders.iter().enumerate() {
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("anoisesrc=d=1:r=48000")
            .args(["-metadata", &format!("title=Song {n}")])
            .args(["-metadata", "artist=Artist", "-c:a", codec])
            .arg(album.join(format!("{n}.{ext}")))
            .status()
            .expect("needs ffmpeg");
        assert!(made.success(), "{ext}");
    }
    let mut torn = make_flac(&["TITLE=Torn"], &[1; 500]);
    torn.truncate(60);
    std::fs::write(album.join("torn.flac"), torn).unwrap();
    std::fs::write(album.join("cover.jpg"), b"no audio").unwrap();
    std::os::unix::fs::symlink(album.join("0.flac"), library.join("link.flac")).unwrap();
    library
}

/// Ask for everything that would change a file, through the mount. All of it is refused.
fn try_to_change(path: &Path) {
    let aside = path.with_extension("aside");
    let file = std::fs::File::open(path).unwrap();
    let attribute = Command::new("setfattr")
        .args(["-n", "user.x", "-v", "1"])
        .arg(path)
        .output();
    let refused = [
        (
            "write",
            std::fs::File::options().write(true).open(path).is_err(),
        ),
        (
            "append",
            std::fs::File::options().append(true).open(path).is_err(),
        ),
        ("replace", std::fs::write(path, b"x").is_err()),
        ("cut", file.set_len(0).is_err()),
        ("times", file.set_modified(std::time::UNIX_EPOCH).is_err()),
        (
            "mode",
            file.set_permissions(PermissionsExt::from_mode(0o777))
                .is_err(),
        ),
        ("rename", std::fs::rename(path, &aside).is_err()),
        ("link", std::fs::hard_link(path, &aside).is_err()),
        ("symlink", std::os::unix::fs::symlink(path, &aside).is_err()),
        ("new file", std::fs::write(&aside, b"x").is_err()),
        ("new folder", std::fs::create_dir(&aside).is_err()),
        ("delete", std::fs::remove_file(path).is_err()),
        // Not everybody has the program.
        (
            "attribute",
            attribute.is_ok_and(|out| !out.status.success()) || !has_setfattr(),
        ),
    ];
    for (what, refused) in refused {
        assert!(refused, "{}: {what}", path.display());
    }
}

fn has_setfattr() -> bool {
    Command::new("setfattr").arg("--version").output().is_ok()
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and ffmpeg; run with: cargo test -p musefs -- --ignored"]
fn whatever_musefs_does_the_originals_stay_as_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let library = library(dir.path());
    let before = state(&library);
    assert_eq!(before.len(), 13, "{:?}", before.keys());
    // Ten milliseconds, so that a write has a time of its own on any filesystem.
    std::thread::sleep(std::time::Duration::from_millis(10));
    let same = |after: &str| {
        let now = state(&library);
        assert!(
            before.keys().eq(now.keys()),
            "after {after}: {:?}",
            now.keys()
        );
        for (path, old) in &before {
            assert!(
                *old == now[path],
                "after {after}: {} changed",
                path.display()
            );
        }
    };
    let store = dir.path().join("library.db");
    let run = |args: &[&str], on: &[&Path]| {
        let mut command = musefs();
        command.args(args).args(on).arg("--db").arg(&store);
        let out = command.output().unwrap();
        // 2: the damaged file.
        let code = out.status.code();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(matches!(code, Some(0 | 2)), "{args:?}: {code:?} {said}");
        same(&args.join(" "));
    };
    let library = library.as_path();

    run(&["scan"], &[library]);
    run(
        &["scan", "--checksum", "full", "--follow-symlinks"],
        &[library],
    );
    run(&["scan", "--force"], &[library]);
    run(&["revalidate"], &[library]);

    let conn = Connection::open(&store).unwrap();
    let tracks: usize = conn
        .query_row("SELECT count(*) FROM tracks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tracks, 7);
    for (edits, (mode, extra)) in (1..).zip([
        ("synthesis", "--keep-cache=true"),
        ("synthesis", "--read-ahead-prefetch"),
        ("structure-only", "--keep-cache=false"),
    ]) {
        let template = "$artist/$title";
        let mount = Mounted::new(
            &store,
            &[
                "--mode",
                mode,
                extra,
                "--template",
                template,
                "--poll-interval-ms",
                "0",
            ],
        );
        // While the store is edited, as every other program would.
        conn.execute(
            "UPDATE tags SET value = value || '!' WHERE key = 'title'",
            [],
        )
        .unwrap();
        // Until the mount has their new names.
        let start = std::time::Instant::now();
        let files = loop {
            let mut files = walk(mount.path());
            files.retain(|path| path.is_file());
            let renamed = |path: &PathBuf| path.to_str().unwrap().matches('!').count() == edits;
            if files.len() == 7 && files.iter().all(renamed) {
                break files;
            }
            assert!(start.elapsed().as_secs() < 30, "{files:?}");
        };
        for path in &files {
            let mut file = std::fs::File::open(path).unwrap();
            let len = std::io::copy(&mut file, &mut std::io::sink()).unwrap();
            file.seek(SeekFrom::Start(len / 2)).unwrap();
            file.read_exact(&mut [0; 100]).unwrap();
            try_to_change(path);
        }
        drop(mount);
        same(&format!("a mount with {mode} {extra}"));
    }

    // With their tracks gone, and with the files that are not served.
    run(
        &["revalidate", "--prune", "--recursive", "--confirm"],
        &[library],
    );
    conn.execute("DELETE FROM tracks", []).unwrap();
    drop(conn);
    run(&["vacuum"], &[]);
    run(&["scan", "--match", "fast"], &[library]);
    std::fs::remove_file(&store).unwrap();
    for left in ["library.db-wal", "library.db-shm"] {
        let _ = std::fs::remove_file(dir.path().join(left));
    }
    musefs_db::seed_store_at_version(&store, musefs_db::LATEST_VERSION - 1).unwrap();
    let conn = Connection::open(&store).unwrap();
    let path = library.join("Artist/Album/0.flac");
    conn.execute(
        "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, backing_size, \
         backing_mtime_ns, backing_ctime_ns, updated_at) VALUES (?1, 'flac', 0, 0, 0, 0, 0, 0)",
        [path.to_str().unwrap()],
    )
    .unwrap();
    drop(conn);
    run(
        &["migrate", "--yes", "--vacuum=true", "--revalidate=true"],
        &[],
    );
}

/// SQLite goes by the name of the files it keeps beside the store. One that is a hard link to
/// a song would be written over, whatever the command.
#[test]
fn a_song_that_is_linked_where_sqlite_writes_stays_as_it_is() {
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().canonicalize().unwrap();
    let library = dir.join("music");
    std::fs::create_dir(&library).unwrap();
    let song = library.join("a.flac");
    std::fs::write(&song, common::make_flac(&["TITLE=A"], &vec![7; 20_000])).unwrap();
    let (store, old) = (dir.join("s.db"), dir.join("old.db"));
    let nowhere = dir.join("mnt");
    std::fs::create_dir(&nowhere).unwrap();
    let run = |args: &[&str], on: Option<&Path>, store: &Path| {
        let mut command = musefs();
        command.args(args).args(on).arg("--db").arg(store);
        let out = command.output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code(), said)
    };
    assert_eq!(run(&["scan"], Some(&library), &store).0, Some(0));
    musefs_db::seed_store_at_version(&old, musefs_db::LATEST_VERSION - 1).unwrap();
    let commands: [(&[&str], Option<&Path>, &Path); 9] = [
        (&["scan"], Some(&library), &store),
        (&["scan", "--force"], Some(&library), &store),
        (&["revalidate"], Some(&library), &store),
        (&["revalidate", "--prune"], Some(&library), &store),
        (
            &["revalidate", "--prune", "--dry-run"],
            Some(&library),
            &store,
        ),
        (&["vacuum"], None, &store),
        (&["mount", "--dry-run"], None, &store),
        (&["mount"], Some(&nowhere), &store),
        (&["migrate", "--yes"], None, &old),
    ];
    for suffix in ["-wal", "-shm", "-journal"] {
        for (args, on, store) in commands {
            let side = PathBuf::from(format!("{}{suffix}", store.display()));
            let _ = std::fs::remove_file(&side);
            std::fs::hard_link(&song, &side).unwrap();
            let before = state(&library);
            let (code, said) = run(args, on, store);
            assert_eq!(code, Some(1), "{suffix} {args:?}: {said}");
            assert!(said.contains(side.to_str().unwrap()), "{args:?}: {said}");
            assert!(before == state(&library), "{suffix} {args:?}");
            std::fs::remove_file(&side).unwrap();
        }
    }
    for (args, on, store) in &commands[..7] {
        assert_eq!(run(args, *on, store).0, Some(0), "{args:?}");
    }
}
