//! Scans and prunes while something else writes to the store and moves files about: a
//! plugin, a second scan, or a drive that comes back.
//!
//! The hooks put the other writer in the gaps where it does the most harm. The last test
//! leaves the timing to chance, for the gaps nobody has thought of.

use super::*;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

const AUDIO: usize = 40_000;

fn flac(id: u32) -> Vec<u8> {
    let mut audio = Vec::with_capacity(AUDIO);
    while audio.len() < AUDIO {
        audio.extend_from_slice(&id.to_be_bytes());
        audio.extend_from_slice(&u32::try_from(audio.len()).unwrap().to_be_bytes());
    }
    let mut info = vec![0u8; 34];
    info[10..14].copy_from_slice(&[0x0A, 0xC4, 0x42, 0xF0]);
    info[18..22].copy_from_slice(&id.to_be_bytes());
    let title = b"TITLE=embedded";
    let len = u32::try_from(title.len()).unwrap().to_le_bytes();
    let comments = [&[0, 0, 0, 0, 1, 0, 0, 0][..], &len, title].concat();
    let mut out = b"fLaC".to_vec();
    for (kind, body) in [(0u8, &info), (0x80 | 4, &comments)] {
        out.push(kind);
        out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes()[1..]);
        out.extend_from_slice(body);
    }
    out.extend_from_slice(&audio);
    out
}

struct Library {
    dir: tempfile::TempDir,
    root: PathBuf,
    db: Db,
}

impl Library {
    fn new() -> Library {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("music");
        std::fs::create_dir(&root).unwrap();
        let db = Db::open(dir.path().join("m.db")).unwrap();
        Library { dir, root, db }
    }

    fn with(names: &[&str]) -> Library {
        let lib = Library::new();
        for (n, name) in names.iter().enumerate() {
            lib.write(name, u32::try_from(n).unwrap());
        }
        scan_directory(&lib.db, &lib.root).unwrap();
        lib
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.flac"))
    }

    /// Of a file or folder by its whole name, or the root for none.
    fn place(&self, name: &str) -> PathBuf {
        self.root.join(name).components().collect()
    }

    fn write(&self, name: &str, id: u32) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, flac(id)).unwrap();
    }

    /// Another program's connection.
    fn other(&self) -> Db {
        Db::open(self.dir.path().join("m.db")).unwrap()
    }

    fn title(&self, name: &str) -> Option<String> {
        title_of(&self.db, &self.path(name))
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = (self.db.list_tracks().unwrap().iter())
            .map(|t| {
                let name = t.backing_path.strip_prefix(&self.root).unwrap();
                name.with_extension("").to_str().unwrap().to_owned()
            })
            .collect();
        names.sort();
        names
    }
}

fn title_of(db: &Db, path: &Path) -> Option<String> {
    let id = db.get_track_by_path(path).unwrap()?.id;
    let tags = db.get_tags(id).unwrap();
    tags.into_iter()
        .find(|t| t.key.eq_ignore_ascii_case("title"))
        .map(|t| t.value)
}

fn retitle(db: &Db, path: &Path, title: &str) {
    let id = db.get_track_by_path(path).unwrap().unwrap().id;
    db.replace_tags(id, &[Tag::new("title", title, 0)]).unwrap();
}

