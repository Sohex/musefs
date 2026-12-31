use super::*;
use musefs_format::ogg::page_test_support::{
    build_header_pub, lace_packet_pub, vorbis_body_empty, vorbis_body_with,
};
use std::io::Write;

#[test]
fn probe_detects_opus_and_seeds_tags() {
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&vorbis_body_empty());
    let (mut bytes, _) = build_header_pub(0x1234, &[&head, &tags]);
    let (audio, _) = lace_packet_pub(0x1234, 2, false, 960, &[0u8; 100]);
    bytes.extend_from_slice(&audio);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("song.opus");
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();

    let probed = probe_full(&path, &bytes).expect("opus should probe");
    assert_eq!(probed.format, Format::Opus);
    assert_eq!(probed.audio_offset, (bytes.len() - audio.len()) as u64);
}

#[test]
fn scan_single_opus_file_ingests_it() {
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&vorbis_body_empty());
    let (mut bytes, _) = build_header_pub(0x1234, &[&head, &tags]);
    let (audio, _) = lace_packet_pub(0x1234, 2, false, 960, &[0u8; 100]);
    bytes.extend_from_slice(&audio);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("single.opus");
    std::io::Write::write_all(&mut std::fs::File::create(&path).unwrap(), &bytes).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    // Pass the FILE path directly (not the directory).
    let stats = crate::scan_directory(&db, &path).unwrap();
    assert_eq!(stats.scanned, 1);
    assert_eq!(stats.skipped, 0);
}

#[test]
fn probe_recognizes_oga_alias() {
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&vorbis_body_empty());
    let (mut bytes, _) = build_header_pub(0x1234, &[&head, &tags]);
    let (audio, _) = lace_packet_pub(0x1234, 2, false, 960, &[0u8; 100]);
    bytes.extend_from_slice(&audio);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("song.oga");
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();

    let probed = probe_full(&path, &bytes).expect("oga should probe");
    assert_eq!(probed.format, Format::Opus);
}

/// A FLAC PICTURE block body carrying a one-byte PNG, base64-encoded the way a
/// `METADATA_BLOCK_PICTURE` comment value is.
fn encoded_picture(marker: u8) -> String {
    use base64::Engine;
    let mut block = Vec::new();
    block.extend_from_slice(&3u32.to_be_bytes()); // picture type: front cover
    block.extend_from_slice(&9u32.to_be_bytes());
    block.extend_from_slice(b"image/png");
    block.extend_from_slice(&0u32.to_be_bytes()); // description length
    block.extend_from_slice(&1u32.to_be_bytes()); // width
    block.extend_from_slice(&1u32.to_be_bytes()); // height
    block.extend_from_slice(&8u32.to_be_bytes()); // depth
    block.extend_from_slice(&0u32.to_be_bytes()); // colors used
    block.extend_from_slice(&1u32.to_be_bytes()); // image length
    block.push(marker);
    base64::engine::general_purpose::STANDARD.encode(&block)
}

#[test]
fn probe_logs_an_undecodable_picture_and_keeps_the_others() {
    // A dropped picture reaches the operator only if the scan logs it (#673).
    crate::warn_limit::log_capture::install();

    let good = encoded_picture(0xAB);
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&vorbis_body_with(&[
        ("METADATA_BLOCK_PICTURE", "not!valid!base64"),
        ("METADATA_BLOCK_PICTURE", &good),
    ]));
    let (mut bytes, _) = build_header_pub(0x1234, &[&head, &tags]);
    let (audio, _) = lace_packet_pub(0x1234, 2, false, 960, &[0u8; 100]);
    bytes.extend_from_slice(&audio);

    let dir = tempfile::tempdir().unwrap();
    // A path unique to this test: the capture buffer is shared by the whole
    // test binary, so the needle has to pick out only these records.
    let path = dir.path().join("undecodable-art-probe.opus");
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();

    let probed = probe_full(&path, &bytes).expect("opus should probe");
    // The valid picture survives the bad one.
    assert_eq!(probed.pictures.len(), 1);
    assert_eq!(probed.pictures[0].data, vec![0xAB]);

    let db = musefs_db::Db::open_in_memory().unwrap();
    assert_eq!(crate::scan_directory(&db, &path).unwrap().scanned, 1);
    let logged = crate::warn_limit::log_capture::messages_containing("undecodable-art-probe.opus");
    assert_eq!(logged.len(), 1, "one drop, one warn line: {logged:?}");
    assert!(logged[0].contains("undecodable base64"), "{}", logged[0]);
    assert!(logged[0].contains("16 bytes"), "{}", logged[0]);
}

