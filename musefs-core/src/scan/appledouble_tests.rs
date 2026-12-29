//! The files that macOS writes beside songs (#892): which of them `scan` skips, and that
//! nothing else is.

use super::refusal_tests::{bx, m4a};
use super::*;
use crate::warn_limit::log_capture;

/// Such a file as macOS writes it: 4 KiB, with the Finder's data and an empty resource fork.
fn sidecar() -> Vec<u8> {
    let mut bytes = b"\x00\x05\x16\x07\x00\x02\x00\x00Mac OS X        \x00\x02".to_vec();
    for field in [9u32, 50, 3760, 2, 3810, 286] {
        bytes.extend(field.to_be_bytes());
    }
    bytes.resize(4096, 0);
    bytes
}

fn flac() -> Vec<u8> {
    [&b"fLaC\x80\0\0\x22"[..], &[0; 34], b"AUDIO"].concat()
}

/// A folder with these files, and the path that the store has for it.
fn library(files: &[(&str, &[u8])]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    for (name, bytes) in files {
        std::fs::write(root.join(name), bytes).unwrap();
    }
    (dir, root)
}

/// (scanned, already present, skipped, failed)
fn counts(stats: &ScanStats) -> (u64, u64, u64, u64) {
    (
        stats.scanned,
        stats.already_present,
        stats.skipped,
        stats.failed,
    )
}

#[test]
fn a_scan_skips_the_files_that_macos_writes_beside_songs() {
    log_capture::install();
    let sidecar = sidecar();
    let mut files = vec![("01.flac", flac()), ("cover.jpg", b"art".to_vec())];
    let names = [
        "._01.flac",
        "._01.FLAC.mp3",
        "._01.m4a",
        "._01.m4b",
        "._01.ogg",
        "._01.oga",
        "._01.opus",
        "._01.wav",
    ];
    files.extend(names.map(|name| (name, sidecar.clone())));
    let files: Vec<_> = files.iter().map(|(n, b)| (*n, &b[..])).collect();
    let (_dir, root) = library(&files);

    let done = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&done);
    let opts = ScanOptions {
        progress: Some(ProgressSink::new(move |event| match event {
            ScanProgress::Ingested { done, total, .. } | ScanProgress::Failed { done, total } => {
                seen.lock().unwrap().push((done, total));
            }
            _ => {}
        })),
        ..Default::default()
    };
    let db = Db::open_in_memory().unwrap();
    let stats = scan_directory_with(&db, &root, &opts).unwrap();
    assert_eq!(counts(&stats), (1, 0, 9, 0));
    let expected: Vec<_> = (1..=9).map(|n| (n, 9)).collect();
    assert_eq!(*done.lock().unwrap(), expected, "the bar gets to its end");
    let said = log_capture::messages_containing("skipped 9: appledouble=8, jpg=1");
    assert_eq!(said.len(), 1);

    let again = scan_directory(&db, &root).unwrap();
    assert_eq!(counts(&again), (0, 1, 9, 0));
    let force = ScanOptions {
        force: true,
        ..Default::default()
    };
    let forced = scan_directory_with(&db, &root, &force).unwrap();
    assert_eq!(counts(&forced), (1, 0, 9, 0));
    let by_name = scan_directory(&db, &root.join("._01.flac")).unwrap();
    assert_eq!(counts(&by_name), (0, 0, 1, 0));
}

/// The name and the contents both have to be right, or it is a song or a failure as ever.
#[test]
fn a_scan_skips_nothing_that_only_resembles_such_a_file() {
    let sidecar = sidecar();
    let mut version_1 = sidecar.clone();
    version_1[5] = 1;
    // An `M4A` can begin with the four bytes of the number, as the size of its first box.
    let free = bx(b"free", &vec![0; 0x0005_1607 - 8]);
    let ftyp = bx(b"ftyp", b"M4A \0\0\0\0");
    let song = m4a(&[free, ftyp].concat(), b"");
    assert_eq!(song[..4], sidecar[..4]);

    let flac = flac();
    let cases: [(&str, &[u8], bool); 8] = [
        ("._song.flac", &flac, true),
        ("._song.m4a", &song, true),
        // A song that such a file was written over is lost, and that has to be seen.
        ("01.flac", &sidecar, false),
        (".01.flac", &sidecar, false),
        ("_.01.flac", &sidecar, false),
        ("._damaged.flac", b"garbage, and more of it", false),
        ("._short.flac", &sidecar[..7], false),
        ("._version.flac", &version_1, false),
    ];
    for (name, bytes, stored) in cases {
        let (_dir, root) = library(&[(name, bytes)]);
        let db = Db::open_in_memory().unwrap();
        let stats = scan_directory(&db, &root).unwrap();
        let expected = if stored { (1, 0, 0, 0) } else { (0, 0, 0, 1) };
        assert_eq!(counts(&stats), expected, "{name}");
    }
}

#[test]
fn such_a_file_that_cannot_be_read_still_fails() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, root) = library(&[("._01.flac", &sidecar())]);
    let path = root.join("._01.flac");
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o000)).unwrap();
    // Root reads it all the same.
    if std::fs::File::open(&path).is_ok() {
        return;
    }
    let db = Db::open_in_memory().unwrap();
    let stats = scan_directory(&db, &root).unwrap();
    assert_eq!(counts(&stats), (0, 0, 0, 1));
}

/// A followed link is judged by what it leads to, as for any other file.
#[test]
fn a_link_is_judged_by_the_name_of_its_target() {
    let (_dir, root) = library(&[("01.flac", &flac())]);
    let (_elsewhere, other) = library(&[("._01.flac", &sidecar()), ("whole.flac", &sidecar())]);
    let opts = ScanOptions {
        follow_symlinks: true,
        ..Default::default()
    };
    std::os::unix::fs::symlink(other.join("._01.flac"), root.join("02.flac")).unwrap();
    std::os::unix::fs::symlink(other.join("whole.flac"), root.join("._03.flac")).unwrap();
    let db = Db::open_in_memory().unwrap();
    let stats = scan_directory_with(&db, &root, &opts).unwrap();
    assert_eq!(counts(&stats), (1, 0, 1, 1));
}

/// `revalidate` only looks at files that have a track. If one of those is such a file now,
/// its song is gone, and that is said.
#[test]
fn a_track_whose_file_became_one_still_fails_a_revalidate() {
    let (_dir, root) = library(&[("._01.flac", &flac())]);
    let db = Db::open_in_memory().unwrap();
    assert_eq!(scan_directory(&db, &root).unwrap().scanned, 1);
    std::fs::write(root.join("._01.flac"), sidecar()).unwrap();
    let stats = revalidate_with(&db, &root, &ScanOptions::default()).unwrap();
    assert_eq!((stats.updated, stats.failed, stats.pruned), (0, 1, 0));
    assert_eq!(db.list_tracks().unwrap().len(), 1);
}

#[test]
fn the_breakdown_names_them_only_if_there_were_any() {
    let mut tally = SkipTally::default();
    tally.record_appledouble(0);
    assert_eq!(tally.summary(), None);
    tally.record(Path::new("cover.jpg"));
    tally.record_appledouble(0);
    assert_eq!(tally.summary().as_deref(), Some("skipped 1: jpg=1"));
    tally.record_appledouble(2);
    assert_eq!(
        tally.summary().as_deref(),
        Some("skipped 3: appledouble=2, jpg=1")
    );
}
