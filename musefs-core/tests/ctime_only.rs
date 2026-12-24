//! ctime moves without the bytes when a file's other hard link is removed. The
//! mount probes such a file once and serves it if the fingerprint still holds
//! (#830), and refuses it, as any other change, if it does not.
mod common;

use musefs_core::{ChecksumTier, CoreError, HeaderCache, Mode, ScanOptions};
use musefs_core::{revalidate_with, scan_directory_with};
use musefs_db::Db;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Lib {
    _dir: tempfile::TempDir,
    db: Db,
    file: PathBuf,
    other: PathBuf,
    id: i64,
}

/// A scanned FLAC with a second hard link to it.
fn hard_linked(tier: ChecksumTier) -> Lib {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (file, other) = (root.join("a.flac"), root.join("other"));
    common::write_flac(&file, &["TITLE=T"], &vec![0xAB; 100_000]);
    std::fs::hard_link(&file, &other).unwrap();
    let db = Db::open_in_memory().unwrap();
    let mut opts = ScanOptions::default();
    opts.checksum = tier;
    scan_directory_with(&db, &file, &opts).unwrap();
    let id = db.get_track_by_path(&file).unwrap().unwrap().id;
    Lib {
        _dir: dir,
        db,
        file,
        other,
        id,
    }
}

/// Wait out the filesystem's timestamp granularity, so what follows moves ctime.
fn tick() {
    std::thread::sleep(std::time::Duration::from_millis(20));
}

/// Flip one byte `back` from the end, then put mtime back: ctime alone moves.
fn rewrite_with_mtime_restored(file: &Path, back: usize) {
    let modified = std::fs::metadata(file).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(file).unwrap();
    let at = bytes.len() - back;
    bytes[at] ^= 0xFF;
    std::fs::write(file, bytes).unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(file).unwrap();
    f.set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
}

#[track_caller]
fn refused(cache: &HeaderCache, lib: &Lib) {
    let err = cache.resolve(&lib.db, lib.id).unwrap_err();
    assert!(matches!(err, CoreError::BackingChanged(_)), "{err:?}");
}

#[test]
fn a_file_whose_other_link_is_removed_keeps_serving() {
    let lib = hard_linked(ChecksumTier::Fingerprint);
    let cache = HeaderCache::new(Mode::Synthesis);
    let before = cache.resolve(&lib.db, lib.id).unwrap();
    assert_eq!(before.stamp, before.row_stamp);
    tick();
    std::fs::remove_file(&lib.other).unwrap();

    let after = cache.resolve(&lib.db, lib.id).unwrap();
    assert_eq!(
        after.row_stamp, before.row_stamp,
        "the store is not written"
    );
    assert_eq!(after.stamp.ctime_ns, common::real_ctime_ns(&lib.file));
    assert_ne!(after.stamp, before.stamp);
    assert_eq!(after.total_len, before.total_len);
    assert_eq!(after.mtime, before.mtime);
    // Remembered: the next resolve is a hit, not another probe.
    let again = cache.resolve(&lib.db, lib.id).unwrap();
    assert!(Arc::ptr_eq(&after, &again));

    // A later move is checked afresh.
    tick();
    std::fs::hard_link(&lib.file, &lib.other).unwrap();
    let relinked = cache.resolve(&lib.db, lib.id).unwrap();
    assert_eq!(relinked.stamp.ctime_ns, common::real_ctime_ns(&lib.file));

    // And a revalidate restamps the row, which the entry then follows.
    revalidate_with(&lib.db, &lib.file, &ScanOptions::default()).unwrap();
    let restamped = cache.resolve(&lib.db, lib.id).unwrap();
    assert_eq!(restamped.stamp, restamped.row_stamp);
    assert_eq!(restamped.stamp.ctime_ns, common::real_ctime_ns(&lib.file));
}

#[test]
fn a_rewrite_with_its_mtime_put_back_is_still_refused() {
    let lib = hard_linked(ChecksumTier::Fingerprint);
    let cache = HeaderCache::new(Mode::Synthesis);
    cache.resolve(&lib.db, lib.id).unwrap();
    // First a move that is vouched for, so the entry under test is one of those.
    tick();
    std::fs::remove_file(&lib.other).unwrap();
    cache.resolve(&lib.db, lib.id).unwrap();

    tick();
    rewrite_with_mtime_restored(&lib.file, 1);
    refused(&cache, &lib);
    refused(&HeaderCache::new(Mode::Synthesis), &lib);
    refused(&HeaderCache::new(Mode::StructureOnly), &lib);
}

/// Audio between the fingerprint's samples is not looked at. `revalidate` goes by
/// the same proof, so the two agree on what counts as the same file.
#[test]
fn the_check_is_the_one_revalidate_makes() {
    let lib = hard_linked(ChecksumTier::Fingerprint);
    let version = lib.db.track_content_version(lib.id).unwrap();
    tick();
    rewrite_with_mtime_restored(&lib.file, 20_000);
    HeaderCache::new(Mode::Synthesis)
        .resolve(&lib.db, lib.id)
        .unwrap();
    revalidate_with(&lib.db, &lib.file, &ScanOptions::default()).unwrap();
    assert_eq!(lib.db.track_content_version(lib.id).unwrap(), version);
}

#[test]
fn a_row_with_no_fingerprint_has_nothing_to_vouch_for_it() {
    let lib = hard_linked(ChecksumTier::None);
    tick();
    std::fs::remove_file(&lib.other).unwrap();
    refused(&HeaderCache::new(Mode::Synthesis), &lib);
}

/// The same bytes under another inode are another file, wherever the filesystem's
/// inode numbers say so.
#[test]
fn a_copy_put_in_its_place_is_refused_by_its_inode() {
    let lib = hard_linked(ChecksumTier::Fingerprint);
    if !musefs_core::freshness::filesystem_keeps_inodes_for_test(&lib.file) {
        return;
    }
    let modified = std::fs::metadata(&lib.file).unwrap().modified().unwrap();
    let copy = lib.file.with_extension("copy");
    std::fs::copy(&lib.file, &copy).unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(&copy).unwrap();
    f.set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    std::fs::rename(&copy, &lib.file).unwrap();
    refused(&HeaderCache::new(Mode::Synthesis), &lib);
}