/// Stream A (serial 0x1234) complete, then a second logical bitstream under its
/// own serial: a chain in the shape RFC 3533 defines.
fn chained_opus_bytes() -> Vec<u8> {
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&vorbis_body_empty());
    let (mut bytes, _) = build_header_pub(0x1234, &[&head, &tags]);
    let (audio, _) = lace_packet_pub(0x1234, 2, false, 960, &[0u8; 100]);
    bytes.extend_from_slice(&audio);

    let (b_header, b_pages) = build_header_pub(0x5678, &[&head, &tags]);
    bytes.extend_from_slice(&b_header);
    let (b_audio, _) = lace_packet_pub(0x5678, b_pages, false, 960, &[1u8; 100]);
    bytes.extend_from_slice(&b_audio);
    bytes
}

#[test]
fn scan_skips_a_chained_ogg_and_says_so() {
    // Chained Ogg was accepted, and a tag edit then renumbered the second
    // stream's pages into self-consistent corruption (#722). Both probe paths
    // must now refuse the file, and the operator must be told why.
    crate::warn_limit::log_capture::install();
    let bytes = chained_opus_bytes();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chained-scan.opus");
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();

    assert!(
        probe_full(&path, &bytes).is_none(),
        "the oracle path must refuse it too"
    );

    let db = musefs_db::Db::open_in_memory().unwrap();
    let stats = crate::scan_directory(&db, &path).unwrap();
    assert_eq!(stats.scanned, 0);
    assert_eq!(stats.failed, 1);

    let logged = crate::warn_limit::log_capture::messages_containing("chained-scan.opus");
    assert_eq!(logged.len(), 1, "one skip, one line: {logged:?}");
    assert!(logged[0].contains("chained Ogg"), "{}", logged[0]);
}

/// Plant the row an older binary stored for `path`: every build since #722
/// refuses a chained file, so no scan of this one would write it (#747).
fn plant_stored_row(db: &musefs_db::Db, path: &std::path::Path) {
    let meta = std::fs::metadata(path).unwrap();
    let stamp = BackingStamp::from_metadata(&meta);
    db.upsert_track(&musefs_db::NewTrack {
        backing_path: std::fs::canonicalize(path).unwrap(),
        format: Format::Opus,
        audio_offset: 0,
        audio_length: meta.len(),
        backing_size: stamp.size,
        backing_mtime_ns: stamp.mtime_ns,
        backing_ctime_ns: stamp.ctime_ns,
        // As V4 leaves every row, which makes revalidate re-probe it.
        backing_ino: None,
    })
    .unwrap();
}

/// #747: a chained Ogg row stored before 2.0.0 fails every revalidate — the
/// probe refuses it and nothing is written — and neither a rescan nor pruning
/// missing files removes it. `--prune` does, and only for that refusal: a stored
/// file that merely fails to parse, which a download still in progress can,
/// keeps its row.
#[test]
fn revalidate_prunes_a_stored_chained_ogg_only_when_asked() {
    crate::warn_limit::log_capture::install();
    let dir = tempfile::tempdir().unwrap();
    let chained = dir.path().join("stuck-chained.opus");
    std::fs::write(&chained, chained_opus_bytes()).unwrap();
    let broken = dir.path().join("stuck-broken.opus");
    std::fs::write(&broken, b"OggS and nothing after it").unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    plant_stored_row(&db, &chained);
    plant_stored_row(&db, &broken);

    for pass in 0..2 {
        let stats = crate::revalidate(&db, dir.path()).unwrap();
        assert_eq!(
            (stats.failed, stats.pruned),
            (2, 0),
            "pass {pass}: both fail, neither is pruned unasked"
        );
        assert_eq!(db.list_tracks().unwrap().len(), 2);
    }
    // Unasked, the run says what `--prune` would remove. The count is this
    // test's own: no other test stores a refused file, so no other can log it.
    let told = crate::warn_limit::log_capture::messages_containing(
        "1 stored track(s) are in a form this version refuses to serve",
    );
    assert!(!told.is_empty(), "an unpruned refusal is reported");

    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let stats = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
    assert_eq!(
        (stats.failed, stats.pruned),
        (2, 1),
        "both still fail on the pass that prunes, and only the chained row goes"
    );
    let left = db.list_tracks().unwrap();
    assert_eq!(left.len(), 1);
    assert!(
        left[0].backing_path.ends_with("stuck-broken.opus"),
        "the unparseable file keeps its row: {}",
        left[0].backing_path.display()
    );

    let stats = crate::revalidate(&db, dir.path()).unwrap();
    assert_eq!(stats.failed, 1, "the failure count comes back down");
}

