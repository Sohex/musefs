use super::*;
use musefs_format::{RegionLayout, Segment};
use std::collections::HashMap;

#[test]
fn fh_round_trips_slab_key_and_maps_full_to_error() {
    // None (slab at capacity) -> HandleTableFull.
    assert!(matches!(fh_from_key(None), Err(CoreError::HandleTableFull)));
    // Wire value is the slab key + 1, so the kernel never sees 0 ("no
    // handle"). Non-zero needs no runtime assertion — NonZeroU64 makes a
    // zero handle unrepresentable.
    assert_eq!(fh_from_key(Some(0)).unwrap().get(), 1);
    assert_eq!(fh_from_key(Some(41)).unwrap().get(), 42);
    // The two private conversion methods invert each other.
    assert_eq!(Fh::from_slab_key(0).slab_key(), 0);
    assert_eq!(Fh::from_slab_key(41).slab_key(), 41);
}

#[test]
fn validate_opened_backing_rejects_mismatched_descriptor_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let expected_path = dir.path().join("expected.flac");
    let replacement_path = dir.path().join("replacement.flac");
    std::fs::write(&expected_path, [1_u8; 8]).unwrap();
    std::fs::write(&replacement_path, [2_u8; 16]).unwrap();
    let expected_meta = std::fs::metadata(&expected_path).unwrap();
    let replacement = std::fs::File::open(&replacement_path).unwrap();

    let resolved = ResolvedFile {
        layout: RegionLayout::validated(vec![Segment::BackingAudio { offset: 0, len: 8 }]).unwrap(),
        total_len: 8,
        track_id: 1,
        content_version: 1,
        backing_path: expected_path,
        stamp: crate::freshness::BackingStamp::from_metadata(&expected_meta),
        row_stamp: crate::freshness::BackingStamp::from_metadata(&expected_meta),
        mtime: crate::VirtualMtime {
            secs: crate::freshness::BackingStamp::from_metadata(&expected_meta).display_secs(),
            content_version: 0,
        },
        checksums: [None, None],
        last_page: std::sync::Mutex::new(None),
        cache_bytes: 0,
        streams_db_rowid: false,
        held: crate::HeldBytes::default(),
    };

    assert!(matches!(
        validate_opened_backing(&replacement, &resolved),
        Err(CoreError::BackingChanged(_))
    ));
}

#[test]
fn open_handle_reresolves_after_content_version_bump() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }

    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let fh = fs.open_handle(file_inode).unwrap();
    let len_before = fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap().len();
    assert!(len_before > 0, "baseline read must be non-empty");

    // Out-of-band re-tag: a long comment grows the synthesized ID3v2 region.
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let track_id = db.list_tracks().unwrap().into_iter().next().unwrap().id;
        db.replace_tags(
            track_id,
            &[musefs_db::Tag::new("comment", &"x".repeat(4096), 0)],
        )
        .unwrap();
    }
    assert!(
        fs.poll_refresh().unwrap(),
        "poll_refresh must detect the change"
    );

    // Same handle: must re-resolve and serve the larger layout.
    let len_after = fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap().len();
    assert!(
        len_after > len_before,
        "handle did not re-resolve: {len_before} -> {len_after}"
    );
    fs.release_handle(fh);
}

/// A mount over one scanned MP3, returning its file inode and backing path.
fn mount_over_one_mp3() -> (tempfile::TempDir, Musefs, u64, std::path::PathBuf) {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let backing = dir.path().join("a.mp3");
    let mut tag = id3::Tag::new();
    tag.set_artist("Pix");
    tag.set_title("Song");
    let mut bytes = Vec::new();
    tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
    bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
    std::fs::write(&backing, &bytes).unwrap();

    let db_path = dir.path().join("m.db");
    scan_directory(&musefs_db::Db::open(&db_path).unwrap(), dir.path()).unwrap();
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    (dir, fs, file_inode, std::fs::canonicalize(backing).unwrap())
}

/// Rewrite `path` in place: same inode, same size, new bytes and timestamps.
fn rewrite_in_place(path: std::path::PathBuf) -> impl FnMut() {
    move || {
        use std::os::unix::fs::FileExt;
        let len = std::fs::metadata(&path).unwrap().len();
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.write_all_at(&vec![0x5A; usize::try_from(len).unwrap()], 0)
            .unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_hours(1))
            .unwrap();
    }
}

/// #682: a backing rewrite landing between a handle read acquiring its bytes
/// and returning them fails that read. With the stat taken before the read, as
/// the handle path used to, this read succeeded with the new file's bytes
/// spliced into the old layout, and only the next read noticed.
#[test]
fn a_rewrite_during_a_handle_read_fails_that_read() {
    let (_dir, fs, file_inode, backing) = mount_over_one_mp3();
    let fh = fs.open_handle(file_inode).unwrap();
    fs.read(file_inode, Some(fh), 0, 1 << 20)
        .expect("an untouched file reads");

    set_after_backing_read_hook(rewrite_in_place(backing));
    let read = fs.read(file_inode, Some(fh), 0, 1 << 20);
    clear_after_backing_read_hook();
    assert!(
        matches!(read, Err(CoreError::BackingChanged(_))),
        "{:?}",
        read.map(|b| b.len())
    );
    fs.release_handle(fh);
}

/// #830: removing the backing file's other hard link moves its ctime and leaves
/// its bytes. Every way in still serves it: attributes already cached, a handle
/// already open, a read under way, and a new open.
#[test]
fn a_removed_hard_link_does_not_stop_a_file_serving() {
    let (dir, fs, file_inode, backing) = mount_over_one_mp3();
    let tick = || std::thread::sleep(std::time::Duration::from_millis(20));
    let other = dir.path().join("other");
    let relink = move || {
        tick();
        std::fs::hard_link(&backing, &other).unwrap();
        std::fs::remove_file(&other).unwrap();
    };
    let size = fs.getattr(file_inode).unwrap().size;
    let fh = fs.open_handle(file_inode).unwrap();
    let bytes = fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();

    relink();
    assert_eq!(fs.getattr(file_inode).unwrap().size, size);
    assert_eq!(fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap(), bytes);
    relink();
    assert_eq!(fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap(), bytes);
    relink();
    assert_eq!(fs.read(file_inode, None, 0, 1 << 20).unwrap(), bytes);
    relink();
    let second = fs.open_handle(file_inode).unwrap();
    assert_eq!(
        fs.read(file_inode, Some(second), 0, 1 << 20).unwrap(),
        bytes
    );

    // The read starts over, without the bytes of its first attempt.
    for handle in [Some(fh), None] {
        let mut once = Some(relink.clone());
        set_after_backing_read_hook(move || {
            if let Some(relink) = once.take() {
                relink();
            }
        });
        let during = fs.read(file_inode, handle, 0, 1 << 20);
        clear_after_backing_read_hook();
        assert_eq!(during.unwrap(), bytes, "{handle:?}");
    }
    fs.release_handle(fh);
    fs.release_handle(second);
}

/// #830: a rewrite that puts mtime back also moves nothing but ctime, and is
/// refused on the same ways in.
#[test]
fn a_rewrite_with_its_mtime_put_back_is_refused_everywhere() {
    use std::os::unix::fs::FileExt;
    let (_dir, fs, file_inode, backing) = mount_over_one_mp3();
    fs.getattr(file_inode).unwrap();
    let fh = fs.open_handle(file_inode).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let meta = std::fs::metadata(&backing).unwrap();
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&backing)
        .unwrap();
    f.write_all_at(&[0x5A], meta.len() - 1).unwrap();
    f.set_modified(meta.modified().unwrap()).unwrap();
    drop(f);

    let changed = |what: &str, r: std::result::Result<(), CoreError>| {
        assert!(
            matches!(r, Err(CoreError::BackingChanged(_))),
            "{what}: {r:?}"
        );
    };
    changed("getattr", fs.getattr(file_inode).map(drop));
    changed("getattr again", fs.getattr(file_inode).map(drop));
    changed(
        "held handle",
        fs.read(file_inode, Some(fh), 0, 64).map(drop),
    );
    changed("stateless", fs.read(file_inode, None, 0, 64).map(drop));
    changed("open", fs.open_handle(file_inode).map(drop));
    fs.release_handle(fh);
}

/// #682, the stateless path: it opened the file and checked it before reading,
/// so the same rewrite slipped past it the same way.
#[test]
fn a_rewrite_during_a_stateless_read_fails_that_read() {
    let (_dir, fs, file_inode, backing) = mount_over_one_mp3();
    set_after_backing_read_hook(rewrite_in_place(backing));
    let read = fs.read(file_inode, None, 0, 1 << 20);
    clear_after_backing_read_hook();
    assert!(
        matches!(read, Err(CoreError::BackingChanged(_))),
        "{:?}",
        read.map(|b| b.len())
    );
}

/// Run `read` with every backing `pread` coming back empty, as one past a
/// truncation would, so the read fails on its own.
fn with_empty_preads<T>(read: impl FnOnce() -> T) -> T {
    crate::readahead::PREAD_CAP.with(|cap| cap.set(0));
    let out = read();
    crate::readahead::PREAD_CAP.with(|cap| cap.set(usize::MAX));
    out
}

/// #682: a handle read that fails on its own while a rewrite lands reports the
/// rewrite. A rewrite can surface as a short read before anything else, and
/// `BackingChanged` is what retires the cached attrs (#668), so the detected
/// drift outranks the read's own error. Checking the read's result first
/// returned the I/O error instead.
#[test]
fn a_rewrite_outranks_a_failing_handle_read() {
    let (_dir, fs, file_inode, backing) = mount_over_one_mp3();
    let fh = fs.open_handle(file_inode).unwrap();

    let alone = with_empty_preads(|| fs.read(file_inode, Some(fh), 0, 1 << 20));
    assert!(
        matches!(alone, Err(CoreError::Io(_))),
        "without a rewrite the read reports its own failure: {:?}",
        alone.map(|b| b.len())
    );

    set_after_backing_read_hook(rewrite_in_place(backing));
    let read = with_empty_preads(|| fs.read(file_inode, Some(fh), 0, 1 << 20));
    clear_after_backing_read_hook();
    assert!(
        matches!(read, Err(CoreError::BackingChanged(_))),
        "{:?}",
        read.map(|b| b.len())
    );
    fs.release_handle(fh);
}

/// #682, the stateless path: the same ordering, in `read_at_into`.
#[test]
fn a_rewrite_outranks_a_failing_stateless_read() {
    let (_dir, fs, file_inode, backing) = mount_over_one_mp3();

    let alone = with_empty_preads(|| fs.read(file_inode, None, 0, 1 << 20));
    assert!(
        matches!(alone, Err(CoreError::Io(_))),
        "without a rewrite the read reports its own failure: {:?}",
        alone.map(|b| b.len())
    );

    set_after_backing_read_hook(rewrite_in_place(backing));
    let read = with_empty_preads(|| fs.read(file_inode, None, 0, 1 << 20));
    clear_after_backing_read_hook();
    assert!(
        matches!(read, Err(CoreError::BackingChanged(_))),
        "{:?}",
        read.map(|b| b.len())
    );
}

