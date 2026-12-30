mod common;
use common::make_flac;
use common::{streaminfo_body, vorbis_comment_body};
use musefs_core::{CoreError, Invalidation, MountConfig, Musefs, VirtualTree, scan_directory};

fn config() -> MountConfig {
    let mut config = MountConfig::default();
    config.template = "$artist/$title".to_string();
    config.poll_interval = std::time::Duration::ZERO;
    config.case_insensitive = false;
    config
}

fn scanned_db(dir: &std::path::Path) -> musefs_db::Db {
    let a = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &[0xAB; 64],
    );
    std::fs::write(dir.join("a.flac"), &a).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();
    // Use an on-disk DB? in-memory is fine; scan writes absolute backing paths.
    scan_directory(&db, dir).unwrap();
    db
}

#[test]
fn lookup_getattr_readdir_and_read_through_the_facade() {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();

    // Tree: /Alice/Song.flac
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").expect("artist dir");
    let dattr = fs.getattr(artist).unwrap();
    assert!(dattr.is_dir);

    let entries = fs.readdir(artist).unwrap();
    assert_eq!(entries.len(), 1);
    let (name, file_inode, is_dir) = entries.into_iter().next().unwrap();
    assert_eq!(name, "Song.flac");
    assert!(!is_dir);

    let fattr = fs.getattr(file_inode).unwrap();
    assert!(!fattr.is_dir);
    assert!(fattr.size > 0);

    // Reading the whole file yields a valid FLAC whose TITLE is the synthesized value.
    let bytes = fs.read(file_inode, None, 0, fattr.size).unwrap();
    assert_eq!(bytes.len() as u64, fattr.size);
    let tag = metaflac::Tag::read_from(&mut std::io::Cursor::new(&bytes)).unwrap();
    assert_eq!(
        tag.vorbis_comments()
            .unwrap()
            .get("TITLE")
            .map(std::vec::Vec::as_slice),
        Some(["Song".to_string()].as_slice())
    );
}

/// The names of the formats in the store will not do: no player looks for a `.vorbis` or an
/// `.oggflac` file (#923).
#[test]
fn each_format_is_served_with_the_extension_that_players_know() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let audio = [0x11; 64];
    let picture = common::picture_block_body(b"picture");
    common::write_flac(&at("a.flac"), &[], &audio);
    common::write_mp3(
        &at("a.mp3"),
        musefs_format::fuzz_check::fixtures::MP3_FIXTURE_AUDIO,
    );
    common::write_m4a(&at("a.m4a"), &audio);
    // Each Ogg file under a name that is right for another codec: the codec decides.
    common::write_ogg(&at("opus.ogg"), &audio);
    common::write_ogg_vorbis(&at("vorbis.oga"), &[], None, &audio);
    common::write_oggflac_with_art(&at("flac.opus"), &[], &picture, &audio);
    common::write_wav(&at("a.wav"), &audio);
    // An M4A too, and only its name tells it apart (#929).
    common::write_m4a(&at("book.M4B"), &audio);

    // The two ways to render a path.
    for skip_on_missing in [false, true] {
        let db = musefs_db::Db::open_in_memory().unwrap();
        scan_directory(&db, dir.path()).unwrap();
        let mut config = config();
        config.template = "song".to_string();
        config.skip_on_missing = skip_on_missing;
        let fs = Musefs::open(db, config).unwrap();

        let entries = fs.readdir(VirtualTree::ROOT).unwrap();
        let mut names: Vec<_> = entries.iter().map(|(name, ..)| name.clone()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "song.flac",
                "song.m4a",
                "song.m4b",
                "song.mp3",
                "song.oga",
                "song.ogg",
                "song.opus",
                "song.wav"
            ]
        );
    }
}

#[test]
fn parent_exposes_the_tree_hierarchy() {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    assert_eq!(fs.parent(artist), Some(VirtualTree::ROOT));
    assert_eq!(fs.parent(VirtualTree::ROOT), Some(VirtualTree::ROOT));
    assert_eq!(fs.parent(424_242), None);
}

#[test]
fn refresh_rebuilds_tree_after_new_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();
    assert!(fs.lookup(VirtualTree::ROOT, "Alice").is_some());
    assert!(fs.lookup(VirtualTree::ROOT, "Bob").is_none());

    // This test only asserts refresh_for_test() runs and the tree is rebuilt from
    // the DB; adding rows would require a handle to the DB, which Musefs now owns.
    // So we simply confirm it succeeds and the existing entry is still present.
    fs.refresh_for_test().unwrap();
    assert!(fs.lookup(VirtualTree::ROOT, "Alice").is_some());
}

#[test]
fn readdir_distinguishes_a_file_from_an_unknown_inode() {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let file = fs.readdir(artist).unwrap()[0].1;

    match fs.readdir(file) {
        Err(CoreError::NotADir(i)) => assert_eq!(i, file),
        other => panic!("expected NotADir, got {other:?}"),
    }
    match fs.readdir(987_654) {
        Err(CoreError::NoEntry(i)) => assert_eq!(i, 987_654),
        other => panic!("expected NoEntry, got {other:?}"),
    }
}

#[test]
fn reads_a_synthesized_mp3_through_the_facade() {
    use id3::TagLike;
    use std::io::Cursor;

    let dir = tempfile::tempdir().unwrap();

    // Backing MP3: ID3v2.4 tag (artist=Zoe, title=Old) + a fake audio frame.
    let mut tag = id3::Tag::new();
    tag.set_artist("Zoe");
    tag.set_title("Old");
    let mut bytes = Vec::new();
    tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
    let audio = [0xFFu8, 0xFB, 7, 7, 7, 7];
    bytes.extend_from_slice(&audio);
    std::fs::write(dir.path().join("song.mp3"), &bytes).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();

    // Tree: /Zoe/Old.mp3
    let artist = fs.lookup(VirtualTree::ROOT, "Zoe").expect("artist dir");
    let entries = fs.readdir(artist).unwrap();
    let (name, file_inode, _) = entries.into_iter().next().unwrap();
    assert_eq!(name, "Old.mp3");

    let attr = fs.getattr(file_inode).unwrap();
    let whole = fs.read(file_inode, None, 0, attr.size).unwrap();
    assert_eq!(whole.len() as u64, attr.size);

    // The synthesized file is a valid ID3v2.4 stream carrying the DB tags, and the
    // original audio frames are spliced in unchanged at the tail.
    let parsed = id3::Tag::read_from2(Cursor::new(&whole)).unwrap();
    assert_eq!(parsed.artist(), Some("Zoe"));
    assert_eq!(parsed.title(), Some("Old"));
    assert_eq!(&whole[whole.len() - audio.len()..], &audio);
}

#[test]
fn reads_a_synthesized_m4a_through_the_facade() {
    let dir = tempfile::tempdir().unwrap();

    // Backing M4A: moov-first with ilst (title="Orig M4A", artist="Orig Artist")
    // and an mdat carrying verbatim audio.
    let audio = b"AUDIODATA";
    std::fs::write(dir.path().join("song.m4a"), common::minimal_m4a(audio)).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();

    // Tree: /Orig Artist/Orig M4A.m4a
    let artist = fs
        .lookup(VirtualTree::ROOT, "Orig Artist")
        .expect("artist dir");
    let entries = fs.readdir(artist).unwrap();
    let (name, file_inode, _) = entries.into_iter().next().unwrap();
    assert_eq!(name, "Orig M4A.m4a");

    let attr = fs.getattr(file_inode).unwrap();
    let whole = fs.read(file_inode, None, 0, attr.size).unwrap();
    assert_eq!(whole.len() as u64, attr.size);

    // The original audio frames are spliced in verbatim at the tail of the
    // synthesized stream.
    assert!(
        whole.windows(audio.len()).any(|w| w == audio),
        "synthesized m4a should contain the verbatim audio payload"
    );
    assert_eq!(&whole[whole.len() - audio.len()..], audio);
}