/// #747's other condition: `--prune` deletes a refused file only while it still
/// carries the stamp the refusing probe saw. One rewritten in between keeps its
/// row for the next pass to judge, which here refuses it again and prunes it.
#[test]
fn revalidate_prune_spares_a_refused_file_rewritten_since_the_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let chained = dir.path().join("rewritten-chained.opus");
    std::fs::write(&chained, chained_opus_bytes()).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();
    plant_stored_row(&db, &chained);

    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            clear_hook(&BEFORE_PRUNE_REFUSED_HOOK);
        }
    }
    let pc = chained.clone();
    // An explicit mtime rather than a second write: a rewrite this soon after
    // the probe can land in the same coarse timestamp tick and move nothing.
    set_hook(&BEFORE_PRUNE_REFUSED_HOOK, move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&pc)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
            .unwrap();
    });
    let _guard = HookGuard;

    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let stats = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
    assert_eq!(
        (stats.failed, stats.pruned),
        (1, 0),
        "refused, but rewritten before the prune"
    );
    assert_eq!(db.list_tracks().unwrap().len(), 1);

    let stats = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
    assert_eq!(
        (stats.failed, stats.pruned),
        (1, 1),
        "unchanged since this pass refused it"
    );
    assert!(db.list_tracks().unwrap().is_empty());
}

/// Nor is a track deleted that someone has tagged since the pass read it, although its
/// file is as it was refused.
#[test]
fn revalidate_prune_spares_a_refused_file_whose_track_was_edited_since() {
    for hook in [&AFTER_KNOWN_HOOK, &BEFORE_PRUNE_REFUSED_HOOK] {
        let dir = tempfile::tempdir().unwrap();
        let chained = dir.path().join("edited-chained.opus");
        std::fs::write(&chained, chained_opus_bytes()).unwrap();
        let store = dir.path().join("store.db");
        let db = musefs_db::Db::open(&store).unwrap();
        plant_stored_row(&db, &chained);
        let id = db.list_tracks().unwrap()[0].id;
        set_hook(hook, move || {
            let other = musefs_db::Db::open(&store).unwrap();
            other
                .replace_tags(id, &[musefs_db::Tag::new("title", "Mine", 0)])
                .unwrap();
        });
        let opts = ScanOptions {
            prune: true,
            ..ScanOptions::default()
        };
        let pruned = crate::revalidate_with(&db, dir.path(), &opts);
        clear_hook(hook);
        assert_eq!(pruned.unwrap().pruned, 0);
        assert_eq!(db.get_tags(id).unwrap()[0].value, "Mine");
        // The next pass has seen the edit.
        let stats = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
        assert_eq!(stats.pruned, 1);
    }
}

