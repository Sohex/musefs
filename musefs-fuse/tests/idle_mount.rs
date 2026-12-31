//! E2E: a mount takes up edits while nobody uses it (#990).
//!
//! Whether a refresh is over is asked of the core. Anything asked of the mount would have it
//! look for edits, and that it does so without being asked is what these tests are about.
//!
//! Run with:
//!   cargo test -p musefs-fuse --test idle_mount -- --ignored

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fuser::BackgroundSession;
use musefs_core::{Musefs, scan_directory};
use musefs_fuse::FuseConfig;

mod common;
use common::{config, make_flac};

const DEADLINE: Duration = Duration::from_secs(30);

struct Idle {
    core: Arc<Musefs>,
    session: BackgroundSession,
    mountpoint: tempfile::TempDir,
    store: PathBuf,
    // Kept for the length of the test.
    _library: tempfile::TempDir,
}

impl Idle {
    /// A mount of one song, `Artist/before.flac`, that has been listed once.
    fn mount(interval: Duration, case_insensitive: bool) -> Idle {
        let library = tempfile::tempdir().unwrap();
        let store = library.path().join("musefs.db");
        let song = make_flac(&["ARTIST=Artist", "TITLE=before"], &[0xAB; 64]);
        std::fs::write(library.path().join("song.flac"), song).unwrap();
        scan_directory(&musefs_db::Db::open(&store).unwrap(), library.path()).unwrap();

        let mut config = config();
        config.poll_interval = interval;
        config.case_insensitive = case_insensitive;
        let db = musefs_db::Db::open(&store).unwrap();
        let core = Arc::new(Musefs::open(db, config).unwrap());
        let mountpoint = tempfile::tempdir().unwrap();
        let session = musefs_fuse::spawn_shared(
            Arc::clone(&core),
            mountpoint.path(),
            "musefs-idle",
            FuseConfig::default(),
        )
        .unwrap();
        let idle = Idle {
            core,
            session,
            mountpoint,
            store,
            _library: library,
        };
        assert_eq!(idle.names(), ["before.flac"]);
        idle
    }