/// Rewrite `path` in place — same inode, same size — ending in `audio` instead
/// of what it ended in, with an mtime an hour ahead so the stamp moves even
/// where timestamps are coarse.
fn rewrite_audio_in_place(path: &std::path::Path, audio: &[u8]) {
    use std::os::unix::fs::FileExt;
    let len = std::fs::metadata(path).unwrap().len();
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.write_all_at(audio, len - audio.len() as u64).unwrap();
    f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_hours(1))
        .unwrap();
}

/// Record the backing file as it now stands, as `musefs revalidate` does after
/// an out-of-band rewrite.
fn restamp(dir: &tempfile::TempDir) {
    let db = musefs_db::Db::open(dir.path().join("m.db")).unwrap();
    crate::scan::revalidate(&db, dir.path()).unwrap();
}

/// A handle's read-ahead windows are keyed by backing offset alone, and hold
/// bytes read under whatever stamp was current. Once a rewritten backing file
/// is restamped, the held fd matches the row again and the post-read check
/// passes, so a window cached before the rewrite would be served behind the
/// new header. The re-resolve that picks up the new stamp has to drop it.
#[test]
fn a_restamped_backing_drops_the_handles_read_ahead() {
    let (dir, fs, file_inode, backing) = mount_over_one_mp3();
    let fh = fs.open_handle(file_inode).unwrap();
    let before = fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();
    assert!(before.ends_with(&[1, 2, 3, 4]), "{before:?}");

    rewrite_audio_in_place(&backing, &[9, 9, 9, 9]);
    let caught = fs.read(file_inode, Some(fh), 0, 1 << 20);
    assert!(
        matches!(caught, Err(CoreError::BackingChanged(_))),
        "the rewrite is caught while the store still describes the old file: {:?}",
        caught.map(|b| b.len())
    );

    restamp(&dir);
    assert!(fs.poll_refresh().unwrap(), "the restamp is a store change");
    let fresh = fs.read(file_inode, None, 0, 1 << 20).unwrap();
    assert!(fresh.ends_with(&[9, 9, 9, 9]), "{fresh:?}");
    assert_eq!(
        fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap(),
        fresh,
        "the handle must serve the rewritten file, not a window cached before it"
    );

    fs.release_handle(fh);
    assert_eq!(
        fs.pool_charged(),
        0,
        "the dropped windows must be uncharged"
    );
}

/// Reads of one handle run at the same time, so one that resolved before a refresh can
/// publish its layout after one that resolved since. It must not pass for the new one.
#[test]
fn an_old_layout_that_is_published_late_is_resolved_again() {
    let (dir, fs, file_inode, _backing) = mount_over_one_mp3();
    let fh = fs.open_handle(file_inode).unwrap();
    let h = fs
        .handles
        .get(fh.slab_key())
        .map(|g| Arc::clone(&g))
        .unwrap();
    let old = Arc::clone(&h.layout.load().resolved);

    let db = musefs_db::Db::open(dir.path().join("m.db")).unwrap();
    db.replace_tags(h.track_id, &[musefs_db::Tag::new("title", "Renamed", 0)])
        .unwrap();
    assert!(fs.poll_refresh().unwrap());
    let new = fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();
    let current = h.layout.load().generation;
    assert_eq!(current, 1, "the read took up the new layout");

    h.publish(0, old, false).unwrap();
    assert_eq!(fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap(), new);
    assert_eq!(h.layout.load().generation, current);
}

/// A refresh that is cut short may have entered a change in the snapshot and told no one,
/// so the rebuild that makes up for it goes by none of what the snapshot says.
#[test]
fn a_rebuild_that_heals_reports_every_track() {
    let (_dir, fs, file_inode, _backing) = mount_over_one_mp3();
    let reported = |fs: &Musefs| {
        let mut seen = Vec::new();
        assert!(fs.poll_refresh_notify(|what| seen.push(what)).unwrap());
        seen
    };
    fs.mark_needs_rebuild_for_test();
    assert_eq!(reported(&fs), [Invalidation::File { inode: file_inode }]);
}

/// #837, case 3, and a file that was replaced, where the stamp does not show it because the
/// clock is too coarse and no inode is kept. The handle served the file it had open, behind
/// the header of the new one. It may go on only with the file that the row describes.
#[test]
fn a_handle_fails_once_its_file_is_not_the_one_that_the_row_describes() {
    let (dir, fs, file_inode, now) = mount_over_one_mp3();
    let fh = fs.open_handle(file_inode).unwrap();
    let h = Arc::clone(&*fs.handles.get(fh.slab_key()).unwrap());
    let before = dir.path().join("before.mp3");
    std::fs::write(&before, b"the file from before").unwrap();
    let db = musefs_db::Db::open(dir.path().join("m.db")).unwrap();
    let mut stamp = h.layout.load().resolved.stamp;
    stamp.ino = None;
    let row = |checksums: [&str; 2], path: &std::path::Path| {
        // The cache is dropped by the end of the statement, and its hold on the entry.
        let resolved = HeaderCache::new(Mode::Synthesis)
            .resolve(&db, h.track_id)
            .unwrap();
        let mut row = Arc::into_inner(resolved).expect("no one else holds it");
        row.stamp = stamp;
        row.checksums = checksums.map(|sum| Some(sum.to_string()));
        row.backing_path = path.to_path_buf();
        Arc::new(row)
    };
    for (what, held, drifted) in [
        ("nothing", row(["f", "h"], &now), false),
        ("the fingerprint", row(["e", "h"], &now), false),
        ("the hash", row(["f", "e"], &now), false),
        ("the path", row(["f", "h"], &before), false),
        ("what a read found", row(["f", "h"], &now), true),
    ] {
        for (replaced, open) in [(true, &before), (false, &now)] {
            let was_open = Arc::new(HeldBacking {
                file: Arc::new(std::fs::File::open(open).unwrap()),
                readahead: Arc::new(Mutex::new(crate::readahead::ReadAhead::new(1 << 20))),
                registered: AtomicBool::new(false),
                epoch: Arc::default(),
                prefetched_upto: AtomicU64::new(0),
                pool: Arc::clone(&fs.readahead_pool),
            });
            h.layout.store(Arc::new(HeldLayout {
                generation: 0,
                resolved: Arc::clone(&held),
                backing: Arc::clone(&was_open),
            }));
            let published = h.publish(1, row(["f", "h"], &now), drifted);
            if what == "nothing" {
                assert!(Arc::ptr_eq(&published.unwrap().backing, &was_open));
            } else if replaced {
                assert!(
                    matches!(published, Err(CoreError::BackingChanged(_))),
                    "{what} differs"
                );
                assert_eq!(h.layout.load().generation, 0, "and it is asked again");
            } else {
                let layout = published.unwrap();
                assert!(!Arc::ptr_eq(&layout.backing, &was_open), "{what} differs");
            }
        }
    }
}

/// A file that takes the place of another is not served through a handle from before that,
/// also not once the store has it: a program that is copying the file would get half of
/// each. A new handle serves it.
#[test]
fn a_handle_does_not_go_over_to_the_file_that_replaced_its_own() {
    let (dir, fs, file_inode, backing) = mount_over_one_mp3();
    let fh = fs.open_handle(file_inode).unwrap();
    fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();
    let mut bytes = std::fs::read(&backing).unwrap();
    bytes.extend_from_slice(&[7; 100]);
    let new = dir.path().join("new");
    std::fs::write(&new, bytes).unwrap();
    std::fs::rename(new, &backing).unwrap();
    let read = |fh| fs.read(file_inode, fh, 0, 1 << 20);
    assert!(matches!(read(Some(fh)), Err(CoreError::BackingChanged(_))));

    restamp(&dir);
    assert!(fs.poll_refresh().unwrap());
    let fresh = read(None).unwrap();
    assert!(fresh.ends_with(&[7; 100]));
    for _ in 0..2 {
        assert!(matches!(read(Some(fh)), Err(CoreError::BackingChanged(_))));
    }
    fs.release_handle(fh);
    let second = fs.open_handle(file_inode).unwrap();
    assert_eq!(read(Some(second)).unwrap(), fresh);
    fs.release_handle(second);
    assert_eq!(fs.pool_charged(), 0);
}

/// The same restamp, racing a prefetch that read the old file before it and lands after
/// the handle re-resolved. What it brings is for the file that was open then, and the pool
/// has forgotten that one.
#[test]
fn a_prefetch_landing_after_a_restamp_is_refused() {
    let (dir, fs, file_inode, backing) = mount_over_one_mp3();
    let fh = fs.open_handle(file_inode).unwrap();
    fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();
    let h = Arc::clone(&*fs.handles.get(fh.slab_key()).unwrap());

    // A job dispatched now, over the file as it now stands.
    let (buffer, epoch) = {
        let was_open = &h.layout.load().backing;
        (Arc::clone(&was_open.readahead), Arc::clone(&was_open.epoch))
    };
    let dispatched = epoch.load(Ordering::Acquire);
    let old = std::fs::read(&backing).unwrap();

    rewrite_audio_in_place(&backing, &[9, 9, 9, 9]);
    restamp(&dir);
    assert!(fs.poll_refresh().unwrap(), "the restamp is a store change");
    fs.read(file_inode, Some(fh), 0, 1)
        .expect("the header reads against the new stamp");

    let charged = fs.pool_charged();
    let stored = crate::readahead::try_store_prefetch(
        &fs.readahead_pool,
        &buffer,
        &epoch,
        dispatched,
        0,
        old,
    );
    assert!(!stored, "a window from before the restamp was cached");
    assert_eq!(fs.pool_charged(), charged);
    let fresh = fs.read(file_inode, None, 0, 1 << 20).unwrap();
    assert!(fresh.ends_with(&[9, 9, 9, 9]), "{fresh:?}");
    assert_eq!(fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap(), fresh);

    drop(h);
    fs.release_handle(fh);
    assert_eq!(fs.pool_charged(), 0);
}

/// Most re-resolves are not restamps. A retag moves the generation and leaves
/// the backing file alone, and the windows a handle holds are still the file's
/// bytes, so they survive — as does the epoch an in-flight prefetch carries.
#[test]
fn a_retag_keeps_the_handles_read_ahead() {
    let (dir, fs, file_inode, _backing) = mount_over_one_mp3();
    let fh = fs.open_handle(file_inode).unwrap();
    fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();
    let h = fs
        .handles
        .get(fh.slab_key())
        .map(|g| Arc::clone(&g))
        .unwrap();
    let open = Arc::clone(&h.layout.load().backing);
    let cached = open.readahead.lock().unwrap().len();
    assert!(cached > 0, "the read cached a window");
    let epoch = open.epoch.load(Ordering::Acquire);

    {
        let db = musefs_db::Db::open(dir.path().join("m.db")).unwrap();
        let track_id = db.list_tracks().unwrap()[0].id;
        db.replace_tags(track_id, &[musefs_db::Tag::new("comment", "retagged", 0)])
            .unwrap();
    }
    assert!(fs.poll_refresh().unwrap(), "the retag is a store change");
    fs.read(file_inode, Some(fh), 0, 1)
        .expect("the header reads against the new layout");

    assert!(Arc::ptr_eq(&open, &h.layout.load().backing));
    assert_eq!(open.readahead.lock().unwrap().len(), cached);
    assert_eq!(open.epoch.load(Ordering::Acquire), epoch);
    drop(h);
    fs.release_handle(fh);
}