/// A scan that finds a moved file gives the row its new path. One landing after a
/// prune found the old path gone keeps the row, and its curated tags.
#[test]
fn a_prune_spares_a_row_a_scan_pointed_at_its_moved_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let store = root.join("store.db");
    let db = musefs_db::Db::open(&store).unwrap();
    let mp3 = |n: u8| {
        let mut bytes = vec![0xFF, 0xFB, 0x90, 0x00];
        bytes.extend((0..=255u8).cycle().take(4000).map(|i| i.wrapping_mul(n)));
        bytes
    };
    let (old, new) = (root.join("old.mp3"), root.join("new.mp3"));
    std::fs::write(&old, mp3(7)).unwrap();
    std::fs::write(root.join("other.mp3"), mp3(11)).unwrap();
    crate::scan_directory(&db, &root).unwrap();
    let id = db.get_track_by_path(&old).unwrap().unwrap().id;
    std::fs::rename(&old, root.join("new.tmp")).unwrap();

    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            clear_hook(&BEFORE_PRUNE_REFUSED_HOOK);
        }
    }
    let (from, to, at) = (root.join("new.tmp"), new.clone(), store);
    set_hook(&BEFORE_PRUNE_REFUSED_HOOK, move || {
        std::fs::rename(&from, &to).unwrap();
        crate::scan_directory(&musefs_db::Db::open(&at).unwrap(), &to).unwrap();
    });
    let _guard = HookGuard;

    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let stats = crate::revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!(stats.pruned, 0);
    assert_eq!(db.get_track(id).unwrap().unwrap().backing_path, new);
}

/// An Opus header region over 4 MiB, from a comment carrying a long text tag,
/// plus one audio page. Returns the bytes and the header region's length.
///
/// Over 4 MiB because that is where the probe's widening used to run out of
/// retries from a 64-byte window, and hand the file to a whole-buffer fallback
/// that parsed the wrong length of it: the tests below scan with that window,
/// which keeps the fixture a few megabytes rather than the 8 MiB the default
/// window needed. Real files get there with a few megabytes of base64 cover art.
fn opus_with_a_large_header(serial: u32) -> (Vec<u8>, u64) {
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
    let long = "x".repeat(4 << 20 | 1 << 19);
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&vorbis_body_with(&[("comment", &long)]));
    let (mut bytes, pages) = build_header_pub(serial, &[&head, &tags]);
    let header_len = bytes.len() as u64;
    let (audio, _) = lace_packet_pub(serial, pages, false, 960, &[0u8; 100]);
    bytes.extend_from_slice(&audio);
    (bytes, header_len)
}

/// Scan options with the 64-byte first window [`opus_with_a_large_header`]
/// is sized for.
fn small_window() -> ScanOptions {
    ScanOptions {
        window: 64,
        ..ScanOptions::default()
    }
}

/// Write `front` at the start of a sparse file `len` bytes long, and `tail` at
/// its very end.
fn write_sparse(path: &std::path::Path, front: &[u8], len: u64, tail: &[u8]) {
    use std::os::unix::fs::FileExt;
    let f = std::fs::File::create(path).unwrap();
    f.set_len(len).unwrap();
    f.write_all_at(front, 0).unwrap();
    f.write_all_at(tail, len - tail.len() as u64).unwrap();
}

/// An Ogg file past the probe ceiling whose header region takes the widening a
/// while to cover. The whole-buffer fallback it used to reach took the 64 MiB
/// buffer's length for the file's, so the stored audio region stopped at the
/// ceiling and the mount served the file cut short.
#[test]
fn an_ogg_past_the_probe_ceiling_keeps_its_whole_audio_region() {
    let (front, header_len) = opus_with_a_large_header(0x1234);
    // The stream's own final page, ending on the file's last byte.
    let (last, _) = lace_packet_pub(0x1234, 9, false, 48_000, &[0u8; 100]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large-header.opus");
    let len = 100 << 20;
    write_sparse(&path, &front, len, &last);

    let db = musefs_db::Db::open_in_memory().unwrap();
    let stats = crate::scan_directory_with(&db, &path, &small_window()).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0), "{stats:?}");
    let t = db.list_tracks().unwrap().remove(0);
    assert_eq!(
        (t.bounds.audio_offset(), t.bounds.audio_length()),
        (header_len, len - header_len),
        "the audio runs to the end of the file, not to the probe ceiling"
    );
}