/// A scan without `--force` leaves a track alone that something else has added and
/// tagged since the scan began (#841).
#[test]
fn a_plain_scan_keeps_a_track_added_since_it_began() {
    let lib = Library::new();
    lib.write("a", 1);
    lib.write("b", 2);
    let (other, path) = (lib.other(), lib.path("a"));
    set_hook(&AFTER_KNOWN_HOOK, move || {
        scan_directory(&other, &path).unwrap();
        retitle(&other, &path, "curated");
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    let opts = ScanOptions {
        jobs: 1,
        progress: Some(ProgressSink::new(move |event| {
            let event = match event {
                ScanProgress::Ingested { path, .. } => path.file_name().unwrap().to_os_string(),
                ScanProgress::Left { .. } => "left".into(),
                _ => return,
            };
            seen.lock().unwrap().push(event);
        })),
        ..ScanOptions::default()
    };
    let stats = scan_directory_with(&lib.db, &lib.root, &opts).unwrap();
    assert_eq!(lib.title("a").as_deref(), Some("curated"));
    assert_eq!(lib.title("b").as_deref(), Some("embedded"));
    assert_eq!((stats.scanned, stats.already_present), (1, 1));
    // Only a file that was written is reported as that.
    let mut events = events.lock().unwrap().clone();
    events.sort();
    assert_eq!(events, ["b.flac", "left"]);
}

/// `--force` asks for the file's own tags, whenever the track came.
#[test]
fn a_forced_scan_replaces_the_tags_of_such_a_track_too() {
    let lib = Library::new();
    lib.write("a", 1);
    let (other, path) = (lib.other(), lib.path("a"));
    set_hook(&AFTER_KNOWN_HOOK, move || {
        scan_directory(&other, &path).unwrap();
        retitle(&other, &path, "curated");
    });
    let opts = ScanOptions {
        force: true,
        ..ScanOptions::default()
    };
    let stats = scan_directory_with(&lib.db, &lib.root, &opts).unwrap();
    assert_eq!(lib.title("a").as_deref(), Some("embedded"));
    assert_eq!((stats.scanned, stats.already_present), (1, 0));
}

/// What the maintenance guide says to do about files that take each other's names: by way of
/// another folder, each keeps its tags.
#[test]
fn renumbered_files_keep_their_tags_by_way_of_another_folder() {
    let lib = Library::with(&["album/1", "album/2", "album/3"]);
    for name in ["album/1", "album/2", "album/3"] {
        retitle(&lib.db, &lib.path(name), name);
    }
    let rename = |from: &str, to: &str| {
        std::fs::create_dir_all(lib.path(to).parent().unwrap()).unwrap();
        std::fs::rename(lib.path(from), lib.path(to)).unwrap();
    };
    rename("album/1", "new/1");
    rename("album/2", "new/2");
    scan_directory(&lib.db, &lib.root).unwrap();
    rename("new/1", "album/2");
    rename("new/2", "album/1");
    scan_directory(&lib.db, &lib.root).unwrap();
    assert_eq!(lib.names(), ["album/1", "album/2", "album/3"]);
    for (name, title) in [("1", "2"), ("2", "1"), ("3", "3")] {
        let title = format!("album/{title}");
        assert_eq!(lib.title(&format!("album/{name}")), Some(title));
    }
}

/// `revalidate` updates tracks and never adds one, so one that was deleted while its
/// file was being read stays deleted (#841).
#[test]
fn a_revalidate_does_not_bring_back_a_deleted_track() {
    let lib = Library::with(&["a", "b"]);
    lib.write("a", 7);
    lib.write("b", 8);
    let (other, path) = (lib.other(), lib.path("a"));
    set_hook(&AFTER_KNOWN_HOOK, move || {
        let id = other.get_track_by_path(&path).unwrap().unwrap().id;
        other.delete_track(id).unwrap();
    });
    let stats = revalidate(&lib.db, &lib.root).unwrap();
    assert_eq!(lib.names(), ["b"]);
    assert_eq!((stats.updated, stats.failed, stats.raced), (1, 0, 0));
}

/// What a pass read of a file is not stored once the file is another. A second scan can
/// have stored that one by then, and the first would put its older sizes back.
#[test]
fn what_was_read_of_a_file_replaced_since_is_not_stored() {
    for force in [false, true] {
        let lib = Library::with(&["a"]);
        retitle(&lib.db, &lib.path("a"), "curated");
        lib.write("a", 7);
        let path = lib.path("a");
        set_hook(&DURING_INGEST_HOOK, move || {
            std::fs::write(&path, [&flac(8)[..], &[0; 100]].concat()).unwrap();
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        let opts = ScanOptions {
            force,
            progress: Some(ProgressSink::new(move |event| match event {
                ScanProgress::Failed { done, total } => seen.lock().unwrap().push((done, total)),
                ScanProgress::Ingested { .. } => panic!("stored"),
                _ => {}
            })),
            ..ScanOptions::default()
        };
        let before = lib.db.list_tracks().unwrap();
        let (stored, raced) = if force {
            let stats = scan_directory_with(&lib.db, &lib.root, &opts).unwrap();
            (stats.scanned, stats.raced)
        } else {
            let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
            (stats.updated, stats.raced)
        };
        clear_hook(&DURING_INGEST_HOOK);
        assert_eq!((stored, raced), (0, 1), "force: {force}");
        assert_eq!(*events.lock().unwrap(), [(1, 1)]);
        assert_eq!(lib.db.list_tracks().unwrap(), before);
        assert_eq!(lib.title("a").as_deref(), Some("curated"));
        // The next pass takes it up.
        assert_eq!(revalidate(&lib.db, &lib.root).unwrap().updated, 1);
    }
}

/// A revalidate decides which files are new versions of their songs before it reads them for
/// the update. A file that is another one by then was not decided on.
#[test]
fn a_file_replaced_since_it_was_decided_on_is_not_stored() {
    let lib = Library::with(&["a", "b"]);
    lib.write("b", 7);
    let (a, b) = (lib.path("a"), lib.path("b"));
    set_hook(&AFTER_DISTRUST_HOOK, move || {
        std::fs::copy(&a, &b).unwrap();
    });
    let before = lib.db.list_tracks().unwrap();
    let stats = revalidate(&lib.db, &lib.root).unwrap();
    clear_hook(&AFTER_DISTRUST_HOOK);
    assert_eq!((stats.updated, stats.failed, stats.raced), (0, 0, 1));
    assert_eq!(lib.db.list_tracks().unwrap(), before);

    // The next pass decides on the one that is there now.
    let stats = revalidate(&lib.db, &lib.root).unwrap();
    assert_eq!((stats.updated, stats.failed, stats.raced), (0, 1, 0));
    assert_eq!(lib.db.list_tracks().unwrap(), before);
}

/// A file that could not be read when it was checked, and then can be, is not known to be the
/// song of its track. What it had may be that of a track whose file is gone, so none is
/// pruned either.
#[test]
fn a_file_that_could_not_be_checked_is_not_stored_and_nothing_is_pruned() {
    let lib = Library::with(&["a", "b", "c"]);
    std::fs::rename(lib.path("a"), lib.path("b")).unwrap();
    let b = lib.path("b");
    set_checksum_fault(&b, true);
    set_hook(&AFTER_DISTRUST_HOOK, move || set_checksum_fault(&b, false));
    let before = lib.db.list_tracks().unwrap();
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    clear_hook(&AFTER_DISTRUST_HOOK);
    assert_eq!((stats.updated, stats.failed, stats.pruned), (0, 1, 0));
    assert_eq!(lib.db.list_tracks().unwrap(), before);

    // Once it can be read, it is known to be another song.
    let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    assert_eq!((stats.updated, stats.failed, stats.pruned), (0, 1, 0));
    assert_eq!(lib.db.list_tracks().unwrap(), before);
}

/// What is renamed over a file between the look at it and its update is not known to be the
/// song of a track whose file is gone by then, whether or not the first look succeeded.
#[test]
fn nothing_is_pruned_if_a_file_changed_since_it_was_decided_on() {
    for unread in [false, true] {
        let lib = Library::with(&["a", "b", "c"]);
        let (a, b) = (lib.path("a"), lib.path("b"));
        if unread {
            std::fs::rename(&a, &b).unwrap();
        } else {
            lib.write("b", 7);
        }
        set_checksum_fault(&b, unread);
        set_hook(&AFTER_DISTRUST_HOOK, move || {
            set_checksum_fault(&b, false);
            if unread {
                std::fs::File::open(&b)
                    .unwrap()
                    .set_modified(std::time::UNIX_EPOCH)
                    .unwrap();
            } else {
                std::fs::rename(&a, &b).unwrap();
            }
        });
        let before = lib.db.list_tracks().unwrap();
        let opts = ScanOptions {
            prune: true,
            ..ScanOptions::default()
        };
        let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
        clear_hook(&AFTER_DISTRUST_HOOK);
        let did = (stats.updated, stats.failed, stats.raced, stats.pruned);
        assert_eq!(did, (0, 0, 1, 0), "unread: {unread}");
        assert_eq!(lib.db.list_tracks().unwrap(), before);
        // The next run finds that it is the song of the other track.
        let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
        assert_eq!((stats.updated, stats.failed, stats.pruned), (0, 1, 0));
    }
}

/// A file that is refused is not read again, but what is renamed over it meanwhile may be a
/// missing file all the same.
#[test]
fn nothing_is_pruned_if_a_refused_file_changed_since_it_was_decided_on() {
    for (refused, unread) in [
        (SkipReason::Distrusted, false),
        (SkipReason::PossiblyMoved, true),
    ] {
        let lib = Library::with(&["a", "b", "c"]);
        let (a, b, c) = (lib.path("a"), lib.path("b"), lib.path("c"));
        // They can have been written within one tick of the clock.
        for (n, path) in (1..).zip([&a, &b, &c]) {
            let file = std::fs::File::options().append(true).open(path).unwrap();
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(n);
            file.set_modified(time).unwrap();
        }
        assert_eq!(revalidate(&lib.db, &lib.root).unwrap().updated, 3);
        std::fs::rename(&a, &b).unwrap();
        lib.write("a", 7);
        set_checksum_fault(&b, unread);
        let over = a.clone();
        set_hook(&AFTER_DISTRUST_HOOK, move || {
            std::fs::rename(&c, &over).unwrap();
        });
        let before = lib.db.list_tracks().unwrap();
        let opts = ScanOptions {
            prune: true,
            ..ScanOptions::default()
        };
        let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
        clear_hook(&AFTER_DISTRUST_HOOK);
        set_checksum_fault(&b, false);
        let did = (stats.updated, stats.failed, stats.missing, stats.pruned);
        assert_eq!(did, (0, 2, 1, 0), "{refused:?}");
        assert_eq!(lib.db.list_tracks().unwrap(), before);
    }
}

/// A pass says once how many tracks were kept or refused, and what to do. One with none of
/// them does not say it of 0.
#[test]
fn how_many_tracks_were_kept_or_refused_is_said_only_if_there_are_any() {
    use crate::warn_limit::log_capture::{install, messages_containing};
    install();
    // No other test has as many, and all of them share what is captured.
    let names: Vec<String> = (0..29).map(|n| format!("old/{n}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let lib = Library::with(&names);
    lib.write("stays", 99);
    scan_directory(&lib.db, &lib.root).unwrap();
    let mut opts = ScanOptions {
        prune: true,
        prune_recursive: true,
        ..ScanOptions::default()
    };
    revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    std::fs::rename(lib.place("old"), lib.place("new")).unwrap();
    for follow_symlinks in [false, true] {
        opts.follow_symlinks = follow_symlinks;
        let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
        assert_eq!((stats.missing, stats.pruned), (29, 0));
    }
    let said = messages_containing("29 track(s) were kept because their files may have moved");
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].contains("run `musefs scan`, and"), "{said:?}");
    assert!(
        said[1].contains("run `musefs scan` without --follow-symlinks, and"),
        "{said:?}"
    );
    for none in [
        "0 track(s) were kept because their files may have moved",
        "0 track(s) were not updated, because",
    ] {
        let said = messages_containing(none);
        assert!(!said.iter().any(|line| line.starts_with(none)), "{said:?}");
    }
}

/// One that is replaced by a file that musefs does not serve has changed as well. A prune
/// does not go by that before the next run has looked at it.
#[test]
fn a_file_replaced_by_a_refused_one_since_it_was_decided_on_keeps_its_track() {
    let wav = |id: &[u8], sample: u8| {
        let mut wav = [id, b"\x28\0\0\0WAVEfmt \x10\0\0\0"].concat();
        wav.extend([1, 0, 1, 0, 0x44, 0xAC, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0]);
        wav.extend(b"data\x04\0\0\0");
        wav.extend([sample; 4]);
        wav
    };
    let lib = Library::with(&["a"]);
    let song = lib.root.join("song.wav");
    std::fs::write(&song, wav(b"RIFF", 1)).unwrap();
    scan_directory(&lib.db, &lib.root).unwrap();
    std::fs::write(&song, [&wav(b"RIFF", 2)[..], &[0; 8]].concat()).unwrap();
    let refused = [&wav(b"RF64", 2)[..], &[0; 20]].concat();
    set_hook(&AFTER_DISTRUST_HOOK, move || {
        std::fs::write(&song, &refused).unwrap();
    });
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    clear_hook(&AFTER_DISTRUST_HOOK);
    assert_eq!((stats.failed, stats.raced, stats.pruned), (0, 1, 0));
    let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    assert_eq!((stats.failed, stats.raced, stats.pruned), (1, 0, 1));
}

/// The pass over one target can prune the track that would be the evidence in the next, since
/// nothing is worked out across targets. A preview of both foresees that.
#[test]
fn a_preview_leaves_out_the_tracks_that_an_earlier_target_would_prune() {
    let lib = Library::with(&["one/a", "one/b", "two/c", "two/d"]);
    std::fs::rename(lib.path("one/a"), lib.path("two/c")).unwrap();
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let targets = [lib.place("one"), lib.place("two")];
    let mut before = Previewed::default();
    let told = targets.each_ref().map(|target| {
        preview_prune(&lib.db, target, &opts, &mut before)
            .unwrap()
            .0
    });
    let done = targets
        .each_ref()
        .map(|target| revalidate_with(&lib.db, target, &opts).unwrap());
    assert_eq!(told, done);
    assert_eq!((done[0].pruned, done[1].updated), (1, 1));
}

/// The run says how many tracks it refused, and what to do about it.
#[test]
fn a_revalidate_says_how_to_settle_what_it_refused() {
    crate::warn_limit::log_capture::install();
    // A number that no other test refuses, since they share the log.
    let names: Vec<String> = (0..23).map(|n| n.to_string()).collect();
    let lib = Library::with(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let aside = lib.path("aside");
    std::fs::rename(lib.path("0"), &aside).unwrap();
    for pair in names.windows(2) {
        std::fs::rename(lib.path(&pair[1]), lib.path(&pair[0])).unwrap();
    }
    std::fs::rename(&aside, lib.path("22")).unwrap();
    assert_eq!(revalidate(&lib.db, &lib.root).unwrap().failed, 23);
    let said = crate::warn_limit::log_capture::messages_containing("23 track(s) were not updated");
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("musefs scan --force"), "{said:?}");
}

/// The file that a track moves to, or that a new track is for, is looked at again as well,
/// whenever it is that it was replaced. The track of the other file keeps its own tags.
#[test]
fn a_file_replaced_since_it_was_read_gets_no_track() {
    for (hook, moved, full) in [
        (&DURING_INGEST_HOOK, false, false),
        (&DURING_INGEST_HOOK, true, false),
        (&AFTER_MISSING_HOOK, false, false),
        (&AFTER_MISSING_HOOK, true, false),
        (&DURING_FULL_HASH_HOOK, true, true),
    ] {
        let lib = Library::new();
        lib.write("a", 1);
        let first = ScanOptions {
            checksum: [ChecksumTier::Fingerprint, ChecksumTier::Full][usize::from(full)],
            ..ScanOptions::default()
        };
        scan_directory_with(&lib.db, &lib.root, &first).unwrap();
        retitle(&lib.db, &lib.path("a"), "curated");
        let before = lib.db.list_tracks().unwrap();
        if moved {
            std::fs::rename(lib.path("a"), lib.path("b")).unwrap();
        } else {
            lib.write("b", 2);
        }
        let path = lib.path("b");
        set_hook(hook, move || {
            std::fs::write(&path, [&flac(8)[..], &[0; 100]].concat()).unwrap();
        });
        let stats = scan_directory_with(&lib.db, &lib.root, &ScanOptions::default()).unwrap();
        clear_hook(hook);
        assert_eq!((stats.scanned, stats.raced), (0, 1), "{moved}, {full}");
        assert_eq!(lib.db.list_tracks().unwrap(), before);
        assert_eq!(lib.title("a").as_deref(), Some("curated"));
        // The next scan finds what is there now, and that is another song.
        assert_eq!(scan_directory(&lib.db, &lib.root).unwrap().scanned, 1);
        assert_eq!(lib.names(), ["a", "b"]);
        assert_eq!(lib.title("b").as_deref(), Some("embedded"));
    }
}

/// What has taken the place of a file that is to be hashed is not waited for. Nothing else
/// could write to the store until someone writes to the FIFO.
#[test]
fn a_fifo_in_place_of_a_moved_file_does_not_hold_the_store() {
    let lib = Library::new();
    lib.write("a", 1);
    let first = ScanOptions {
        checksum: ChecksumTier::Full,
        ..ScanOptions::default()
    };
    scan_directory_with(&lib.db, &lib.root, &first).unwrap();
    let before = lib.db.list_tracks().unwrap();
    std::fs::rename(lib.path("a"), lib.path("b")).unwrap();
    let fifo = lib.path("b");
    let (opened, hung) = (Arc::new(AtomicBool::new(false)), fifo.clone());
    let done = Arc::clone(&opened);
    set_hook(&AFTER_MISSING_HOOK, move || {
        std::fs::remove_file(&fifo).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        // So that a scan that waits for it ends, and the test with it.
        let (fifo, opened) = (hung.clone(), Arc::clone(&opened));
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(5));
            if !opened.load(Ordering::Relaxed) {
                drop(std::fs::OpenOptions::new().write(true).open(fifo));
            }
        });
    });
    let started = std::time::Instant::now();
    let stats = scan_directory_with(&lib.db, &lib.root, &ScanOptions::default()).unwrap();
    done.store(true, Ordering::Relaxed);
    clear_hook(&AFTER_MISSING_HOOK);
    assert!(started.elapsed() < std::time::Duration::from_secs(4));
    assert_eq!((stats.scanned, stats.raced), (0, 1));
    assert_eq!(lib.db.list_tracks().unwrap(), before);
}

/// `scan --force` reads a file that has not changed too, and it can do so until the tags
/// that it read are written.
#[test]
fn a_forced_scan_keeps_the_tags_of_a_file_replaced_since_it_was_read() {
    let lib = Library::with(&["a"]);
    retitle(&lib.db, &lib.path("a"), "curated");
    let (path, before) = (lib.path("a"), lib.db.list_tracks().unwrap());
    set_hook(&DURING_INGEST_HOOK, move || {
        std::fs::write(&path, [&flac(8)[..], &[0; 100]].concat()).unwrap();
    });
    let opts = ScanOptions {
        force: true,
        ..ScanOptions::default()
    };
    let stats = scan_directory_with(&lib.db, &lib.root, &opts).unwrap();
    clear_hook(&DURING_INGEST_HOOK);
    assert_eq!((stats.scanned, stats.raced), (0, 1));
    assert_eq!(lib.db.list_tracks().unwrap(), before);
    assert_eq!(lib.title("a").as_deref(), Some("curated"));
}

/// Nor is one that was stamped anew, which does not count as a change of what is served.
#[test]
fn a_prune_keeps_a_track_that_was_restamped_since_it_began() {
    let lib = Library::with(&["a", "b"]);
    std::fs::remove_file(lib.path("a")).unwrap();
    let id = lib
        .db
        .get_track_by_path(&lib.path("a"))
        .unwrap()
        .unwrap()
        .id;
    let version = |db: &Db| db.get_track(id).unwrap().unwrap().content_version;
    let (store, before) = (lib.other(), version(&lib.db));
    set_hook(&AFTER_KNOWN_HOOK, move || {
        let sql = rusqlite::Connection::open(store.path().unwrap()).unwrap();
        let sql = sql.execute(
            "UPDATE tracks SET backing_ctime_ns = backing_ctime_ns + 1 WHERE id = ?1",
            [id],
        );
        assert_eq!(sql.unwrap(), 1);
    });
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let pruned = || revalidate_with(&lib.db, &lib.root, &opts).unwrap().pruned;
    assert_eq!(pruned(), 0);
    clear_hook(&AFTER_KNOWN_HOOK);
    assert_eq!(version(&lib.db), before, "the store does not count it");
    assert_eq!(pruned(), 1);
}

/// A track that is tagged while a prune still reads the other files is not the one that the
/// prune found without a file.
#[test]
fn a_prune_keeps_a_track_that_was_tagged_since_it_began() {
    let lib = Library::with(&["a", "b", "c"]);
    std::fs::remove_file(lib.path("a")).unwrap();
    std::fs::remove_file(lib.path("b")).unwrap();
    let (other, path) = (lib.other(), lib.path("a"));
    set_hook(&AFTER_KNOWN_HOOK, move || retitle(&other, &path, "curated"));
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    assert_eq!(
        revalidate_with(&lib.db, &lib.root, &opts).unwrap().pruned,
        1
    );
    clear_hook(&AFTER_KNOWN_HOOK);
    assert_eq!(lib.names(), ["a", "c"]);
    assert_eq!(lib.title("a").as_deref(), Some("curated"));
    // It is as the next one finds it.
    assert_eq!(
        revalidate_with(&lib.db, &lib.root, &opts).unwrap().pruned,
        1
    );
    assert_eq!(lib.names(), ["c"]);
}

/// A drive that is a target by itself has the protection of one, also in the pass it shares
/// with the library around it. Only `--confirm` says that it is there.
#[test]
fn a_nested_target_without_any_of_its_files_is_kept() {
    for (confirmed, nested, kept) in [
        (false, &["usb"][..], 2),
        (false, &["usb/x", "usb"], 2),
        (false, &["usb/x"], 1),
        (false, &[], 0),
        (true, &["usb"], 0),
    ] {
        let lib = Library::with(&["here", "usb/a", "usb/x/b"]);
        for name in ["usb/a", "usb/x/b"] {
            std::fs::remove_file(lib.path(name)).unwrap();
        }
        // Not hidden, so it passes for storage that is there.
        for name in ["usb/leftover", "usb/x/leftover"] {
            std::fs::write(lib.root.join(name), b"").unwrap();
        }
        let opts = ScanOptions {
            prune: true,
            prune_confirmed: confirmed,
            nested: nested.iter().map(|name| lib.root.join(name)).collect(),
            ..ScanOptions::default()
        };
        let (preview, _) =
            preview_prune(&lib.db, &lib.root, &opts, &mut Previewed::default()).unwrap();
        let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
        assert_eq!((stats.kept, stats.pruned), (kept, 2 - kept), "{nested:?}");
        assert_eq!((preview.kept, preview.pruned), (kept, 2 - kept));
        assert_eq!(lib.names().len(), 1 + usize_from(kept));
    }
}

/// Whether the target is a folder is not asked of the drive, which can go at any time and
/// take the folder with it. `--recursive` alone does not say that it was deleted.
#[test]
fn a_nested_target_that_goes_during_the_prune_is_kept() {
    for (confirmed, kept) in [(false, 1), (true, 0)] {
        let lib = Library::with(&["here", "usb/a"]);
        let (usb, away) = (lib.root.join("usb"), lib.dir.path().join("away"));
        let nested = vec![usb.clone()];
        set_hook(&AFTER_KNOWN_HOOK, move || {
            std::fs::rename(&usb, &away).unwrap();
        });
        let opts = ScanOptions {
            prune: true,
            prune_recursive: true,
            prune_confirmed: confirmed,
            nested,
            ..ScanOptions::default()
        };
        let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
        clear_hook(&AFTER_KNOWN_HOOK);
        assert_eq!((stats.kept, stats.pruned), (kept, 1 - kept));
    }
}

/// A root that was resolved before the pass is the one that the pass is over, or none is.
#[test]
fn a_root_that_leads_elsewhere_by_now_is_left_alone() {
    let lib = Library::with(&["a", "b"]);
    std::fs::remove_file(lib.path("a")).unwrap();
    let link = lib.dir.path().join("link");
    std::os::unix::fs::symlink(&lib.root, &link).unwrap();
    let mut opts = ScanOptions {
        prune: true,
        root_resolved: true,
        ..ScanOptions::default()
    };
    let refused = revalidate_with(&lib.db, &link, &opts).unwrap_err();
    assert!(refused.to_string().contains("nothing was done there"));
    assert_eq!(lib.names(), ["a", "b"]);
    // Given as a link in the first place it is followed, as ever.
    opts.root_resolved = false;
    let (preview, _) = preview_prune(&lib.db, &link, &opts, &mut Previewed::default()).unwrap();
    assert_eq!(preview.pruned, 1);
    opts.root_resolved = true;
    assert_eq!(
        revalidate_with(&lib.db, &lib.root, &opts).unwrap().pruned,
        1
    );
}

/// The same goes for the targets inside it. What a link in place of one leads to is not what
/// was named, and says nothing of the track that is stored for it.
#[test]
fn a_nested_target_that_leads_elsewhere_by_now_is_left_alone() {
    for nested in ["usb", "usb/a.flac"] {
        let lib = Library::with(&["here", "gone", "usb/a"]);
        std::fs::remove_file(lib.path("gone")).unwrap();
        // Refused, and so a reason to prune.
        let other = lib.dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("a.flac"), b"OggS").unwrap();
        let target = lib.root.join(nested);
        std::fs::rename(&target, lib.dir.path().join("away")).unwrap();
        let instead = if nested == "usb" {
            other
        } else {
            other.join("a.flac")
        };
        std::os::unix::fs::symlink(instead, &target).unwrap();
        let opts = ScanOptions {
            prune: true,
            nested: vec![target],
            ..ScanOptions::default()
        };
        let preview = preview_prune(&lib.db, &lib.root, &opts, &mut Previewed::default());
        let refused = revalidate_with(&lib.db, &lib.root, &opts).unwrap_err();
        assert!(refused.to_string().contains("nothing was done there"));
        assert_eq!(preview.unwrap_err().to_string(), refused.to_string());
        assert_eq!(lib.names(), ["gone", "here", "usb/a"]);
    }
}

