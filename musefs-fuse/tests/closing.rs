//! E2E: what is closed is let go, closing gives no error, and a file may be read.
//!
//! Run with:
//!   cargo test -p musefs-fuse --test closing -- --ignored

use std::path::Path;
use std::time::{Duration, Instant};

use musefs_core::{Musefs, scan_directory};
use musefs_fuse::FuseConfig;

mod common;
use common::{config, make_flac};

/// Mount one song, `Alice/Song.flac`, with the metrics exposed, and run `test` on it.
fn mounted(test: impl FnOnce(&Path)) {
    let backing = tempfile::tempdir().unwrap();
    let flac = make_flac(&["ARTIST=Alice", "TITLE=Song"], &[0xAB; 4096]);
    std::fs::write(backing.path().join("a.flac"), flac).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, backing.path()).unwrap();
    let core = Musefs::open(db, config()).unwrap();
    let mut fuse_config = FuseConfig::default();
    fuse_config.expose_metrics = true;
    let mountpoint = tempfile::tempdir().unwrap();
    let session =
        musefs_fuse::spawn_with(core, mountpoint.path(), "musefs-closing", fuse_config).unwrap();
    test(mountpoint.path());
    drop(session);
}

/// How many files and folders are open, by the metrics.
fn open_handles(mount: &Path) -> [u64; 2] {
    let text = std::fs::read_to_string(mount.join(".musefs-metrics/metrics")).unwrap();
    ["musefs_handles_open ", "musefs_dir_handles "].map(|name| {
        let value = text.lines().find_map(|line| line.strip_prefix(name));
        value.unwrap().parse().unwrap()
    })
}

#[test]
#[ignore = "requires /dev/fuse + fusermount3; run with --ignored"]
fn a_closed_file_and_folder_are_let_go() {
    mounted(|mount| {
        assert_eq!(open_handles(mount), [0, 0]);
        let folder = mount.join("Alice");
        let open: Vec<_> = (0..3)
            .map(|_| {
                let song = std::fs::File::open(folder.join("Song.flac")).unwrap();
                (song, std::fs::File::open(&folder).unwrap())
            })
            .collect();
        // FreeBSD asks once for all that a process opens of a file, and musefs keeps no
        // folder open there.
        let expected = if cfg!(target_os = "freebsd") {
            [1, 0]
        } else {
            [3, 3]
        };
        assert_eq!(open_handles(mount), expected);
        drop(open);
        // The kernel tells of a close without waiting for it to be done.
        let end = Instant::now() + Duration::from_secs(30);
        while open_handles(mount) != [0, 0] {
            assert!(Instant::now() < end, "{:?}", open_handles(mount));
            std::thread::sleep(Duration::from_millis(10));
        }
    });
}

/// The standard library drops the error of a close, and `cp` reports it.
#[test]
#[ignore = "requires /dev/fuse + fusermount3; run with --ignored"]
fn closing_a_file_gives_no_error() {
    mounted(|mount| {
        let copy = tempfile::tempdir().unwrap();
        let mut cp = std::process::Command::new("cp");
        let out = cp.arg(mount.join("Alice/Song.flac")).arg(copy.path());
        let out = out.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
    });
}

/// Musefs has to answer, or the kernel reports an I/O error for a file that can be read.
#[test]
#[ignore = "requires /dev/fuse + fusermount3; run with --ignored"]
fn a_program_that_asks_may_read_a_file() {
    use rustix::fs::{Access, access};
    mounted(|mount| {
        let song = mount.join("Alice/Song.flac");
        assert_eq!(access(&song, Access::READ_OK), Ok(()));
        assert_eq!(
            access(&song, Access::WRITE_OK),
            Err(rustix::io::Errno::ROFS)
        );
    });
}