/// The chain check (#722) reads the file's final page. The fallback ran it on
/// the last page-sized window of its 64 MiB buffer instead — sparse zeros in
/// the middle of this file, which prove nothing — and so stored a chain whose
/// second stream sits past the ceiling.
#[test]
fn the_chain_check_reads_the_real_final_page_past_the_probe_ceiling() {
    crate::warn_limit::log_capture::install();
    let (front, _) = opus_with_a_large_header(0x1234);
    let (foreign, _) = lace_packet_pub(0x5678, 3, false, 48_000, &[1u8; 100]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large-header-chained-far.opus");
    write_sparse(&path, &front, 100 << 20, &foreign);

    let db = musefs_db::Db::open_in_memory().unwrap();
    let stats = crate::scan_directory_with(&db, &path, &small_window()).unwrap();
    assert_eq!((stats.scanned, stats.failed), (0, 1), "{stats:?}");
    let logged =
        crate::warn_limit::log_capture::messages_containing("large-header-chained-far.opus");
    assert!(
        logged.iter().any(|m| m.contains("chained Ogg")),
        "{logged:?}"
    );
}

/// #747 prunes a stored file refused as *unsupported*, and only that. A chained
/// Ogg whose header region sent the probe to the whole-buffer fallback was
/// refused there as *unparseable* instead, so `revalidate --prune` could never
/// remove its row.
#[test]
fn a_chained_ogg_with_a_large_header_is_refused_as_unsupported_and_pruned() {
    let (mut bytes, _) = opus_with_a_large_header(0x1234);
    // A second, small link under its own serial, as in `chained_opus_bytes`.
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&vorbis_body_empty());
    let (link, link_pages) = build_header_pub(0x5678, &[&head, &tags]);
    bytes.extend_from_slice(&link);
    let (link_audio, _) = lace_packet_pub(0x5678, link_pages, false, 960, &[1u8; 100]);
    bytes.extend_from_slice(&link_audio);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large-header-chained.opus");
    std::fs::write(&path, &bytes).unwrap();
    drop(bytes);

    let db = musefs_db::Db::open_in_memory().unwrap();
    plant_stored_row(&db, &path);
    let opts = ScanOptions {
        prune: true,
        ..small_window()
    };
    let stats = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
    assert_eq!(
        (stats.failed, stats.pruned),
        (1, 1),
        "refused for its shape, so --prune removes it"
    );
    assert!(db.list_tracks().unwrap().is_empty());
}

/// The FLAC-in-Ogg file #723 is about — a mapping packet whose following-packet
/// count is zero, then a VORBIS_COMMENT flagged last — plus one audio page.
/// Returns the bytes and the length of the true header region.
fn oggflac_with_unknown_count() -> (Vec<u8>, usize) {
    let mut streaminfo = Vec::new();
    streaminfo.push(0u8); // STREAMINFO, not the last block
    streaminfo.extend_from_slice(&34u32.to_be_bytes()[1..]); // 24-bit length
    streaminfo.extend(std::iter::repeat_n(0u8, 34));

    let mut mapping = vec![0x7F];
    mapping.extend_from_slice(b"FLAC");
    mapping.push(1);
    mapping.push(0);
    mapping.extend_from_slice(&0u16.to_be_bytes()); // count: unknown
    mapping.extend_from_slice(b"fLaC");
    mapping.extend_from_slice(&streaminfo);

    let body = vorbis_body_with(&[("title", "RealTitle")]);
    let mut comment = vec![0x80 | 4]; // VORBIS_COMMENT, last block
    comment.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes()[1..]);
    comment.extend_from_slice(&body);

    let (mut bytes, pages) = build_header_pub(0x4321, &[&mapping, &comment]);
    let header_len = bytes.len();
    let (audio, _) = lace_packet_pub(0x4321, pages, false, 4096, &[0xFFu8, 0xF8, 0x69, 0x18]);
    bytes.extend_from_slice(&audio);
    (bytes, header_len)
}