/// What is excluded is not looked at. So it is no sign that a drive is there, of the library
/// or of a target inside it, and its own track stays whatever is asked for.
#[test]
fn an_excluded_file_does_not_show_that_a_drive_is_there() {
    for (names, nested) in [
        (["usb/keep", "usb/gone"].as_slice(), None),
        (&["here", "usb/keep", "usb/gone"], Some("usb")),
    ] {
        let lib = Library::with(names);
        std::fs::remove_file(lib.path("usb/gone")).unwrap();
        let mut opts = ScanOptions {
            prune: true,
            prune_recursive: true,
            nested: nested.iter().map(|name| lib.place(name)).collect(),
            exclude: Exclusions::new(&["keep.flac".into()]).unwrap(),
            ..ScanOptions::default()
        };
        match revalidate_with(&lib.db, &lib.root, &opts) {
            Ok(stats) => assert_eq!((stats.pruned, stats.kept, nested), (0, 1, Some("usb"))),
            Err(e) => assert!(nested.is_none() && e.to_string().contains("none of"), "{e}"),
        }
        assert_eq!(lib.names().len(), names.len());

        std::fs::remove_file(lib.path("usb/keep")).unwrap();
        opts.prune_confirmed = true;
        let pruned = revalidate_with(&lib.db, &lib.root, &opts).unwrap().pruned;
        assert_eq!(pruned, 1);
        assert!(lib.names().contains(&"usb/keep".to_owned()));
    }
}