#[test]
fn serves_flac_with_embedded_art_through_the_facade() {
    let dir = tempfile::tempdir().unwrap();
    let img = vec![0xC3u8; 120];

    // Build a FLAC with a PICTURE block (type 3 = front cover).
    fn picture_body(mime: &str, data: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&3u32.to_be_bytes()); // front cover
        b.extend_from_slice(&u32::try_from(mime.len()).unwrap().to_be_bytes());
        b.extend_from_slice(mime.as_bytes());
        b.extend_from_slice(&0u32.to_be_bytes()); // description length
        b.extend_from_slice(&0u32.to_be_bytes()); // width
        b.extend_from_slice(&0u32.to_be_bytes()); // height
        b.extend_from_slice(&0u32.to_be_bytes()); // color depth
        b.extend_from_slice(&0u32.to_be_bytes()); // colors used
        b.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        b.extend_from_slice(data);
        b
    }
    let mut flac = Vec::new();
    flac.extend_from_slice(b"fLaC");
    flac.extend_from_slice(&common::flac_block(0, &common::streaminfo_body(), false));
    flac.extend_from_slice(&common::flac_block(
        4,
        &common::vorbis_comment_body("v", &["ARTIST=Art", "TITLE=Cover"]),
        false,
    ));
    flac.extend_from_slice(&common::flac_block(
        6,
        &picture_body("image/png", &img),
        true,
    ));
    flac.extend_from_slice(&[0x5Au8; 40]);
    std::fs::write(dir.path().join("c.flac"), &flac).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Art").unwrap();
    let (_name, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let attr = fs.getattr(file_inode).unwrap();
    let whole = fs.read(file_inode, None, 0, attr.size).unwrap();
    assert_eq!(whole.len() as u64, attr.size);

    // The synthesized FLAC carries the embedded picture with the original bytes.
    let tag = metaflac::Tag::read_from(&mut std::io::Cursor::new(&whole)).unwrap();
    let pic = tag.pictures().next().expect("a picture");
    assert_eq!(pic.data, img);
    assert_eq!(pic.mime_type, "image/png");
}

#[test]
fn serves_mp3_with_embedded_art_through_the_facade() {
    use id3::TagLike;

    let dir = tempfile::tempdir().unwrap();
    let img = vec![0xD4u8; 90];

    let mut tag = id3::Tag::new();
    tag.set_artist("Pix");
    tag.set_title("Song");
    tag.add_frame(id3::frame::Picture {
        mime_type: "image/jpeg".to_string(),
        picture_type: id3::frame::PictureType::CoverFront,
        description: String::new(),
        data: img.clone(),
    });
    let mut bytes = Vec::new();
    tag.write_to(&mut bytes, id3::Version::Id3v24).unwrap();
    bytes.extend_from_slice(&[0xFF, 0xFB, 1, 2, 3, 4]);
    std::fs::write(dir.path().join("s.mp3"), &bytes).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Pix").unwrap();
    let (_name, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let attr = fs.getattr(file_inode).unwrap();
    let whole = fs.read(file_inode, None, 0, attr.size).unwrap();
    assert_eq!(whole.len() as u64, attr.size);

    // The synthesized MP3 carries the embedded APIC picture with the original bytes.
    let parsed = id3::Tag::read_from2(std::io::Cursor::new(&whole)).unwrap();
    let pic = parsed.pictures().next().expect("a picture");
    assert_eq!(pic.data, img);
    assert_eq!(pic.mime_type, "image/jpeg");
}

#[test]
fn poll_refresh_picks_up_external_db_edits() {
    use musefs_db::{Format, NewTrack, Tag};

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");

    // Seed one track (Alice) and open a mount over the on-disk DB.
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/a.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[Tag::new("artist", "Alice", 0), Tag::new("title", "A", 0)],
        )
        .unwrap();
    }
    let db = musefs_db::Db::open(&db_path).unwrap();
    let fs = Musefs::open(db, config()).unwrap();
    assert!(fs.lookup(VirtualTree::ROOT, "Alice").is_some());
    assert!(fs.lookup(VirtualTree::ROOT, "Bob").is_none());

    // A separate connection adds a track (as beets/picard would).
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        let id = db2
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/b.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db2.replace_tags(
            id,
            &[Tag::new("artist", "Bob", 0), Tag::new("title", "B", 0)],
        )
        .unwrap();
    }

    // Polling notices the external commit and rebuilds the tree.
    assert!(fs.poll_refresh().unwrap());
    assert!(fs.lookup(VirtualTree::ROOT, "Bob").is_some());
    // The rebuild is additive — the pre-existing entry is still present.
    assert!(fs.lookup(VirtualTree::ROOT, "Alice").is_some());
    // A second poll with no further change is a no-op.
    assert!(!fs.poll_refresh().unwrap());
}

#[test]
fn open_handle_read_and_release_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let size = fs.getattr(file_inode).unwrap().size;

    let fh = fs.open_handle(file_inode).unwrap();
    let via_handle = fs.read(file_inode, Some(fh), 0, size).unwrap();
    let via_fallback = fs.read(file_inode, None, 0, size).unwrap();
    assert_eq!(via_handle, via_fallback);
    assert_eq!(via_handle.len() as u64, size);

    fs.release_handle(fh);
    let after = fs.read(file_inode, Some(fh), 0, size).unwrap(); // unknown fh → fallback
    assert_eq!(after, via_fallback);
}

#[test]
fn stale_fh_after_release_and_reopen_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let size = fs.getattr(file_inode).unwrap().size;
    let canonical = fs.read(file_inode, None, 0, size).unwrap(); // inode fallback bytes

    let fh_a = fs.open_handle(file_inode).unwrap();
    fs.release_handle(fh_a);
    let fh_b = fs.open_handle(file_inode).unwrap();

    // Generation-encoded keys: the reissued handle must not collide with the stale one.
    assert_ne!(fh_a, fh_b);
    // A read on the stale fh_a misses the slab (None) and falls back to inode
    // resolution — correct bytes, never fh_b's handle, never a panic.
    let via_stale = fs.read(file_inode, Some(fh_a), 0, size).unwrap();
    assert_eq!(via_stale, canonical);
    // The live handle still serves correctly.
    let via_live = fs.read(file_inode, Some(fh_b), 0, size).unwrap();
    assert_eq!(via_live, canonical);

    fs.release_handle(fh_b);
}

#[test]
fn poll_refresh_keeps_unchanged_entries_and_prunes_vanished() {
    use musefs_db::{Format, NewTrack, Tag};
    let dir = tempfile::tempdir().unwrap();
    let backing = dir.path().join("a.flac");
    let bytes = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &[0xAB; 64],
    );
    std::fs::write(&backing, &bytes).unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let size_before = fs.getattr(inode).unwrap().size;

    // Unrelated external commit bumps data_version without changing Alice's track.
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        let id = db2
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/ghost.mp3"),
                format: Format::Mp3,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db2.replace_tags(
            id,
            &[Tag::new("artist", "Ghost", 0), Tag::new("title", "G", 0)],
        )
        .unwrap();
    }
    assert!(fs.poll_refresh().unwrap());

    let size_after = fs.getattr(inode).unwrap().size;
    assert_eq!(size_before, size_after);
    assert!(fs.lookup(VirtualTree::ROOT, "Ghost").is_some());
}

#[test]
fn poll_refresh_debounces_within_interval() {
    use musefs_db::{Format, NewTrack, Tag};
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/a.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[Tag::new("artist", "Alice", 0), Tag::new("title", "A", 0)],
        )
        .unwrap();
    }
    let mut cfg = config();
    cfg.poll_interval = std::time::Duration::from_hours(1);
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        let id = db2
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/b.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db2.replace_tags(
            id,
            &[Tag::new("artist", "Bob", 0), Tag::new("title", "B", 0)],
        )
        .unwrap();
    }
    assert!(!fs.poll_refresh().unwrap()); // debounced (within 1h of open)
    assert!(fs.lookup(VirtualTree::ROOT, "Bob").is_none());
}

