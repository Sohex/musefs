#![cfg(feature = "metrics")]

mod common;
use common::{
    make_flac, picture_block_body, streaminfo_body, vorbis_comment_body, write_ogg,
    write_oggflac_with_art, write_opus_with_art,
};
use musefs_core::{
    ChecksumTier, MountConfig, Musefs, ScanOptions, VirtualTree, metrics, scan_directory,
    scan_directory_with,
};
use std::sync::Mutex;

/// Serialise every test that calls `metrics::reset()` / `metrics::snapshot()`.
/// The counters are global statics; parallel threads would corrupt each other's
/// measurements without this lock.
static METRICS_LOCK: Mutex<()> = Mutex::new(());

/// Scan options that compute no checksums, so a read-count assertion measures
/// only the probe itself.
fn no_checksum_opts() -> ScanOptions {
    let mut options = ScanOptions::default();
    options.checksum = ChecksumTier::None;
    options
}

fn config() -> MountConfig {
    let mut config = MountConfig::default();
    config.template = "$artist/$title".to_string();
    config.poll_interval = std::time::Duration::ZERO;
    config.case_insensitive = false;
    config
}

/// Scan `dir`, mount, read the single track end-to-end in 16 KiB chunks under
/// template `$artist/$title`, and return the metrics snapshot for those reads.
/// Caller must hold `METRICS_LOCK`.
fn read_all_and_snapshot(dir: &std::path::Path, artist_dir: &str) -> metrics::Snapshot {
    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir).unwrap();
    let fs = Musefs::open(db, config()).unwrap();
    let parent = fs.lookup(VirtualTree::ROOT, artist_dir).unwrap();
    let (_, inode, _) = fs.readdir(parent).unwrap().into_iter().next().unwrap();
    let size = fs.getattr(inode).unwrap().size;
    metrics::reset();
    let mut off = 0u64;
    while off < size {
        let got = fs.read(inode, None, off, 16 * 1024).unwrap();
        if got.is_empty() {
            break;
        }
        off += got.len() as u64;
    }
    metrics::snapshot()
}

#[test]
fn ogg_serve_counts_backing_preads() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    write_ogg(&dir.path().join("a.ogg"), &vec![0xAB_u8; 8 * 1024]);

    let s = read_all_and_snapshot(dir.path(), "Unknown");
    assert!(s.preads > 0, "Ogg serve must count backing preads, got 0");
    assert!(
        s.pread_bytes > 0,
        "Ogg serve must count backing bytes read, got 0"
    );
}

#[test]
fn baseline_one_open_per_read_call() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let flac = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &vec![0xCD_u8; 64 * 1024],
    );
    std::fs::write(dir.path().join("a.flac"), &flac).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (name, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    assert_eq!(name, "Song.flac");
    let size = fs.getattr(file_inode).unwrap().size;

    metrics::reset();
    // Read the file in 16 KiB chunks (the access pattern a streaming player produces).
    let chunk = 16 * 1024u64;
    let mut off = 0u64;
    let mut reads = 0u64;
    while off < size {
        let got = fs.read(file_inode, None, off, chunk).unwrap();
        if got.is_empty() {
            break;
        }
        off += got.len() as u64;
        reads += 1;
    }
    let s = metrics::snapshot();

    // BASELINE (pre-handle-lifecycle): the backing file is reopened on every
    // read() call. A later phase will reduce this to ~1 open per file.
    assert!(reads >= 2, "expected a multi-chunk read, got {reads}");
    assert_eq!(s.opens, reads, "currently one open() per read() call");
    // The 64 KiB audio body is read exactly once across the chunked reads; the
    // inline FLAC header is an Inline segment and is not pread-counted.
    assert_eq!(s.pread_bytes, 64 * 1024, "audio body read exactly once");
}