#[test]
fn prefetch_workers_created_only_with_budget_and_flag() {
    use std::collections::BTreeMap;
    let mk = |budget: u64, prefetch: bool| {
        let cfg = MountConfig {
            template: "$artist/$title".to_string(),
            fallbacks: BTreeMap::new(),
            default_fallback: "Unknown".to_string(),
            mode: Mode::Synthesis,
            poll_interval: std::time::Duration::ZERO,
            case_insensitive: false,
            read_ahead_budget: budget,
            read_ahead_prefetch: prefetch,
            skip_on_missing: false,
            trust_backing_mtime: false,
        };
        Musefs::open(musefs_db::Db::open_in_memory().unwrap(), cfg).unwrap()
    };
    assert!(
        !mk(64 << 20, false).prefetch_workers_active(),
        "default is Phase-1 amplification only"
    );
    assert!(mk(64 << 20, true).prefetch_workers_active(), "flag opts in");
    assert!(
        !mk(0, true).prefetch_workers_active(),
        "budget 0 disables read-ahead entirely"
    );
    assert!(!mk(0, false).prefetch_workers_active());
}

#[test]
fn read_then_release_does_not_leak_budget() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let fh = fs.open_handle(file_inode).unwrap();
    assert!(
        !fs.read(file_inode, Some(fh), 0, 1 << 20)
            .unwrap()
            .is_empty()
    );
    // The read registers the stream and charges its window; release must
    // deregister and uncharge it. A registration that does not fire on the
    // first read leaks the charge (the buffer is never in the pool to free).
    fs.release_handle(fh);
    assert_eq!(fs.pool_charged(), 0, "release leaked the read-ahead charge");
}

#[test]
fn two_handles_get_distinct_pool_keys() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    // Two handles on the same inode hold DISTINCT read-ahead buffers, so their
    // pool keys (buffer addresses) must differ. A constant pool_key collides
    // both onto one registry entry: the second registration overwrites the
    // first, so only one of the two charges is freed on release — a leak.
    let fh1 = fs.open_handle(inode).unwrap();
    let fh2 = fs.open_handle(inode).unwrap();
    assert!(!fs.read(inode, Some(fh1), 0, 1 << 20).unwrap().is_empty());
    assert!(!fs.read(inode, Some(fh2), 0, 1 << 20).unwrap().is_empty());
    fs.release_handle(fh1);
    fs.release_handle(fh2);
    assert_eq!(
        fs.pool_charged(),
        0,
        "distinct keys must each free their charge"
    );
}

/// The safety property the transactional `content_version` guard exists to
/// protect: a handle holding a `Segment::BinaryTag { payload_id }` must never
/// serve the bytes of a *different* row that later reused that rowid under the
/// stale layout's framing.
///
/// We free the original PRIV row's rowid and reuse it with a different-length
/// payload **without** calling `poll_refresh`, so `refresh_gen` does not move
/// and the gen-gated re-resolve cannot mask the bug — the content_version
/// guard is the only thing standing between the read and torn bytes. With the
/// guard, a successful read is byte-identical to a fresh resolve of the new DB
/// state (the guard forces a re-resolve on the version mismatch); a clean
/// `Err` is the only other acceptable outcome. Without the guard the stale
/// handle would serve `len_a` bytes off the reused rowid, framed by the old
/// header — neither the original nor a valid new file.
#[test]
fn binary_tag_handle_never_serves_reused_rowid_bytes() {
    use crate::scan::scan_directory;
    use id3::frame::{Content, Unknown};
    use id3::{Encoder, Frame, TagLike, Version};
    use std::collections::BTreeMap;

    let needle_a = [0xDEu8, 0xAD, 0xBE, 0xEF, 0x01, 0x02];
    let needle_b = [0x11u8, 0x22, 0x33]; // different bytes AND different length

    let dir = tempfile::tempdir().unwrap();
    {
        // PRIV-only tag: text frames are omitted because the `id3` crate's
        // reader errors on a `Content::Unknown` frame it round-tripped, which
        // would drop the text tags (the raw binary walker is unaffected). The
        // track therefore renders under the `$artist/$title` fallback path.
        let mut tag = id3::Tag::new();
        tag.add_frame(Frame::with_content(
            "PRIV",
            Content::Unknown(Unknown {
                data: needle_a.to_vec(),
                version: Version::Id3v24,
            }),
        ));
        let mut bytes = Vec::new();
        Encoder::new()
            .version(Version::Id3v24)
            .encode(&tag, &mut bytes)
            .unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 0, 0, 0, 0]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }

    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();

    let artist = fs
        .lookup(VirtualTree::ROOT, "Unknown")
        .expect("fallback artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    // Open the handle and read the original synthesized file (carries needle_a).
    let fh = fs.open_handle(file_inode).unwrap();
    let whole_a = fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();
    assert!(
        whole_a.windows(needle_a.len()).any(|w| w == needle_a),
        "baseline must carry the original PRIV body"
    );

    // Out-of-band: free the PRIV row's rowid, then reuse it with a different
    // payload. With no other tag rows present, deleting the PRIV row empties
    // `tags` and the next insert reclaims the freed rowid (plain INTEGER
    // PRIMARY KEY, no AUTOINCREMENT). Both writes bump content_version. No
    // poll_refresh, so refresh_gen stays put — only the guard can catch this.
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let track_id = db.list_tracks().unwrap().into_iter().next().unwrap().id;
        db.set_binary_tags(track_id, &[]).unwrap();
        db.set_binary_tags(
            track_id,
            &[musefs_db::BinaryTag {
                key: "PRIV".into(),
                payload: needle_b.to_vec(),
                ordinal: 0,
            }],
        )
        .unwrap();
    }

    // What a freshly resolved handle serves for the *current* DB state.
    let fh2 = fs.open_handle(file_inode).unwrap();
    let whole_b = fs.read(file_inode, Some(fh2), 0, 1 << 20).unwrap();
    fs.release_handle(fh2);
    assert!(
        whole_b.windows(needle_b.len()).any(|w| w == needle_b),
        "fresh resolve must carry the new PRIV body"
    );
    assert!(
        !whole_b.windows(needle_a.len()).any(|w| w == needle_a),
        "fresh resolve must not carry the freed payload"
    );
    assert_ne!(
        whole_a.len(),
        whole_b.len(),
        "test setup: payloads must differ in length to expose stale framing"
    );

    // The stale handle: either a clean error, or — via the guard's forced
    // re-resolve — byte-identical to the fresh resolve. Never torn bytes.
    // Err is acceptable too (the guard can surface a retryable error).
    if let Ok(bytes) = fs.read(file_inode, Some(fh), 0, 1 << 20) {
        assert_eq!(
            bytes, whole_b,
            "stale handle served torn/reused-rowid bytes instead of re-resolving"
        );
    }
    fs.release_handle(fh);
}

/// The per-handle fast-path read loop retries a stale binary-tag layout a
/// bounded number of times (`0..4`) before surfacing a retryable
/// `BackingChanged`, which the FUSE layer maps to `EIO`. A writer
/// tight-looping commits to one track can lose the `content_version` race on
/// every attempt; this pins the exact bound — three forced same-track misses
/// still serve on the final attempt, a fourth exhausts the loop and errors.
/// (#187)
#[test]
fn same_track_retag_storm_exhausts_read_retry_into_backing_changed() {
    use crate::scan::scan_directory;
    use id3::frame::{Content, Unknown};
    use id3::{Encoder, Frame, TagLike, Version};
    use std::collections::BTreeMap;

    let needle = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let dir = tempfile::tempdir().unwrap();
    {
        // PRIV-only tag → a binary-tag layout under the fallback path, so the
        // transactional `content_version` guard (and its test seam) is live.
        let mut tag = id3::Tag::new();
        tag.add_frame(Frame::with_content(
            "PRIV",
            Content::Unknown(Unknown {
                data: needle.to_vec(),
                version: Version::Id3v24,
            }),
        ));
        let mut bytes = Vec::new();
        Encoder::new()
            .version(Version::Id3v24)
            .encode(&tag, &mut bytes)
            .unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 0, 0, 0, 0]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }

    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();

    let artist = fs
        .lookup(VirtualTree::ROOT, "Unknown")
        .expect("fallback artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let fh = fs.open_handle(file_inode).unwrap();

    let baseline = fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();
    assert!(
        baseline.windows(needle.len()).any(|w| w == needle),
        "baseline read must serve the binary-tag layout"
    );

    // bound-1 same-track misses: attempts retry, the final attempt serves.
    fs.force_version_mismatches_for_test(3);
    let after_three = fs
        .read(file_inode, Some(fh), 0, 1 << 20)
        .expect("three retries must still serve on the final attempt");
    assert_eq!(
        after_three, baseline,
        "bytes served after surviving the retries must match the layout"
    );

    // One miss per attempt with none left over: the loop exhausts.
    let _ = fs.getattr(file_inode).expect("attrs to cache");
    assert_eq!(
        fs.telemetry().cache_size_entries,
        1,
        "the getattr above must have cached this track's attrs"
    );
    fs.force_version_mismatches_for_test(4);
    match fs.read(file_inode, Some(fh), 0, 1 << 20) {
        Err(CoreError::BackingChanged(_)) => {}
        other => panic!("exhausted retry must return BackingChanged, got {other:?}"),
    }
    // No cached attrs survive a read that could not be served: under
    // `--trust-backing-mtime` nothing else would retire them (#668).
    assert_eq!(
        fs.telemetry().cache_size_entries,
        0,
        "exhausted retries must drop the attrs the read could not stand behind"
    );

    // Seam drained: the handle is otherwise healthy and serves again.
    let recovered = fs.read(file_inode, Some(fh), 0, 1 << 20).unwrap();
    assert_eq!(recovered, baseline, "handle must recover after the storm");
    fs.release_handle(fh);
}

/// The stateless fallback path (`read` with no open handle — a freshly
/// looked-up inode) must absorb a mid-read `content_version` race the same way
/// the handle fast path does: re-resolve and re-serve up to the bound rather
/// than surfacing a spurious `BackingChanged`/EIO for a perfectly servable
/// file. Three forced misses still serve on the final attempt; a fourth
/// exhausts the loop and errors. (#541)
#[test]
fn no_handle_fallback_retries_content_version_race_before_backing_changed() {
    use crate::scan::scan_directory;
    use id3::frame::{Content, Unknown};
    use id3::{Encoder, Frame, TagLike, Version};
    use std::collections::BTreeMap;

    let needle = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.add_frame(Frame::with_content(
            "PRIV",
            Content::Unknown(Unknown {
                data: needle.to_vec(),
                version: Version::Id3v24,
            }),
        ));
        let mut bytes = Vec::new();
        Encoder::new()
            .version(Version::Id3v24)
            .encode(&tag, &mut bytes)
            .unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 0, 0, 0, 0]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }

    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();

    let artist = fs
        .lookup(VirtualTree::ROOT, "Unknown")
        .expect("fallback artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    // No `open_handle` — every read here exercises the stateless fallback.
    let baseline = fs.read(file_inode, None, 0, 1 << 20).unwrap();
    assert!(
        baseline.windows(needle.len()).any(|w| w == needle),
        "baseline fallback read must serve the binary-tag layout"
    );

    // bound-1 forced misses: the fallback retries and serves on the final attempt.
    fs.force_version_mismatches_for_test(3);
    let after_three = fs
        .read(file_inode, None, 0, 1 << 20)
        .expect("three retries must still serve on the final attempt");
    assert_eq!(after_three, baseline);

    // One miss per attempt: the loop exhausts and surfaces the retryable error.
    fs.force_version_mismatches_for_test(4);
    match fs.read(file_inode, None, 0, 1 << 20) {
        Err(CoreError::BackingChanged(_)) => {}
        other => panic!("exhausted fallback retry must return BackingChanged, got {other:?}"),
    }

    // Seam drained: the fallback serves again.
    let recovered = fs.read(file_inode, None, 0, 1 << 20).unwrap();
    assert_eq!(recovered, baseline, "fallback must recover after the storm");
}