/// The pass begins before it goes through the folders, which can take long.
#[test]
fn a_prune_keeps_a_track_tagged_during_the_walk() {
    for tagged in [false, true] {
        let lib = Library::with(&["gone", "here"]);
        std::fs::remove_file(lib.path("gone")).unwrap();
        let (other, path) = (std::sync::Mutex::new(lib.other()), lib.path("gone"));
        let walked = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&walked);
        let opts = ScanOptions {
            prune: true,
            progress: Some(ProgressSink::new(move |event| {
                if let ScanProgress::Discovered { .. } = event {
                    seen.fetch_add(1, Ordering::Relaxed);
                    if tagged {
                        retitle(&other.lock().unwrap(), &path, "curated");
                    }
                }
            })),
            ..ScanOptions::default()
        };
        let pruned = revalidate_with(&lib.db, &lib.root, &opts).unwrap().pruned;
        assert_ne!(walked.load(Ordering::Relaxed), 0);
        assert_eq!(pruned, u64::from(!tagged));
        assert_eq!(lib.title("gone").as_deref(), tagged.then_some("curated"));
    }
}

/// A file that is refused is so at its own place, and not where a link leads by the time
/// that its track is to be deleted.
#[test]
fn a_refused_file_behind_a_link_by_now_keeps_its_track() {
    for linked in [None, Some("b"), Some("b/odd.wav"), Some("")] {
        let lib = Library::with(&["a"]);
        let wav = lib.root.join("b/odd.wav");
        let chunk = |id: &[u8], body: &[u8]| {
            let len = u32::try_from(body.len()).unwrap().to_le_bytes();
            [id, &len, body].concat()
        };
        let fmt = b"\x01\0\x01\0\x44\xAC\0\0\x88\x58\x01\0\x02\0\x10\0";
        let body = [
            &b"WAVE"[..],
            &chunk(b"fmt ", fmt),
            &chunk(b"data", &[7; 64]),
        ]
        .concat();
        std::fs::create_dir(lib.root.join("b")).unwrap();
        std::fs::write(&wav, chunk(b"RIFF", &body)).unwrap();
        scan_directory(&lib.db, &lib.root).unwrap();
        std::fs::write(&wav, chunk(b"RF64", &body)).unwrap();
        if let Some(linked) = linked {
            let (path, away) = (lib.place(linked), lib.dir.path().join("away"));
            set_hook(&BEFORE_PRUNE_REFUSED_HOOK, move || {
                std::fs::rename(&path, &away).unwrap();
                std::os::unix::fs::symlink(&away, &path).unwrap();
            });
        }
        let opts = ScanOptions {
            prune: true,
            prune_confirmed: true,
            ..ScanOptions::default()
        };
        let pruned = revalidate_with(&lib.db, &lib.root, &opts).unwrap().pruned;
        clear_hook(&BEFORE_PRUNE_REFUSED_HOOK);
        assert_eq!(pruned, u64::from(linked.is_none()), "{linked:?}");
    }
}

