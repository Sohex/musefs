//! E2E: what a refresh that fails again and again writes to the log (#990).
//!
//! A test binary of its own: both limits, and the logger, are of the whole process.
//!
//! Run with:
//!   cargo test -p musefs-fuse --test refresh_warnings -- --ignored

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::Level;
use musefs_core::{Musefs, scan_directory};
use musefs_fuse::FuseConfig;

mod common;
use common::{config, make_flac};

static LOG: Mutex<Vec<(Level, String)>> = Mutex::new(Vec::new());

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        let line = (record.level(), record.args().to_string());
        LOG.lock().unwrap().push(line);
    }
    fn flush(&self) {}
}

const REFRESH: &str = "poll_refresh_notify failed";
const SLOW_WAY: &str = "incremental tree mutation failed";
const READ: &str = "read(";

/// The lines at `level` that begin with `what`.
fn lines(level: Level, what: &str) -> Vec<String> {
    let log = LOG.lock().unwrap();
    log.iter()
        .filter(|(at, line)| *at == level && line.starts_with(what))
        .map(|(_, line)| line.clone())
        .collect()
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn failed_refreshes_and_failed_reads_have_a_limit_each() {
    log::set_logger(&Logger).unwrap();
    log::set_max_level(log::LevelFilter::Debug);

    let library = tempfile::tempdir().unwrap();
    let store = library.path().join("musefs.db");
    let song = library.path().join("song.flac");
    std::fs::write(
        &song,
        make_flac(&["ARTIST=Artist", "TITLE=Song"], &[0xAB; 64]),
    )
    .unwrap();
    scan_directory(&musefs_db::Db::open(&store).unwrap(), library.path()).unwrap();
    let db = musefs_db::Db::open(&store).unwrap();
    let core = Arc::new(Musefs::open(db, config()).unwrap());
    let mountpoint = tempfile::tempdir().unwrap();
    let _session = musefs_fuse::spawn_shared(
        Arc::clone(&core),
        mountpoint.path(),
        "musefs-refresh-warnings",
        FuseConfig::default(),
    )
    .unwrap();

    let served = File::open(mountpoint.path().join("Artist/Song.flac")).unwrap();
    // Open, and then no longer the file that was scanned.
    std::fs::write(&song, b"something else").unwrap();
    let fail_a_read = || assert!(served.read_at(&mut [0; 16], 0).is_err());

    // With an interval of zero, each lookup has it try again. It is one at a time, so not
    // every lookup counts.
    core.force_rebuild_errors_for_test(true);
    core.mark_needs_rebuild_for_test();
    let tries = || lines(Level::Warn, REFRESH).len() + lines(Level::Debug, REFRESH).len();
    let fail_refreshes = |up_to: usize| {
        let start = Instant::now();
        while tries() < up_to {
            assert!(start.elapsed() < Duration::from_secs(20));
            assert!(!mountpoint.path().join("no such name").exists());
        }
    };
    let begun = Instant::now();
    fail_refreshes(25);
    assert_eq!(lines(Level::Warn, REFRESH).len(), 10);
    assert!(lines(Level::Debug, REFRESH).len() >= 15);
    assert_eq!(core.telemetry().serve_warns_suppressed, 0);

    fail_a_read();
    // The kernel can ask more than once.
    assert!(
        !lines(Level::Warn, READ).is_empty(),
        "refreshes hid a failed read"
    );

    // Once the refreshes may warn again, the reads have used up what is theirs.
    core.force_rebuild_errors_for_test(false);
    let left_out = loop {
        // Until one succeeds, the timer goes on as well.
        assert!(!mountpoint.path().join("no such name").exists());
        if !core.telemetry().refresh_needs_rebuild && !core.refresh_in_progress_for_test() {
            break lines(Level::Debug, REFRESH).len();
        }
        assert!(begun.elapsed() < Duration::from_secs(20));
    };
    // A refresh that takes the slow way warns out of the same limit, which is used up.
    core.force_apply_failure_for_test(true);
    let changed = rusqlite::Connection::open(&store)
        .unwrap()
        .execute("UPDATE tags SET value = 'New' WHERE key = 'title'", [])
        .unwrap();
    assert_eq!(changed, 1);
    while lines(Level::Debug, SLOW_WAY).is_empty() {
        assert_eq!(lines(Level::Warn, SLOW_WAY), [""; 0]);
        assert!(begun.elapsed() < Duration::from_secs(25));
        assert!(!mountpoint.path().join("no such name").exists());
    }
    let left_out = left_out + lines(Level::Debug, SLOW_WAY).len();
    std::thread::sleep(Duration::from_secs(32).saturating_sub(begun.elapsed()));
    while core.telemetry().serve_warns_suppressed < 5 {
        assert!(begun.elapsed() < Duration::from_mins(1));
        fail_a_read();
    }
    core.force_rebuild_errors_for_test(true);
    core.mark_needs_rebuild_for_test();
    let before = tries();
    fail_refreshes(before + 1);
    let warnings = lines(Level::Warn, REFRESH);
    let next = &warnings[10];
    let count = format!("({left_out} similar refresh warnings suppressed in the last 30s)");
    assert!(next.ends_with(&count), "{next} does not say {count}");
}