#[test]
fn render_entries_returns_paths_and_snapshot() {
    use crate::scan::scan_directory;
    use id3::TagLike;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db = musefs_db::Db::open(dir.path().join("m.db")).unwrap();
    scan_directory(&db, dir.path()).unwrap();

    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };

    let refresh::Rendered { entries, snapshot } = Musefs::render_entries(
        &db,
        &Template::parse(&cfg.template).expect("valid template"),
        &cfg,
    )
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(&*entries[0].1, "Pix/Song.mp3");
    let id = entries[0].0;
    assert_eq!(&*snapshot.shown[&id].path, "Pix/Song.mp3");
    assert!(snapshot.shown[&id].content_version >= 1);
}

#[test]
fn render_entries_skips_tracks_missing_top_level_field_when_enabled() {
    use crate::scan::scan_directory;
    use id3::TagLike;

    let dir = tempfile::tempdir().unwrap();
    let mk = |name: &str, artist: Option<&str>, title: &str| {
        let mut tag = id3::Tag::new();
        if let Some(a) = artist {
            tag.set_artist(a);
        }
        tag.set_title(title);
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join(name), &bytes).unwrap();
    };
    mk("full.mp3", Some("Pix"), "Song");
    mk("partial.mp3", None, "Lonely");

    let db = musefs_db::Db::open(dir.path().join("m.db")).unwrap();
    scan_directory(&db, dir.path()).unwrap();

    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: true,
        trust_backing_mtime: false,
    };

    let refresh::Rendered { entries, snapshot } = Musefs::render_entries(
        &db,
        &Template::parse(&cfg.template).expect("valid template"),
        &cfg,
    )
    .unwrap();
    assert_eq!(entries.len(), 1, "the artist-less track must be skipped");
    assert_eq!(&*entries[0].1, "Pix/Song.mp3");
    let id = entries[0].0;
    assert_eq!(snapshot.shown.len(), 1);
    assert!(snapshot.shown.contains_key(&id));
    let all = db.list_tracks().unwrap();
    let left_out = all.iter().find(|t| t.id != id).unwrap();
    assert_eq!(
        snapshot.hidden,
        HashMap::from([(left_out.id, left_out.content_version)])
    );
}

#[test]
fn needs_rebuild_flag_forces_full_rebuild_on_next_poll() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();

    // data_version is unchanged since open, so a normal poll is a no-op.
    assert!(!fs.poll_refresh().unwrap(), "baseline poll must be a no-op");

    // Advance data_version out-of-band so the forced rebuild has newer DB state
    // to incorporate and stamp; the trailing normal poll then proves it stamped.
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let track_id = db.list_tracks().unwrap().into_iter().next().unwrap().id;
        db.replace_tags(track_id, &[musefs_db::Tag::new("comment", "hi", 0)])
            .unwrap();
    }

    // Simulate recovery from a poisoned VFS-state lock.
    fs.mark_needs_rebuild_for_test();
    assert!(
        fs.needs_rebuild_is_set_for_test(),
        "flag reads set after marking"
    );
    assert!(
        fs.poll_refresh().unwrap(),
        "a set needs_rebuild flag must force a rebuild"
    );
    assert!(
        !fs.needs_rebuild_is_set_for_test(),
        "flag cleared after rebuild"
    );

    // The forced rebuild incorporated the out-of-band write and stamped its
    // data_version, so a subsequent normal poll detects no change.
    assert!(
        !fs.poll_refresh().unwrap(),
        "forced rebuild must stamp data_version (next poll is a no-op)"
    );
}

#[test]
fn failed_forced_rebuild_keeps_needs_rebuild_set() {
    // A forced rebuild that fails must re-arm the request it consumed up front,
    // so the next poll retries instead of leaving the poisoned VFS state only
    // re-validated by a data_version change a quiescent DB may never produce (#369).
    let (_d, fs) = fs_with_poll_interval(std::time::Duration::ZERO);
    fs.mark_needs_rebuild_for_test();
    fs.force_rebuild_errors_for_test(true);
    assert!(
        fs.poll_refresh().is_err(),
        "forced rebuild propagates the rebuild error"
    );
    assert!(
        fs.needs_rebuild_is_set_for_test(),
        "a failed forced rebuild must leave needs_rebuild set for retry"
    );
}

#[test]
fn failed_case_insensitive_rebuild_does_not_arm_needs_rebuild() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    // The case-insensitive poll path also routes through force_full_rebuild, but
    // with needs_rebuild unset. A rebuild failure there must NOT raise the flag:
    // only a request we actually consumed is re-armed, so a transient error
    // can't pin the bypass-backoff rebuild branch into a busy retry (#369).
    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: true,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();

    // Bump data_version so the poll enters the version-changed (case-insensitive)
    // rebuild branch instead of short-circuiting as a no-op.
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let track_id = db.list_tracks().unwrap().into_iter().next().unwrap().id;
        db.replace_tags(track_id, &[musefs_db::Tag::new("comment", "hi", 0)])
            .unwrap();
    }
    assert!(
        !fs.needs_rebuild_is_set_for_test(),
        "precondition: needs_rebuild is unset"
    );
    fs.force_rebuild_errors_for_test(true);
    assert!(fs.poll_refresh().is_err(), "rebuild error propagates");
    assert!(
        !fs.needs_rebuild_is_set_for_test(),
        "a failed rebuild with no pending request must not raise needs_rebuild"
    );
}

#[test]
fn poll_read_error_arms_backoff() {
    // A failing data_version read propagates before the `refreshing` CAS; it must
    // still stamp the failed-refresh time so the existing backoff gate suppresses
    // an immediate re-dispatch on the next metadata op (#369).
    let (_d, fs) = fs_with_poll_interval(std::time::Duration::from_hours(1));
    fs.expire_poll_debounce_for_test(); // past the debounce so the read is reached
    fs.force_poll_read_errors_for_test(true);
    assert!(
        fs.poll_refresh().is_err(),
        "a broken poll read propagates the error"
    );
    fs.force_poll_read_errors_for_test(false);
    assert!(
        !fs.poll_due(),
        "the read error must arm the retry backoff, suppressing an immediate re-poll"
    );
    fs.expire_refresh_backoff_for_test();
    assert!(
        fs.poll_due(),
        "past the backoff window the poll is due again"
    );
}

fn fs_with_poll_interval(interval: std::time::Duration) -> (tempfile::TempDir, Musefs) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: interval,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(dir.path().join("m.db")).unwrap(), cfg).unwrap();
    (dir, fs)
}

/// The FUSE layer decides by this how long the kernel may keep a name.
#[test]
fn folds_case_is_what_the_mount_was_opened_with() {
    for case_insensitive in [false, true] {
        let cfg = MountConfig {
            case_insensitive,
            ..MountConfig::default()
        };
        let fs = Musefs::open(musefs_db::Db::open_in_memory().unwrap(), cfg).unwrap();
        assert_eq!(fs.folds_case(), case_insensitive);
    }
}

#[test]
fn poll_due_false_within_interval_true_after_expiry() {
    let (_d, fs) = fs_with_poll_interval(std::time::Duration::from_hours(1));
    assert!(!fs.poll_due(), "fresh open is within the debounce window");
    fs.expire_poll_debounce_for_test();
    assert!(fs.poll_due(), "past the debounce window");
}

#[test]
fn poll_due_true_when_needs_rebuild_regardless_of_interval() {
    let (_d, fs) = fs_with_poll_interval(std::time::Duration::from_hours(1));
    assert!(!fs.poll_due());
    fs.mark_needs_rebuild_for_test();
    assert!(fs.poll_due(), "needs_rebuild bypasses the debounce");
}

#[test]
fn poll_due_true_when_interval_zero() {
    let (_d, fs) = fs_with_poll_interval(std::time::Duration::ZERO);
    assert!(fs.poll_due(), "zero interval disables the debounce");
}

#[test]
fn poll_due_respects_failure_backoff_window() {
    let (_d, fs) = fs_with_poll_interval(std::time::Duration::from_hours(1));
    fs.expire_poll_debounce_for_test(); // get past the debounce gate first
    fs.fail_refresh_now_for_test();
    assert!(!fs.poll_due(), "inside the retry backoff window");
    fs.expire_refresh_backoff_for_test();
    assert!(fs.poll_due(), "past the retry backoff window");
}

#[test]
fn passthrough_fd_exposes_backing_only_in_structure_only() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = |mode| MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };

    // StructureOnly: exposed, and the fd refers to the backing inode.
    let fs = Musefs::open(
        musefs_db::Db::open(&db_path).unwrap(),
        cfg(Mode::StructureOnly),
    )
    .unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let fh = fs.open_handle(file_inode).unwrap();
    let pfd = fs
        .passthrough_fd(fh)
        .expect("StructureOnly exposes the backing fd");
    let fd_meta = std::fs::File::from(pfd.as_fd().try_clone_to_owned().unwrap())
        .metadata()
        .unwrap();
    let backing_meta = std::fs::metadata(dir.path().join("a.mp3")).unwrap();
    assert_eq!(
        (fd_meta.dev(), fd_meta.ino()),
        (backing_meta.dev(), backing_meta.ino()),
        "passthrough fd must be the backing file"
    );

    // A released handle no longer resolves.
    fs.release_handle(fh);
    assert!(fs.passthrough_fd(fh).is_none());

    // Synthesis: never exposed, even for a live handle.
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg(Mode::Synthesis)).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let fh = fs.open_handle(file_inode).unwrap();
    assert!(fs.passthrough_fd(fh).is_none());
}

#[test]
fn order_entries_sorts_ascending_by_id() {
    // A real Db never hands render_entries id-unordered rows (list_tracks is
    // ORDER BY id), so this descending input is constructed directly to pin
    // the sort itself. Deleting/mutating order_entries' sort fails this test.
    let unordered = vec![
        (9_i64, "z.flac".into()),
        (2_i64, "a.flac".into()),
        (5_i64, "m.flac".into()),
    ];
    let ordered = Musefs::order_entries(unordered);
    let ids: Vec<i64> = ordered.iter().map(|(id, _)| *id).collect();
    assert_eq!(
        ids,
        vec![2, 5, 9],
        "order_entries must sort ascending by id"
    );
    // The pairing is preserved, not just the id column.
    assert_eq!(
        ordered,
        vec![
            (2_i64, "a.flac".into()),
            (5_i64, "m.flac".into()),
            (9_i64, "z.flac".into()),
        ]
    );
}