/// A file that cannot be looked at does not show that the drive is there.
#[test]
fn a_nested_target_with_only_a_file_out_of_reach_is_kept() {
    let lib = Library::with(&["here", "usb/a", "usb/x/b"]);
    std::fs::remove_file(lib.path("usb/a")).unwrap();
    let Some(locked) = Locked::new(vec![lib.root.join("usb/x")]) else {
        return;
    };
    let opts = ScanOptions {
        prune: true,
        nested: vec![lib.root.join("usb")],
        ..ScanOptions::default()
    };
    let preview = preview_prune(&lib.db, &lib.root, &opts, &mut Previewed::default());
    let stats = revalidate_with(&lib.db, &lib.root, &opts);
    drop(locked);
    let (preview, stats) = (preview.unwrap().0, stats.unwrap());
    assert_eq!((stats.kept, stats.pruned), (1, 0));
    assert_eq!((preview.kept, preview.pruned), (1, 0));
    assert_eq!(lib.names().len(), 3);
}

/// Folders that nothing can be read of until this is dropped.
struct Locked(Vec<PathBuf>);

impl Locked {
    /// `None` for root, which reads everything.
    fn new(folders: Vec<PathBuf>) -> Option<Locked> {
        let locked = Locked(folders);
        locked.set(0o000);
        let closed = (locked.0.iter()).all(|folder| std::fs::read_dir(folder).is_err());
        closed.then_some(locked)
    }

    fn set(&self, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        for folder in &self.0 {
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        self.set(0o755);
    }
}

/// One file left is enough to show that the drive is there.
#[test]
fn a_nested_target_with_one_of_its_files_is_pruned() {
    let lib = Library::with(&["here", "usb/a", "usb/b"]);
    std::fs::remove_file(lib.path("usb/a")).unwrap();
    let opts = ScanOptions {
        prune: true,
        nested: vec![lib.root.join("usb")],
        ..ScanOptions::default()
    };
    assert_eq!(
        revalidate_with(&lib.db, &lib.root, &opts).unwrap().pruned,
        1
    );
    assert_eq!(lib.names(), ["here", "usb/b"]);
}

/// Pictures that nothing uses are looked for with a folder. For a single file it is done
/// only where something was deleted: a plugin can give a thousand of them.
#[test]
fn a_file_target_looks_for_unused_pictures_only_after_a_delete() {
    let lib = Library::with(&["a", "b"]);
    let picture = |n: u8| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.resize(40, n);
        lib.db.upsert_art(&musefs_db::NewArt { data }).unwrap()
    };
    let there = |id| lib.db.get_art(id).unwrap().is_some();
    let opts = ScanOptions {
        prune: true,
        prune_confirmed: true,
        ..ScanOptions::default()
    };
    let first = picture(1);
    revalidate_with(&lib.db, &lib.path("a"), &opts).unwrap();
    assert!(there(first));
    revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    assert!(!there(first));
}