/// Plant the row 1.3.0 stored for [`oggflac_with_unknown_count`]: it read the
/// zero count as "none", so its audio region starts right after the mapping
/// packet's page, and V4 left it with no inode and no fingerprint. Returns the
/// track id and that 1.3.0 `audio_offset`.
fn plant_1_3_0_oggflac_row(db: &musefs_db::Db, path: &std::path::Path) -> (i64, u64) {
    let bytes = std::fs::read(path).unwrap();
    let cut = musefs_format::ogg::parse_page(&bytes, 0)
        .unwrap()
        .total_len() as u64;
    let meta = std::fs::metadata(path).unwrap();
    let stamp = BackingStamp::from_metadata(&meta);
    let id = db
        .upsert_track(&musefs_db::NewTrack {
            backing_path: std::fs::canonicalize(path).unwrap(),
            format: Format::OggFlac,
            audio_offset: cut,
            audio_length: meta.len() - cut,
            backing_size: stamp.size,
            backing_mtime_ns: stamp.mtime_ns,
            backing_ctime_ns: stamp.ctime_ns,
            backing_ino: None,
        })
        .unwrap();
    (id, cut)
}

/// #723's upgrade edge. A row 1.3.0 stored for a zero-count OggFLAC has its
/// audio region starting right after the mapping packet, and the serve path
/// re-parses exactly that region. The discovery walk ran off its end, so every
/// read was EIO until a re-probe corrected the row — and a `--checksum none`
/// revalidate on a filesystem where no inode is recorded never re-probes it.
/// Until one does, the file serves as it did under 1.3.0.
#[test]
fn a_1_3_0_row_for_an_unknown_count_oggflac_still_serves() {
    let (bytes, _) = oggflac_with_unknown_count();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unknown-count-1.3.0.oga");
    std::fs::write(&path, &bytes).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();
    let (id, _) = plant_1_3_0_oggflac_row(&db, &path);

    {
        let _fat = crate::freshness::pretend_no_inodes();
        let stats = crate::revalidate_with(
            &db,
            dir.path(),
            &ScanOptions {
                checksum: ChecksumTier::None,
                ..ScanOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            (stats.unchanged, stats.updated),
            (1, 0),
            "nothing about the row asks this pass to re-probe it"
        );
    }

    let resolved = crate::HeaderCache::new(crate::Mode::Synthesis)
        .resolve(&db, id)
        .expect("the stored region parses");
    let served = crate::reader::read_at(&resolved, &db, 0, resolved.total_len).unwrap();
    assert_eq!(served.len() as u64, resolved.total_len);
}

/// #723's other test gap: the re-probe that corrects a 1.3.0 row. The file
/// parses, so unlike a chained Ogg the revalidate rewrites the row's bounds to
/// the true header region instead of refusing it.
#[test]
fn a_revalidate_corrects_the_audio_offset_1_3_0_stored() {
    let (bytes, header_len) = oggflac_with_unknown_count();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unknown-count-revalidated.oga");
    std::fs::write(&path, &bytes).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();
    let (id, cut) = plant_1_3_0_oggflac_row(&db, &path);
    assert!(cut < header_len as u64, "the planted row is the short one");

    let stats = crate::revalidate(&db, dir.path()).unwrap();
    assert_eq!((stats.updated, stats.failed), (1, 0));
    let t = db.get_track(id).unwrap().unwrap();
    assert_eq!(
        (t.bounds.audio_offset(), t.bounds.audio_length()),
        (header_len as u64, (bytes.len() - header_len) as u64)
    );
}

#[test]
fn scan_ingests_an_oggflac_whose_header_count_is_unknown() {
    // A zero following-packet count means "unknown", not "none": the real
    // VORBIS_COMMENT still follows. Reading it as "none" left the tags inside
    // the audio region, un-ingested and replayed by synthesis (#723).
    let (bytes, header_len) = oggflac_with_unknown_count();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unknown-count.oga");
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();

    let probed = probe_full(&path, &bytes).expect("oggflac should probe");
    assert_eq!(probed.format, Format::OggFlac);
    assert_eq!(probed.audio_offset, header_len as u64);
    assert_eq!(
        probed.tags,
        vec![("title".to_string(), "RealTitle".to_string())]
    );

    let db = musefs_db::Db::open_in_memory().unwrap();
    let stats = crate::scan_directory(&db, &path).unwrap();
    assert_eq!(stats.scanned, 1);
    assert_eq!(stats.failed, 0);
}