#[test]
fn full_rebuild_gives_bare_colliding_name_to_lower_id() {
    use musefs_db::{Format, NewTrack, Tag};
    use std::collections::BTreeMap;

    let db = musefs_db::Db::open_in_memory().unwrap();
    // Two tracks whose `$title` both render to "Same" -> colliding "Same.flac".
    // Insertion order fixes ascending ids: id_a < id_b.
    let id_a = db
        .upsert_track(&NewTrack {
            backing_path: std::path::PathBuf::from("/a.flac"),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 1,
            backing_size: 1,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();
    let id_b = db
        .upsert_track(&NewTrack {
            backing_path: std::path::PathBuf::from("/b.flac"),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 1,
            backing_size: 1,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();
    assert!(id_a < id_b, "insertion assigns ascending ids");
    db.replace_tags(id_a, &[Tag::new("title", "Same", 0)])
        .unwrap();
    db.replace_tags(id_b, &[Tag::new("title", "Same", 0)])
        .unwrap();

    let config = MountConfig {
        template: "$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let template = Template::parse(&config.template).expect("valid template");

    let mut alloc = InodeAllocator::new(false);
    let (tree, _snapshot) = Musefs::build_full(&db, &template, &config, &mut alloc).unwrap();

    let root = VirtualTree::ROOT;
    let bare = tree.lookup(root, "Same.flac").expect("bare name exists");
    let suffixed = tree
        .lookup(root, "Same (2).flac")
        .expect("suffixed name exists");
    // The LOWER id owns the bare name; the higher id is disambiguated. This
    // matches the incremental path's min-id rule (tree.rs introducing_id).
    assert_eq!(tree.inode_of_track(id_a), Some(bare));
    assert_eq!(tree.inode_of_track(id_b), Some(suffixed));
}

#[test]
fn entry_counts_reports_files_and_dirs() {
    use musefs_db::{Format, NewTrack, Tag};
    use std::collections::BTreeMap;

    let db = musefs_db::Db::open_in_memory().unwrap();
    // Two tracks under two distinct artist dirs -> 2 files, 2 dirs. Both counts
    // are >1, so this distinguishes the real result from every entry_counts
    // constant-return mutant ((0,0)/(0,1)/(1,0)/(1,1)).
    for (path, artist, title) in [("/a.flac", "Alice", "One"), ("/b.flac", "Bob", "Two")] {
        let id = db
            .upsert_track(&NewTrack {
                backing_path: path.into(),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 1,
                backing_size: 1,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[Tag::new("artist", artist, 0), Tag::new("title", title, 0)],
        )
        .unwrap();
    }

    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 0,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(db, cfg).unwrap();
    assert_eq!(fs.entry_counts(), (2, 2));
}

#[test]
fn getattr_size_cache_hit_detects_backing_change() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let backing = dir.path().join("a.mp3");
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(&backing, &bytes).unwrap();
    }

    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    // First getattr populates size_cache (miss path: full resolve).
    let attr1 = fs.getattr(file_inode).unwrap();
    assert!(attr1.size > 0, "baseline attr must be non-empty");

    // Second getattr with the file unchanged is a clean cache hit.
    let attr2 = fs.getattr(file_inode).unwrap();
    assert_eq!(attr1.size, attr2.size, "unchanged backing must stay a hit");

    // Change the backing file out-of-band, without any DB write — so
    // content_version is unchanged and the size_cache would otherwise hit.
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&backing)
            .unwrap();
        f.write_all(&[0u8; 64]).unwrap();
    }

    // getattr must now refuse to advertise stale attrs.
    assert!(
        matches!(fs.getattr(file_inode), Err(CoreError::BackingChanged(_))),
        "getattr must degrade to BackingChanged after an on-disk backing change"
    );
}

/// `TreeSnapshot::parent` is what `readdir` builds its `..` entry from, and a
/// nested tree is what tells a real answer apart from the degenerate ones: root
/// is its own parent, so a one-level tree cannot distinguish "the parent" from
/// "the root" or from "the inode itself".
#[test]
fn tree_snapshot_parent_reports_the_real_parent_of_a_nested_directory() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_album("Album");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let cfg = MountConfig {
        template: "$artist/$album/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(db, cfg).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let album = fs.lookup(artist, "Album").expect("album dir");
    let (_, file_inode, _) = fs.readdir(album).unwrap().into_iter().next().unwrap();
    assert!(
        artist > VirtualTree::ROOT && album > artist,
        "the fixture needs allocated inodes above the root: {artist}, {album}"
    );

    let snapshot = fs.tree_snapshot();
    assert_eq!(
        snapshot.parent(album),
        Some(artist),
        "a nested directory's parent is the directory above it"
    );
    assert_eq!(
        snapshot.parent(file_inode),
        Some(album),
        "a file's parent is the directory holding it"
    );
    assert_eq!(
        snapshot.parent(VirtualTree::ROOT),
        Some(VirtualTree::ROOT),
        "the root is its own parent"
    );
    assert_eq!(
        snapshot.parent(u64::MAX),
        None,
        "an inode this tree does not hold has no parent"
    );
}

/// `TreeSnapshot::id` names the pinned generation, and the FUSE layer keys
/// shared `readdir` listings on it (#675). Two things have to hold for that key
/// to mean anything: clones of one snapshot agree, and a snapshot of a rebuilt
/// tree does not agree with one taken before the rebuild. A constant would
/// satisfy the first and collapse the second, serving one generation's listing
/// to the next.
#[test]
fn tree_snapshot_id_distinguishes_generations_and_not_clones() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();

    let before = fs.tree_snapshot();
    // Re-tag out of band and refresh: the rebuild publishes a new tree.
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let track_id = db.list_tracks().unwrap().into_iter().next().unwrap().id;
        db.replace_tags(track_id, &[musefs_db::Tag::new("artist", "Nix", 0)])
            .unwrap();
    }
    assert!(
        fs.poll_refresh().unwrap(),
        "poll_refresh must detect the re-tag"
    );

    let after = fs.tree_snapshot();
    // The FUSE layer keys its listings by the generation, without keeping the tree (#864), and its
    // stateless listings rely on the order to never re-tag the current
    // generation back to one a late worker loaded before the refresh.
    assert_eq!(
        before.generation(),
        before.clone().generation(),
        "clones pin one generation"
    );
    assert!(
        after.generation() > before.generation(),
        "a refresh publishes a newer generation: {} after {}",
        after.generation(),
        before.generation()
    );
    assert_eq!(
        fs.tree_snapshot().generation(),
        after.generation(),
        "loading again without a refresh is the same generation"
    );
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let track_id = db.list_tracks().unwrap().into_iter().next().unwrap().id;
        db.replace_tags(track_id, &[musefs_db::Tag::new("artist", "Pix", 0)])
            .unwrap();
    }
    assert!(fs.poll_refresh().unwrap());
    assert_eq!(
        fs.tree_snapshot().generation(),
        after.generation() + 1,
        "each publish is exactly one generation on"
    );
}

/// The track `name` in directory `Art` resolves to on `fs`, and its inode.
fn art_holder(fs: &Musefs, name: &str) -> (i64, u64) {
    let art = fs.lookup(VirtualTree::ROOT, "Art").expect("Art is listed");
    let ino = fs
        .lookup(art, name)
        .unwrap_or_else(|| panic!("{name} is not listed"));
    let tree = fs.tree.load();
    match &tree.node(ino).expect("a listed inode has a node").kind {
        NodeKind::File { track_id } => (*track_id, ino),
        NodeKind::Dir => panic!("{name} is a directory"),
    }
}

/// A track under artist "Art" titled `title`, recorded but never probed.
fn add_art_track(dir: &std::path::Path, db: &Db, file: &str, title: &str) -> i64 {
    let id = db
        .upsert_track(&musefs_db::NewTrack {
            backing_path: dir.join(file),
            format: musefs_db::Format::Flac,
            audio_offset: 0,
            audio_length: 1,
            backing_size: 1,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();
    db.replace_tags(
        id,
        &[
            musefs_db::Tag::new("artist", "Art", 0),
            musefs_db::Tag::new("title", title, 0),
        ],
    )
    .unwrap();
    id
}

/// A refresh that creates a name collision must rank it as a fresh build of the
/// same store does. A mount that has been running and a mount opened after the
/// change are both serving that store, and a name must reach the same track on
/// either.
#[test]
fn an_incremental_refresh_ranks_a_new_collision_as_a_fresh_build_does() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");
    let db = Db::open(&db_path).unwrap();
    let low = add_art_track(dir.path(), &db, "one.flac", "Other");
    let high = add_art_track(dir.path(), &db, "two.flac", "X");
    assert!(low < high);

    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        ..MountConfig::default()
    };
    let running = Musefs::open(Db::open(&db_path).unwrap(), cfg.clone()).unwrap();
    assert_eq!(art_holder(&running, "X.flac").0, high);

    db.replace_tags(
        low,
        &[
            musefs_db::Tag::new("artist", "Art", 0),
            musefs_db::Tag::new("title", "X", 0),
        ],
    )
    .unwrap();
    assert!(running.poll_refresh().unwrap());
    let fresh = Musefs::open(Db::open(&db_path).unwrap(), cfg).unwrap();

    for name in ["X.flac", "X (2).flac"] {
        let (running_track, _) = art_holder(&running, name);
        let (fresh_track, _) = art_holder(&fresh, name);
        assert_eq!(
            running_track, fresh_track,
            "{name} must reach the same track on a running mount as on a fresh one"
        );
    }
}

/// A one-track mount over a backing file the caller is about to change out of
/// band, plus that track's inode and the backing path to change. Shared by the
/// `--trust-backing-mtime` tests, which differ only in which serve path they
/// then use to prove the cached attrs wrong. The `TempDir` is returned because
/// dropping it would take the store and the backing file with it.
fn drifting_mount(
    trust_backing_mtime: bool,
) -> (tempfile::TempDir, Musefs, u64, std::path::PathBuf) {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let backing = dir.path().join("a.mp3");
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(&backing, &bytes).unwrap();
    }

    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    (dir, fs, file_inode, backing)
}

/// Change the backing file's bytes without any DB write, so `content_version`
/// stays put and the size cache would otherwise keep hitting.
fn append_out_of_band(backing: &std::path::Path) {
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(backing)
        .unwrap();
    f.write_all(&[0u8; 64]).unwrap();
}

