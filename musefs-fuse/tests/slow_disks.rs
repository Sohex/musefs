#![cfg(target_os = "linux")]
//! E2E: what is slow holds up only what needs it, with one worker and with many.
//!
//! The library lies on two disks. One is `musefs-latencyfs`, which takes as long over each
//! `stat`, `read` or `close` as a test asks for, one after the other as a real disk does.
//! The other is as fast as the machine. While something keeps the slow disk busy, the
//! tests go on using a track on the fast one and note the longest it took.
//!
//! A limit here is a multiple of the delay, and well below what waiting in one queue
//! with the slow work came to.
//!
//! Run with:
//!   cargo test -p musefs-fuse --test slow_disks -- --ignored --nocapture --test-threads=1

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fuser::BackgroundSession;
use musefs_core::{ChecksumTier, Musefs, ScanOptions, scan_directory, scan_directory_with};
use musefs_db::{Db, NewArt};
use musefs_fuse::FuseConfig;
use musefs_latencyfs::{Latency, LatencyMount};

mod common;
use common::{config, make_flac};

/// One, a few, and more than the listings keep busy.
const WORKERS: [usize; 3] = [1, 4, 64];

/// What the slow disk takes for one thing.
const DELAY: Duration = Duration::from_millis(20);

/// Folders on the slow disk, and tracks in each. More than one listing asks for at once.
const FOLDERS: usize = 3;
const TRACKS: usize = 80;

const FAST_AUDIO: usize = 16 << 20;
/// More than one read of the kernel's, so that none of them is answered from its cache.
const STRIDE: usize = 1 << 20;

struct Library {
    // Unmounts musefs first, then the disk under it.
    _session: BackgroundSession,
    mountpoint: tempfile::TempDir,
    disk: LatencyMount,
    _dir: tempfile::TempDir,
}

impl Library {
    /// `slow_audio` bytes of audio in each track on the slow disk, which is not slow yet.
    fn new(workers: usize, slow_audio: usize) -> Library {
        let dir = tempfile::tempdir().unwrap();
        let (slow, fast) = (dir.path().join("slow"), dir.path().join("fast"));
        std::fs::create_dir_all(&slow).unwrap();
        std::fs::create_dir_all(&fast).unwrap();
        for folder in 0..FOLDERS {
            for track in 0..TRACKS {
                let tags = [format!("ARTIST=Slow {folder}"), format!("TITLE={track}")];
                let tags = tags.each_ref().map(String::as_str);
                let audio = vec![u8::try_from(track).unwrap(); slow_audio];
                let name = format!("{folder}-{track}.flac");
                std::fs::write(slow.join(name), make_flac(&tags, &audio)).unwrap();
            }
        }
        let playing = make_flac(&["ARTIST=Fast", "TITLE=Playing"], &vec![0x5A; FAST_AUDIO]);
        std::fs::write(fast.join("playing.flac"), playing).unwrap();

        let disk = LatencyMount::new(&slow, "none").unwrap();
        let store = dir.path().join("m.db");
        let db = Db::open(&store).unwrap();
        scan_directory(&db, &disk.path()).unwrap();
        scan_directory(&db, &fast).unwrap();
        let core = Musefs::open(db, config()).unwrap();
        let mountpoint = tempfile::tempdir().unwrap();
        let mut options = FuseConfig::default();
        options.workers = workers;
        // Nothing here is to be answered from the kernel's memory.
        options.ttl = Duration::ZERO;
        options.keep_cache = false;
        let session =
            musefs_fuse::spawn_with(core, mountpoint.path(), "musefs-slow-disks", options).unwrap();
        Library {
            _session: session,
            mountpoint,
            disk,
            _dir: dir,
        }
    }

    fn slow_down(&self, latency: Latency) {
        // Past the second that the kernel keeps the attributes the scan has asked for.
        std::thread::sleep(Duration::from_millis(1_100));
        self.disk.set(latency);
    }

    fn folder(&self, n: usize) -> PathBuf {
        self.mountpoint.path().join(format!("Slow {n}"))
    }

    fn playing(&self) -> PathBuf {
        self.mountpoint.path().join("Fast/Playing.flac")
    }
}

