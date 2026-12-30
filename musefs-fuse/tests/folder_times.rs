//! E2E: the time of a folder, where the kernel may keep attributes for a long time.
//!
//! Run with:
//!   cargo test -p musefs-fuse --test folder_times -- --ignored

use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use musefs_core::{Musefs, scan_directory};
use musefs_fuse::FuseConfig;

mod common;
use common::{config, make_flac};

fn time(folder: &Path) -> SystemTime {
    folder.metadata().unwrap().modified().unwrap()
}

/// No name goes when a song is only added, so it is not by dropping one that the kernel comes
/// to ask for the folder's attributes again.
#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn a_new_song_moves_the_time_of_a_folder_that_the_kernel_has_cached() {
    let music = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let store = elsewhere.path().join("musefs.db");
    let add = |artist: &str, title: &str| {
        let tags = [format!("ARTIST={artist}"), format!("TITLE={title}")];
        let song = make_flac(&tags.each_ref().map(String::as_str), &[0xAB; 64]);
        std::fs::write(music.path().join(format!("{title}.flac")), song).unwrap();
        scan_directory(&musefs_db::Db::open(&store).unwrap(), music.path()).unwrap();
    };
    add("Alice", "One");
    add("Bob", "Two");

    let fs = Musefs::open(musefs_db::Db::open(&store).unwrap(), config()).unwrap();
    let mut long = FuseConfig::default();
    long.ttl = Duration::from_mins(1);
    let mountpoint = tempfile::tempdir().unwrap();
    let _session =
        musefs_fuse::spawn_with(fs, mountpoint.path(), "musefs-folder-times", long).unwrap();
    let root = mountpoint.path();
    let [alice, bob] = ["Alice", "Bob"].map(|name| root.join(name));
    let before = [root, &alice, &bob].map(time);

    add("Alice", "Three");
    // The refresh follows a listing, and the kernel is told once it is done.
    let start = Instant::now();
    while time(&alice) == before[1] {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the folder has its old time, and lists {:?}",
            std::fs::read_dir(&alice).unwrap().collect::<Vec<_>>()
        );
        assert!(std::fs::read_dir(&alice).unwrap().count() > 0);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(alice.join("Three.flac").exists());
    assert!(time(&alice) > before[1]);
    assert_eq!([root, &bob].map(time), [before[0], before[2]]);
}