#[test]
fn handle_reuses_one_open_and_no_per_read_stat() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let flac = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &vec![0xCD_u8; 64 * 1024],
    );
    std::fs::write(dir.path().join("a.flac"), &flac).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();
    let size = fs.getattr(file_inode).unwrap().size;

    let fh = fs.open_handle(file_inode).unwrap();
    metrics::reset(); // measure only the reads, not open_handle's resolve+open
    let chunk = 16 * 1024u64;
    let mut off = 0u64;
    let mut reads = 0u64;
    while off < size {
        let got = fs.read(file_inode, Some(fh), off, chunk).unwrap();
        if got.is_empty() {
            break;
        }
        off += got.len() as u64;
        reads += 1;
    }
    let s = metrics::snapshot();
    fs.release_handle(fh);

    assert!(reads >= 2, "expected a multi-chunk read, got {reads}");
    // The whole point of Phase 2: reads reuse the handle's fd and never stat.
    assert_eq!(s.opens, 0, "no per-read open() on the handle path");
    assert_eq!(s.stats, 0, "no per-read stat() on the handle path");
    assert_eq!(s.pread_bytes, 64 * 1024, "audio body read exactly once");
}

#[test]
fn getattr_size_cache_hit_restats_backing() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let flac = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &[0xCD; 4096],
    );
    std::fs::write(dir.path().join("a.flac"), &flac).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, file_inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    let first = fs.getattr(file_inode).unwrap(); // miss → resolve → stat
    metrics::reset();
    let second = fs.getattr(file_inode).unwrap(); // hit → size from cache, re-stat for freshness
    let s = metrics::snapshot();

    assert_eq!(first.size, second.size);
    assert_eq!(
        s.stats, 1,
        "a warm getattr re-stats the backing file to detect out-of-band changes (#279)"
    );
}

#[test]
fn layout_cache_survives_unrelated_refresh() {
    use musefs_db::{Format, NewTrack, Tag};
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let dir = tempfile::tempdir().unwrap();
    let bytes = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &[0xCD; 8192],
    );
    std::fs::write(dir.path().join("a.flac"), &bytes).unwrap();
    let db_path = dir.path().join("m.db");
    {
        let db = musefs_db::Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let fs = Musefs::open(musefs_db::Db::open(&db_path).unwrap(), config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    let fh = fs.open_handle(inode).unwrap(); // warms the layout cache
    fs.release_handle(fh);

    // Unrelated external commit + refresh (does NOT touch Alice's track).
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

    // Re-open: the layout cache entry survived (content_version unchanged), so
    // resolve hits the cache — no FLAC front-read re-synthesis open. Only the
    // single handle fd open should be counted.
    metrics::reset();
    let fh2 = fs.open_handle(inode).unwrap();
    let s = metrics::snapshot();
    fs.release_handle(fh2);

    // (resolve still fires one on_stat even on a cache hit — backing validation; not asserted here)
    assert_eq!(
        s.opens, 1,
        "warm cache: only the handle fd open, no re-synthesis open"
    );
}

#[test]
fn rescanned_flac_resolve_does_no_front_read() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let flac = make_flac(
        &[
            (0, streaminfo_body()),
            (2, b"testAPPDATA".to_vec()), // APPLICATION -> stored as a binary tag
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &vec![0xCD_u8; 64 * 1024],
    );
    std::fs::write(dir.path().join("a.flac"), &flac).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let fs = Musefs::open(db, config()).unwrap();

    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    // Cold cache: this open_handle forces a resolve. For a rescanned FLAC the
    // structural store supplies STREAMINFO/SEEKTABLE, so the only open() is the
    // handle's read fd — NOT a synthesis front re-read (which would make it 2).
    metrics::reset();
    let fh = fs.open_handle(inode).unwrap();
    let s = metrics::snapshot();
    fs.release_handle(fh);
    assert_eq!(
        s.opens, 1,
        "rescanned FLAC resolve must not re-read the backing front"
    );
}

#[test]
fn revalidated_legacy_flac_resolve_does_no_front_read() {
    use musefs_core::revalidate;
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let dir = tempfile::tempdir().unwrap();
    let flac = make_flac(
        &[
            (0, streaminfo_body()),
            (2, b"testAPPDATA".to_vec()),
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &vec![0xCD_u8; 64 * 1024],
    );
    std::fs::write(dir.path().join("a.flac"), &flac).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();

    // Scan, then strip to a legacy (V1) state, then backfill via revalidate.
    scan_directory(&db, dir.path()).unwrap();
    let id = db.list_tracks().unwrap()[0].id;
    db.set_structural_blocks(id, &[]).unwrap();
    db.set_binary_tags(id, &[]).unwrap();
    revalidate(&db, dir.path()).unwrap();

    let fs = Musefs::open(db, config()).unwrap();
    let artist = fs.lookup(VirtualTree::ROOT, "Alice").unwrap();
    let (_, inode, _) = fs.readdir(artist).unwrap().into_iter().next().unwrap();

    metrics::reset();
    let fh = fs.open_handle(inode).unwrap();
    let s = metrics::snapshot();
    fs.release_handle(fh);
    assert_eq!(
        s.opens, 1,
        "after revalidate-backfill, FLAC resolve must not re-read the backing front"
    );
}

#[test]
fn flac_art_serve_increments_art_chunks() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let flac = make_flac(
        &[
            (0, streaminfo_body()),
            (6, picture_block_body(&[0x89_u8; 256])), // PICTURE -> Segment::ArtImage
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &vec![0xCD_u8; 16 * 1024],
    );
    std::fs::write(dir.path().join("a.flac"), &flac).unwrap();

    let s = read_all_and_snapshot(dir.path(), "Alice");
    assert!(
        s.art_chunks > 0,
        "serving Segment::ArtImage must increment art_chunks"
    );
}

#[test]
fn flac_binary_tag_serve_increments_binary_tag_chunks() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let flac = make_flac(
        &[
            (0, streaminfo_body()),
            (2, b"testAPPDATA".to_vec()), // APPLICATION -> Segment::BinaryTag
            (4, vorbis_comment_body("v", &["ARTIST=Alice", "TITLE=Song"])),
        ],
        &vec![0xCD_u8; 16 * 1024],
    );
    std::fs::write(dir.path().join("a.flac"), &flac).unwrap();

    let s = read_all_and_snapshot(dir.path(), "Alice");
    assert!(
        s.binary_tag_chunks > 0,
        "serving Segment::BinaryTag must increment binary_tag_chunks"
    );
}

#[test]
fn opus_base64_art_serve_increments_art_chunks() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    write_opus_with_art(
        &dir.path().join("a.opus"),
        &["ARTIST=Alice", "TITLE=Song"],
        &picture_block_body(&[0x89_u8; 256]),
        &vec![0xAB_u8; 8 * 1024],
    );

    let s = read_all_and_snapshot(dir.path(), "Alice");
    assert!(
        s.art_chunks > 0,
        "serving OggArtSlice (base64 METADATA_BLOCK_PICTURE) must increment art_chunks"
    );
}