/// How long the longest of `probe` took, one after the other for as long as `load` runs.
fn longest_during(load: impl FnOnce() + Send, mut probe: impl FnMut(usize)) -> (Duration, usize) {
    /// Set when it goes, also if `load` panics: the test is to fail then, not to hang.
    struct Done<'a>(&'a AtomicBool);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let done = AtomicBool::new(false);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let _done = Done(&done);
            load();
        });
        let mut longest = Duration::ZERO;
        let mut n = 0;
        while !done.load(Ordering::Relaxed) {
            let start = Instant::now();
            probe(n);
            longest = longest.max(start.elapsed());
            n += 1;
            std::thread::sleep(Duration::from_millis(1));
        }
        (longest, n)
    })
}

/// Read the `n`th part of the track that is playing from the mount, not from the kernel.
fn play(file: &File, n: usize) {
    let at = (n * STRIDE % (FAST_AUDIO - STRIDE)) as u64;
    rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed).unwrap();
    let mut buf = [0; 4096];
    file.read_exact_at(&mut buf, at).unwrap();
}

fn open_to_play(library: &Library) -> File {
    let file = File::open(library.playing()).unwrap();
    rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::Random).unwrap();
    play(&file, 0);
    file
}

fn list_slow_folders(library: &Library) {
    std::thread::scope(|threads| {
        for n in 0..FOLDERS {
            threads.spawn(move || {
                let folder = std::fs::read_dir(library.folder(n)).unwrap();
                let sizes = folder.map(|entry| entry.unwrap().metadata().unwrap().len());
                assert_eq!(sizes.filter(|&len| len > 0).count(), TRACKS);
            });
        }
    });
}