/// Nothing can write between a scan's look at a row and its own write, so the scan is
/// not turned away by the store for having looked first (#855).
#[test]
fn a_scan_holds_the_write_lock_from_its_first_look() {
    let lib = Library::with(&["a"]);
    lib.write("b", 2);
    let other = rusqlite::Connection::open(lib.dir.path().join("m.db")).unwrap();
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    let locked = Arc::new(AtomicBool::new(false));
    let saw = Arc::clone(&locked);
    set_hook(&DURING_INGEST_HOOK, move || {
        let wrote = other.execute("UPDATE tracks SET updated_at = updated_at + 1", []);
        saw.store(wrote.is_err(), Ordering::Relaxed);
    });
    scan_directory(&lib.db, &lib.root).unwrap();
    assert!(locked.load(Ordering::Relaxed));
    assert_eq!(lib.names(), ["a", "b"]);
}

/// A file that has come back while its copy was being hashed keeps its track, and the
/// copy gets one of its own (#842).
#[test]
fn a_move_is_not_recognised_once_the_old_file_is_back() {
    let lib = Library::with(&["a"]);
    let opts = ScanOptions {
        checksum: ChecksumTier::Full,
        ..ScanOptions::default()
    };
    revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    retitle(&lib.db, &lib.path("a"), "curated");
    let (old, new) = (lib.path("a"), lib.path("moved"));
    std::fs::rename(&old, &new).unwrap();
    set_hook(&DURING_FULL_HASH_HOOK, move || {
        std::fs::copy(&new, &old).unwrap();
    });
    // The confirm hashes on the thread that writes, which is the one with the hook.
    scan_directory(&lib.db, &lib.root).unwrap();
    assert_eq!(lib.names(), ["a", "moved"]);
    assert_eq!(lib.title("a").as_deref(), Some("curated"));
    assert_eq!(lib.title("moved").as_deref(), Some("embedded"));
}

/// A store that cannot be written to is no fault of the file at hand: the scan stops, and
/// says so (#662).
#[test]
fn a_store_that_breaks_stops_the_scan() {
    let lib = Library::with(&["a"]);
    lib.write("b", 2);
    lib.write("c", 3);
    let other = rusqlite::Connection::open(lib.dir.path().join("m.db")).unwrap();
    set_hook(&AFTER_KNOWN_HOOK, move || {
        other.execute_batch("DROP TABLE structural_blocks").unwrap();
    });
    let error = scan_directory(&lib.db, &lib.root).unwrap_err();
    assert!(error.to_string().contains("structural_blocks"), "{error}");
    assert_eq!(lib.names(), ["a"]);
}

/// A file can turn out to have moved only once the scan has the store: the old one went in
/// that moment. It takes a hash to tell, and others can write while that is worked out
/// (#876).
#[test]
fn a_move_seen_late_is_confirmed_without_the_write_lock() {
    let lib = Library::with(&["a"]);
    let full = ScanOptions {
        checksum: ChecksumTier::Full,
        ..ScanOptions::default()
    };
    revalidate_with(&lib.db, &lib.root, &full).unwrap();
    retitle(&lib.db, &lib.path("a"), "curated");
    std::fs::copy(lib.path("a"), lib.path("moved")).unwrap();
    let old = lib.path("a");
    set_hook(&DURING_INGEST_HOOK, move || {
        let _ = std::fs::remove_file(&old);
    });
    let other = rusqlite::Connection::open(lib.dir.path().join("m.db")).unwrap();
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&writes);
    set_hook(&DURING_FULL_HASH_HOOK, move || {
        let wrote = other.execute("UPDATE tracks SET updated_at = updated_at + 1", []);
        seen.lock().unwrap().push(wrote.is_ok());
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let reported = Arc::clone(&events);
    let opts = ScanOptions {
        progress: Some(ProgressSink::new(move |event| {
            if let ScanProgress::Ingested { done, total, .. } = event {
                reported.lock().unwrap().push((done, total));
            }
        })),
        // Of the smallest budget: what waits for its hash keeps its place in it.
        batch_bytes: 1,
        ..ScanOptions::default()
    };
    let stats = scan_directory_with(&lib.db, &lib.root, &opts).unwrap();
    clear_hook(&DURING_INGEST_HOOK);
    clear_hook(&DURING_FULL_HASH_HOOK);
    assert_eq!(*writes.lock().unwrap(), [true]);
    assert_eq!((stats.scanned, stats.failed), (1, 0));
    assert_eq!(*events.lock().unwrap(), [(1, 1)]);
    assert_eq!(lib.names(), ["moved"]);
    assert_eq!(lib.title("moved").as_deref(), Some("curated"));
}

/// A prune deletes nothing outside its target, whatever a link in it leads to (#840).
#[test]
fn a_prune_does_not_follow_a_link_out_of_its_target() {
    let lib = Library::with(&["a"]);
    let outside = lib.dir.path().canonicalize().unwrap().join("other");
    std::fs::create_dir(&outside).unwrap();
    let wav = outside.join("o.wav");
    let chunk = |id: &[u8], body: &[u8]| {
        let len = u32::try_from(body.len()).unwrap().to_le_bytes();
        [id, &len, body].concat()
    };
    let fmt = chunk(
        b"fmt ",
        b"\x01\0\x01\0\x44\xAC\0\0\x88\x58\x01\0\x02\0\x10\0",
    );
    let body = [&b"WAVE"[..], &fmt, &chunk(b"data", &[7; 64])].concat();
    std::fs::write(&wav, chunk(b"RIFF", &body)).unwrap();
    scan_directory(&lib.db, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, lib.root.join("link")).unwrap();
    std::fs::write(&wav, chunk(b"RF64", &body)).unwrap();

    let opts = ScanOptions {
        prune: true,
        follow_symlinks: true,
        ..ScanOptions::default()
    };
    let (_, listed) = preview_prune(&lib.db, &lib.root, &opts, &mut Previewed::default()).unwrap();
    assert_eq!(listed, []);
    let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    assert_eq!(stats.pruned, 0);
    assert!(lib.db.get_track_by_path(&wav).unwrap().is_some());
    // It is the target's own that go.
    assert_eq!(revalidate_with(&lib.db, &outside, &opts).unwrap().pruned, 1);
}

/// Previews of roots that a link connects say what the prunes would, one after the other.
#[test]
fn a_preview_goes_on_from_the_ones_before_it() {
    for order in [[0, 1], [1, 0]] {
        let lib = Library::with(&["b/changed", "b/same", "b/gone"]);
        let roots = ["a", "b"].map(|name| lib.root.join(name));
        std::fs::create_dir(&roots[0]).unwrap();
        lib.write("a/own", 9);
        scan_directory(&lib.db, &lib.root).unwrap();
        std::os::unix::fs::symlink(&roots[1], roots[0].join("link")).unwrap();
        lib.write("b/changed", 7);
        std::fs::remove_file(lib.path("b/gone")).unwrap();
        // Refused, with a track from before it was: it is only there to be pruned once.
        let wav = lib.root.join("b/odd.wav");
        let chunk = |id: &[u8], body: &[u8]| {
            let len = u32::try_from(body.len()).unwrap().to_le_bytes();
            [id, &len, body].concat()
        };
        let fmt = chunk(
            b"fmt ",
            b"\x01\0\x01\0\x44\xAC\0\0\x88\x58\x01\0\x02\0\x10\0",
        );
        let body = [&b"WAVE"[..], &fmt, &chunk(b"data", &[7; 64])].concat();
        std::fs::write(&wav, chunk(b"RIFF", &body)).unwrap();
        scan_directory(&lib.db, &wav).unwrap();
        std::fs::write(&wav, chunk(b"RF64", &body)).unwrap();

        let reported = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&reported);
        let opts = ScanOptions {
            prune: true,
            follow_symlinks: true,
            progress: Some(ProgressSink::new(move |event| {
                if let ScanProgress::Ingested { .. } = event {
                    seen.fetch_add(1, Ordering::Relaxed);
                }
            })),
            ..ScanOptions::default()
        };
        let mut before = Previewed::default();
        let previews = order.map(|n| {
            preview_prune(&lib.db, &roots[n], &opts, &mut before)
                .unwrap()
                .0
        });
        assert_eq!(reported.load(Ordering::Relaxed), 1, "what it does is shown");
        let real = order.map(|n| revalidate_with(&lib.db, &roots[n], &opts).unwrap());
        assert_eq!(previews, real, "{order:?}");
        assert_eq!((real[0].updated, real[1].updated), (1, 0));
        assert_eq!(real[0].pruned + real[1].pruned, 2);
        assert!(lib.names().contains(&"b/same".to_owned()));
    }
}