#[test]
fn unchanged_refresh_poll_consumes_debounce_window() {
    use musefs_db::{Format, NewTrack, Tag};
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/a.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[Tag::new("artist", "Alice", 0), Tag::new("title", "A", 0)],
        )
        .unwrap();
    }
    // A generous interval keeps the DB-mutation gap below reliably within the
    // debounce window; the window is crossed via the test hook, not a sleep, so
    // the assertions don't race wall-clock jitter on a loaded CI runner.
    let mut cfg = config();
    cfg.poll_interval = std::time::Duration::from_secs(30);
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    fs.expire_poll_debounce_for_test();
    assert!(!fs.poll_refresh().unwrap());
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        let id = db2
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/b.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db2.replace_tags(
            id,
            &[Tag::new("artist", "Bob", 0), Tag::new("title", "B", 0)],
        )
        .unwrap();
    }
    assert!(
        !fs.poll_refresh().unwrap(),
        "unchanged poll should have reset the debounce window"
    );
    fs.expire_poll_debounce_for_test();
    assert!(fs.poll_refresh().unwrap());
}

#[test]
fn failed_refresh_retries_after_backoff_not_every_call() {
    use musefs_db::{Format, NewTrack, Tag};
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/a.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[Tag::new("artist", "Alice", 0), Tag::new("title", "A", 0)],
        )
        .unwrap();
    }
    let mut cfg = config();
    cfg.poll_interval = std::time::Duration::from_millis(20);
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(25));
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        let id = db2
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/b.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db2.replace_tags(
            id,
            &[Tag::new("artist", "Bob", 0), Tag::new("title", "B", 0)],
        )
        .unwrap();
    }
    fs.force_rebuild_errors_for_test(true);
    assert!(fs.poll_refresh().is_err());
    assert!(
        !fs.poll_refresh().unwrap(),
        "immediate retry should be suppressed by refresh failure backoff"
    );
    std::thread::sleep(std::time::Duration::from_millis(110));
    assert!(fs.poll_refresh().is_err());
}

#[test]
fn poll_refresh_single_flights_concurrent_callers() {
    use musefs_db::{Format, NewTrack, Tag};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/a.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[Tag::new("artist", "Alice", 0), Tag::new("title", "A", 0)],
        )
        .unwrap();
    }
    let mut cfg = config();
    cfg.poll_interval = std::time::Duration::ZERO;
    let fs = Arc::new(Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap());
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        let id = db2
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/b.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db2.replace_tags(
            id,
            &[Tag::new("artist", "Bob", 0), Tag::new("title", "B", 0)],
        )
        .unwrap();
    }
    let trues: usize = std::thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let fs = Arc::clone(&fs);
                s.spawn(move || usize::from(fs.poll_refresh().unwrap()))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).sum()
    });
    assert_eq!(trues, 1, "single-flight: exactly one caller rebuilds");
    assert!(fs.lookup(VirtualTree::ROOT, "Bob").is_some());
}

#[test]
fn inode_is_stable_across_refresh() {
    use musefs_db::{Format, NewTrack, Tag};
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/a.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[Tag::new("artist", "Alice", 0), Tag::new("title", "A", 0)],
        )
        .unwrap();
    }
    let mut cfg = config();
    cfg.poll_interval = std::time::Duration::ZERO;
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), cfg).unwrap();
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, song_before, _) = fs.readdir(alice).unwrap().into_iter().next().unwrap();
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        let id = db2
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/b.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db2.replace_tags(
            id,
            &[Tag::new("artist", "Bob", 0), Tag::new("title", "B", 0)],
        )
        .unwrap();
    }
    assert!(fs.poll_refresh().unwrap());
    let alice_after = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, song_after, _) = fs.readdir(alice_after).unwrap().into_iter().next().unwrap();
    assert_eq!(alice, alice_after);
    assert_eq!(song_before, song_after);
}

#[test]
fn poll_refresh_notify_reports_changed_track_inode() {
    use musefs_db::Tag;
    let dir = tempfile::tempdir().unwrap();
    // Two backing files -> two tracks: Alice/Song and Bob/Tune.
    for (name, artist, title) in [("a.flac", "Alice", "Song"), ("b.flac", "Bob", "Tune")] {
        let bytes = make_flac(
            &[
                (0, streaminfo_body()),
                (
                    4,
                    vorbis_comment_body(
                        "v",
                        &[&format!("ARTIST={artist}"), &format!("TITLE={title}")],
                    ),
                ),
            ],
            &[0xAB; 64],
        );
        std::fs::write(dir.path().join(name), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();

    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let alice_song = fs.lookup(alice, "Song.flac").unwrap();

    // Find Alice's track id (scan assigns ids by discovery order).
    let alice_id = musefs_db::Db::open(&db_path)
        .unwrap()
        .list_tracks()
        .unwrap()
        .into_iter()
        .find(|t| t.backing_path.ends_with("a.flac"))
        .unwrap()
        .id;

    // External edit: retag Alice WITHOUT moving her (same artist/title, extra
    // album tag) so her path/inode is stable but content_version bumps.
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        db2.replace_tags(
            alice_id,
            &[
                Tag::new("artist", "Alice", 0),
                Tag::new("title", "Song", 0),
                Tag::new("album", "New", 0),
            ],
        )
        .unwrap();
    }

    let mut changed = Vec::new();
    assert!(fs.poll_refresh_notify(|what| changed.push(what)).unwrap());
    assert_eq!(changed, vec![file(alice_song)], "only Alice's file changed");
    // Inode stayed stable across the refresh.
    assert_eq!(
        fs.lookup(fs.lookup(VirtualTree::ROOT, "Alice").unwrap(), "Song.flac")
            .unwrap(),
        alice_song
    );
}

#[test]
fn poll_refresh_notify_reports_changed_inode_on_full_rebuild_fallback() {
    use musefs_db::Tag;
    let dir = tempfile::tempdir().unwrap();
    // Two backing files -> two tracks: Alice/Song and Bob/Tune.
    for (name, artist, title) in [("a.flac", "Alice", "Song"), ("b.flac", "Bob", "Tune")] {
        let bytes = make_flac(
            &[
                (0, streaminfo_body()),
                (
                    4,
                    vorbis_comment_body(
                        "v",
                        &[&format!("ARTIST={artist}"), &format!("TITLE={title}")],
                    ),
                ),
            ],
            &[0xAB; 64],
        );
        std::fs::write(dir.path().join(name), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();

    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let alice_song = fs.lookup(alice, "Song.flac").unwrap();

    let alice_id = musefs_db::Db::open(&db_path)
        .unwrap()
        .list_tracks()
        .unwrap()
        .into_iter()
        .find(|t| t.backing_path.ends_with("a.flac"))
        .unwrap()
        .id;

    // Path-stable retag: content_version bumps, inode/path stay put.
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        db2.replace_tags(
            alice_id,
            &[
                Tag::new("artist", "Alice", 0),
                Tag::new("title", "Song", 0),
                Tag::new("album", "New", 0),
            ],
        )
        .unwrap();
    }

    // Force the changelog-gap full-rebuild path, which finds what changed by
    // comparing whole snapshots where the sibling test's refresh reads the log.
    {
        let writer = musefs_db::Db::open(&db_path).unwrap();
        let max_seq = writer.changelog_since(0).unwrap().max_seq;
        writer.delete_changelog_through_for_test(max_seq).unwrap();
    }
    let mut changed = Vec::new();
    assert!(fs.poll_refresh_notify(|what| changed.push(what)).unwrap());
    assert_eq!(
        changed,
        vec![file(alice_song)],
        "full-rebuild path must invalidate exactly the changed track's stable inode"
    );
}

#[test]
fn poll_refresh_notify_reports_the_file_and_the_old_name_of_a_renaming_retag() {
    use musefs_db::Tag;
    let dir = tempfile::tempdir().unwrap();
    let bytes = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &[0xAB; 64],
    );
    std::fs::write(dir.path().join("a.flac"), &bytes).unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let old_inode = fs.lookup(alice, "Song.flac").unwrap();
    let track_id = musefs_db::Db::open(&db_path)
        .unwrap()
        .list_tracks()
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .id;

    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        db2.replace_tags(
            track_id,
            &[
                Tag::new("artist", "Alice", 0),
                Tag::new("title", "Moved", 0),
            ],
        )
        .unwrap();
    }

    let changed = refresh_notified(&fs);
    // The file keeps its inode, so its cache holds the old tags and has to go. The
    // folder is still there, with a new time, and the new name is one no kernel has heard of.
    assert_eq!(alice_inode(&fs, "Moved.flac"), old_inode);
    assert_eq!(
        changed,
        vec![file(old_inode), name(alice, "Song.flac"), folder(alice)]
    );
}