#[test]
fn oggflac_raw_art_serve_increments_art_chunks() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    write_oggflac_with_art(
        &dir.path().join("a.ogg"),
        &["ARTIST=Alice", "TITLE=Song"],
        &picture_block_body(&[0x89_u8; 256]),
        &vec![0xAB_u8; 8 * 1024],
    );

    let s = read_all_and_snapshot(dir.path(), "Alice");
    assert!(
        s.art_chunks > 0,
        "serving OggArtSlice (raw OggFLAC PICTURE) must increment art_chunks"
    );
}

/// #67: only .mp3 consumes the ID3v1 tail; non-MP3 formats must not pay the
/// 128-byte tail read. A 300-byte FLAC (< the 64 KiB window) probes in exactly
/// one positioned read of exactly the file's length.
///
/// Scanned at `--checksum=none` so the count is the tail question alone: the
/// fingerprint tier adds its own bounded audio-sample reads (#691), covered by
/// `fingerprint_tier_samples_bounded_audio` below.
#[test]
fn scan_reads_no_id3v1_tail_for_flac() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    // Minimal valid FLAC padded to 300 bytes: marker + last STREAMINFO + audio.
    let mut b = b"fLaC".to_vec();
    b.push(0x80); // last-block flag | STREAMINFO
    b.extend_from_slice(&[0, 0, 34]);
    b.extend(std::iter::repeat_n(0u8, 34));
    b.extend(std::iter::repeat_n(0x55u8, 300 - b.len())); // audio payload
    let path = dir.path().join("t.flac");
    std::fs::write(&path, &b).unwrap();
    let len = std::fs::metadata(&path).unwrap().len();

    let db = musefs_db::Db::open_in_memory().unwrap();
    metrics::reset();
    scan_directory_with(&db, dir.path(), &no_checksum_opts()).unwrap();
    let s = metrics::snapshot();
    assert_eq!(
        s.scan_preads, 1,
        "flac: one bounded prefix read, no tail read"
    );
    assert_eq!(s.scan_bytes_read, len, "no +128 ID3v1 tail for non-mp3");
}