/// A prune that refuses a root has stored its updates by then, which a preview of the next
/// root has to know too.
#[test]
fn a_preview_goes_on_from_one_that_was_refused() {
    let lib = Library::with(&["a/gone", "b/changed"]);
    let roots = ["a", "b"].map(|name| lib.root.join(name));
    std::os::unix::fs::symlink(&roots[1], roots[0].join("link")).unwrap();
    lib.write("b/changed", 7);
    std::fs::remove_file(lib.path("a/gone")).unwrap();
    let opts = ScanOptions {
        prune: true,
        follow_symlinks: true,
        ..ScanOptions::default()
    };
    let refused = |result: Result<RevalidateStats>| match result {
        Err(crate::error::CoreError::LibraryMissing { tracks, .. }) => assert_eq!(tracks, 1),
        other => panic!("not refused: {other:?}"),
    };
    let mut before = Previewed::default();
    let mut preview = |root| preview_prune(&lib.db, root, &opts, &mut before).map(|(s, _)| s);
    refused(preview(&roots[0]));
    let previewed = preview(&roots[1]).unwrap();
    refused(revalidate_with(&lib.db, &roots[0], &opts));
    let real = revalidate_with(&lib.db, &roots[1], &opts).unwrap();
    assert_eq!((real.updated, real.unchanged), (0, 1));
    assert_eq!(previewed, real);
}