fn file(inode: u64) -> Invalidation {
    Invalidation::File { inode }
}

fn name(parent: u64, name: &str) -> Invalidation {
    let name = name.into();
    Invalidation::Name { parent, name }
}

fn folder(inode: u64) -> Invalidation {
    Invalidation::Folder { inode }
}

/// One FLAC per title under artist "Alice", scanned into an on-disk store, the
/// titles assigned in ascending track-id order so a collision's ranking is
/// known, and mounted. Returns the store's directory (keep it alive), the store
/// path, the mount, and the ids in ascending order, one per title.
fn collision_mount(titles: &[&str]) -> (tempfile::TempDir, std::path::PathBuf, Musefs, Vec<i64>) {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..titles.len() {
        let bytes = make_flac(
            &[
                (0, streaminfo_body()),
                (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Scan"])),
            ],
            &[0xAB; 64],
        );
        std::fs::write(dir.path().join(format!("{i}.flac")), &bytes).unwrap();
    }
    let db_path = dir.path().join("m.db");
    let writer = musefs_db::Db::open(&db_path).unwrap();
    scan_directory(&writer, dir.path()).unwrap();
    let mut ids: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();
    ids.sort_unstable();
    assert_eq!(ids.len(), titles.len());
    for (id, title) in ids.iter().zip(titles) {
        retitle_alice(&writer, *id, title);
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();
    (dir, db_path, fs, ids)
}

/// Give track `id` artist "Alice" and `title`.
fn retitle_alice(db: &musefs_db::Db, id: i64, title: &str) {
    db.replace_tags(
        id,
        &[
            musefs_db::Tag::new("artist", "Alice", 0),
            musefs_db::Tag::new("title", title, 0),
        ],
    )
    .unwrap();
}

/// The inode `name` resolves to in Alice's directory.
fn alice_inode(fs: &Musefs, name: &str) -> u64 {
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    fs.lookup(alice, name)
        .unwrap_or_else(|| panic!("{name} is not listed"))
}

/// Refresh, and return everything the refresh reported, sorted with any
/// duplicates kept, so a test can assert the exact notifications.
fn refresh_notified(fs: &Musefs) -> Vec<Invalidation> {
    let mut changed = Vec::new();
    assert!(fs.poll_refresh_notify(|what| changed.push(what)).unwrap());
    changed.sort();
    changed
}

/// Route the next refresh down the changelog-gap full rebuild.
fn force_full_rebuild_refresh(db_path: &std::path::Path) {
    let writer = musefs_db::Db::open(db_path).unwrap();
    let max_seq = writer.changelog_since(0).unwrap().max_seq;
    writer.delete_changelog_through_for_test(max_seq).unwrap();
}

/// Two tracks, the lower id about to take "X" from the higher, by the refresh that
/// `prepare` arranges. The names that changed hands are what the kernel must forget: a
/// file keeps its inode, so `X.flac` would go on leading to the one it used to be
/// (#778, #836). The displaced file's bytes are what they were, and its cache stays.
fn a_name_taken_over(prepare: impl FnOnce(&Musefs, &std::path::Path)) {
    let (_dir, db_path, fs, ids) = collision_mount(&["Other", "X"]);
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let low = alice_inode(&fs, "Other.flac");
    let high = alice_inode(&fs, "X.flac");

    retitle_alice(&musefs_db::Db::open(&db_path).unwrap(), ids[0], "X");
    prepare(&fs, &db_path);
    let changed = refresh_notified(&fs);

    assert_eq!(alice_inode(&fs, "X.flac"), low);
    assert_eq!(alice_inode(&fs, "X (2).flac"), high);
    assert_eq!(
        changed,
        vec![
            file(low),
            name(alice, "Other.flac"),
            name(alice, "X.flac"),
            folder(alice)
        ]
    );
}

#[test]
fn a_name_that_passes_to_another_track_is_reported() {
    a_name_taken_over(|_, _| {});
}

#[test]
fn a_name_that_passes_to_another_track_is_reported_on_a_full_rebuild() {
    a_name_taken_over(|_, db_path| force_full_rebuild_refresh(db_path));
}

/// When the incremental mutation fails, the refresh falls back to a full build inside
/// the incremental path and has no list of the tracks that moved.
#[test]
fn a_name_that_passes_to_another_track_is_reported_when_the_mutation_falls_back() {
    a_name_taken_over(|fs, _| fs.force_apply_failure_for_test(true));
}

/// #778: a re-rank cascades through a collision group, and every name that changes
/// track is reported, including those of tracks the refresh did not otherwise touch.
/// Three tracks hold `X.flac`, `X (2).flac` and `X (3).flac`; the first moves away, so
/// the second takes `X.flac` and the third `X (2).flac`.
#[test]
fn a_rerank_cascade_reports_every_name_that_changes_track() {
    let (_dir, db_path, fs, ids) = collision_mount(&["X", "X", "X"]);
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let first = alice_inode(&fs, "X.flac");

    retitle_alice(&musefs_db::Db::open(&db_path).unwrap(), ids[0], "Y");
    let changed = refresh_notified(&fs);

    assert_eq!(
        changed,
        vec![
            file(first),
            name(alice, "X (2).flac"),
            name(alice, "X (3).flac"),
            name(alice, "X.flac"),
            folder(alice),
        ]
    );
}

/// A folder that empties is gone along with the file that was in it. What changed is the one
/// above it.
#[test]
fn a_folder_that_vanishes_is_reported() {
    let (_dir, db_path, fs, ids) = collision_mount(&["X"]);
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let x = alice_inode(&fs, "X.flac");

    let writer = musefs_db::Db::open(&db_path).unwrap();
    writer.delete_track(ids[0]).unwrap();
    let mut changed = refresh_notified(&fs);

    let mut want = vec![
        file(x),
        name(alice, "X.flac"),
        name(VirtualTree::ROOT, "Alice"),
        folder(VirtualTree::ROOT),
    ];
    want.sort();
    changed.sort();
    assert_eq!(changed, want);
}

/// By the time anything is reported, an open handle serves the new layout: a page the
/// kernel drops can be read again at once, and must not come back old (#838).
fn a_handle_is_ahead_of_the_notifications(prepare: impl FnOnce(&Musefs, &std::path::Path)) {
    let (_dir, db_path, fs, ids) = collision_mount(&["X"]);
    let x = alice_inode(&fs, "X.flac");
    let fh = fs.open_handle(x).unwrap();
    let size = fs.getattr(x).unwrap().size;
    let old = fs.read(x, Some(fh), 0, size).unwrap();

    let writer = musefs_db::Db::open(&db_path).unwrap();
    let mut tags = writer.get_tags(ids[0]).unwrap();
    tags.push(musefs_db::Tag::new("album", "New", 0));
    writer.replace_tags(ids[0], &tags).unwrap();
    prepare(&fs, &db_path);

    let mut seen = Vec::new();
    let generation = fs.telemetry().refresh_generation;
    fs.poll_refresh_notify(|_| {
        seen.push(fs.read(x, Some(fh), 0, size + 100).unwrap());
        assert_eq!(
            fs.telemetry().refresh_generation,
            generation,
            "a refresh is not over while it is still notifying"
        );
    })
    .unwrap();
    assert_eq!(seen.len(), 1);
    assert_ne!(
        seen[0], old,
        "a read during the notification got the old layout"
    );
    assert_eq!(seen[0], fs.read(x, None, 0, size + 100).unwrap());
    assert_eq!(fs.telemetry().refresh_generation, generation + 1);
}

#[test]
fn a_handle_is_ahead_of_the_notifications_of_a_refresh() {
    a_handle_is_ahead_of_the_notifications(|_, _| {});
}

#[test]
fn a_handle_is_ahead_of_the_notifications_of_a_full_rebuild() {
    a_handle_is_ahead_of_the_notifications(|_, db_path| force_full_rebuild_refresh(db_path));
}

/// The coherence harness waits for this before it looks at the mount.
#[test]
fn a_refresh_is_in_progress_until_its_last_notification() {
    let (_dir, db_path, fs, ids) = collision_mount(&["X"]);
    assert!(!fs.refresh_in_progress_for_test());
    retitle_alice(&musefs_db::Db::open(&db_path).unwrap(), ids[0], "Y");
    let mut notified = 0;
    fs.poll_refresh_notify(|_| {
        notified += 1;
        assert!(fs.refresh_in_progress_for_test());
    })
    .unwrap();
    assert!(notified > 0);
    assert!(!fs.refresh_in_progress_for_test());
}

/// A refresh that is cut short while it reports has changed the tree already, so the next
/// one finds nothing new. It reports what the first one could not, also when it `fails`.
fn a_report_that_is_cut_short_is_finished_by_the_next_refresh(
    fails: bool,
    prepare: impl Fn(&std::path::Path),
) {
    let (_dir, db_path, fs, ids) = collision_mount(&["X"]);
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let x = alice_inode(&fs, "X.flac");
    let writer = musefs_db::Db::open(&db_path).unwrap();
    let retagged = [
        musefs_db::Tag::new("artist", "Bob", 0),
        musefs_db::Tag::new("title", "Y", 0),
    ];
    writer.replace_tags(ids[0], &retagged).unwrap();
    prepare(&db_path);
    let mut due = vec![
        file(x),
        name(alice, "X.flac"),
        name(VirtualTree::ROOT, "Alice"),
        folder(VirtualTree::ROOT),
    ];
    due.sort();

    // Each time one arrives, and the one after it does not.
    let mut seen = Vec::new();
    for _ in 0..2 {
        let cut_short = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut first = true;
            fs.poll_refresh_notify(|what| {
                assert!(std::mem::take(&mut first), "cut short");
                seen.push(what);
            })
        }));
        assert!(cut_short.is_err());
    }
    if fails {
        fs.force_rebuild_errors_for_test(true);
        assert!(fs.poll_refresh_notify(|what| seen.push(what)).is_err());
        fs.force_rebuild_errors_for_test(false);
        assert_eq!(refresh_notified(&fs), [], "there is nothing left to report");
    } else {
        seen.extend(refresh_notified(&fs));
    }
    seen.sort();
    assert_eq!(seen, due, "each of them, and once");
    writer.replace_tags(ids[0], &retagged).unwrap();
    prepare(&db_path);
    assert_eq!(refresh_notified(&fs), [file(x)], "and they are not kept");
}