/// #862.
#[test]
#[ignore = "real mounts; needs /dev/fuse"]
fn a_listing_on_a_slow_disk_does_not_hold_up_playback() {
    let mut failed = vec![];
    for workers in WORKERS {
        let library = Library::new(workers, 64);
        let file = open_to_play(&library);
        library.slow_down(Latency {
            stat: DELAY,
            ..Latency::default()
        });
        let start = Instant::now();
        let (longest, reads) = longest_during(|| list_slow_folders(&library), |n| play(&file, n));
        let took = start.elapsed();
        println!("{workers} workers: longest of {reads} reads {longest:?}, listing {took:?}");
        assert!(took > DELAY * 100, "the disk was not slow: {took:?}");
        if longest >= DELAY * 10 {
            failed.push(format!("{workers} workers: a read took {longest:?}"));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// The other side of it: reads come first, but not only they.
#[test]
#[ignore = "real mounts; needs /dev/fuse"]
fn reads_from_a_slow_disk_do_not_stop_everything_else() {
    let mut failed = vec![];
    for workers in WORKERS {
        let library = Library::new(workers, 1 << 20);
        let playing = library.playing();
        // Opened while the disk is fast: an open is no read, and a stat waits behind those
        // that came before it.
        let files: Vec<File> = (0..32)
            .map(|n| {
                let folder = library.folder(n % FOLDERS);
                File::open(folder.join(format!("{n}.flac"))).unwrap()
            })
            .collect();
        library.slow_down(Latency {
            read: DELAY / 4,
            ..Latency::default()
        });
        let until = Instant::now() + Duration::from_secs(3);
        let readers = || {
            std::thread::scope(|threads| {
                for file in &files {
                    threads.spawn(move || {
                        while Instant::now() < until {
                            for part in 0..7 {
                                play_part(file, part * 128 * 1024);
                            }
                        }
                    });
                }
            });
        };
        let (longest, stats) = longest_during(readers, |_| {
            assert!(std::fs::metadata(&playing).unwrap().len() > 0);
        });
        println!("{workers} workers: longest of {stats} stats {longest:?}");
        // With as many readers as workers or more, one has to finish first. Each waits
        // for the disk behind the reads of the others.
        if longest >= DELAY * 40 {
            failed.push(format!("{workers} workers: a stat took {longest:?}"));
        }
        assert!(
            stats > 5,
            "{workers} workers: only {stats} stats got through"
        );
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

fn play_part(file: &File, at: u64) {
    rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed).unwrap();
    let mut buf = [0; 4096];
    file.read_exact_at(&mut buf, at).unwrap();
}

/// #863.
#[test]
#[ignore = "real mounts; needs /dev/fuse"]
fn closing_a_file_on_a_slow_disk_does_not_hold_up_the_mount() {
    let mut failed = vec![];
    for workers in WORKERS {
        let library = Library::new(workers, 64);
        let fast = library.playing();
        let file = open_to_play(&library);
        // Opened while the disk is fast: an open has to wait for the disk, and with one
        // worker, everything else for the open.
        let opened: Vec<File> = (0..5)
            .map(|n| File::open(library.folder(0).join(format!("{n}.flac"))).unwrap())
            .collect();
        // Nothing but closing is slow.
        library.slow_down(Latency {
            other: DELAY * 20,
            ..Latency::default()
        });
        let close_some = || {
            for file in opened {
                drop(file);
                std::thread::sleep(DELAY * 5);
            }
            std::thread::sleep(DELAY * 40);
        };
        let (longest, n) = longest_during(close_some, |n| {
            if n % 2 == 0 {
                play(&file, n);
            } else {
                assert!(std::fs::metadata(&fast).unwrap().len() > 0);
            }
        });
        println!("{workers} workers: longest of {n} uses {longest:?}");
        if longest >= DELAY * 8 {
            failed.push(format!("{workers} workers: something took {longest:?}"));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// #876: confirming that files have moved reads them whole, and that is no reason to keep
/// others from the store.
#[test]
#[ignore = "real mounts; needs /dev/fuse"]
fn confirming_moved_files_on_a_slow_disk_does_not_lock_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let (backing, store) = (dir.path().join("music"), dir.path().join("m.db"));
    std::fs::create_dir_all(backing.join("old")).unwrap();
    for n in 0..24u8 {
        let flac = make_flac(&[&format!("TITLE={n}")], &vec![n; 1 << 20]);
        std::fs::write(backing.join(format!("old/{n}.flac")), flac).unwrap();
    }
    let disk = LatencyMount::new(&backing, "none").unwrap();
    let mut full = ScanOptions::default();
    full.checksum = ChecksumTier::Full;
    let db = Db::open(&store).unwrap();
    assert_eq!(
        scan_directory_with(&db, &disk.path(), &full)
            .unwrap()
            .scanned,
        24
    );
    std::fs::rename(backing.join("old"), backing.join("new")).unwrap();
    std::thread::sleep(Duration::from_millis(1_100));
    disk.set(Latency {
        read: DELAY,
        ..Latency::default()
    });

    let writer = Db::open(&store).unwrap();
    let (disk_path, rescanned) = (disk.path(), Db::open(&store).unwrap());
    let rescan = move || {
        let moved = scan_directory(&rescanned, &disk_path).unwrap();
        assert_eq!(moved.failed, 0);
    };
    let (longest, writes) = longest_during(rescan, |n| {
        let data = n.to_be_bytes().to_vec();
        writer.upsert_art(&NewArt { data }).unwrap();
    });
    println!("longest of {writes} writes {longest:?}");
    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 24, "every file was recognised");
    // Whether a file is still there is asked under the lock, and that waits its turn behind
    // what other workers read. SQLite sleeps up to 100 ms at a time on top. It was 3.8 s
    // when the files were read under the lock.
    assert!(longest < DELAY * 100, "a write took {longest:?}");
}

/// A library of `n` tracks and nothing slow, under a mount whose core can be asked what it
/// has in memory.
fn long_lived(n: usize, case_insensitive: bool) -> (Arc<Musefs>, Db, Library) {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    for track in 0..n {
        let tags = [
            format!("ARTIST=Artist {}", track % 10),
            format!("TITLE={track}"),
        ];
        let flac = make_flac(&tags.each_ref().map(String::as_str), &vec![7; 300_000]);
        std::fs::write(music.join(format!("{track}.flac")), flac).unwrap();
    }
    let disk = LatencyMount::new(&music, "none").unwrap();
    let store = dir.path().join("m.db");
    let db = Db::open(&store).unwrap();
    scan_directory(&db, &disk.path()).unwrap();
    let mut mount = config();
    mount.case_insensitive = case_insensitive;
    mount.read_ahead_prefetch = true;
    let core = Arc::new(Musefs::open(Db::open(&store).unwrap(), mount).unwrap());
    let mountpoint = tempfile::tempdir().unwrap();
    let mut options = FuseConfig::default();
    options.workers = 4;
    options.ttl = Duration::ZERO;
    let session = musefs_fuse::spawn_shared(
        Arc::clone(&core),
        mountpoint.path(),
        "musefs-long-lived",
        options,
    )
    .unwrap();
    let library = Library {
        _session: session,
        mountpoint,
        disk,
        _dir: dir,
    };
    (core, db, library)
}

/// #864, #867: with folders and files opened, held and closed over many refreshes, what is
/// in memory stays as large as the library, and with all of them closed nothing is left.
#[test]
#[ignore = "real mounts; needs /dev/fuse"]
fn what_is_in_memory_does_not_grow_over_a_long_run() {
    for case_insensitive in [true, false] {
        let (core, db, library) = long_lived(100, case_insensitive);
        let mut ids: Vec<i64> = db.list_tracks().unwrap().iter().map(|t| t.id).collect();
        let mut held = Vec::new();
        for round in 0..30 {
            for artist in 0..3 {
                let folder = library.mountpoint.path().join(format!("Artist {artist}"));
                let mut listing = std::fs::read_dir(&folder).unwrap();
                // One listed in part, and left open.
                let first = listing.next().unwrap().unwrap();
                let mut file = File::open(first.path()).unwrap();
                std::io::copy(&mut file, &mut std::io::sink()).unwrap();
                held.push((listing, (round % 3 == 0).then_some(file)));
            }
            let gone = ids.pop().unwrap();
            db.delete_track(gone).unwrap();
            let title = musefs_db::Tag::new("title", &format!("Round {round}"), 0);
            let artist = musefs_db::Tag::new("artist", "Artist 0", 0);
            db.replace_tags(ids[round], &[artist, title]).unwrap();
            // Not until the tree is another one: that can have happened already.
            let renamed = format!("Artist 0/Round {round}.flac");
            let start = Instant::now();
            while !library.mountpoint.path().join(&renamed).exists() {
                assert!(start.elapsed() < Duration::from_secs(20), "no refresh");
            }
        }
        // A worker may still hold the tree it has just answered from.
        let settled = |what: &str, done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                let now = core.telemetry();
                assert!(start.elapsed() < Duration::from_secs(10), "{what}: {now:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        settled("one tree, with 90 folders open", &|| {
            core.telemetry().trees == 1
        });
        let now = core.telemetry();
        assert_eq!(now.handles_open, 30);
        assert!(now.cache_header_entries <= ids.len() as u64, "{now:?}");
        assert!(now.cache_size_entries <= ids.len() as u64, "{now:?}");
        drop(held);
        settled("nothing of what was closed", &|| {
            let now = core.telemetry();
            now.handles_open == 0
                && now.readahead_charged_bytes == 0
                && now.header_bytes_held == now.cache_header_bytes
        });
    }
}

/// #867: a track that is deleted while the disk is asked about it is not kept.
#[test]
#[ignore = "real mounts; needs /dev/fuse"]
fn a_track_deleted_while_it_is_looked_up_is_not_kept() {
    let (core, db, library) = long_lived(8, false);
    library.slow_down(Latency {
        stat: DELAY * 5,
        ..Latency::default()
    });
    let tracks = db.list_tracks().unwrap();
    let root = core.readdir(musefs_core::VirtualTree::ROOT).unwrap();
    let inodes: Vec<u64> = (root.iter())
        .flat_map(|(_, folder, _)| core.readdir(*folder).unwrap())
        .map(|(_, inode, _)| inode)
        .collect();
    assert_eq!(inodes.len(), 8);
    std::thread::scope(|threads| {
        for inode in inodes {
            let core = &core;
            threads.spawn(move || core.getattr(inode));
        }
        std::thread::sleep(DELAY);
        for track in &tracks {
            db.delete_track(track.id).unwrap();
        }
        assert!(core.poll_refresh().unwrap());
    });
    let now = core.telemetry();
    assert_eq!((now.cache_header_entries, now.cache_size_entries), (0, 0));
}