/// `--trust-backing-mtime` (#668) is scoped to the `getattr` hit path: the
/// cached attrs are served without the re-stat that
/// `getattr_size_cache_hit_detects_backing_change` relies on, while `open` —
/// which resolves through `HeaderCache::resolve` — still validates and still
/// refuses the changed backing. That scoping is the whole safety argument for
/// the flag, so both halves are asserted together.
#[test]
fn trust_backing_mtime_skips_the_getattr_restat_but_not_open() {
    let (_dir, fs, file_inode, backing) = drifting_mount(true);

    // Miss path: full resolve, populating size_cache.
    let before = fs.getattr(file_inode).unwrap();
    assert!(before.size > 0, "baseline attr must be non-empty");

    append_out_of_band(&backing);

    let after = fs
        .getattr(file_inode)
        .expect("trusted getattr must serve the cached attrs, not BackingChanged");
    assert_eq!(
        before.size, after.size,
        "trusted getattr must not re-stat, so the cached size stands"
    );
    assert!(
        matches!(
            fs.open_handle(file_inode),
            Err(CoreError::BackingChanged(_))
        ),
        "open must still validate: the flag is scoped to getattr"
    );

    // And that open bounds the staleness the flag admits. Without dropping the
    // attrs it just proved wrong, `getattr` would keep serving the pre-change
    // size for as long as the store went unupdated — the flag's documented
    // window is "until the next open", not "forever".
    assert!(
        matches!(fs.getattr(file_inode), Err(CoreError::BackingChanged(_))),
        "the failed open must have dropped the attrs it proved wrong"
    );
}

/// The stateless read path — no prior `open`, so no handle — proves the cached
/// attrs wrong the same way, and must retire them the same way. It resolves and
/// validates per read rather than through a held fd, so it is the path a client
/// that only ever `pread`s takes, and under `--trust-backing-mtime` it is then
/// the only thing standing between a changed backing and an indefinitely stale
/// `stat`.
#[test]
fn trust_backing_mtime_stateless_read_also_retires_the_cached_attrs() {
    let (_dir, fs, file_inode, backing) = drifting_mount(true);

    let before = fs.getattr(file_inode).unwrap();
    assert!(before.size > 0, "baseline attr must be non-empty");

    append_out_of_band(&backing);

    assert_eq!(
        fs.getattr(file_inode).unwrap().size,
        before.size,
        "trusted getattr serves the cached size until something proves it wrong"
    );
    assert!(
        matches!(
            fs.read(file_inode, None, 0, 1 << 20),
            Err(CoreError::BackingChanged(_))
        ),
        "a read with no handle must still validate the backing file"
    );
    assert!(
        matches!(fs.getattr(file_inode), Err(CoreError::BackingChanged(_))),
        "the failed read must have dropped the attrs it proved wrong"
    );
}

#[test]
fn open_rejects_template_with_control_byte() {
    let db = musefs_db::Db::open_in_memory().unwrap();
    let config = MountConfig {
        template: "a\0b/$title".to_string(),
        fallbacks: std::collections::BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    assert!(matches!(
        Musefs::open(db, config),
        Err(crate::CoreError::InvalidTemplate(_))
    ));
}

#[test]
fn telemetry_counts_open_handles() {
    use crate::scan::scan_directory;
    use id3::TagLike;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    {
        let mut tag = id3::Tag::new();
        tag.set_artist("Pix");
        tag.set_title("Song");
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
        bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
        std::fs::write(dir.path().join("a.mp3"), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let cfg = MountConfig {
        template: "$artist/$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: std::time::Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: false,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Pix").expect("artist dir");
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    let base = fs.telemetry().handles_open;
    let fh = fs.open_handle(file_inode).unwrap();
    assert_eq!(fs.telemetry().handles_open, base + 1);
    fs.release_handle(fh);
    assert_eq!(fs.telemetry().handles_open, base);
}

/// The suppressed-warn count reaches the metrics surface through `telemetry()`,
/// so `musefs_serve_warns_suppressed_total` tracks the live limiter rather than
/// a constant (#653). Delta-based and `>`: the limiter is a process-wide static
/// shared with everything else in this test binary.
#[test]
fn telemetry_surfaces_serve_warns_suppressed() {
    let (_dir, fs) = fs_with_poll_interval(std::time::Duration::ZERO);
    let before = fs.telemetry().serve_warns_suppressed;
    // Well past the per-window burst budget, so warns are certainly dropped.
    for i in 0..64 {
        crate::serve_warn!("telemetry warn probe {i}");
    }
    assert!(
        fs.telemetry().serve_warns_suppressed > before,
        "an over-budget burst must move the counter telemetry reports"
    );
}

/// `drain_prefetch` must report the pool's real state, not a constant: trivially
/// satisfied when Phase 2 is off (there is no pool), busy while a job is still
/// outstanding, and satisfied again once that job lands. The busy answer is what
/// callers rely on — the read benches sample the prefetch counters behind this
/// barrier and tear down an in-process backing filesystem after it.
#[test]
fn drain_prefetch_reports_the_pool_state() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("backing.bin");
    // Large enough that the job cannot finish in the time it takes to ask.
    std::fs::write(&path, vec![3u8; 16 * 1024 * 1024]).unwrap();
    let file = Arc::new(std::fs::File::open(&path).unwrap());
    let len = std::fs::metadata(&path).unwrap().len();

    let cfg = |prefetch: bool| MountConfig {
        template: "$title".to_string(),
        fallbacks: BTreeMap::new(),
        default_fallback: "Unknown".to_string(),
        mode: Mode::Synthesis,
        poll_interval: Duration::ZERO,
        case_insensitive: false,
        read_ahead_budget: 64 * 1024 * 1024,
        read_ahead_prefetch: prefetch,
        skip_on_missing: false,
        trust_backing_mtime: false,
    };

    let off = Musefs::open(musefs_db::Db::open_in_memory().unwrap(), cfg(false)).unwrap();
    assert!(
        off.drain_prefetch(Duration::ZERO),
        "no pool to wait for when Phase 2 is off"
    );

    let on = Musefs::open(musefs_db::Db::open_in_memory().unwrap(), cfg(true)).unwrap();
    assert!(on.drain_prefetch(Duration::ZERO), "a fresh pool is idle");

    let buf = Arc::new(std::sync::Mutex::new(crate::readahead::ReadAhead::new(
        on.readahead_pool.per_stream_cap(),
    )));
    // Gate the job on the target buffer's lock rather than on the read being
    // slow: a worker has to take that lock to store its window. A helper thread
    // holds it on a timer (`rx` confirms it is held before the job is queued),
    // so the job stays outstanding for a fixed window and a `drain` that wrongly
    // keeps waiting still finishes the test rather than deadlocking against it.
    let (tx, rx) = std::sync::mpsc::channel();
    let gate_buf = Arc::clone(&buf);
    let gate = std::thread::spawn(move || {
        let held = gate_buf.lock().unwrap();
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        drop(held);
    });
    rx.recv().unwrap();

    on.prefetch
        .as_ref()
        .expect("Phase 2 enabled")
        .request(crate::readahead::PrefetchJob {
            ctx: Arc::new(crate::readahead::PrefetchContext {
                file,
                buf: Arc::clone(&buf),
                pool: Arc::clone(&on.readahead_pool),
                epoch: Arc::new(AtomicU64::new(0)),
                dispatched_epoch: 0,
                len,
                backing_len: len,
            }),
            start: 0,
        });
    assert!(
        !on.drain_prefetch(Duration::ZERO),
        "a pool with an outstanding job is not drained"
    );
    gate.join().unwrap();
    assert!(
        on.drain_prefetch(Duration::from_secs(30)),
        "the pool drains once the job finishes"
    );
}

/// `VirtualMtime::nanos` is the whole of #725's mechanism: the sub-second part
/// a `stat` reports, derived from the store's change counter.
///
/// Tested here rather than only through the FUSE conversion that consumes it.
/// A public method whose only coverage lives in a downstream crate is a method
/// this crate's own mutation gate cannot see — and it did not: both mutants on
/// this function survived a `musefs-core`-scoped run until these landed.
#[test]
fn nanos_is_the_content_version_folded_into_the_sub_second_range() {
    let at = |content_version| {
        VirtualMtime {
            secs: 0,
            content_version,
        }
        .nanos()
    };

    // It is the counter itself while the counter fits.
    assert_eq!(at(0), 0);
    assert_eq!(at(1), 1);
    assert_eq!(at(999_999_999), 999_999_999);

    // Past a billion it wraps, which is the documented collision.
    assert_eq!(at(1_000_000_000), 0);
    assert_eq!(at(1_000_000_007), 7);

    // The property that actually matters: consecutive versions differ, so a
    // bump always moves the reported timestamp.
    for v in [0, 1, 42, 999_999_998, 1_000_000_000, i64::MAX - 1] {
        assert_ne!(at(v), at(v + 1), "version {v} and {} collide", v + 1);
    }

    // And the result is always a legal `tv_nsec`, including for a negative
    // version the column's CHECK is supposed to forbid — `rem_euclid`, not `%`,
    // so a reader that trusted the CHECK and was wrong still produces something
    // the kernel accepts.
    for v in [i64::MIN, -1, 0, i64::MAX] {
        assert!(at(v) < 1_000_000_000, "version {v} -> {}", at(v));
    }
}

/// A mount of `n` tracks, of which each has `text` bytes of a comment in its header.
fn mount_with_comments(n: usize, text: usize) -> (tempfile::TempDir, musefs_db::Db, Musefs) {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..n {
        std::fs::write(
            dir.path().join(format!("{i}.mp3")),
            [0xFF, 0xFB, 0x90, 0, 5, 6],
        )
        .unwrap();
    }
    let store = dir.path().join("m.db");
    let db = musefs_db::Db::open(&store).unwrap();
    crate::scan_directory(&db, dir.path()).unwrap();
    for (i, track) in db.list_tracks().unwrap().iter().enumerate() {
        let tags = [
            musefs_db::Tag::new("title", &format!("{i}"), 0),
            musefs_db::Tag::new("comment", &"x".repeat(text), 0),
        ];
        db.replace_tags(track.id, &tags).unwrap();
    }
    let config = MountConfig {
        template: "$title".to_string(),
        poll_interval: std::time::Duration::ZERO,
        ..MountConfig::default()
    };
    let fs = Musefs::open(musefs_db::Db::open(&store).unwrap(), config).unwrap();
    (dir, db, fs)
}

fn track_inodes(fs: &Musefs) -> Vec<u64> {
    let listed = fs.readdir(VirtualTree::ROOT).unwrap();
    listed.into_iter().map(|(_, inode, _)| inode).collect()
}

/// #865: the index of a long M4A is several MiB, and on a machine with many CPUs a header
/// of 1 MiB was already too large to be kept.
#[test]
fn a_large_header_is_kept_and_built_once() {
    const TEXT: usize = 14 << 20;
    let (_dir, _db, fs) = mount_with_comments(1, TEXT);
    let inode = track_inodes(&fs)[0];
    let start = std::sync::Barrier::new(8);
    let handles: Vec<Fh> = std::thread::scope(|threads| {
        let opens: Vec<_> = (0..8)
            .map(|_| {
                threads.spawn(|| {
                    start.wait();
                    fs.open_handle(inode).unwrap()
                })
            })
            .collect();
        opens.into_iter().map(|open| open.join().unwrap()).collect()
    });
    let now = fs.telemetry();
    assert_eq!((now.handles_open, now.cache_header_entries), (8, 1));
    assert!(now.cache_header_bytes > TEXT as u64);
    assert_eq!(now.header_bytes_held, now.cache_header_bytes, "one for all");
    for fh in handles {
        fs.release_handle(fh);
    }
    assert_eq!(fs.telemetry().header_bytes_held, now.cache_header_bytes);
}

/// What the cache lets go of still counts for as long as an open file holds it.
#[test]
fn headers_that_only_open_files_hold_are_counted() {
    let (_dir, db, fs) = mount_with_comments(2, 10_000);
    let inode = track_inodes(&fs)[0];
    let fh = fs.open_handle(inode).unwrap();
    let held = fs.telemetry().header_bytes_held;
    assert!(held > 10_000);
    for track in db.list_tracks().unwrap() {
        db.delete_track(track.id).unwrap();
    }
    assert!(fs.poll_refresh().unwrap());
    let now = fs.telemetry();
    assert_eq!((now.cache_header_bytes, now.header_bytes_held), (0, held));
    fs.release_handle(fh);
    assert_eq!(fs.telemetry().header_bytes_held, 0);
}

/// A file that waits to be closed is all that is left of its handle (#863): with hundreds
/// of them waiting for a slow disk, their headers would come to gigabytes.
#[test]
fn a_file_that_waits_to_be_closed_holds_nothing_else() {
    let (_dir, db, fs) = mount_with_comments(3, 10_000);
    let handles: Vec<Fh> = (track_inodes(&fs).iter())
        .map(|&inode| fs.open_handle(inode).unwrap())
        .collect();
    let files: Vec<_> = (handles.iter())
        .map(|fh| {
            let handle = fs.handles.get(fh.slab_key()).unwrap();
            Arc::downgrade(&handle.layout.load().backing.file)
        })
        .collect();
    for (track, &fh) in db.list_tracks().unwrap().iter().zip(&handles) {
        fs.read(track_inodes(&fs)[0], Some(fh), 0, 20_000).unwrap();
        db.delete_track(track.id).unwrap();
    }
    assert!(fs.poll_refresh().unwrap());
    assert!(fs.telemetry().header_bytes_held > 30_000);
    let open = |files: &[std::sync::Weak<std::fs::File>]| {
        files.iter().filter(|file| file.strong_count() > 0).count()
    };
    let waiting: Vec<_> = (handles.iter())
        .map(|&fh| fs.detach_handle(fh).unwrap())
        .collect();
    let now = fs.telemetry();
    assert_eq!((now.handles_open, now.header_bytes_held), (0, 0));
    assert_eq!(now.readahead_charged_bytes, 0);
    assert_eq!(open(&files), 3);
    drop(waiting);
    assert_eq!(open(&files), 0);
}

/// #867: what a prefetch brings after the handle is gone is not counted.
#[test]
fn a_prefetch_that_outlives_its_handle_leaves_nothing_counted() {
    let (_dir, _db, fs) = mount_with_comments(1, 10);
    let fh = fs.open_handle(track_inodes(&fs)[0]).unwrap();
    let handle = Arc::clone(&*fs.handles.get(fh.slab_key()).unwrap());
    let reading = Arc::clone(&handle.layout.load().backing);
    drop(handle);
    fs.release_handle(fh);
    // A read that is still under way begins a prefetch, and ends.
    let (pool, buffer) = (Arc::clone(&reading.pool), Arc::clone(&reading.readahead));
    let (epoch, begun) = (
        Arc::clone(&reading.epoch),
        reading.epoch.load(Ordering::Acquire),
    );
    drop(reading);
    let stored = crate::readahead::try_store_prefetch(&pool, &buffer, &epoch, begun, 0, vec![1; 9]);
    assert!(!stored);
    assert_eq!(fs.telemetry().readahead_charged_bytes, 0);
}

/// #864.
#[test]
fn an_old_tree_goes_when_nothing_uses_it() {
    let (_dir, db, fs) = mount_with_comments(3, 10);
    let old = fs.tree_snapshot();
    assert_eq!(fs.telemetry().trees, 1);
    let id = db.list_tracks().unwrap()[0].id;
    for (title, trees) in [("a", 2), ("b", 2)] {
        db.replace_tags(id, &[musefs_db::Tag::new("title", title, 0)])
            .unwrap();
        assert!(fs.poll_refresh().unwrap());
        assert_eq!(fs.telemetry().trees, trees);
    }
    drop(old);
    assert_eq!(fs.telemetry().trees, 1);
}

/// #867: one that is not in the tree has no place in the caches, since no refresh would
/// take it out. It is served all the same: an open file can be hidden from the tree.
#[test]
fn a_track_that_is_not_in_the_tree_is_served_and_not_cached() {
    let (dir, db, fs) = mount_with_comments(1, 10);
    std::fs::write(dir.path().join("new.mp3"), [0xFF, 0xFB, 0x90, 0, 5, 6]).unwrap();
    crate::scan_directory(&db, dir.path()).unwrap();
    let id = db.list_tracks().unwrap().last().unwrap().id;
    let inode = crate::tree::track_inode(id).unwrap();
    let cached = || {
        let now = fs.telemetry();
        (now.cache_header_entries, now.cache_size_entries)
    };
    let size = fs.getattr(inode).unwrap().size;
    assert_eq!(cached(), (0, 0));
    assert!(fs.poll_refresh().unwrap());
    assert_eq!(fs.getattr(inode).unwrap().size, size);
    assert_eq!(cached(), (1, 1));
}

/// A mount of `$artist/$title` on a store that has `songs`, and a second connection to it.
fn mount_of(songs: &[(&str, &str)], case_insensitive: bool) -> (tempfile::TempDir, Db, Musefs) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let db = Db::open(&path).unwrap();
    for (n, (artist, title)) in songs.iter().enumerate() {
        add_song(&db, n, artist, title);
    }
    let config = MountConfig {
        template: "$artist/$title".to_string(),
        poll_interval: std::time::Duration::ZERO,
        case_insensitive,
        skip_on_missing: true,
        ..MountConfig::default()
    };
    let fs = Musefs::open(Db::open(&path).unwrap(), config).unwrap();
    (dir, db, fs)
}

/// Song number `n`, by the name of its file. One without a title is not shown.
fn add_song(db: &Db, n: usize, artist: &str, title: &str) -> i64 {
    let id = add_art_track(std::path::Path::new("/music"), db, &n.to_string(), "");
    retag(db, id, artist, title);
    id
}

fn retag(db: &Db, id: i64, artist: &str, title: &str) {
    let mut tags = vec![musefs_db::Tag::new("artist", artist, 0)];
    if !title.is_empty() {
        tags.push(musefs_db::Tag::new("title", title, 0));
    }
    db.replace_tags(id, &tags).unwrap();
}

/// Every folder below `at`, with what it lists and its time.
type Folders = HashMap<u64, (Vec<(String, u64, bool)>, std::time::SystemTime)>;

fn folders(fs: &Musefs, at: u64, found: &mut Folders) {
    let listing = fs.readdir(at).unwrap();
    for &(_, inode, is_dir) in &listing {
        if is_dir {
            folders(fs, inode, found);
        }
    }
    found.insert(at, (listing, fs.folder_time(at)));
}

fn all_folders(fs: &Musefs) -> Folders {
    let mut found = HashMap::new();
    folders(fs, VirtualTree::ROOT, &mut found);
    found
}

/// How a refresh comes by the new tree.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// It changes the old one.
    Ordinary,
    /// That fails, and it builds a new one after all.
    Fallback,
    /// It does not know what changed, and builds a new one.
    Full,
}