#[test]
fn a_report_of_a_refresh_that_is_cut_short_is_finished() {
    for fails in [false, true] {
        a_report_that_is_cut_short_is_finished_by_the_next_refresh(fails, |_| {});
    }
}

#[test]
fn a_report_of_a_full_rebuild_that_is_cut_short_is_finished() {
    for fails in [false, true] {
        a_report_that_is_cut_short_is_finished_by_the_next_refresh(
            fails,
            force_full_rebuild_refresh,
        );
    }
}

/// The same for ids that no inode can be made from, which SQLite takes and never hands out.
#[test]
fn a_hidden_track_keeps_its_inode_whatever_its_id() {
    for id in [-2, (1 << 62) + 5] {
        for rebuild in [false, true] {
            let (_dir, db_path, shown, _) = collision_mount(&["X"]);
            drop(shown);
            let writer = musefs_db::Db::open(&db_path).unwrap();
            let raw = rusqlite::Connection::open(&db_path).unwrap();
            raw.execute_batch(&format!(
                "PRAGMA foreign_keys = OFF; BEGIN;
                 CREATE TEMP TABLE t AS SELECT * FROM tracks;
                 CREATE TEMP TABLE b AS SELECT * FROM structural_blocks;
                 UPDATE t SET id = {id};
                 UPDATE b SET track_id = {id};
                 DELETE FROM structural_blocks;
                 DELETE FROM tags;
                 DELETE FROM tracks;
                 INSERT INTO tracks SELECT * FROM t;
                 INSERT INTO structural_blocks SELECT * FROM b;
                 COMMIT;"
            ))
            .unwrap();
            retitle_alice(&writer, id, "X");
            let mut hiding = config();
            hiding.skip_on_missing = true;
            let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), hiding).unwrap();
            let x = alice_inode(&fs, "X.flac");
            let shown = fs.getattr(x).unwrap().size;
            let artist_only = musefs_db::Tag::new("artist", "Alice", 0);
            let long = musefs_db::Tag::new("album", &"Later".repeat(2000), 0);
            for (tags, hiding) in [
                (vec![artist_only.clone()], true),
                (vec![artist_only, long], false),
            ] {
                writer.replace_tags(id, &tags).unwrap();
                if rebuild {
                    force_full_rebuild_refresh(&db_path);
                }
                let told = refresh_notified(&fs);
                assert!(told.contains(&file(x)), "{id}: {told:?}");
                assert_eq!(told.len(), if hiding { 4 } else { 1 });
            }
            assert!(fs.getattr(x).unwrap().size > shown);
            assert!(matches!(
                fs.getattr(x + 2),
                Err(musefs_core::CoreError::NoEntry(_) | musefs_core::CoreError::TrackNotFound(_))
            ));
        }
    }
}

/// A track that a missing tag hides is out of the tree and still open wherever it was
/// open, so what changes about it is reported while it is hidden.
fn a_change_to_a_hidden_track_is_reported(prepare: impl Fn(&std::path::Path)) {
    let (_dir, db_path, shown, ids) = collision_mount(&["X"]);
    drop(shown);
    let mut hiding = config();
    hiding.skip_on_missing = true;
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), hiding).unwrap();
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let x = alice_inode(&fs, "X.flac");
    let fh = fs.open_handle(x).unwrap();
    // The size first, as the kernel does it.
    let read = || {
        let size = fs.getattr(x).unwrap().size;
        let bytes = fs.read(x, Some(fh), 0, 1 << 20).unwrap();
        assert_eq!(bytes.len() as u64, size);
        bytes
    };

    let writer = musefs_db::Db::open(&db_path).unwrap();
    let artist_only = musefs_db::Tag::new("artist", "Alice", 0);
    let album = musefs_db::Tag::new("album", "Later", 0);
    writer
        .replace_tags(ids[0], std::slice::from_ref(&artist_only))
        .unwrap();
    prepare(&db_path);
    let mut gone = vec![
        file(x),
        name(alice, "X.flac"),
        name(VirtualTree::ROOT, "Alice"),
        folder(VirtualTree::ROOT),
    ];
    gone.sort();
    assert_eq!(refresh_notified(&fs), gone);
    let hidden = read();

    writer
        .replace_tags(ids[0], &[artist_only.clone(), album])
        .unwrap();
    prepare(&db_path);
    assert_eq!(
        refresh_notified(&fs),
        [file(x)],
        "still hidden, and changed"
    );
    assert_ne!(read(), hidden, "the open file has the new tag");

    retitle_alice(&writer, ids[0], "X");
    prepare(&db_path);
    // `Alice` is new, so no kernel has it.
    let back = [file(x), folder(VirtualTree::ROOT)];
    assert_eq!(refresh_notified(&fs), back);
    assert_eq!(alice_inode(&fs, "X.flac"), x, "back under the inode it had");

    writer
        .replace_tags(ids[0], std::slice::from_ref(&artist_only))
        .unwrap();
    prepare(&db_path);
    assert_eq!(refresh_notified(&fs), gone);
    read();
    writer.delete_track(ids[0]).unwrap();
    prepare(&db_path);
    assert_eq!(refresh_notified(&fs), [file(x)], "deleted while hidden");
    assert!(fs.getattr(x).is_err());
    assert!(fs.read(x, Some(fh), 0, 1 << 20).is_err());
}