    fn names(&self) -> Vec<String> {
        std::fs::read_dir(self.mountpoint.path().join("Artist"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Change the title, as a program that knows nothing of musefs would.
    fn retitle(&self, title: &str) {
        let store = rusqlite::Connection::open(&self.store).unwrap();
        store.busy_timeout(DEADLINE).unwrap();
        let changed = store
            .execute("UPDATE tags SET value = ?1 WHERE key = 'title'", [title])
            .unwrap();
        assert_eq!(changed, 1);
    }

    /// How many refreshes have ended that found an edit.
    fn refreshes(&self) -> u64 {
        self.core.telemetry().refresh_generation
    }

    /// Wait until no request can have a look left that would find the next edit.
    ///
    /// A request starts its look before it is answered, and only one is queued or under way at
    /// a time. So the first to end from now on is the last that a request can have started.
    fn await_the_look_of_a_request(&self) {
        let answered = Instant::now();
        await_that("the mount never looked for edits", || {
            self.core.last_look_for_test() > answered
        });
    }

    fn await_refresh_after(&self, before: u64) {
        await_that("the idle mount never took up the edit", || {
            self.refreshes() > before
        });
    }
}

fn await_that(or_else: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < DEADLINE, "{or_else}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn the_first_listing_after_an_edit_is_right(interval: Duration) {
    let mount = Idle::mount(interval, false);
    mount.await_the_look_of_a_request();
    let before = mount.refreshes();
    mount.retitle("after");
    mount.await_refresh_after(before);
    assert_eq!(mount.names(), ["after.flac"]);
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn the_first_listing_after_an_edit_has_the_new_name() {
    the_first_listing_after_an_edit_is_right(musefs_core::MountConfig::default().poll_interval);
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn the_first_listing_after_an_edit_has_the_new_name_with_an_interval_of_zero() {
    the_first_listing_after_an_edit_is_right(Duration::ZERO);
}

/// Ten edits, one after the other: a timer of a second would take ten seconds for them.
#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn an_idle_mount_looks_as_often_as_it_is_told_to() {
    let mount = Idle::mount(Duration::from_millis(200), false);
    let start = Instant::now();
    for n in 0..10 {
        let before = mount.refreshes();
        mount.retitle(&format!("edit {n}"));
        mount.await_refresh_after(before);
    }
    let took = start.elapsed();
    assert!(took < Duration::from_secs(8), "ten edits took {took:?}");
    assert_eq!(mount.names(), ["edit 9.flac"]);
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn an_idle_mount_does_not_look_before_its_interval_is_over() {
    let mount = Idle::mount(Duration::from_hours(1), false);
    let before = mount.refreshes();
    mount.retitle("after");
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(mount.refreshes(), before);
    assert_eq!(mount.names(), ["before.flac"]);
}

/// How far apart the tries of an idle mount are, while each of them fails.
fn pauses_between_tries(mount: &Idle) -> Vec<Duration> {
    let mut tries = Vec::new();
    let start = Instant::now();
    while tries.len() < 4 {
        assert!(start.elapsed() < DEADLINE, "it gave up after {tries:?}");
        if let Some(at) = mount.core.last_failed_look_for_test()
            && tries.last() != Some(&at)
        {
            tries.push(at);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    tries.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

fn a_failed_refresh_is_tried_again(mount: &Idle) {
    for pause in pauses_between_tries(mount) {
        // To the end of the next try, so never less than the pause itself.
        assert!(pause >= Duration::from_secs(1), "only {pause:?} apart");
        assert!(pause < Duration::from_secs(10), "{pause:?} apart");
    }
    let before = mount.refreshes();
    mount.core.force_rebuild_errors_for_test(false);
    mount.await_refresh_after(before);
    assert_eq!(mount.names(), ["after.flac"]);
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn an_idle_mount_tries_a_failed_refresh_again() {
    let mount = Idle::mount(Duration::from_secs(1), false);
    mount.core.force_rebuild_errors_for_test(true);
    mount.retitle("after");
    a_failed_refresh_is_tried_again(&mount);
}

/// With an interval of zero, a request may try again at once. The timer may not.
#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn an_idle_mount_that_folds_case_tries_a_failed_refresh_again() {
    let mount = Idle::mount(Duration::ZERO, true);
    mount.core.force_rebuild_errors_for_test(true);
    mount.retitle("after");
    a_failed_refresh_is_tried_again(&mount);
}

/// With an interval of an hour, so that it is the pause after a failure that it goes by.
#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn an_idle_mount_tries_the_rebuild_after_a_poisoned_lock_again() {
    let mount = Idle::mount(Duration::from_hours(1), false);
    mount.core.force_rebuild_errors_for_test(true);
    mount.retitle("after");
    mount.core.mark_needs_rebuild_for_test();
    // The first try is that of a request. This names nothing that the kernel could know.
    assert!(!mount.mountpoint.path().join("no such name").exists());
    await_that("the request did not have it look", || {
        mount.core.last_failed_look_for_test().is_some()
    });
    // The timer had set out to sleep for an hour.
    a_failed_refresh_is_tried_again(&mount);
}

/// SQLite gives up the write-ahead log only if no other connection has the store open.
fn is_closed(store: &Path) -> bool {
    let store = rusqlite::Connection::open(store).unwrap();
    store.busy_timeout(Duration::ZERO).unwrap();
    store
        .query_row("PRAGMA journal_mode = DELETE", [], |row| {
            row.get::<_, String>(0)
        })
        .is_ok_and(|mode| mode == "delete")
}

/// Whoever unmounts may use the store next.
#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn an_unmount_ends_the_timer_and_closes_the_store() {
    for interval in [Duration::from_millis(200), Duration::from_hours(1)] {
        let mount = Idle::mount(interval, false);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!is_closed(&mount.store));
        let Idle {
            core,
            session,
            store,
            ..
        } = mount;
        let start = Instant::now();
        session.umount_and_join().unwrap();
        // The timer, the refresh and the workers each have a hold on the core.
        await_that("something still uses the core", || {
            Arc::strong_count(&core) == 1
        });
        assert!(start.elapsed() < Duration::from_secs(10));
        drop(core);
        assert!(is_closed(&store), "the store is still open");
    }
}