/// The fingerprint tier's extra I/O is a bounded constant, not a second pass
/// over the file: three positioned windows over the audio region, on top of the
/// probe's own reads (#691). A file whose audio region is shorter than three
/// windows pays one read of that region instead.
#[test]
fn fingerprint_tier_samples_bounded_audio() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let mut b = b"fLaC".to_vec();
    b.push(0x80);
    b.extend_from_slice(&[0, 0, 34]);
    b.extend(std::iter::repeat_n(0u8, 34));
    let audio_offset = b.len() as u64;
    // Audio long enough for three disjoint 8 KiB windows with gaps between them.
    b.extend(std::iter::repeat_n(0x55u8, 512 * 1024));
    let path = dir.path().join("t.flac");
    std::fs::write(&path, &b).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    metrics::reset();
    scan_directory(&db, dir.path()).unwrap(); // default tier: fingerprint
    let s = metrics::snapshot();
    assert_eq!(s.scan_preads, 4, "one prefix read plus three audio windows");
    assert_eq!(
        s.scan_bytes_read,
        64 * 1024 + 3 * 8 * 1024,
        "the 64 KiB prefix plus three 8 KiB windows, nothing whole-file"
    );
    // Sanity: the fixture's audio region really is longer than what was read.
    let t = &db.list_tracks().unwrap()[0];
    assert_eq!(t.bounds.audio_offset(), audio_offset);
    assert!(t.bounds.audio_length() > s.scan_bytes_read);
}

/// A file whose reads are counted, by number and by bytes.
struct Counting(std::fs::File, u64, u64);

impl std::io::Read for Counting {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1 += 1;
        self.2 += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for Counting {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(to)
    }
}

/// The formats that are read by seeking count what they read, and of a refused file too.
#[test]
fn what_the_seeking_readers_read_is_counted() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let chunk = |id: &[u8; 4], body: &[u8]| {
        let len = u32::try_from(body.len()).unwrap();
        [id, &len.to_le_bytes()[..], body].concat()
    };
    let form = |chunks: &[Vec<u8>]| chunk(b"RIFF", &[b"WAVE", &chunks.concat()[..]].concat());
    let fmt = chunk(
        b"fmt ",
        &[1, 0, 1, 0, 0x44, 0xAC, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0],
    );
    let data = chunk(b"data", &vec![0x5A; 100_000]);
    let list = chunk(b"LIST", b"INFOINAM\x02\0\0\0x\0");
    let wav = form(&[fmt.clone(), data.clone(), list]);
    let two = form(&[fmt, data.clone(), data]);
    let m4a = common::minimal_m4a(&vec![0x5A; 100_000]);
    let short = m4a[..m4a.len() - 1].to_vec();
    for (name, bytes, taken) in [
        ("a.wav", wav, true),
        ("a.wav", two, false),
        ("a.m4a", m4a, true),
        ("a.m4a", short, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, &bytes).unwrap();
        let db = musefs_db::Db::open_in_memory().unwrap();
        metrics::reset();
        let stats = scan_directory_with(&db, dir.path(), &no_checksum_opts()).unwrap();
        let counted = metrics::snapshot();
        assert_eq!(stats.scanned, u64::from(taken), "{name}");

        let mut file = Counting(std::fs::File::open(&path).unwrap(), 0, 0);
        let len = bytes.len() as u64;
        let read = if name.ends_with("wav") {
            musefs_format::wav::read_without_audio(&mut file, len, 1 << 20).is_ok()
        } else {
            musefs_format::mp4::read_structure_from(&mut file, len).is_ok()
        };
        assert_eq!(read, taken, "{name}");
        assert!(file.2 > 0 && file.2 < 10_000, "{name}: {} bytes", file.2);
        assert_eq!(
            (counted.scan_preads, counted.scan_bytes_read),
            (file.1, file.2),
            "{name}"
        );
    }
}