/// A hidden track that nothing happened to is not reported again by every refresh, which
/// on a mount that folds case is always a full rebuild.
#[test]
fn a_hidden_track_that_did_not_change_is_not_reported() {
    let (_dir, db_path, shown, ids) = collision_mount(&["X", "Y"]);
    drop(shown);
    let writer = musefs_db::Db::open(&db_path).unwrap();
    let artist_only = musefs_db::Tag::new("artist", "Alice", 0);
    writer.replace_tags(ids[0], &[artist_only]).unwrap();
    for case_insensitive in [false, true] {
        let mut hiding = config();
        hiding.skip_on_missing = true;
        hiding.case_insensitive = case_insensitive;
        let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), hiding).unwrap();
        let y = alice_inode(&fs, "Y.flac");
        retitle_alice(&writer, ids[1], "Y");
        assert_eq!(refresh_notified(&fs), [file(y)]);
        force_full_rebuild_refresh(&db_path);
        assert_eq!(refresh_notified(&fs), []);
    }
}

/// The same for a track that a refresh hid, when a full rebuild comes after it.
#[test]
fn a_full_rebuild_knows_what_a_refresh_hid() {
    let (_dir, db_path, shown, ids) = collision_mount(&["X", "Y"]);
    drop(shown);
    let mut hiding = config();
    hiding.skip_on_missing = true;
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), hiding).unwrap();
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let x = alice_inode(&fs, "X.flac");
    let writer = musefs_db::Db::open(&db_path).unwrap();
    let artist_only = musefs_db::Tag::new("artist", "Alice", 0);
    writer.replace_tags(ids[0], &[artist_only]).unwrap();
    let mut gone = vec![file(x), name(alice, "X.flac"), folder(alice)];
    gone.sort();
    assert_eq!(refresh_notified(&fs), gone);
    force_full_rebuild_refresh(&db_path);
    assert_eq!(refresh_notified(&fs), []);
}

#[test]
fn a_change_to_a_hidden_track_is_reported_by_a_refresh() {
    a_change_to_a_hidden_track_is_reported(|_| {});
}

#[test]
fn a_change_to_a_hidden_track_is_reported_by_a_full_rebuild() {
    a_change_to_a_hidden_track_is_reported(force_full_rebuild_refresh);
}

/// On a mount that folds case any spelling finds a name, and only one is listed. That
/// one alone may be cached, because it alone is reported when the name goes.
#[test]
fn a_lookup_says_whether_the_name_is_the_listed_one() {
    let (_dir, db_path, exact, _ids) = collision_mount(&["X"]);
    let mut folding = config();
    folding.case_insensitive = true;
    let folds = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), folding).unwrap();
    for (fs, other) in [(&exact, false), (&folds, true)] {
        let tree = fs.tree_snapshot();
        let (alice, listed) = tree.lookup(VirtualTree::ROOT, "Alice").unwrap();
        assert!(listed);
        let (x, listed) = tree.lookup(alice, "X.flac").unwrap();
        assert!(listed);
        let shouted = tree.lookup(alice, "x.FLAC");
        assert_eq!(shouted, other.then_some((x, false)));
        assert!(tree.lists(alice, "X.flac", x));
        assert!(!tree.lists(alice, "x.FLAC", x));
        assert!(!tree.lists(alice, "X.flac", alice), "another inode");
        assert!(
            !tree.lists(VirtualTree::ROOT, "X.flac", x),
            "another folder"
        );
    }
}

/// Add a track with the highest id rendering "X" to `db_path`'s store.
fn add_highest_x(dir: &std::path::Path, db_path: &std::path::Path) {
    let writer = musefs_db::Db::open(db_path).unwrap();
    let id = writer
        .upsert_track(&musefs_db::NewTrack {
            backing_path: dir.join("added.flac"),
            format: musefs_db::Format::Flac,
            audio_offset: 0,
            audio_length: 1,
            backing_size: 1,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();
    retitle_alice(&writer, id, "X");
}

/// #778's counterpart: a file that does not change keeps its cache, and a name that
/// still leads to it is not reported. A track joining a collision group at its end
/// rebuilds the group, re-inserting every member at the name it already had. Only the
/// new file is reported, which costs nothing, since no kernel has it cached, and the folder
/// that it is in.
#[test]
fn a_collision_rebuild_that_keeps_every_name_on_its_track_invalidates_nothing() {
    let (dir, db_path, fs, _ids) = collision_mount(&["X", "X"]);
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    add_highest_x(dir.path(), &db_path);
    let changed = refresh_notified(&fs);
    let added = file(alice_inode(&fs, "X (3).flac"));
    assert_eq!(changed, vec![added, folder(alice)]);
}

/// The same, through the full-rebuild notifier, which walks every track.
#[test]
fn a_full_rebuild_that_keeps_every_name_on_its_track_invalidates_nothing() {
    let (dir, db_path, fs, _ids) = collision_mount(&["X", "X"]);
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    add_highest_x(dir.path(), &db_path);
    force_full_rebuild_refresh(&db_path);
    let changed = refresh_notified(&fs);
    let added = file(alice_inode(&fs, "X (3).flac"));
    assert_eq!(changed, vec![added, folder(alice)]);
}

#[test]
fn poll_refresh_notify_invalidates_old_inode_for_removed_track() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &[0xAB; 64],
    );
    std::fs::write(dir.path().join("a.flac"), &bytes).unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let old_inode = fs.lookup(alice, "Song.flac").unwrap();
    let track_id = musefs_db::Db::open(&db_path)
        .unwrap()
        .list_tracks()
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .id;

    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        db2.delete_track(track_id).unwrap();
    }

    assert!(
        refresh_notified(&fs).contains(&file(old_inode)),
        "a removed track's cache should be dropped"
    );
}

#[test]
fn reads_m4b_alias() {
    let dir = tempfile::tempdir().unwrap();
    let audio = b"AUDIODATA";
    let bytes = common::minimal_m4a(audio);
    std::fs::write(dir.path().join("book.m4b"), &bytes).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let track = db.list_tracks().unwrap().into_iter().next().unwrap();
    assert_eq!(track.format, musefs_db::Format::M4a);
    let fs = Musefs::open(db, config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Orig Artist").unwrap();
    let entries = fs.readdir(artist).unwrap();
    let (name, file_inode, _) = entries.into_iter().next().unwrap();
    assert_eq!(name, "Orig M4A.m4b");
    let attr = fs.getattr(file_inode).unwrap();
    assert!(!attr.is_dir);
    assert!(attr.size > 0);
}

/// Walk `buf`'s top-level boxes and return `(payload_start, payload_len)` of the
/// first one of `kind`, or None.
fn find_top_box(buf: &[u8], kind: &[u8; 4]) -> Option<(usize, usize)> {
    let mut pos = 0;
    while pos + 8 <= buf.len() {
        let size = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        if size < 8 || pos + size > buf.len() {
            return None;
        }
        if &buf[pos + 4..pos + 8] == kind {
            return Some((pos + 8, size - 8));
        }
        pos += size;
    }
    None
}

/// Every `stco` entry in `moov`, in track order. Byte-scanning is enough here:
/// the synthesized `moov` holds no audio, so a false `stco` match cannot occur.
fn stco_entries(moov: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(at) = moov[pos..].windows(4).position(|w| w == b"stco") {
        let base = pos + at + 4 + 4; // past the type and version/flags
        let count = u32::from_be_bytes(moov[base..base + 4].try_into().unwrap()) as usize;
        for i in 0..count {
            let e = base + 4 + i * 4;
            out.push(u32::from_be_bytes(moov[e..e + 4].try_into().unwrap()));
        }
        pos = base + 4;
    }
    out
}

#[test]
fn serves_a_chaptered_m4b_with_every_track_relocated() {
    // A chaptered .m4b was rejected outright before #672. It must now ingest,
    // and the served file must relocate the chapter track's chunk offsets along
    // with the audio track's — an unpatched second track is corruption, which is
    // why rejecting the file used to be the safer behavior.
    let dir = tempfile::tempdir().unwrap();
    let audio = b"AUDIODATAAUDIODATA";
    let bytes = common::chaptered_m4b(audio);
    std::fs::write(dir.path().join("book.m4b"), &bytes).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let track = db.list_tracks().unwrap().into_iter().next().unwrap();
    assert_eq!(track.format, musefs_db::Format::M4a);

    let fs = Musefs::open(db, config()).unwrap();
    let (_, artist, _) = fs
        .readdir(VirtualTree::ROOT)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let attr = fs.getattr(file_inode).unwrap();
    let served = fs.read(file_inode, None, 0, attr.size).unwrap();

    // Both tracks survive, and both chunk offsets moved by the same delta — so
    // the gap between the audio chunk and the chapter chunk is preserved and
    // each still points at its own bytes inside the relocated mdat.
    let (moov_start, moov_len) = find_top_box(&served, b"moov").expect("moov");
    let moov = &served[moov_start..moov_start + moov_len];
    let entries = stco_entries(moov);
    assert_eq!(entries.len(), 2, "audio and chapter track offsets");
    let (mdat_start, _) = find_top_box(&served, b"mdat").expect("mdat");
    assert_eq!(
        entries[0] as usize, mdat_start,
        "audio chunk at payload start"
    );
    assert_eq!(
        entries[1] as usize,
        mdat_start + 4,
        "chapter chunk 4 bytes in"
    );

    // The audio payload itself is untouched, and the Nero chapter list survives.
    assert_eq!(&served[mdat_start..], &audio[..]);
    assert!(
        served.windows(4).any(|w| w == b"chpl"),
        "Nero chapter list should be carried through"
    );
}

#[test]
fn refresh_picks_up_externally_added_track() {
    use musefs_db::{Format, NewTrack, Tag};
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/a.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[Tag::new("artist", "Alice", 0), Tag::new("title", "A", 0)],
        )
        .unwrap();
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();
    assert!(fs.lookup(VirtualTree::ROOT, "Bob").is_none());
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        let id = db2
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from("/x/b.flac"),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db2.replace_tags(
            id,
            &[Tag::new("artist", "Bob", 0), Tag::new("title", "B", 0)],
        )
        .unwrap();
    }
    fs.refresh_for_test().unwrap();
    assert!(
        fs.lookup(VirtualTree::ROOT, "Bob").is_some(),
        "refresh must rebuild the tree"
    );
}