/// An album whose name begins with a dot shows that its drive is there only if its song can
/// be seen.
#[test]
fn a_dotted_album_that_cannot_be_read_shows_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let lib = Library::with(&["a/...b/1", "a/c", "d"]);
    let album = lib.root.join("a/...b");
    let mode = |mode| {
        std::fs::set_permissions(&album, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    std::fs::remove_file(lib.path("a/c")).unwrap();
    mode(0o000);
    if lib.path("a/...b/1").exists() {
        mode(0o755);
        return; // root reads everything
    }
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let locked = revalidate_with(&lib.db, &lib.root, &opts);
    mode(0o755);
    let locked = locked.unwrap();
    assert_eq!((locked.pruned, locked.kept), (0, 1));
    let open = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
    assert_eq!((open.pruned, open.kept), (1, 0));
}

/// The table that `prune_missing` is held to as well.
#[test]
fn a_prune_deletes_what_the_shared_table_says() {
    let table = include_str!("../../tests/data/prune_cases.json");
    let table: serde_json::Value = serde_json::from_str(table).unwrap();
    let strings = |v: &serde_json::Value| -> Vec<String> {
        let list = v.as_array().map(Vec::as_slice).unwrap_or_default();
        list.iter()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect()
    };
    for case in table["cases"].as_array().unwrap() {
        let what = case["name"].as_str().unwrap();
        let files = strings(&case["files"]);
        let lib = Library::with(&files.iter().map(String::as_str).collect::<Vec<_>>());
        for name in strings(&case["remove"]) {
            let folder = lib.root.join(&name);
            if folder.is_dir() {
                std::fs::remove_dir_all(folder).unwrap();
            } else {
                std::fs::remove_file(lib.path(&name)).unwrap();
            }
        }
        for name in strings(&case["empty"]) {
            std::fs::remove_dir_all(lib.root.join(&name)).unwrap();
            std::fs::create_dir(lib.root.join(&name)).unwrap();
        }
        for name in strings(&case["replaced"]) {
            std::fs::remove_file(lib.path(&name)).unwrap();
            std::fs::create_dir(lib.path(&name)).unwrap();
        }
        for name in strings(&case["dead_link"]) {
            std::fs::remove_file(lib.path(&name)).unwrap();
            std::os::unix::fs::symlink("/nowhere/at/all", lib.path(&name)).unwrap();
        }
        for name in strings(&case["linked"]) {
            let (path, away) = (lib.root.join(&name), lib.dir.path().join("away"));
            let path = if path.is_dir() { path } else { lib.path(&name) };
            std::fs::rename(&path, &away).unwrap();
            std::os::unix::fs::symlink(&away, &path).unwrap();
        }
        for name in strings(&case["leftover"]) {
            std::fs::write(lib.root.join(&name), b"").unwrap();
        }
        let opts = ScanOptions {
            prune: true,
            prune_recursive: case["recursive"] == true,
            prune_confirmed: case["confirm"] == true,
            ..ScanOptions::default()
        };
        let left = strings(&case["left"]);
        let locked = strings(&case["locked"]);
        let Some(locked) = Locked::new(locked.iter().map(|f| lib.root.join(f)).collect()) else {
            continue;
        };
        let preview = preview_prune(&lib.db, &lib.root, &opts, &mut Previewed::default());

        let between = case["between"].as_object();
        if let Some((change, arg)) = between.and_then(|b| b.iter().next()) {
            let (change, other) = (change.clone(), lib.other());
            let of = |name: &serde_json::Value| lib.path(name.as_str().unwrap());
            let folder = arg.as_str().map(|name| lib.place(name));
            let away = lib.dir.path().join("put away");
            let path = of(if arg.is_array() { &arg[0] } else { arg });
            let to = arg.is_array().then(|| of(&arg[1]));
            set_hook(&BEFORE_DELETE_HOOK, move || {
                let sql = rusqlite::Connection::open(other.path().unwrap()).unwrap();
                match change.as_str() {
                    "restore" => std::fs::write(&path, flac(0)).unwrap(),
                    "link" => {
                        std::fs::rename(folder.as_ref().unwrap(), &away).unwrap();
                        std::os::unix::fs::symlink(&away, folder.as_ref().unwrap()).unwrap();
                    }
                    "retag" => retitle(&other, &path, "curated"),
                    "move" => {
                        std::fs::write(to.as_ref().unwrap(), flac(0)).unwrap();
                        let col = |p: &Path| p.as_os_str().as_encoded_bytes().to_vec();
                        let changed = sql.execute(
                            "UPDATE tracks SET backing_path = ?1 WHERE backing_path = ?2",
                            [col(to.as_ref().unwrap()), col(&path)],
                        );
                        assert_eq!(changed.unwrap(), 1);
                    }
                    "restamp" => {
                        let id = other.get_track_by_path(&path).unwrap().unwrap().id;
                        let sql = sql.execute(
                            "UPDATE tracks SET backing_ino = COALESCE(backing_ino, 0) + 1 WHERE id = ?1",
                            [id],
                        );
                        assert_eq!(sql.unwrap(), 1);
                    }
                    other => panic!("{other}?"),
                }
            });
        }
        let ran = revalidate_with(&lib.db, &lib.root, &opts);
        clear_hook(&BEFORE_DELETE_HOOK);
        // What came back or went elsewhere before the deletion is not missing (#954).
        let missing = (lib.db.list_tracks().unwrap().iter())
            .filter(|track| {
                let found = std::fs::symlink_metadata(&track.backing_path);
                found.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
            .count();
        drop(locked);
        if case["refused"] == true {
            for refused in [preview.err(), ran.err()] {
                assert!(
                    matches!(refused, Some(crate::CoreError::LibraryMissing { .. })),
                    "{what}: {refused:?}"
                );
            }
        } else {
            let ran = ran.unwrap();
            let pruned = ran.pruned;
            assert_eq!(usize_from(pruned), files.len() - left.len(), "{what}");
            assert_eq!(usize_from(ran.missing), missing, "{what}");
            if between.is_none() {
                assert_eq!(preview.unwrap().0.pruned, pruned, "{what}: the preview");
            }
        }
        assert_eq!(lib.names(), left, "{what}");
    }
}

/// #954: without a prune too, it is the end of the pass that counts.
#[test]
fn what_comes_back_or_moves_during_a_revalidate_is_not_missing() {
    let lib = Library::new();
    for (n, name) in (0..).zip(["back", "moved", "gone"]) {
        std::fs::write(lib.path(name), flac(n)).unwrap();
    }
    scan_directory(&lib.db, &lib.root).unwrap();
    for name in ["back", "moved", "gone"] {
        std::fs::remove_file(lib.path(name)).unwrap();
    }
    assert_eq!(revalidate(&lib.db, &lib.root).unwrap().missing, 3);
    let (other, root) = (lib.other(), lib.root.clone());
    let (back, new) = (lib.path("back"), lib.path("new"));
    set_hook(&AFTER_DISTRUST_HOOK, move || {
        std::fs::write(&back, flac(0)).unwrap();
        std::fs::write(&new, flac(1)).unwrap();
        assert_eq!(scan_directory(&other, &root).unwrap().moved, 1);
    });
    let stats = revalidate(&lib.db, &lib.root);
    clear_hook(&AFTER_DISTRUST_HOOK);
    assert_eq!(stats.unwrap().missing, 1);
}

/// #954: the same the other way round, whether the file goes before the pass has looked at
/// it or once it is to be read. The next pass says the same.
#[test]
fn a_file_that_goes_during_a_revalidate_is_missing() {
    for (hook, changed) in [(&AFTER_KNOWN_HOOK, false), (&AFTER_DISTRUST_HOOK, true)] {
        let lib = Library::with(&["a", "b"]);
        if changed {
            lib.write("a", 7);
        }
        let a = lib.path("a");
        set_hook(hook, move || std::fs::remove_file(&a).unwrap());
        let stats = revalidate(&lib.db, &lib.root);
        clear_hook(hook);
        let stats = stats.unwrap();
        assert_eq!((stats.unchanged, stats.missing), (1, 1), "{changed}");
        assert_eq!(revalidate(&lib.db, &lib.root).unwrap().missing, 1);
    }
}

/// One that goes before it is looked at was in the walk, so the revalidate says it failed.
#[test]
fn a_file_that_goes_before_it_is_looked_at_is_a_failure_too() {
    let lib = Library::with(&["a", "b"]);
    let a = lib.path("a");
    set_hook(&AFTER_KNOWN_HOOK, move || std::fs::remove_file(&a).unwrap());
    let stats = revalidate(&lib.db, &lib.root);
    clear_hook(&AFTER_KNOWN_HOOK);
    assert_eq!(stats.unwrap().failed, 1);
    assert_eq!(revalidate(&lib.db, &lib.root).unwrap().failed, 0);
}

/// #954: a file that comes back to its empty folder during a prune was not kept for that.
#[test]
fn a_track_whose_file_is_back_is_not_counted_as_kept() {
    let lib = Library::with(&["a"]);
    let album = lib.place("album");
    std::fs::create_dir(&album).unwrap();
    for (n, name) in [(5, "back.flac"), (6, "gone.flac")] {
        std::fs::write(album.join(name), flac(n)).unwrap();
    }
    scan_directory(&lib.db, &lib.root).unwrap();
    for name in ["back.flac", "gone.flac"] {
        std::fs::remove_file(album.join(name)).unwrap();
    }
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let run = || {
        let stats = revalidate_with(&lib.db, &lib.root, &opts).unwrap();
        (stats.missing, stats.kept, stats.pruned)
    };
    assert_eq!(run(), (2, 2, 0));
    let back = album.join("back.flac");
    set_hook(&BEFORE_DELETE_HOOK, move || {
        std::fs::write(&back, flac(5)).unwrap();
    });
    let counts = run();
    clear_hook(&BEFORE_DELETE_HOOK);
    assert_eq!(counts, (1, 1, 0));
}

/// While one program scans, revalidates and prunes without pause, another moves files
/// about, scans some itself and gives them titles. None of the first one's runs may
/// fail, and a title given to a file that has been there since is still there.
#[test]
fn a_title_survives_whatever_scans_and_prunes_run_beside_it() {
    const FILES: usize = 24;
    const EDITS: usize = 600;
    let names: Vec<String> = (0..FILES).map(|n| format!("d{}/{n}", n % 4)).collect();
    let lib = Library::with(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let done = Arc::new(AtomicBool::new(false));
    let (started, has_started) = std::sync::mpsc::channel();

    let worker = {
        let (db, root, done) = (lib.other(), lib.root.clone(), Arc::clone(&done));
        std::thread::spawn(move || {
            let mut opts = ScanOptions {
                jobs: 2,
                prune: true,
                prune_recursive: true,
                ..ScanOptions::default()
            };
            let mut runs = 0u32;
            while !done.load(Ordering::Relaxed) {
                opts.checksum = [ChecksumTier::Fingerprint, ChecksumTier::Full][runs as usize % 2];
                scan_directory_with(&db, &root, &opts).unwrap();
                revalidate_with(&db, &root, &opts).unwrap();
                runs += 1;
                let _ = started.send(());
            }
            runs
        })
    };
    has_started.recv().unwrap();

    let db = lib.other();
    // Each file by its audio: where it is now, and the title it must have.
    let mut at: Vec<PathBuf> = names.iter().map(|n| lib.path(n)).collect();
    let mut titles: Vec<Option<String>> = vec![None; FILES];
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut below = |n: usize| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        usize_from(rng) % n
    };
    for edit in 0..EDITS {
        let n = below(FILES);
        match below(4) {
            // A drive that drops out for a moment. The track may go with it.
            0 => {
                let away = lib.dir.path().join("away");
                std::fs::rename(&at[n], &away).unwrap();
                titles[n] = None;
                std::thread::yield_now();
                std::fs::rename(&away, &at[n]).unwrap();
            }
            1 => {
                let to = lib.path(&format!("d{}/{n}-{edit}", below(4)));
                std::fs::rename(&at[n], &to).unwrap();
                at[n] = to;
                titles[n] = None;
            }
            // As a plugin does it: a scan of the one file, and then its tags.
            _ => {
                let title = format!("title {edit}");
                let set = || {
                    scan_directory(&db, &at[n]).unwrap();
                    let track = db.get_track_by_path(&at[n]).unwrap()?;
                    db.replace_tags(track.id, &[Tag::new("title", &title, 0)])
                        .ok()
                };
                // A prune that saw the file away can be deleting the track just as this
                // scan reads it. The file is back, so that can happen only once.
                if set().is_none() {
                    set().expect("a second scan brings the track back");
                }
                titles[n] = Some(title);
            }
        }
    }
    done.store(true, Ordering::Relaxed);
    assert!(worker.join().unwrap() > 0);
    assert!(titles.iter().flatten().count() > FILES / 4);
    for (path, title) in at.iter().zip(&titles) {
        if title.is_some() {
            assert_eq!(title_of(&db, path), *title, "{}", path.display());
        }
    }
}