/// #67 inverse: MP3 keeps its tail read (prefix + 128-byte ID3v1 trailer).
#[test]
fn scan_still_reads_id3v1_tail_for_mp3() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    use common::corpus::{CorpusParams, Format as CFormat, prepare_format};
    let tmp = tempfile::tempdir().unwrap();
    let params = CorpusParams::single(CFormat::Mp3, 1, 1);
    let target = prepare_format(&params, tmp.path(), params.format_mix[0]);
    let mp3 = std::fs::read_dir(&target.corpus_dir)
        .unwrap()
        .flat_map(|e| {
            let p = e.unwrap().path();
            if p.is_dir() {
                std::fs::read_dir(p)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .collect()
            } else {
                vec![p]
            }
        })
        .find(|p| p.extension().is_some_and(|x| x == "mp3"))
        .expect("generated mp3");
    let len = std::fs::metadata(&mp3).unwrap().len();

    let db = musefs_db::Db::open_in_memory().unwrap();
    metrics::reset();
    scan_directory_with(&db, &target.corpus_dir, &no_checksum_opts()).unwrap();
    let s = metrics::snapshot();
    // Corpus tracks are far below the default 64 KiB scan window (this test must
    // keep the default ScanOptions::window): one prefix read + the tail. The MP3
    // tail read is 138 bytes, an ID3v1 trailer and the ID3v2.4 footer in front of
    // it, whether or not either is there; it widens only when a footer declares
    // an appended tag, which no corpus file carries (#768). `--checksum=none`
    // keeps the fingerprint tier's audio sampling out of the count.
    assert!(
        len >= 138,
        "the corpus mp3 is at least one tail window long"
    );
    assert_eq!(s.scan_preads, 2, "mp3: prefix read + trailer tail read");
    assert_eq!(s.scan_bytes_read, len + 138, "mp3 reads a 138-byte tail");
}

/// An appended ID3v2.4 tag `len` bytes long in all: header with the footer flag,
/// zeroed (padding) body, and the matching `3DI` footer.
fn appended_id3v24_tag(len: usize) -> Vec<u8> {
    let body = u32::try_from(len - 20).unwrap();
    let size = [body >> 21, body >> 14, body >> 7, body].map(|b| u8::try_from(b & 0x7F).unwrap());
    let mut tag = vec![b'I', b'D', b'3', 4, 0, 0x10];
    tag.extend_from_slice(&size);
    tag.resize(len - 10, 0);
    tag.extend_from_slice(&[b'3', b'D', b'I', 4, 0, 0x10]);
    tag.extend_from_slice(&size);
    tag
}

/// #768: an MP3 whose appended tags take several widenings of the tail read.
/// Each pass reads only the bytes in front of what the last one already holds,
/// so the tail costs its final window in bytes rather than the sum of every
/// window it passed through.
#[test]
fn mp3_tail_widening_reads_each_byte_once() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("appended.mp3");
    let mut audio = vec![0xFF, 0xFB];
    audio.resize(4096, 0);
    common::write_mp3(&path, &audio);
    // Longer than any frame, so none is read to see whether it is one's audio (#857).
    let tags = [12_500, 13_000, 13_500];
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    for len in tags {
        std::io::Write::write_all(&mut file, &appended_id3v24_tag(len)).unwrap();
    }
    drop(file);
    let len = std::fs::metadata(&path).unwrap().len();

    let db = musefs_db::Db::open_in_memory().unwrap();
    metrics::reset();
    let stats = scan_directory_with(&db, tmp.path(), &no_checksum_opts()).unwrap();
    let s = metrics::snapshot();
    assert_eq!((stats.scanned, stats.failed), (1, 0), "the file probes");
    // One window, then one widening per appended tag, newest first: each footer
    // points one tag further back, plus a window for what may sit in front.
    let final_window = tags.iter().sum::<usize>() as u64 + 138;
    assert!(
        len > final_window,
        "the tail window never reaches the ceiling"
    );
    assert_eq!(
        s.scan_preads,
        1 + 1 + tags.len() as u64,
        "prefix + 4 tail reads"
    );
    assert_eq!(
        s.scan_bytes_read,
        len + final_window,
        "the prefix, and the tail's final window once"
    );
}