#[test]
fn open_handle_returns_distinct_ids_and_rejects_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    let fh1 = fs.open_handle(file_inode).unwrap();
    let fh2 = fs.open_handle(file_inode).unwrap();
    assert_ne!(fh1, fh2, "each open must yield a fresh handle id");

    assert!(matches!(fs.open_handle(artist), Err(CoreError::IsDir(_))));
}

/// Scaffold shared by the in-place backing-change tests: scan one FLAC, open a
/// handle, warm the per-handle fast path, apply `mutate` to the backing file, then
/// assert the next read through the held handle reports `BackingChanged` (drift
/// detected on the held fd, not served silently).
fn assert_backing_change_detected_through_handle(mutate: impl FnOnce(&std::path::Path)) {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let size = fs.getattr(file_inode).unwrap().size;

    let fh = fs.open_handle(file_inode).unwrap();
    let warm = fs.read(file_inode, Some(fh), 0, size).unwrap();
    assert_eq!(warm.len() as u64, size);

    mutate(&dir.path().join("a.flac"));

    let err = fs.read(file_inode, Some(fh), 0, size).unwrap_err();
    assert!(matches!(err, CoreError::BackingChanged(_)), "got {err:?}");
}

#[test]
fn read_through_handle_errors_after_backing_grows_in_place() {
    use std::io::Write;
    // In-place grow (same inode), no DB change.
    assert_backing_change_detected_through_handle(|path| {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(&[0u8; 64]).unwrap();
    });
}

#[test]
fn read_through_handle_errors_after_backing_truncated_in_place() {
    // Truncate in place (same inode): std::fs::write create+truncates the path.
    assert_backing_change_detected_through_handle(|path| {
        std::fs::write(path, [0xCDu8; 8]).unwrap();
    });
}

#[test]
fn read_through_handle_errors_after_same_length_rewrite_with_new_mtime() {
    assert_backing_change_detected_through_handle(|path| {
        // Same-length in-place rewrite (same inode), then a distinct mtime second.
        // mtime_secs is whole-second; the rewrite lands in the scan's second, so
        // set a deterministic, distinct timestamp (year ~2001 — well clear of the
        // scan second regardless of wall clock).
        let original_len = std::fs::read(path).unwrap().len();
        std::fs::write(path, vec![0xEEu8; original_len]).unwrap();
        let distinct = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(distinct))
            .unwrap();
    });
}

#[test]
fn read_through_handle_keeps_succeeding_when_backing_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let size = fs.getattr(file_inode).unwrap().size;

    let fh = fs.open_handle(file_inode).unwrap();
    let first = fs.read(file_inode, Some(fh), 0, size).unwrap();
    let second = fs.read(file_inode, Some(fh), 0, size).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.len() as u64, size);
}

#[test]
fn release_handle_forces_fallback_on_next_read() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let db = scanned_db(dir.path());
    let fs = Musefs::open(db, config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let size = fs.getattr(file_inode).unwrap().size;

    let fh = fs.open_handle(file_inode).unwrap();
    fs.release_handle(fh);
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("a.flac"))
            .unwrap();
        f.write_all(&[0u8; 64]).unwrap();
    }
    assert!(matches!(
        fs.read(file_inode, Some(fh), 0, size),
        Err(CoreError::BackingChanged(_))
    ));
}

#[test]
fn getattr_reresolves_size_after_content_version_bump() {
    use common::{make_flac, streaminfo_body, vorbis_comment_body};
    use musefs_db::Tag;
    let dir = tempfile::tempdir().unwrap();
    let backing = dir.path().join("a.flac");
    let bytes = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &[0xAB; 64],
    );
    std::fs::write(&backing, &bytes).unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();
    let alice = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let inode = fs.lookup(alice, "Song.flac").unwrap();
    let size_before = fs.getattr(inode).unwrap().size;

    let track_id = musefs_db::Db::open(&db_path)
        .unwrap()
        .list_tracks()
        .unwrap()[0]
        .id;
    {
        let db2 = musefs_db::Db::open(&db_path).unwrap();
        db2.replace_tags(
            track_id,
            &[
                Tag::new("artist", "Alice", 0),
                Tag::new("title", "Song", 0),
                Tag::new("album", &"X".repeat(500), 0),
            ],
        )
        .unwrap();
    }
    let size_after = fs.getattr(inode).unwrap().size;
    assert!(
        size_after > size_before,
        "size must reflect the larger retagged header"
    );
}

/// Regression for #203: `refresh_for_test` and `poll_refresh` share the
/// `refreshing` single-flight gate, so two rebuilds can never overlap and
/// publish a stale tree. We churn `data_version` from a writer thread while a
/// forced-refresh thread and a poll thread race; if a stale rebuild published an
/// outdated tree last, tracks committed after it would be missing. This is a
/// stress test — it is reliably green with the gate, and probabilistic at
/// catching an un-gated regression — so we run enough iterations to make a race
/// likely.
#[test]
fn forced_refresh_and_poll_refresh_never_publish_stale_tree() {
    use musefs_db::{Format, NewTrack, Tag};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn insert(db: &musefs_db::Db, n: usize) {
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from(format!("/x/track{n}.flac")),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 0,
                backing_size: 0,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.replace_tags(
            id,
            &[
                Tag::new("artist", &format!("A{n}"), 0),
                Tag::new("title", &format!("T{n}"), 0),
            ],
        )
        .unwrap();
    }

    const N: usize = 80;
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        insert(&db, 0);
    }

    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();
    let done = AtomicBool::new(false);

    std::thread::scope(|s| {
        // Writer: commit tracks one at a time, churning `data_version`.
        s.spawn(|| {
            let db = musefs_db::Db::open(&db_path).unwrap();
            for n in 1..=N {
                insert(&db, n);
            }
            done.store(true, Ordering::Release);
        });
        // Forced full rebuilds, racing the writer and the poller.
        s.spawn(|| {
            while !done.load(Ordering::Acquire) {
                fs.refresh_for_test().unwrap();
            }
        });
        // Production refresh path (incremental, with full-rebuild fallback).
        s.spawn(|| {
            while !done.load(Ordering::Acquire) {
                let _ = fs.poll_refresh().unwrap();
            }
        });
    });

    // Settle on the final committed state, then assert nothing was lost.
    fs.refresh_for_test().unwrap();
    for n in 0..=N {
        assert!(
            fs.lookup(VirtualTree::ROOT, &format!("A{n}")).is_some(),
            "track A{n} missing — a stale rebuild published an outdated tree"
        );
    }
}

