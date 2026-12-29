#![cfg(feature = "metrics")]

mod common;
use common::corpus::{ALL_FORMATS, CorpusParams, Format, format_token, prepare_format};
use musefs_core::{MountConfig, Musefs, VirtualTree, metrics, scan_directory};
use std::sync::Mutex;

/// The `metrics` counters are global statics; serialize every measured region.
static METRICS_LOCK: Mutex<()> = Mutex::new(());

/// `AUDIO_BYTES` as `usize` for `CorpusParams::bytes_per_track`.
const AUDIO_BYTES_USIZE: usize = 4 * 1024 * 1024;
/// 128 KiB read chunk (matching `read_throughput`).
const CHUNK: u64 = 128 * 1024;

fn config() -> MountConfig {
    let mut config = MountConfig::default();
    config.template = "$artist/$album/$title".to_string();
    config.poll_interval = std::time::Duration::ZERO;
    config.case_insensitive = false;
    // Read-ahead off: these goldens are exact per-format pread counts that
    // detect synthesis-path regressions; read amplification would collapse
    // and mask them. Read-ahead's own effects are covered in readahead.rs.
    config.read_ahead_budget = 0;
    config
}

/// Recursively collect every file inode (non-FLAC corpus tracks render under
/// the `Unknown/` fallback, so we discover by a format-agnostic tree walk).
fn collect_file_inodes(fs: &Musefs, dir: u64, out: &mut Vec<u64>) {
    for (_, ino, is_dir) in fs.readdir(dir).unwrap() {
        if is_dir {
            collect_file_inodes(fs, ino, out);
        } else {
            out.push(ino);
        }
    }
}

/// Generate a single-format AUDIO-ONLY corpus (fixed seed/size), scan + mount,
/// and return (fs, first-file-inode, tempdir-guard).
fn mount_one(fmt: Format, bytes_per_track: usize) -> (Musefs, u64, tempfile::TempDir) {
    let base = tempfile::tempdir().unwrap();
    let params = CorpusParams {
        albums: 1,
        tracks_per_album: 1,
        bytes_per_track,
        art_bytes_per_track: 0,
        format_mix: vec![fmt],
        seed: 42,
    };
    let target = prepare_format(&params, base.path(), fmt);
    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, &target.corpus_dir).unwrap();
    let fs = Musefs::open(db, config()).unwrap();
    let mut inodes = Vec::new();
    collect_file_inodes(&fs, VirtualTree::ROOT, &mut inodes);
    assert!(!inodes.is_empty(), "no file inodes for {fmt:?}");
    (fs, inodes[0], base)
}

fn read_whole(fs: &Musefs, inode: u64) {
    let size = fs.getattr(inode).unwrap().size;
    let mut off = 0u64;
    while off < size {
        let got = fs.read(inode, None, off, CHUNK).unwrap();
        if got.is_empty() {
            break;
        }
        off += got.len() as u64;
    }
}

/// A whole-file sequential read of an audio-only file must emit zero art and
/// zero binary-tag chunks (guards against accidental art/tag re-emission on the
/// hot read path). Per-format byte/pread goldens live in Task 1.2.
#[test]
fn audio_only_read_emits_no_art_or_tag_chunks() {
    let _g = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for &fmt in ALL_FORMATS {
        let (fs, inode, _dir) = mount_one(fmt, AUDIO_BYTES_USIZE);
        metrics::reset();
        read_whole(&fs, inode);
        let s = metrics::snapshot();
        assert_eq!(
            s.art_chunks,
            0,
            "{}: audio-only must emit no art chunks",
            format_token(fmt)
        );
        assert_eq!(
            s.binary_tag_chunks,
            0,
            "{}: audio-only must emit no binary-tag chunks",
            format_token(fmt),
        );
    }
}

/// Frozen per-format read goldens:
/// `(seq_preads, seq_pread_bytes, seek_preads, seek_pread_bytes)`.
/// seq = whole-file sequential read (audio read exactly once).
/// seek = one 128 KiB read near EOF — must touch a BOUNDED window, never the
/// whole file/index. Filled by the characterization run in Step 3; a change here
/// means real read-path work changed — update in the same PR.
fn goldens(fmt: Format) -> (u64, u64, u64, u64) {
    match fmt {
        Format::Mp3 => (33, 4_194_306, 1, 131_072),
        Format::Ogg => (225, 4_222_042, 10, 262_272),
        Format::OggVorbis => (4_535, 4_842_682, 144, 216_335),
        Format::Flac | Format::M4aMoovFirst | Format::M4aMoovLast | Format::Wav => {
            (33, 4_194_304, 1, 131_072)
        }
    }
}

const SEEK_OFF: u64 = 3_500_000;