const WAYS: [Way; 3] = [Way::Ordinary, Way::Fallback, Way::Full];

/// Refresh by `way`, and return the way it was. After one that was full, the next is too.
fn refresh(dir: &tempfile::TempDir, fs: &Musefs, way: Way) -> Way {
    let gaps = fs.gap_fallbacks_for_test();
    if way == Way::Full {
        let conn = rusqlite::Connection::open(dir.path().join("m.db")).unwrap();
        conn.execute("DELETE FROM track_changes", []).unwrap();
    }
    fs.force_apply_failure_for_test(way == Way::Fallback);
    assert!(fs.poll_refresh().unwrap(), "{way:?}");
    let full = fs.gap_fallbacks_for_test() > gaps;
    assert!(full || way != Way::Full);
    if full { Way::Full } else { way }
}

/// Without it the tests of the fallback would be tests of the ordinary way, and pass.
#[test]
fn the_failure_that_tests_ask_for_is_met_once() {
    let (_dir, db, fs) = mount_of(&[("A", "One")], false);
    let waits = || fs.force_apply_fail.load(Ordering::Acquire);
    fs.force_apply_failure_for_test(true);
    assert!(waits());
    add_song(&db, 1, "A", "Two");
    assert!(fs.poll_refresh().unwrap());
    assert!(!waits(), "the refresh did not meet it");
}

/// Nothing is gone then, so the old tree has no sign of it (#944).
#[test]
fn a_song_that_is_only_added_moves_the_time_of_its_folder() {
    for way in WAYS {
        let (dir, db, fs) = mount_of(&[("A", "One"), ("B", "Two")], false);
        let [a, b] = ["A", "B"].map(|name| fs.lookup(VirtualTree::ROOT, name).unwrap());
        for folder in [VirtualTree::ROOT, a, b] {
            assert_eq!(fs.folder_time(folder), fs.mounted_at(), "{way:?}");
        }

        add_song(&db, 2, "A", "Three");
        assert_eq!(refresh(&dir, &fs, way), way);
        let first = fs.folder_time(a);
        assert!(first > fs.mounted_at(), "{way:?}: a song in a folder");
        assert_eq!(
            fs.folder_time(b),
            fs.mounted_at(),
            "{way:?}: another folder"
        );
        assert_eq!(
            fs.folder_time(VirtualTree::ROOT),
            fs.mounted_at(),
            "{way:?}"
        );

        add_song(&db, 3, "C", "Four");
        assert_eq!(refresh(&dir, &fs, way), way);
        let c = fs.lookup(VirtualTree::ROOT, "C").unwrap();
        assert!(fs.folder_time(c) > first, "{way:?}: a folder that is new");
        assert_eq!(
            fs.folder_time(VirtualTree::ROOT),
            fs.folder_time(c),
            "{way:?}"
        );
        assert_eq!(fs.folder_time(a), first, "{way:?}: one that stays as it is");
    }
}

#[test]
fn a_retag_that_changes_no_name_leaves_the_time_of_the_folder() {
    for way in WAYS {
        let (dir, db, fs) = mount_of(&[("A", "One")], false);
        let a = fs.lookup(VirtualTree::ROOT, "A").unwrap();
        let id = db.list_tracks().unwrap()[0].id;
        let tags = [("artist", "A"), ("title", "One"), ("comment", "new")];
        db.replace_tags(id, &tags.map(|(k, v)| musefs_db::Tag::new(k, v, 0)))
            .unwrap();
        assert_eq!(refresh(&dir, &fs, way), way);
        assert_eq!(fs.folder_time(a), fs.mounted_at(), "{way:?}");
    }
}