// Template-agnostic: walk readdir from the root to the first non-dir entry.
fn first_file_inode(fs: &Musefs) -> u64 {
    fn walk(fs: &Musefs, inode: u64) -> Option<u64> {
        for (name, child, is_dir) in fs.readdir(inode).unwrap() {
            if name == "." || name == ".." {
                continue;
            }
            if is_dir {
                if let Some(f) = walk(fs, child) {
                    return Some(f);
                }
            } else {
                return Some(child);
            }
        }
        None
    }
    walk(fs, VirtualTree::ROOT).expect("a file inode under root")
}

// getattr's warm size-cache hit must re-stat with the full stamp (#276/#279):
// a same-size sub-second rewrite after the first getattr must surface
// BackingChanged, not stale attrs.
#[test]
fn getattr_size_cache_rejects_subsecond_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.flac");
    common::write_flac(&src, &["TITLE=T", "ARTIST=A"], &[0xAB; 4096]);
    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();

    let inode = first_file_inode(&fs);
    fs.getattr(inode).unwrap(); // warm the size cache

    let mut v = std::fs::read(&src).unwrap();
    *v.last_mut().unwrap() ^= 0xFF; // same size, new mtime/ctime
    std::fs::write(&src, v).unwrap();

    let err = fs.getattr(inode).unwrap_err();
    assert!(matches!(err, CoreError::BackingChanged(_)), "got {err:?}");
}

// A pure move retargets the `tracks` row in place and deliberately leaves
// `content_version` alone — the served bytes did not change (#679). Every cache
// that keys on that version while holding a backing-file locator must still
// notice the new locator, or the track is wedged for the life of the mount.
#[test]
fn moved_backing_file_does_not_wedge_a_warm_mount() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.db");
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    let src = lib.join("a.flac");
    common::write_flac(&src, &["TITLE=T", "ARTIST=A"], &[0xAB; 4096]);

    let writer = musefs_db::Db::open(&db_path).unwrap();
    scan_directory(&writer, &lib).unwrap();
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();

    let inode = first_file_inode(&fs);
    let attr = fs.getattr(inode).unwrap(); // warms the size cache
    let before = fs.read(inode, None, 0, attr.size).unwrap(); // warms the header cache

    std::fs::rename(&src, lib.join("b.flac")).unwrap();
    scan_directory(&writer, &lib).unwrap();
    assert!(
        writer.list_tracks().unwrap()[0]
            .backing_path
            .ends_with("b.flac"),
        "the rescan must retarget the row in place"
    );
    fs.poll_refresh().unwrap();

    assert_eq!(fs.getattr(inode).unwrap().size, attr.size);
    assert_eq!(fs.read(inode, None, 0, attr.size).unwrap(), before);
    let fh = fs.open_handle(inode).unwrap();
    assert_eq!(fs.read(inode, Some(fh), 0, attr.size).unwrap(), before);
    fs.release_handle(fh);
}

/// A move leaves `content_version` alone, but it can change the extension, and with it the
/// path in the mount (#929).
#[test]
fn an_m4b_that_is_renamed_to_m4a_is_served_as_m4a_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.db");
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    common::write_m4a(&lib.join("book.m4b"), &[0x11; 4096]);
    let writer = musefs_db::Db::open(&db_path).unwrap();
    scan_directory(&writer, &lib).unwrap();
    let mut config = config();
    config.template = "Book".to_string();
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config).unwrap();
    let names = || -> Vec<String> {
        let entries = fs.readdir(VirtualTree::ROOT).unwrap();
        entries.iter().map(|(name, ..)| name.clone()).collect()
    };
    assert_eq!(names(), ["Book.m4b"]);
    let id = writer.list_tracks().unwrap()[0].id;
    for (from, to) in [("m4b", "m4a"), ("m4a", "m4b")] {
        let book = |extension| lib.join("book").with_extension(extension);
        std::fs::rename(book(from), book(to)).unwrap();
        scan_directory(&writer, &lib).unwrap();
        assert_eq!(writer.list_tracks().unwrap()[0].id, id, "the same track");
        assert!(fs.poll_refresh().unwrap());
        assert_eq!(names(), [format!("Book.{to}")]);
    }
}

// The same move, with a handle opened *before* it: the held fd still points at
// the (renamed) inode, so the reads must keep succeeding rather than failing
// against the pre-move stamp the handle's resolved layout carries (#679).
#[test]
fn move_does_not_wedge_a_handle_opened_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.db");
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    let src = lib.join("a.flac");
    common::write_flac(&src, &["TITLE=T", "ARTIST=A"], &[0xAB; 4096]);

    let writer = musefs_db::Db::open(&db_path).unwrap();
    scan_directory(&writer, &lib).unwrap();
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();

    let inode = first_file_inode(&fs);
    let attr = fs.getattr(inode).unwrap();
    let fh = fs.open_handle(inode).unwrap();
    let before = fs.read(inode, Some(fh), 0, attr.size).unwrap();

    std::fs::rename(&src, lib.join("b.flac")).unwrap();
    scan_directory(&writer, &lib).unwrap();
    fs.poll_refresh().unwrap();

    assert_eq!(fs.read(inode, Some(fh), 0, attr.size).unwrap(), before);
    fs.release_handle(fh);
}

// The move's sibling: a metadata-only change (here a chmod) bumps the backing
// file's ctime without touching its bytes, so a rescan rewrites the row's stamp
// in place and — correctly — leaves `content_version` alone. Same wedge class as
// #679: a cache keyed on the content axis alone validates the live file against
// the stamp it was built from, which no longer matches.
#[test]
fn restamped_backing_file_does_not_wedge_a_warm_mount() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.db");
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    // MP3: its synthesis carries no structural blocks, so a re-probe rewrites
    // the stamp without the structural-store triggers bumping content_version.
    let src = lib.join("a.mp3");
    common::write_mp3(&src, &[&[0xFF, 0xFB, 0x90, 0][..], &[0xFF; 4092]].concat());

    let writer = musefs_db::Db::open(&db_path).unwrap();
    scan_directory(&writer, &lib).unwrap();
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();

    let inode = first_file_inode(&fs);
    let attr = fs.getattr(inode).unwrap();
    let before = fs.read(inode, None, 0, attr.size).unwrap();
    let row_before = writer.list_tracks().unwrap().remove(0);

    // A bare scan skips known paths; revalidation is the pass that re-probes a
    // file whose stamp moved and rewrites the row in place. Derive the new mode
    // from the current one so this is a real permission change under any umask,
    // rather than a request for whatever mode the file already happens to have.
    let mode = std::fs::metadata(&src).unwrap().permissions().mode();
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(mode ^ 0o040)).unwrap();
    musefs_core::revalidate(&writer, &lib).unwrap();
    let row_after = writer.list_tracks().unwrap().remove(0);
    assert_ne!(
        row_after.backing_ctime_ns, row_before.backing_ctime_ns,
        "the revalidation must re-stamp the row in place"
    );
    assert_eq!(
        row_after.content_version, row_before.content_version,
        "a metadata-only change must not bump the content axis"
    );
    assert_eq!(
        row_after.backing_path, row_before.backing_path,
        "the locator is unchanged — only the stamp moved"
    );
    fs.poll_refresh().unwrap();

    assert_eq!(fs.getattr(inode).unwrap().size, attr.size);
    assert_eq!(fs.read(inode, None, 0, attr.size).unwrap(), before);
    let fh = fs.open_handle(inode).unwrap();
    assert_eq!(fs.read(inode, Some(fh), 0, attr.size).unwrap(), before);
    fs.release_handle(fh);
}