#[test]
fn read_preads_and_seek_match_goldens() {
    let _g = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for &fmt in ALL_FORMATS {
        let (exp_seq_preads, exp_seq_bytes, exp_seek_preads, exp_seek_bytes) = goldens(fmt);

        let (fs, inode, _dir) = mount_one(fmt, AUDIO_BYTES_USIZE);
        metrics::reset();
        read_whole(&fs, inode);
        let seq = metrics::snapshot();
        assert_eq!(
            seq.preads,
            exp_seq_preads,
            "{}: sequential preads",
            format_token(fmt)
        );
        assert_eq!(
            seq.pread_bytes,
            exp_seq_bytes,
            "{}: sequential pread_bytes",
            format_token(fmt)
        );
        assert!(
            seq.pread_bytes < AUDIO_BYTES_USIZE as u64 * 2,
            "{}: sequential read {} bytes — slurp?",
            format_token(fmt),
            seq.pread_bytes
        );

        let (fs2, inode2, _dir2) = mount_one(fmt, AUDIO_BYTES_USIZE);
        metrics::reset();
        let _ = fs2.read(inode2, None, SEEK_OFF, CHUNK).unwrap();
        let seek = metrics::snapshot();
        assert_eq!(
            seek.preads,
            exp_seek_preads,
            "{}: seek preads",
            format_token(fmt)
        );
        assert_eq!(
            seek.pread_bytes,
            exp_seek_bytes,
            "{}: seek pread_bytes",
            format_token(fmt)
        );
        assert!(
            seek.pread_bytes < AUDIO_BYTES_USIZE as u64 / 4,
            "{}: seek read {} bytes — not bounded",
            format_token(fmt),
            seek.pread_bytes
        );
    }
}

/// Ingest of files LARGER than the ~64 KiB bounded metadata window: the scanner
/// reads only a bounded prefix, never the whole file. A reintroduced slurp shows
/// up as `scan_bytes_read` jumping toward `tracks * 2 MiB`. Counts frozen below,
/// at the default `fingerprint` tier: per file, one 64 KiB prefix read plus the
/// fingerprint's three 8 KiB audio windows (#691) — four reads of 88 KiB, which
/// is still a bounded constant rather than a pass over the 2 MiB file.
#[test]
fn ingest_reads_bounded_prefix_not_whole_file() {
    let _g = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    const TRACKS: usize = 3;
    const BYTES_PER_TRACK: usize = 2 * 1024 * 1024; // > 64 KiB scan window
    // 3 × (64 KiB prefix + 3 × 8 KiB audio sample)
    let (exp_opens, exp_preads, exp_bytes): (u64, u64, u64) = (3, 12, 270_336);

    let base = tempfile::tempdir().unwrap();
    let params = CorpusParams {
        albums: 1,
        tracks_per_album: TRACKS,
        bytes_per_track: BYTES_PER_TRACK,
        art_bytes_per_track: 0,
        format_mix: vec![Format::Flac],
        seed: 42,
    };
    let target = prepare_format(&params, base.path(), Format::Flac);
    let db = musefs_db::Db::open_in_memory().unwrap();
    metrics::reset();
    scan_directory(&db, &target.corpus_dir).unwrap();
    let s = metrics::snapshot();

    assert_eq!(s.scan_opens, exp_opens, "scan_opens");
    assert_eq!(s.scan_preads, exp_preads, "scan_preads");
    assert_eq!(s.scan_bytes_read, exp_bytes, "scan_bytes_read");
    // Hard upper bound independent of the frozen number: a slurp reads the whole
    // 2 MiB/track (6 MiB total); the bounded prefix is 64 KiB/track (192 KiB). Sit
    // the bound between them so any drift toward a slurp trips even if the golden
    // is updated.
    assert!(
        s.scan_bytes_read < (TRACKS as u64) * BYTES_PER_TRACK as u64 * 3 / 4,
        "scan read {} bytes — looks like a whole-file slurp",
        s.scan_bytes_read,
    );
}

/// A revalidate probes no file more than twice: once to see whether it is the song of its
/// track, which is only asked of some, and once for the update (#890).
#[test]
fn a_revalidate_opens_a_file_twice_at_most() {
    let _guard = METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Six songs of a size of their own, and three that are there twice.
    for song in 0..6u8 {
        let audio = vec![song; 10_000 + 100 * usize::from(song)];
        common::write_flac(&root.join(format!("{song}.flac")), &["TITLE=T"], &audio);
    }
    for song in 0..3u8 {
        let copy = root.join(format!("copy {song}.flac"));
        std::fs::copy(root.join(format!("{song}.flac")), copy).unwrap();
    }
    let db = musefs_db::Db::open_in_memory().unwrap();
    scan_directory(&db, root).unwrap();
    let opens = || {
        metrics::reset();
        let stats = musefs_core::revalidate(&db, root).unwrap();
        (
            (stats.updated, stats.failed),
            metrics::snapshot().scan_opens,
        )
    };
    assert_eq!(opens(), ((0, 0), 0), "nothing has changed");

    // As if on another drive: the same files, with other inodes and times.
    let files: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let aside = root.join("aside");
    for file in &files {
        std::fs::copy(file, &aside).unwrap();
        std::fs::rename(&aside, file).unwrap();
    }
    assert_eq!(
        opens(),
        ((9, 0), 9 + 6),
        "those that are there twice, twice"
    );
    assert_eq!(opens(), ((0, 0), 0));

    // A file that is refused is not opened for an update.
    std::fs::copy(root.join("5.flac"), root.join("4.flac")).unwrap();
    assert_eq!(opens(), ((0, 1), 1));
}