#[test]
fn a_folders_time_is_later_after_each_change_whatever_the_clock_says() {
    use std::time::Duration;
    let mounted = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let entries = [(1, "A/One.flac".into()), (2, "B/Two.flac".into())];
    let tree = VirtualTree::build(&entries);
    let [a, b] = ["A", "B"].map(|name| tree.lookup(VirtualTree::ROOT, name).unwrap());
    let start = FolderTimes::new(mounted);

    // A clock that has not moved since the mount, twice, and then one that was set back.
    let nanosecond = Duration::from_nanos(1);
    let once = start.after_change(&[a], &tree, mounted);
    assert_eq!(once.of(a), mounted + nanosecond);
    let twice = once.after_change(&[a], &tree, mounted);
    assert_eq!(twice.of(a), mounted + 2 * nanosecond);
    let back = twice.after_change(&[b], &tree, mounted - Duration::from_secs(3600));
    assert_eq!(
        back.of(b),
        mounted + 3 * nanosecond,
        "later than of any folder"
    );
    assert_eq!(back.of(a), twice.of(a), "it did not change");

    // One that moves is what counts. A refresh in which no folder changed gives no time.
    let hour = mounted + Duration::from_secs(3600);
    let idle = back.after_change(&[], &tree, hour + Duration::from_secs(9));
    let on = idle.after_change(&[a, b], &tree, hour);
    assert_eq!([on.of(a), on.of(b)], [hour; 2]);
    assert_eq!(on.of(VirtualTree::ROOT), mounted);
}

/// The judge is what the mount lists before and after, folder by folder.
#[test]
fn a_folders_time_moves_when_what_it_lists_changes_and_only_then() {
    let mut taken = Vec::new();
    for seed in 1..=60_u64 {
        let folds = seed % 2 == 0;
        // SplitMix64.
        let mut state = seed;
        let mut below = |n: usize| {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            usize::try_from((z ^ (z >> 31)) % n as u64).unwrap()
        };
        // Names that clash, that differ in case, and that look like ranks. An empty title
        // hides the song.
        let artists = ["A", "a", "B", "B (2)", "C"];
        let titles = ["One", "one", "One (2)", "Two", ""];
        let songs: Vec<_> = (0..6)
            .map(|_| (artists[below(5)], titles[below(5)]))
            .collect();
        let (dir, db, fs) = mount_of(&songs, folds);
        let mut added = songs.len();
        let mut before = all_folders(&fs);
        for step in 0..12 {
            for _ in 0..=below(3) {
                let tracks = db.list_tracks().unwrap();
                let (artist, title) = (artists[below(5)], titles[below(5)]);
                match (below(4), tracks.is_empty()) {
                    (0, _) | (_, true) => {
                        add_song(&db, added, artist, title);
                        added += 1;
                    }
                    (1, _) => {
                        db.delete_track(tracks[below(tracks.len())].id).unwrap();
                    }
                    _ => retag(&db, tracks[below(tracks.len())].id, artist, title),
                }
            }
            let way = if folds {
                // Such a mount never changes the old tree.
                assert!(fs.poll_refresh().unwrap());
                Way::Full
            } else {
                refresh(&dir, &fs, WAYS[below(3)])
            };
            taken.push(way);
            let after = all_folders(&fs);
            let latest = before.values().map(|(_, time)| *time).max().unwrap();
            for (folder, (listing, time)) in &after {
                let what = format!("seed {seed}, step {step}, {way:?}: {folder} {listing:?}");
                match before.get(folder) {
                    Some((old, old_time)) if old == listing => assert_eq!(time, old_time, "{what}"),
                    _ => assert!(*time > latest, "{what}"),
                }
            }
            assert!(
                fs.tree.load().folder_times.len() <= after.len(),
                "seed {seed}, step {step}: a time is kept for a folder that is gone"
            );
            before = after;
        }
    }
    for way in WAYS {
        let times = taken.iter().filter(|&&w| w == way).count();
        assert!(times > 50, "{way:?} only {times} times");
    }
}

/// The timer's schedule (#990), from given times.
#[test]
fn an_idle_mount_looks_when_its_interval_or_its_pause_is_over() {
    use super::refresh::{LastLook, until_next_look};
    use std::time::{Duration, Instant};
    const HOUR: u64 = 3_600_000;
    let ended = Instant::now();
    // The interval, then the wait after a look that went well, and after one that failed.
    for (interval, good, failed) in [
        (0, 1000, 1000),
        (1, 1, 100),
        (99, 99, 100),
        (100, 100, 100),
        (101, 101, 101),
        (999, 999, 999),
        (1000, 1000, 1000),
        (1001, 1001, 1000),
        (HOUR, HOUR, 1000),
    ] {
        for (failed, wait) in [(false, good), (true, failed)] {
            let left = |ms| {
                let now = ended + Duration::from_millis(ms);
                until_next_look(
                    Duration::from_millis(interval),
                    LastLook { ended, failed },
                    now,
                )
            };
            let what = format!("an interval of {interval} ms, failed: {failed}");
            assert_eq!(left(0), Duration::from_millis(wait), "{what}");
            assert_eq!(left(wait - 1), Duration::from_millis(1), "{what}");
            assert_eq!(left(wait), Duration::ZERO, "{what}");
            assert_eq!(left(wait + 5000), Duration::ZERO, "{what}");
        }
    }
}

#[test]
fn a_look_that_is_under_way_is_asked_about_again_within_a_second() {
    for (interval, again) in [(0, 1000), (1, 1), (200, 200), (1000, 1000), (60_000, 1000)] {
        let (_d, fs) = fs_with_poll_interval(std::time::Duration::from_millis(interval));
        assert_eq!(
            fs.look_again_after(),
            std::time::Duration::from_millis(again)
        );
    }
}

/// Whoever made the mount look, the timer counts from then.
#[test]
fn a_look_that_a_request_made_puts_off_the_timer() {
    use std::time::Duration;
    let interval = Duration::from_mins(1);
    let (_d, fs) = fs_with_poll_interval(interval);
    let long_ago = Duration::from_secs(50);
    let left = Duration::from_secs(10);
    let backdate = |fs: &Musefs| {
        let ended = std::time::Instant::now().checked_sub(long_ago).unwrap();
        *fs.last_look.lock().unwrap() = super::refresh::LastLook {
            ended,
            failed: false,
        };
    };
    backdate(&fs);
    assert!(!fs.poll_refresh().unwrap(), "too early to look");
    assert!(
        fs.until_next_look() <= left,
        "one that did not look does not count"
    );
    fs.expire_poll_debounce_for_test();
    assert!(!fs.poll_refresh().unwrap(), "it looked, and found nothing");
    assert!(fs.until_next_look() > left);
}

/// Every way to fail has the timer wait, also those after which a request need not.
#[test]
fn every_failed_look_has_the_timer_pause() {
    use std::time::Duration;
    type Fail = fn(&Musefs);
    let ways: [(&str, Fail); 2] = [
        ("the store cannot be read", |fs| {
            fs.force_poll_read_errors_for_test(true);
        }),
        ("the rebuild after a poisoned lock", |fs| {
            fs.mark_needs_rebuild_for_test();
            fs.force_rebuild_errors_for_test(true);
        }),
    ];
    for (what, fail) in ways {
        let (_d, fs) = fs_with_poll_interval(Duration::from_hours(1));
        fs.expire_poll_debounce_for_test();
        fail(&fs);
        assert!(fs.last_failed_look_for_test().is_none(), "{what}");
        assert!(fs.poll_refresh().is_err(), "{what}");
        assert!(fs.last_failed_look_for_test().is_some(), "{what}");
        let wait = fs.until_next_look();
        assert!(!wait.is_zero() && wait <= Duration::from_secs(1), "{what}");
    }
}

/// A panic is caught on the refresh lane, so the timer goes on after it.
#[test]
fn a_look_that_panics_has_the_timer_pause() {
    let (dir, fs) = fs_with_poll_interval(std::time::Duration::ZERO);
    let audio = dir.path().join("a.mp3");
    std::fs::write(&audio, [0xFF, 0xFB, 1, 2, 3, 4]).unwrap();
    let db = musefs_db::Db::open(dir.path().join("m.db")).unwrap();
    crate::scan::scan_directory(&db, dir.path()).unwrap();
    let look = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fs.poll_refresh_notify(|_| panic!("on purpose"))
    }));
    assert!(look.is_err());
    assert!(fs.last_failed_look_for_test().is_some());
}

/// A mount whose store has an edit that it has not looked for yet, though it is time to.
fn fs_with_an_edit(
    interval: std::time::Duration,
    case_insensitive: bool,
) -> (tempfile::TempDir, Musefs) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.mp3"), [0xFF, 0xFB, 1, 2, 3, 4]).unwrap();
    let store = || musefs_db::Db::open(dir.path().join("m.db")).unwrap();
    let cfg = MountConfig {
        poll_interval: interval,
        case_insensitive,
        ..MountConfig::default()
    };
    let fs = Musefs::open(store(), cfg).unwrap();
    crate::scan::scan_directory(&store(), dir.path()).unwrap();
    fs.expire_poll_debounce_for_test();
    assert!(fs.poll_due());
    (dir, fs)
}

/// Ways for a refresh to fail: what to call it, whether the mount folds case, and what has
/// it fail.
type WayToFail = (&'static str, bool, fn(&std::path::Path, &Musefs));

const WAYS_TO_FAIL: [WayToFail; 4] = [
    ("a rebuild", false, |_, fs| {
        fs.force_rebuild_errors_for_test(true);
        assert!(fs.poll_refresh().is_err());
    }),
    ("a rebuild that folds case", true, |_, fs| {
        fs.force_rebuild_errors_for_test(true);
        assert!(fs.poll_refresh().is_err());
    }),
    ("the read after a changelog gap", false, |dir, fs| {
        let db = musefs_db::Db::open(dir.join("m.db")).unwrap();
        let last = db.changelog_since(0).unwrap().max_seq;
        db.delete_changelog_through_for_test(last).unwrap();
        fs.force_gap_read_errors_for_test(true);
        assert!(fs.poll_refresh().is_err());
        assert_eq!(fs.gap_fallbacks_for_test(), 1);
    }),
    ("a panic", false, |_, fs| {
        let look = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fs.poll_refresh_notify(|_| panic!("on purpose"))
        }));
        assert!(look.is_err());
    }),
];

/// Else each request starts another one, for as long as they fail (#996).
#[test]
fn a_request_waits_after_every_failed_refresh() {
    for (what, case_insensitive, fail) in WAYS_TO_FAIL {
        let (dir, fs) = fs_with_an_edit(std::time::Duration::from_hours(1), case_insensitive);
        fail(dir.path(), &fs);
        assert!(!fs.needs_rebuild_is_set_for_test(), "{what}");
        assert!(!fs.poll_due(), "{what}: a request may try again at once");
        fs.expire_refresh_backoff_for_test();
        assert!(fs.poll_due(), "{what}: the pause does not end");
    }
}

#[test]
fn a_request_waits_after_no_failure_with_an_interval_of_zero() {
    for (what, case_insensitive, fail) in WAYS_TO_FAIL {
        let (dir, fs) = fs_with_an_edit(std::time::Duration::ZERO, case_insensitive);
        fail(dir.path(), &fs);
        assert!(fs.poll_due(), "{what}");
    }
}

#[test]
fn a_failed_rebuild_after_a_poisoned_lock_has_no_request_wait() {
    for case_insensitive in [false, true] {
        let (_d, fs) = fs_with_an_edit(std::time::Duration::from_hours(1), case_insensitive);
        fs.mark_needs_rebuild_for_test();
        fs.force_rebuild_errors_for_test(true);
        assert!(fs.poll_refresh().is_err());
        assert!(fs.poll_due());
    }
}
