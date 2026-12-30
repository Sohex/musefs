use super::*;
use musefs_format::{EmbeddedPicture, PictureType};
use std::io::Write;

// --- ScanOptions defaults (WINDOW L16, BATCH_BYTES L12) ---

// kills the WINDOW `<<`→`>>` and BATCH_BYTES initializer mutants: the
// right-hand sides are decimal literals, so a mutated const/Default
// initializer cannot flow to both sides of the assertion.
#[test]
fn scan_options_defaults() {
    let d = ScanOptions::default();
    assert_eq!(d.jobs, 0, "jobs default = use available parallelism");
    assert_eq!(d.window, 65_536, "window default = 64 KiB");
    assert_eq!(d.batch_bytes, 67_108_864, "batch_bytes default = 64 MiB");
}

// --- read_tail_128() (lines 170-178) ---

fn write_temp(name: &str, bytes: &[u8]) -> (tempfile::TempDir, std::fs::File) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::File::create(&path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
    let file = std::fs::File::open(&path).unwrap();
    (dir, file)
}

// kills scan L171 `<`→`<=` (128-byte file must be Some)
// kills scan L172 Ok(None) constant, L178 Ok(Some) value
// kills scan L176 `file_len - 128`→`/` (offset 0 vs 1 shifts the bytes)
// kills scan L175 buf init [0;128]/[1;128] constants (exact bytes asserted)
/// Each widening takes what the probe asked for, but never less than twice
/// what it already had, and never more than the ceiling. The doubling is what
/// keeps a file whose metadata spans many blocks from walking toward the
/// ceiling one exact block at a time.
#[test]
fn widening_asks_for_at_least_double_and_stops_at_the_ceiling() {
    const CAP: u64 = 1 << 20;
    assert_eq!(
        widened(100, 110, CAP),
        200,
        "a small ask still doubles the window"
    );
    assert_eq!(
        widened(100, 5000, CAP),
        5000,
        "a large ask is met in one step"
    );
    assert_eq!(
        widened(CAP / 2 + 1, CAP / 2 + 2, CAP),
        CAP,
        "doubling is capped"
    );
    assert_eq!(widened(100, CAP * 4, CAP), CAP, "so is the ask");
}

#[test]
fn read_tail_128_exact_128_bytes() {
    // Distinct, position-sensitive pattern: byte[i] = i (0..=127).
    let pattern: Vec<u8> = (0u8..128).collect();
    let (_dir, file) = write_temp("tail128.bin", &pattern);

    let tail = read_tail_128(&file, 128).unwrap();
    let expected: [u8; 128] = pattern.clone().try_into().unwrap();
    // Exact equality kills:
    //  - Ok(None) (would be None, not Some)
    //  - [0;128]/[1;128] buf-init constants (would mismatch the pattern)
    //  - `<`→`<=` (128<=128 true → returns None for a 128-byte file)
    //  - `-`→`/` (offset 128/128==1 reads bytes[1..], shifting the pattern)
    assert_eq!(tail, Some(expected));
}

// kills scan L171 `<`→`<=` boundary the other way (127 bytes → None)
/// The end of a FLAC is read for an ID3v1 trailer only where `TAG` says there may be
/// one, and then with as much in front of it as is searched for a frame.
#[test]
fn read_flac_tail_takes_the_last_frame_with_a_trailer() {
    use std::os::unix::fs::FileExt;
    let read = |len: u64, magic: &[u8]| {
        let file = tempfile::tempfile().unwrap();
        file.set_len(len).unwrap();
        file.write_all_at(magic, len - 128).unwrap();
        read_flac_tail(&file, len)
            .unwrap()
            .map(|tail| tail.len() as u64)
    };
    let most = flac::FRAME_SEARCH_LEN + 128;
    assert_eq!(read(3 << 20, b"TAG"), Some(most));
    assert_eq!(read(most - 1, b"TAG"), Some(most - 1));
    assert_eq!(read(3 << 20, b"TAX"), None);
}

#[test]
fn read_tail_128_short_file_is_none() {
    let (_dir, file) = write_temp("tail127.bin", &[0xABu8; 127]);
    assert_eq!(read_tail_128(&file, 127).unwrap(), None);
}

// --- read_mp3_tail() (#768) ---

fn syncsafe(n: u64) -> [u8; 4] {
    let n = u32::try_from(n).unwrap();
    [
        ((n >> 21) & 0x7F) as u8,
        ((n >> 14) & 0x7F) as u8,
        ((n >> 7) & 0x7F) as u8,
        (n & 0x7F) as u8,
    ]
}

/// An appended ID3v2.4 tag's 10-byte header and matching `3DI` footer, for a
/// tag `tag_len` bytes long in all.
fn header_and_footer(tag_len: u64) -> (Vec<u8>, Vec<u8>) {
    let mut header = vec![b'I', b'D', b'3', 4, 0, 0x10];
    header.extend_from_slice(&syncsafe(tag_len - 20));
    let mut footer = b"3DI".to_vec();
    footer.extend_from_slice(&header[3..]);
    (header, footer)
}

#[test]
fn read_mp3_tail_reads_one_window_when_no_footer_asks_for_more() {
    let mut bytes = vec![0xFF, 0xFB];
    bytes.resize(4096, 0);
    let (_dir, file) = write_temp("plain.mp3", &bytes);
    let tail = read_mp3_tail(&file, 4096).unwrap().expect("a tail");
    assert_eq!(
        tail.bytes,
        bytes[4096 - 138..],
        "an ID3v1 trailer and a footer"
    );

    let (_dir, file) = write_temp("tiny.mp3", &bytes[..50]);
    let tail = read_mp3_tail(&file, 50).unwrap().expect("a tail");
    assert_eq!(
        tail.bytes,
        bytes[..50],
        "a file shorter than one window, whole"
    );
}

#[test]
fn read_mp3_tail_widens_to_the_declared_tag_and_one_window_more() {
    let (header, footer) = header_and_footer(20_020);
    let mut bytes = vec![0xFF, 0xFB];
    bytes.resize(8192, 0);
    bytes.extend_from_slice(&header);
    bytes.resize(bytes.len() + 20_000, 0);
    bytes.extend_from_slice(&footer);
    let len = bytes.len() as u64;
    let (_dir, file) = write_temp("appended.mp3", &bytes);

    let tail = read_mp3_tail(&file, len).unwrap().expect("a tail");
    assert_eq!(
        tail.bytes,
        bytes[bytes.len() - 20_020 - 138..],
        "the tag, and room for a footer or an ID3v1 trailer in front of it"
    );
    let bounds = match mp3::locate_audio_bounded(&bytes, len, &tail.trailer).unwrap() {
        Extent::Complete(b) => b,
        Extent::NeedMore { up_to } => panic!("a whole prefix asked for {up_to}"),
    };
    assert_eq!((bounds.audio_offset, bounds.audio_length), (0, 8192));
}

/// The tail read is held to the probe ceiling: a tag reaching exactly
/// `MAX_PROBE_BYTES` back from the end is read whole, one byte further is not
/// read at all. Sparse files, so neither costs the disk its size.
#[test]
fn read_mp3_tail_stops_at_the_probe_ceiling() {
    use std::os::unix::fs::FileExt;
    for (tag_len, fits) in [(MAX_PROBE_BYTES, true), (MAX_PROBE_BYTES + 1, false)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.mp3");
        // Four bytes of audio, so no footer or ID3v1 trailer can sit in front.
        let len = 4 + tag_len;
        let (header, footer) = header_and_footer(tag_len);
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(len).unwrap();
        f.write_all_at(&[0xFF, 0xFB], 0).unwrap();
        f.write_all_at(&header, 4).unwrap();
        f.write_all_at(&footer, len - 10).unwrap();
        let file = std::fs::File::open(&path).unwrap();

        let tail = read_mp3_tail(&file, len).unwrap();
        assert_eq!(tail.is_some(), fits, "a {tag_len}-byte appended tag");
        if let Some(tail) = tail {
            assert_eq!(tail.bytes.len() as u64, MAX_PROBE_BYTES);
        }
    }
}

// --- effective_jobs() (lines 313-318) ---

// kills scan L314 effective_jobs body→1 (assuming parallelism > 1)
#[test]
fn effective_jobs_zero_uses_parallelism_and_nonzero_passes_through() {
    let par = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    assert_eq!(effective_jobs(0), par);
    assert_eq!(effective_jobs(4), 4);
    assert_eq!(effective_jobs(1), 1);
}

// --- payload_weight() ---

// Sums picture + binary-tag + structural-block byte lengths (batch backpressure).
#[test]
fn payload_weight_sums_all_buffered_payloads() {
    let pic = |n: usize| EmbeddedPicture {
        mime: "image/png".to_string(),
        picture_type: PictureType::new(3).unwrap(),
        description: String::new(),
        width: 0,
        height: 0,
        depth: 0,
        colors: 0,
        data: vec![0u8; n],
    };
    let probed = Probed {
        skipped: Skipped::default(),
        outside_audio: [0; 32],
        format: Format::Flac,
        audio_offset: 0,
        audio_length: 0,
        tags: Vec::new(),
        pictures: vec![pic(3), pic(5)],
        binary_tags: vec![EmbeddedBinaryTag {
            key: "APPLICATION".into(),
            payload: vec![0u8; 4],
        }],
        structural_blocks: vec![("SEEKTABLE".into(), vec![0u8; 2])],
    };
    // 3 + 5 (pictures) + 4 (binary) + 2 (structural) = 14.
    assert_eq!(payload_weight(&probed), 14);

    // Empty → 0, distinguishes the →1 constant (which ignores the input).
    let empty = Probed {
        skipped: Skipped::default(),
        outside_audio: [0; 32],
        format: Format::Flac,
        audio_offset: 0,
        audio_length: 0,
        tags: Vec::new(),
        pictures: Vec::new(),
        binary_tags: Vec::new(),
        structural_blocks: Vec::new(),
    };
    assert_eq!(payload_weight(&empty), 0);
}

/// Minimal-but-valid m4a that `mp4::locate_audio` accepts (one `soun` trak),
/// with a `udta/meta/ilst` carrying one binary `----` atom. `value` is the raw
/// binary `data` payload (type code 0). Not synthesis-grade (no stco), but
/// `probe_full` only locates audio + reads tags, never synthesizes.
pub(super) fn mp4_with_binary_freeform(mean: &str, name: &str, value: &[u8]) -> Vec<u8> {
    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = u32::try_from(8 + body.len())
            .unwrap()
            .to_be_bytes()
            .to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }
    // mdia/hdlr with handler type `soun` at payload offset 8..12 (FullBox
    // version/flags [0..4], pre_defined [4..8], handler_type [8..12]).
    let mut hdlr_body = vec![0u8; 8];
    hdlr_body.extend_from_slice(b"soun");
    hdlr_body.extend_from_slice(&[0u8; 12]); // reserved(12) + empty name
    let trak = bx(
        b"trak",
        &bx(
            b"mdia",
            &[
                bx(b"hdlr", &hdlr_body),
                // No chunks, but a track must have the table.
                bx(b"minf", &bx(b"stbl", &bx(b"stco", &[0; 8]))),
            ]
            .concat(),
        ),
    );

    // udta/meta/ilst with one binary `----` atom.
    let mut mean_body = 0u32.to_be_bytes().to_vec();
    mean_body.extend_from_slice(mean.as_bytes());
    let mut name_body = 0u32.to_be_bytes().to_vec();
    name_body.extend_from_slice(name.as_bytes());
    let mut data_body = 0u32.to_be_bytes().to_vec(); // type 0 = binary
    data_body.extend_from_slice(&0u32.to_be_bytes()); // locale
    data_body.extend_from_slice(value);
    let mut free = bx(b"mean", &mean_body);
    free.extend(bx(b"name", &name_body));
    free.extend(bx(b"data", &data_body));
    let ilst = bx(b"ilst", &bx(b"----", &free));
    let mut meta = 0u32.to_be_bytes().to_vec();
    meta.extend(bx(b"hdlr", &[0u8; 25]));
    meta.extend(ilst);
    let udta = bx(b"udta", &bx(b"meta", &meta));

    let moov = bx(b"moov", &[trak, udta].concat());
    [bx(b"ftyp", b"M4A "), moov, bx(b"mdat", b"AUDIODATA")].concat()
}

#[test]
fn probe_full_surfaces_mp4_binary_freeform() {
    use musefs_format::mp4;
    let bytes = mp4_with_binary_freeform("com.serato.dj", "analysis", &[0x00, 0xAB, 0xCD]);
    let probed = probe_full(std::path::Path::new("/x.m4a"), &bytes).expect("probed");
    assert_eq!(probed.format, Format::M4a);
    let keys: Vec<&str> = probed.binary_tags.iter().map(|b| b.key.as_str()).collect();
    assert!(
        keys.contains(&"----:com.serato.dj:analysis"),
        "binary freeform not surfaced: {keys:?}"
    );
    let bt = probed
        .binary_tags
        .iter()
        .find(|b| b.key == "----:com.serato.dj:analysis")
        .unwrap();
    assert_eq!(bt.payload, vec![0x00, 0xAB, 0xCD]);
    let scan = mp4::read_structure(&bytes).unwrap();
    assert_eq!(probed.audio_offset, scan.mdat_payload_offset);
}

fn mp4_with_covr(type_code: u32, value: &[u8]) -> Vec<u8> {
    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = u32::try_from(8 + body.len())
            .unwrap()
            .to_be_bytes()
            .to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }
    let mut hdlr_body = vec![0u8; 8];
    hdlr_body.extend_from_slice(b"soun");
    hdlr_body.extend_from_slice(&[0u8; 12]);
    let trak = bx(
        b"trak",
        &bx(
            b"mdia",
            &[
                bx(b"hdlr", &hdlr_body),
                // No chunks, but a track must have the table.
                bx(b"minf", &bx(b"stbl", &bx(b"stco", &[0; 8]))),
            ]
            .concat(),
        ),
    );

    let mut data_body = type_code.to_be_bytes().to_vec();
    data_body.extend_from_slice(&0u32.to_be_bytes());
    data_body.extend_from_slice(value);
    let ilst = bx(b"ilst", &bx(b"covr", &bx(b"data", &data_body)));
    let mut meta = 0u32.to_be_bytes().to_vec();
    meta.extend(bx(b"hdlr", &[0u8; 25]));
    meta.extend(ilst);
    let udta = bx(b"udta", &bx(b"meta", &meta));

    let moov = bx(b"moov", &[trak, udta].concat());
    [bx(b"ftyp", b"M4A "), moov, bx(b"mdat", b"AUDIODATA")].concat()
}

/// #644: an oversize `covr` fails the whole file rather than being dropped from
/// an otherwise-stored track. The size check still happens before any copy, so
/// the image is described and refused, never materialized — that property is
/// what forces the verdict here at the probe rather than in `check_storable`.
#[test]
fn probe_file_fails_file_with_oversized_mp4_covr() {
    let oversized = vec![0xFFu8; MAX_ART_BYTES + 1];
    let bytes = mp4_with_covr(13, &oversized);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oversized_art.m4a");
    std::fs::write(&path, &bytes).unwrap();
    assert!(
        matches!(
            probe_file(
                &path,
                0,
                ChecksumTier::Fingerprint,
                &InodeKeeping::default()
            )
            .unwrap(),
            ProbeOutcome::Failed(_)
        ),
        "an oversized covr must fail the file, not yield a track without its art"
    );
}

#[test]
fn probe_file_fails_file_with_oversized_mp4_binary_freeform() {
    let oversized = vec![0xABu8; MAX_BINARY_TAG_BYTES + 1];
    let bytes = mp4_with_binary_freeform("com.serato.dj", "analysis", &oversized);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oversized_bin.m4a");
    std::fs::write(&path, &bytes).unwrap();
    assert!(
        matches!(
            probe_file(
                &path,
                0,
                ChecksumTier::Fingerprint,
                &InodeKeeping::default()
            )
            .unwrap(),
            ProbeOutcome::Failed(_)
        ),
        "an oversized `----` value must fail the file"
    );
}

/// An at-cap `covr` is still stored: the boundary is inclusive, and a drop here
/// would be exactly the silent art loss #644 set out to remove.
#[test]
fn probe_file_keeps_mp4_covr_at_cap() {
    let at_cap = vec![0xFFu8; MAX_ART_BYTES];
    let bytes = mp4_with_covr(13, &at_cap);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("at_cap_art.m4a");
    std::fs::write(&path, &bytes).unwrap();
    let probed = match probe_file(
        &path,
        0,
        ChecksumTier::Fingerprint,
        &InodeKeeping::default(),
    )
    .unwrap()
    {
        ProbeOutcome::Probed(p, _, _) => p,
        other => panic!("expected Probed, got {other:?}"),
    };
    assert_eq!(probed.format, Format::M4a);
    assert_eq!(probed.pictures.len(), 1);
    assert_eq!(probed.pictures[0].data.len(), MAX_ART_BYTES);
}

#[test]
fn scan_options_debug_includes_progress_sink() {
    let opts = ScanOptions {
        progress: Some(ProgressSink::new(|_| {})),
        ..Default::default()
    };
    assert!(format!("{opts:?}").contains("ProgressSink"));
}

#[test]
fn scan_emits_discovered_walked_ingested_events() {
    use std::sync::Mutex;
    let dir = tempfile::tempdir().unwrap();
    for i in 0..5 {
        let mut bytes = b"fLaC".to_vec();
        bytes.push(0x80);
        bytes.extend_from_slice(&[0, 0, 34]);
        bytes.extend(std::iter::repeat_n(0u8, 34));
        bytes.extend_from_slice(format!("AUDIO-{i}").as_bytes());
        std::fs::write(dir.path().join(format!("t{i}.flac")), &bytes).unwrap();
    }

    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorder = Arc::clone(&events);
    let sink = ProgressSink::new(move |ev| {
        let line = match ev {
            ScanProgress::Looked => "looked".to_owned(),
            ScanProgress::Discovered { found } => format!("disc:{found}"),
            ScanProgress::Walked { total } => format!("walk:{total}"),
            ScanProgress::Ingested { done, total, .. } => format!("ing:{done}/{total}"),
            ScanProgress::Failed { done, total } => format!("fail:{done}/{total}"),
            ScanProgress::Left { done, total } => format!("left:{done}/{total}"),
        };
        recorder.lock().unwrap().push(line);
    });

    let db = Db::open_in_memory().unwrap();
    let opts = ScanOptions {
        jobs: 1,
        progress: Some(sink),
        ..Default::default()
    };
    let stats = scan_directory_with(&db, dir.path(), &opts).unwrap();
    assert_eq!(stats.scanned, 5);

    let ev = events.lock().unwrap();
    assert_eq!(ev[0], "looked", "before the first folder is listed");
    // Discovery climbs to the full count.
    assert!(ev.iter().any(|e| e == "disc:5"), "events: {ev:?}");
    // Walk reports the total to ingest.
    assert!(ev.contains(&"walk:5".to_string()), "events: {ev:?}");
    // Ingest reports each committed file, done strictly 1..=total.
    let ing: Vec<&String> = ev.iter().filter(|e| e.starts_with("ing:")).collect();
    assert_eq!(
        ing,
        vec!["ing:1/5", "ing:2/5", "ing:3/5", "ing:4/5", "ing:5/5"],
    );
}

/// A revalidate can go through a whole library and find nothing to do. It shows that it is
/// alive for every track it looks at, and a prune for each again.
#[test]
fn a_revalidate_that_changes_nothing_still_reports() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    for name in ["a", "b", "c"] {
        let mut bytes = b"fLaC\x80\0\0\x22".to_vec();
        bytes.extend_from_slice(&[0; 34]);
        bytes.extend_from_slice(format!("AUDIO-{name}").as_bytes());
        std::fs::write(dir.path().join(format!("{name}.flac")), &bytes).unwrap();
    }
    let db = Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let looked = |prune| {
        let count = Arc::new(AtomicUsize::new(0));
        let sink = {
            let count = Arc::clone(&count);
            ProgressSink::new(move |ev| {
                if matches!(ev, ScanProgress::Looked) {
                    count.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        let opts = ScanOptions {
            prune,
            progress: Some(sink),
            ..Default::default()
        };
        assert_eq!(
            revalidate_with(&db, dir.path(), &opts).unwrap().unchanged,
            3
        );
        count.load(Ordering::Relaxed)
    };
    // The folder and the three files, and the three tracks.
    assert_eq!((looked(false), looked(true)), (6, 9));
    std::fs::remove_file(dir.path().join("a.flac")).unwrap();
    std::fs::remove_file(dir.path().join("b.flac")).unwrap();
    let opts = ScanOptions::default();
    assert_eq!(
        revalidate_with(&db, dir.path(), &opts).unwrap().unchanged,
        1
    );
}

/// #655: a file that fails to probe still has to advance the progress sequence,
/// or the bar stalls short of its length and a completed scan reads as aborted.
/// Three good files and two unparseable ones must produce a 1..=5 run of events
/// ending at 5/5, whatever order the two kinds interleave in.
#[test]
fn progress_reaches_the_total_when_files_fail() {
    use std::sync::Arc;
    use std::sync::Mutex;
    let dir = tempfile::tempdir().unwrap();
    for i in 0..3 {
        let mut bytes = b"fLaC".to_vec();
        bytes.push(0x80);
        bytes.extend_from_slice(&[0, 0, 34]);
        bytes.extend(std::iter::repeat_n(0u8, 34));
        bytes.extend_from_slice(format!("AUDIO-{i}").as_bytes());
        std::fs::write(dir.path().join(format!("good{i}.flac")), &bytes).unwrap();
    }
    // Supported extension, unparseable content: the walk queues these, and the
    // probe worker fails them — the case that used to leave the bar short.
    for i in 0..2 {
        std::fs::write(dir.path().join(format!("bad{i}.flac")), b"not a flac").unwrap();
    }

    let events = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let recorder = Arc::clone(&events);
    let sink = ProgressSink::new(move |ev| match ev {
        ScanProgress::Ingested { done, total, .. } | ScanProgress::Failed { done, total } => {
            recorder.lock().unwrap().push((done, total));
        }
        _ => {}
    });

    let db = Db::open_in_memory().unwrap();
    let opts = ScanOptions {
        jobs: 1,
        progress: Some(sink),
        ..Default::default()
    };
    let stats = scan_directory_with(&db, dir.path(), &opts).unwrap();
    assert_eq!(stats.scanned, 3, "the three parseable files ingest");
    assert_eq!(
        stats.failed, 2,
        "the two unparseable files are counted failed"
    );

    let ev = events.lock().unwrap();
    // Every dispatched file reports exactly once, and `done` is a dense 1..=5
    // sequence — so the bar lands on its length rather than stopping at 3/5.
    assert_eq!(
        ev.iter().map(|(d, _)| *d).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5],
        "events: {ev:?}"
    );
    assert!(ev.iter().all(|(_, t)| *t == 5), "events: {ev:?}");
}

// --- fingerprint_of() / full_file_hash() / ChecksumTier / MatchStrictness ---

fn clone_probed(p: &Probed) -> Probed {
    Probed {
        skipped: p.skipped.clone(),
        outside_audio: p.outside_audio,
        format: p.format,
        audio_offset: p.audio_offset,
        audio_length: p.audio_length,
        tags: p.tags.clone(),
        pictures: Vec::new(),
        binary_tags: Vec::new(),
        structural_blocks: p.structural_blocks.clone(),
    }
}

/// One input at a time, with all the others the same.
#[test]
fn fingerprint_is_deterministic_and_sensitive_to_content() {
    let audio = b"AUDIO".as_slice();
    let of = |audio_length, parts: &[&[u8]], sample| {
        let file = Identity {
            format: Format::Flac,
            audio_offset: 8,
            audio_length,
            outside_audio: digest_of_parts(parts.iter().copied()),
        };
        fingerprint_of(file, sample)
    };
    let base = of(100, &[b"title=A"], audio);
    assert_eq!(
        base,
        of(100, &[b"title=A"], audio),
        "same content => same fp"
    );
    assert_ne!(
        base,
        of(101, &[b"title=A"], audio),
        "length change => fp change"
    );
    assert_ne!(
        base,
        of(100, &[b"title=B"], audio),
        "tag change => fp change"
    );

    // What a served header copies from the file's own (#837).
    let (none, fmt, fact) = (
        of(100, &[], audio),
        of(100, &[b"fmt "], audio),
        of(100, &[b"fact"], audio),
    );
    assert_ne!(none, fmt);
    assert_ne!(fmt, fact);
    assert_ne!(
        of(100, &[b"fm", b"t "], audio),
        fmt,
        "the same bytes in other parts => fp change"
    );

    // The #691 half: two files with all else the same still differ if
    // their sampled audio differs.
    assert_ne!(
        base,
        of(100, &[b"title=A"], b"OTHER"),
        "sampled audio change => fp change"
    );
}

/// A file of each format with a title, and a picture with a description where the format
/// has those. The same lengths of both make files of one length.
fn tagged_files(title: &str, description: &str) -> Vec<(&'static str, Vec<u8>)> {
    use base64::Engine as _;
    use credits_tests::{mp3_with, wav_with};
    use musefs_format::fuzz_check::fixtures;
    use musefs_format::ogg::page_test_support::{build_header_pub, lace_packet_pub};

    let be = |n: usize| u32::try_from(n).unwrap().to_be_bytes();
    let block = [
        &be(3)[..],
        &be(9),
        b"image/png",
        &be(description.len()),
        description.as_bytes(),
        &[0; 16],
        &be(4),
        b"\x89PNG",
    ]
    .concat();
    let title_comment = format!("TITLE={title}");
    let comments = fixtures::vorbis_comment_body("v", &[&title_comment]);
    let in_base64 = base64::engine::general_purpose::STANDARD.encode(&block);
    let picture_comment = format!("METADATA_BLOCK_PICTURE={in_base64}");
    let with_picture = fixtures::vorbis_comment_body("v", &[&title_comment, &picture_comment]);

    let ogg = |headers: &[&[u8]]| {
        let (mut file, pages) = build_header_pub(7, headers);
        file.extend(lace_packet_pub(7, pages, false, 960, &[5; 300]).0);
        file
    };
    let mut vorbis_id = b"\x01vorbis\0\0\0\0\x02\x44\xac\0\0".to_vec();
    vorbis_id.extend([0; 12]);
    vorbis_id.extend([0xb8, 1]);
    let flac_id = [
        &b"\x7fFLAC\x01\0\0\x02fLaC"[..],
        &fixtures::flac_block(0, &fixtures::streaminfo_body(), false),
    ]
    .concat();

    let text = [b"\x03", title.as_bytes()].concat();
    let apic = [b"\0image/png\0\x03", description.as_bytes(), b"\0\x89PNG"].concat();
    let frames: [(&str, &[u8]); 2] = [("TIT2", &text), ("APIC", &apic)];

    let mut m4a = fixtures::m4a(&[5; 300]);
    let at = m4a.windows(8).position(|w| w == b"Orig M4A").unwrap();
    m4a[at..at + title.len()].copy_from_slice(title.as_bytes());

    vec![
        (
            "a.flac",
            fixtures::make_flac(
                &[
                    (0, fixtures::streaminfo_body()),
                    (4, comments.clone()),
                    (6, block.clone()),
                ],
                &[5; 300],
            ),
        ),
        ("a.mp3", mp3_with(&frames)),
        ("a.wav", wav_with(&[], &frames)),
        (
            "a.opus",
            ogg(&[
                b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0",
                &[b"OpusTags", &with_picture[..]].concat(),
            ]),
        ),
        (
            "a.ogg",
            ogg(&[
                &vorbis_id,
                &[b"\x03vorbis", &with_picture[..], b"\x01"].concat(),
                b"\x05vorbis",
            ]),
        ),
        (
            "a.oga",
            ogg(&[
                &flac_id,
                &fixtures::flac_block(4, &comments, false),
                &fixtures::flac_block(6, &block, true),
            ]),
        ),
        ("a.m4a", m4a),
    ]
}

/// The one track that a scan makes of `bytes`, its title and descriptions, and its audio.
fn scan_one(name: &str, bytes: &[u8]) -> (musefs_db::Track, String, Vec<String>, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(name), bytes).unwrap();
    let db = Db::open_in_memory().unwrap();
    let stats = crate::scan_directory(&db, dir.path()).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0), "{name}");
    let track = db.list_tracks().unwrap().remove(0);
    let mut tags = db.get_tags(track.id).unwrap();
    tags.retain(|tag| tag.key == "title");
    let art = db.get_track_art(track.id).unwrap();
    let start = usize_from(track.bounds.audio_offset());
    let audio = bytes[start..start + usize_from(track.bounds.audio_length())].to_vec();
    let descriptions = art.into_iter().map(|a| a.description).collect();
    (track, tags.remove(0).value, descriptions, audio)
}

/// Scans `one` and `other`, of which only a tag may differ, and wants two fingerprints.
fn assert_the_tag_is_in_the_fingerprint(name: &str, one: &[u8], other: &[u8]) {
    let (one, .., one_audio) = scan_one(name, one);
    let (other, .., other_audio) = scan_one(name, other);
    assert_eq!(
        one.bounds, other.bounds,
        "{name}: the audio is in its place"
    );
    assert_eq!(one_audio, other_audio, "{name}: and is the same");
    assert!(one.fingerprint.is_some());
    assert_ne!(one.fingerprint, other.fingerprint, "{name}");
}

#[test]
fn fingerprint_changes_with_the_title() {
    let (one, other) = (tagged_files("Aaaa", "front"), tagged_files("Bbbb", "front"));
    for ((name, one), (_, other)) in one.iter().zip(&other) {
        assert!(scan_one(name, one).1.starts_with("Aaaa"), "{name}");
        assert_the_tag_is_in_the_fingerprint(name, one, other);
    }
}

#[test]
fn full_file_hash_matches_known_sha256() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.bin");
    std::fs::write(&path, b"abc").unwrap();
    // sha256("abc")
    assert_eq!(
        full_file_hash(&std::fs::File::open(&path).unwrap()).unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

/// The fingerprint's audio sampling: three bounded windows over the audio
/// region, and the whole region when it is shorter than three windows.
#[test]
fn audio_sample_reads_three_bounded_windows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.bin");
    let span = usize_from(AUDIO_SAMPLE_BYTES);
    // Region long enough for three disjoint windows, with a distinct byte in
    // each so a dropped or mispositioned window is visible.
    let len = 10 * span;
    let mut bytes = vec![0u8; 16 + len];
    bytes[16] = 1; // first window
    bytes[16 + (len - span) / 2] = 2; // middle window
    bytes[16 + len - span] = 3; // last window
    std::fs::write(&path, &bytes).unwrap();
    let p = Probed {
        skipped: Skipped::default(),
        outside_audio: [0; 32],
        format: Format::Flac,
        audio_offset: 16,
        audio_length: len as u64,
        tags: Vec::new(),
        pictures: Vec::new(),
        binary_tags: Vec::new(),
        structural_blocks: Vec::new(),
    };
    let f = std::fs::File::open(&path).unwrap();
    let sample = audio_sample(&f, &p).unwrap();
    assert_eq!(sample.len(), 3 * span, "three windows, nothing more");
    assert_eq!(sample[0], 1);
    assert_eq!(sample[span], 2);
    assert_eq!(sample[2 * span], 3);

    // A region shorter than three windows is read whole, once.
    let short = Probed {
        audio_offset: 16,
        audio_length: 32,
        ..clone_probed(&p)
    };
    assert_eq!(audio_sample(&f, &short).unwrap(), bytes[16..48]);

    // The branch boundary sits at three windows, not one: a region of two
    // windows is still read whole (2 × span contiguous), not sampled as three
    // overlapping ones (3 × span).
    let two = Probed {
        audio_offset: 16,
        audio_length: 2 * AUDIO_SAMPLE_BYTES,
        ..clone_probed(&p)
    };
    assert_eq!(audio_sample(&f, &two).unwrap(), bytes[16..16 + 2 * span]);

    // A zero-length audio region reads nothing at all.
    let empty = Probed {
        audio_offset: 16,
        audio_length: 0,
        ..clone_probed(&p)
    };
    assert!(audio_sample(&f, &empty).unwrap().is_empty());

    // Nor does a malformed region running past u64: the sampler declines it
    // rather than overflowing its window arithmetic on untrusted geometry.
    let overflowing = Probed {
        audio_offset: u64::MAX - 4,
        audio_length: 8,
        ..clone_probed(&p)
    };
    assert!(audio_sample(&f, &overflowing).unwrap().is_empty());
}

/// `records_same_bytes` is the whole Keep-vs-Clear decision (#689), so each of
/// the four facts it compares has to be able to say "not the same content" on
/// its own — an `||` slipped between them would let three agreeing fields vouch
/// for a fourth that does not.
#[test]
fn records_same_bytes_needs_every_field_to_agree() {
    let mut unit = unit_with("/m/a.flac", Some("a".repeat(64)));
    unit.stamp.ino = Some(7);
    // A real row to vary: `Track` is `#[non_exhaustive]`, so outside musefs-db
    // one comes from the store rather than a literal.
    let db = Db::open_in_memory().unwrap();
    let id = db
        .upsert_track(&NewTrack {
            backing_path: unit.abs_path.clone(),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 0,
            backing_size: unit.stamp.size,
            backing_mtime_ns: unit.stamp.mtime_ns,
            backing_ctime_ns: unit.stamp.ctime_ns,
            backing_ino: unit.stamp.ino,
        })
        .unwrap();
    let stored = db.get_track(id).unwrap().expect("the row just written");
    let row = |stamp: BackingStamp, format, offset, length| {
        let mut track = stored.clone();
        track.format = format;
        track.bounds = musefs_db::TrackBounds::new(offset, length, stamp.size).unwrap();
        track.backing_size = stamp.size;
        track.backing_mtime_ns = stamp.mtime_ns;
        track.backing_ctime_ns = stamp.ctime_ns;
        track.backing_ino = stamp.ino;
        track
    };
    let same = row(unit.stamp, Format::Flac, 0, 0);
    assert!(
        records_same_bytes(&unit, Some(&same)),
        "a row agreeing on stamp, format and geometry is the same content"
    );
    assert!(
        !records_same_bytes(&unit, None),
        "no stored row means nothing is known to be unchanged"
    );

    // One disagreement at a time, the rest agreeing.
    let other_stamp = BackingStamp {
        ctime_ns: unit.stamp.ctime_ns + 1,
        ..unit.stamp
    };
    for (label, t) in [
        ("stamp", row(other_stamp, Format::Flac, 0, 0)),
        ("format", row(unit.stamp, Format::Mp3, 0, 0)),
        ("audio_offset", row(unit.stamp, Format::Flac, 4, 0)),
        ("audio_length", row(unit.stamp, Format::Flac, 0, 4)),
        // A stored row with no recorded inode, everything else agreeing: the
        // wildcard that serving allows cannot vouch for a checksum (#689).
        (
            "unrecorded inode",
            row(
                BackingStamp {
                    ino: None,
                    ..unit.stamp
                },
                Format::Flac,
                0,
                0,
            ),
        ),
    ] {
        assert!(
            !records_same_bytes(&unit, Some(&t)),
            "a differing {label} must not read as the same content"
        );
    }
}

/// #837: a checksum this pass computed outranks a stamp that agrees. A row whose
/// fingerprint it contradicts is of other bytes, and so is its full hash, which must
/// be cleared and not kept beside a fingerprint it does not belong to.
#[test]
fn records_same_bytes_believes_a_checksum_over_the_stamp() {
    let [a, b] = ["a", "b"].map(|c| Some(c.repeat(64)));
    let db = Db::open_in_memory().unwrap();
    let mut unit = unit_with("/m/c.flac", None);
    let id = db
        .upsert_track(&NewTrack {
            backing_path: unit.abs_path.clone(),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 0,
            backing_size: unit.stamp.size,
            backing_mtime_ns: unit.stamp.mtime_ns,
            backing_ctime_ns: unit.stamp.ctime_ns,
            backing_ino: unit.stamp.ino,
        })
        .unwrap();
    let mut row = db.get_track(id).unwrap().unwrap();
    for (what, stored, computed, same) in [
        ("equal", &a, &a, true),
        ("differing", &a, &b, false),
        ("not computed now", &a, &None, true),
        ("not computed before", &None, &a, true),
        ("never computed", &None, &None, true),
    ] {
        (row.fingerprint, row.content_hash) = (stored.clone(), None);
        (unit.fingerprint, unit.content_hash) = (computed.clone(), None);
        assert_eq!(
            records_same_bytes(&unit, Some(&row)),
            same,
            "fingerprint {what}"
        );

        (row.fingerprint, row.content_hash) = (a.clone(), stored.clone());
        (unit.fingerprint, unit.content_hash) = (a.clone(), computed.clone());
        assert_eq!(
            records_same_bytes(&unit, Some(&row)),
            same,
            "full hash {what}"
        );
    }
}

/// Where the filesystem keeps no inode numbers, the probe records none, so the
/// live stamp has no inode either — and then the other three fields plus the
/// geometry decide. A cheap pass over an unchanged file there must keep what
/// an expensive one computed ("a cheap pass never undoes an expensive one").
/// A stored row with no inode beside a live stamp that has one is still not
/// proof: that is the upgraded row the test above covers.
#[test]
fn records_same_bytes_needs_no_inode_where_neither_side_has_one() {
    let unit = unit_with("/m/b.flac", None);
    assert_eq!(unit.stamp.ino, None, "the probe recorded no inode");
    let db = Db::open_in_memory().unwrap();
    let id = db
        .upsert_track(&NewTrack {
            backing_path: unit.abs_path.clone(),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 0,
            backing_size: unit.stamp.size,
            backing_mtime_ns: unit.stamp.mtime_ns,
            backing_ctime_ns: unit.stamp.ctime_ns,
            backing_ino: None,
        })
        .unwrap();
    let stored = db.get_track(id).unwrap().expect("the row just written");
    assert!(
        records_same_bytes(&unit, Some(&stored)),
        "neither side records an inode, and everything else agrees"
    );

    let mut live_has_one = unit_with("/m/b.flac", None);
    live_has_one.stamp.ino = Some(7);
    assert!(
        !records_same_bytes(&live_has_one, Some(&stored)),
        "an unrecorded stored inode cannot vouch for a file whose filesystem keeps them"
    );

    let mut grown = unit_with("/m/b.flac", None);
    grown.stamp.size += 1;
    assert!(
        !records_same_bytes(&grown, Some(&stored)),
        "no inode on either side excuses nothing else"
    );
}

/// The revalidate re-probe for rows an earlier scan cut short, at each edge of
/// its criterion: the formats whose correct probe runs the audio to the file's
/// end, a file over the ceiling, and an audio end short by more than an ID3v1
/// trailer.
#[test]
fn a_row_cut_short_at_the_ceiling_is_recognised_and_a_correct_one_is_not() {
    let big = MAX_PROBE_BYTES + (1 << 20);
    for format in [Format::Flac, Format::Opus, Format::Vorbis, Format::OggFlac] {
        assert!(
            cut_short_at_the_ceiling(format, big, MAX_PROBE_BYTES),
            "{format:?} ending at the ceiling"
        );
        assert!(
            !cut_short_at_the_ceiling(format, big, big),
            "{format:?} ending at the end of the file"
        );
        assert!(
            !cut_short_at_the_ceiling(format, big, big - 128),
            "{format:?} short by exactly an ID3v1 trailer"
        );
        assert!(
            cut_short_at_the_ceiling(format, big, big - 129),
            "{format:?} short by more than a trailer"
        );
        assert!(
            !cut_short_at_the_ceiling(format, MAX_PROBE_BYTES, 0),
            "{format:?} not over the ceiling"
        );
        assert!(
            cut_short_at_the_ceiling(format, MAX_PROBE_BYTES + 1, 0),
            "{format:?} one byte over the ceiling"
        );
    }
    for format in [Format::Mp3, Format::M4a, Format::Wav] {
        assert!(
            !cut_short_at_the_ceiling(format, big, MAX_PROBE_BYTES),
            "{format:?} is not a format the ceiling cut short"
        );
    }
}

/// `(fingerprint, content_hash)` for the one track in `db`.
fn stored_checksums(db: &Db) -> (Option<String>, Option<String>) {
    let t = db.list_tracks().unwrap().remove(0);
    (t.fingerprint, t.content_hash)
}

/// A pass that answers `keeps` for the filesystem `path` is on, standing in for
/// one that keeps no inode numbers (or does) whatever the suite runs on. Unlike
/// `pretend_no_inodes`, the answer reaches the scan's probe workers.
fn pass_answering(path: &std::path::Path, keeps: bool) -> Arc<InodeKeeping> {
    use std::os::unix::fs::MetadataExt;
    let inodes = Arc::new(InodeKeeping::default());
    inodes.pretend(std::fs::metadata(path).unwrap().dev(), keeps);
    inodes
}

/// #689's rule, on a filesystem that keeps no inode numbers: a `scan --force`
/// below the full tier used to clear the `content_hash` a `--checksum full`
/// pass computed, and `--checksum none` the fingerprint too — disabling move
/// recovery — because keeping a checksum required a recorded inode that no
/// pass there can ever record.
#[test]
fn a_cheap_rescan_keeps_the_checksums_of_an_unchanged_file_where_no_inode_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unchanged-no-inode.m4a");
    std::fs::write(&path, mp4_with_covr(13, &[0xFF; 8])).unwrap();
    let db = Db::open_in_memory().unwrap();
    let pass = |checksum: ChecksumTier, force: bool| {
        let opts = ScanOptions {
            checksum,
            force,
            ..ScanOptions::default()
        };
        scan_directory_in(&db, dir.path(), &opts, &pass_answering(&path, false)).unwrap()
    };

    pass(ChecksumTier::Full, false);
    assert_eq!(db.list_tracks().unwrap()[0].backing_ino, None);
    let full = stored_checksums(&db);
    assert!(full.0.is_some() && full.1.is_some(), "{full:?}");

    assert_eq!(pass(ChecksumTier::Fingerprint, true).scanned, 1);
    assert_eq!(
        stored_checksums(&db),
        full,
        "a fingerprint-tier rescan of an unchanged file keeps its full hash"
    );
    assert_eq!(pass(ChecksumTier::None, true).scanned, 1);
    assert_eq!(
        stored_checksums(&db),
        full,
        "and a none-tier rescan keeps its fingerprint too"
    );
}

/// The other direction, which the rule must keep: on a filesystem that keeps
/// inode numbers, a row with none recorded is what an upgraded store holds, and
/// a stamp agreeing on the other three fields cannot vouch for its hash.
#[test]
fn a_cheap_rescan_clears_the_checksums_an_unrecorded_inode_cannot_vouch_for() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgraded-row.m4a");
    std::fs::write(&path, mp4_with_covr(13, &[0xFF; 8])).unwrap();
    let db = Db::open_in_memory().unwrap();
    let pass = |checksum: ChecksumTier, force: bool| {
        let opts = ScanOptions {
            checksum,
            force,
            ..ScanOptions::default()
        };
        scan_directory_in(&db, dir.path(), &opts, &pass_answering(&path, true)).unwrap()
    };

    pass(ChecksumTier::Full, false);
    let t = db.list_tracks().unwrap().remove(0);
    assert!(t.backing_ino.is_some(), "the inode is recorded");
    db.upsert_track(&NewTrack {
        backing_path: t.backing_path,
        format: t.format,
        audio_offset: t.bounds.audio_offset(),
        audio_length: t.bounds.audio_length(),
        backing_size: t.backing_size,
        backing_mtime_ns: t.backing_mtime_ns,
        backing_ctime_ns: t.backing_ctime_ns,
        backing_ino: None,
    })
    .unwrap();

    pass(ChecksumTier::Fingerprint, true);
    let (fingerprint, content_hash) = stored_checksums(&db);
    assert!(fingerprint.is_some(), "the pass computed a fingerprint");
    assert_eq!(
        content_hash, None,
        "a hash an unrecorded inode cannot vouch for is cleared"
    );
}

#[test]
fn checksum_tier_defaults_to_fingerprint() {
    assert_eq!(ScanOptions::default().checksum, ChecksumTier::Fingerprint);
    assert_eq!(ScanOptions::default().strictness, MatchStrictness::Auto);
}

// --- ingest_unit through the `&Db` TrackSink path ---

fn empty_probed() -> Probed {
    Probed {
        skipped: Skipped::default(),
        outside_audio: [0; 32],
        format: Format::Flac,
        audio_offset: 0,
        audio_length: 0,
        tags: Vec::new(),
        pictures: Vec::new(),
        binary_tags: Vec::new(),
        structural_blocks: Vec::new(),
    }
}

fn unit_with(abs_path: &str, fingerprint: Option<String>) -> Unit {
    Unit {
        abs_path: std::path::PathBuf::from(abs_path),
        stamp: BackingStamp {
            size: 10,
            mtime_ns: 1,
            ctime_ns: 2,
            ino: None,
        },
        probed: empty_probed(),
        weight: 0,
        fingerprint,
        content_hash: None,
        arrival: Arrival::NotLookedAt,
        partial: None,
    }
}

/// The same for a file that is there, as a scan has probed it.
fn unit_of(path: &Path, fingerprint: Option<String>) -> Unit {
    std::fs::write(path, b"0123456789").unwrap();
    let mut unit = unit_with(path.to_str().unwrap(), fingerprint);
    unit.stamp = BackingStamp::from_metadata(&std::fs::metadata(path).unwrap());
    unit
}

// Exercises the `&Db: TrackSink` ingest path: a fresh insert must persist the
// unit's fingerprint through `Db::upsert_track_with_checksums`, the one
// statement that writes the row and its checksums together — without the
// checksums in that write the row's fingerprint stays NULL.
#[test]
fn ingest_unit_db_path_sets_checksums_on_fresh_insert() {
    let db = Db::open_in_memory().unwrap();
    let fp = "a".repeat(64);
    let dir = tempfile::tempdir().unwrap();
    let unit = unit_of(&dir.path().join("new.flac"), Some(fp.clone()));
    ingest_unit(&db, unit, MatchStrictness::Auto, WritePolicy::Full, &|_| {
        false
    })
    .unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].fingerprint.as_deref(), Some(fp.as_str()));
}

/// #876: a file is hashed before its batch locks the store, if it takes a hash to tell
/// whether it is one that is gone.
#[test]
fn a_file_that_may_have_moved_is_hashed_before_the_batch() {
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("new.flac");
    std::fs::write(&new, b"0123456789").unwrap();
    let stamp = BackingStamp::from_metadata(&std::fs::metadata(&new).unwrap());
    let (fp, other) = ("c".repeat(64), "d".repeat(64));
    let db = Db::open_in_memory().unwrap();
    let add = |path: std::path::PathBuf, hash: ChecksumWrite<'_>| {
        let track = NewTrack {
            backing_path: path,
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 10,
            backing_size: 10,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        };
        let id = db.upsert_track(&track).unwrap();
        db.set_track_checksums(id, ChecksumWrite::Set(&fp), hash)
            .unwrap();
        id
    };
    let arrival = |strictness| {
        let mut unit = unit_with(new.to_str().unwrap(), Some(fp.clone()));
        unit.stamp = stamp;
        hash_arrival(&db, &mut unit, strictness, &|_| false).unwrap();
        match unit.arrival {
            Arrival::NotLookedAt => None,
            Arrival::Hashed(hash) => Some(hash.expect("the file can be read")),
        }
    };
    // SHA-256 of the ten digits.
    let hash = "84d89877f0d4041efb6bf91a16f0248f2fd573e6af05c19f96bedb9f882f7882";

    assert_eq!(arrival(MatchStrictness::Strict), None, "none is gone");
    // Out of reach is not gone, so these two leave one that is.
    add(new.join("under a file"), ChecksumWrite::Set(&other));
    add(dir.path().to_path_buf(), ChecksumWrite::Set(&other));
    assert_eq!(arrival(MatchStrictness::Auto), None);
    let gone = add(dir.path().join("gone.flac"), ChecksumWrite::Keep);
    assert_eq!(arrival(MatchStrictness::Auto), None, "it has no hash");
    db.set_track_checksums(gone, ChecksumWrite::Keep, ChecksumWrite::Set(&other))
        .unwrap();
    assert_eq!(arrival(MatchStrictness::Auto).as_deref(), Some(hash));
    assert_eq!(arrival(MatchStrictness::Strict).as_deref(), Some(hash));
    assert_eq!(arrival(MatchStrictness::Fast), None);
    let second = add(dir.path().join("gone too.flac"), ChecksumWrite::Set(&other));
    assert_eq!(arrival(MatchStrictness::Auto), None, "there are two");
    db.delete_track(second).unwrap();
    add(new.clone(), ChecksumWrite::Keep);
    assert_eq!(arrival(MatchStrictness::Auto), None, "its path is known");
}

/// A store with the track of a file of ten digits that is gone, and that file under another
/// name, as a scan has probed it.
fn moved_file(dir: &Path) -> (Db, i64, Unit) {
    let new = dir.join("new.flac");
    std::fs::write(&new, b"0123456789").unwrap();
    let db = Db::open_in_memory().unwrap();
    let id = db
        .upsert_track(&NewTrack {
            backing_path: dir.join("gone.flac"),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 10,
            backing_size: 10,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();
    let (print, hash) = ("c".repeat(64), DIGITS_HASH);
    db.set_track_checksums(id, ChecksumWrite::Set(&print), ChecksumWrite::Set(hash))
        .unwrap();
    let mut unit = unit_with(new.to_str().unwrap(), Some(print));
    unit.stamp = BackingStamp::from_metadata(&std::fs::metadata(&new).unwrap());
    (db, id, unit)
}

/// SHA-256 of the ten digits.
const DIGITS_HASH: &str = "84d89877f0d4041efb6bf91a16f0248f2fd573e6af05c19f96bedb9f882f7882";

/// A file can change after it was hashed, while the batch hashes others. Then it is not
/// known to be the one that is gone, whose track keeps its tags for the one that is. Nor is
/// it stored as another, since what was read of it is not true any more.
#[test]
fn a_file_that_changes_after_its_hash_gets_no_track_of_another() {
    for changes in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (db, id, mut unit) = moved_file(dir.path());
        hash_arrival(&db, &mut unit, MatchStrictness::Auto, &|_| false).unwrap();
        let new = unit.abs_path.clone();
        if changes {
            std::fs::write(&new, b"another song").unwrap();
        }
        let auto = MatchStrictness::Auto;
        let done = ingest_unit(&db, unit, auto, WritePolicy::Add, &|_| false).unwrap();
        assert_eq!(matches!(done, Ingested::Raced), changes);
        let track = db.get_track(id).unwrap().unwrap();
        assert_eq!(track.backing_path != new, changes);
        assert_eq!(db.list_tracks().unwrap().len(), 1);
    }
}

/// Its own track stays, whatever would confirm the move, and the file is not read for it. It
/// also stays a candidate, so that leaving it out does not make another one sure.
#[test]
fn an_excluded_track_does_not_move_and_is_no_less_a_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let (db, id, mut unit) = moved_file(dir.path());
    let new = unit.abs_path.clone();
    let print = unit.fingerprint.clone().unwrap();
    let is_excluded = |path: &Path| path.ends_with("gone.flac");
    let auto = MatchStrictness::Auto;
    hash_arrival(&db, &mut unit, auto, &is_excluded).unwrap();
    assert!(matches!(unit.arrival, Arrival::NotLookedAt));
    let done = ingest_unit(&db, unit, auto, WritePolicy::Add, &is_excluded).unwrap();
    assert!(matches!(done, Ingested::Written));
    let gone = dir.path().join("gone.flac");
    assert_eq!(db.get_track(id).unwrap().unwrap().backing_path, gone);
    let fresh = db.get_track_by_path(&new).unwrap().unwrap();
    assert_ne!(fresh.id, id);

    // Of two that are gone, one is excluded. Which has moved is no clearer for that.
    db.delete_track(fresh.id).unwrap();
    let other = db
        .upsert_track(&NewTrack {
            backing_path: dir.path().join("other.flac"),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 10,
            backing_size: 10,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();
    db.set_track_checksums(
        other,
        ChecksumWrite::Set(&print),
        ChecksumWrite::Set(DIGITS_HASH),
    )
    .unwrap();
    let unit = unit_of(&new, Some(print));
    ingest_unit(&db, unit, auto, WritePolicy::Add, &is_excluded).unwrap();
    assert_eq!(db.list_tracks().unwrap().len(), 3);
}

/// Looking at all the candidates can take a while. What is true of the two files after that
/// is what counts, whether or not there is a hash to compare: a store can also lose the one
/// that it had, once this file was hashed for it.
#[test]
fn a_track_moves_only_between_the_files_that_were_looked_at() {
    for strictness in [
        MatchStrictness::Auto,
        MatchStrictness::Fast,
        MatchStrictness::Strict,
    ] {
        for what in ["nothing", "gone.flac", "new.flac"] {
            for (hashed, stored) in [(true, true), (true, false), (false, false)] {
                let dir = tempfile::tempdir().unwrap();
                let (db, id, mut unit) = moved_file(dir.path());
                if hashed {
                    unit.arrival = Arrival::Hashed(Some(DIGITS_HASH.to_owned()));
                }
                if !stored {
                    let print = unit.fingerprint.clone().unwrap();
                    db.set_track_checksums(id, ChecksumWrite::Set(&print), ChecksumWrite::Clear)
                        .unwrap();
                }
                let (new, path) = (unit.abs_path.clone(), dir.path().join(what));
                set_hook(&AFTER_MISSING_HOOK, move || {
                    std::fs::write(&path, b"another song").unwrap();
                });
                let done =
                    ingest_unit(&db, unit, strictness, WritePolicy::Add, &|_| false).unwrap();
                // Nothing is stored of a file that is no longer what was read.
                assert_eq!(matches!(done, Ingested::Raced), what == "new.flac");
                let stored_it = matches!(done, Ingested::Written | Ingested::Moved(_));
                assert_eq!(stored_it, what != "new.flac");
                let moved = db.get_track(id).unwrap().unwrap().backing_path == new;
                // Strict is not content with a fingerprint.
                let enough = stored || !matches!(strictness, MatchStrictness::Strict);
                assert_eq!(
                    moved,
                    what == "nothing" && enough,
                    "{strictness:?}, {what}, hashed: {hashed}, stored: {stored}"
                );
            }
        }
    }
}

/// What was no candidate before the batch is not hashed in it, which would keep every other
/// writer waiting (#876). It is handed back, with nothing written.
#[test]
fn a_file_that_nobody_has_hashed_is_handed_back() {
    for (strictness, probed) in [
        (MatchStrictness::Auto, false),
        (MatchStrictness::Strict, false),
        (MatchStrictness::Auto, true),
        (MatchStrictness::Fast, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (db, id, mut unit) = moved_file(dir.path());
        unit.content_hash = probed.then(|| DIGITS_HASH.to_owned());
        let new = unit.abs_path.clone();
        set_hook(&DURING_FULL_HASH_HOOK, || panic!("hashed in the batch"));
        let mut done = ingest_unit(&db, unit, strictness, WritePolicy::Add, &|_| false).unwrap();
        clear_hook(&DURING_FULL_HASH_HOOK);
        let fast = matches!(strictness, MatchStrictness::Fast);
        if let Ingested::Unhashed(mut unit) = done {
            assert!(!fast && !probed);
            assert_ne!(db.get_track(id).unwrap().unwrap().backing_path, new);
            assert_eq!(db.list_tracks().unwrap().len(), 1);
            unit.arrival = Arrival::Hashed(arrival_hash(&unit));
            done = ingest_unit(&db, *unit, strictness, WritePolicy::Add, &|_| false).unwrap();
        } else {
            assert!(fast || probed);
        }
        assert!(matches!(done, Ingested::Written | Ingested::Moved(_)));
        let track = db.get_track(id).unwrap().unwrap();
        assert_eq!(track.backing_path, new, "{strictness:?}");
        // Fast does not read it, and so has no hash to vouch for.
        let hash = (!fast).then_some(DIGITS_HASH);
        assert_eq!(track.content_hash.as_deref(), hash, "{strictness:?}");
    }
}

// Exercises the `&Db` retarget path: an orphan (backing file gone) with a unique
// fingerprint match must be retargeted in place, not duplicated. Auto with a
// candidate that has no content_hash needs no full-file read. The orphan's path must
// NOT exist on disk (so it passes the copy-vs-move filter). Kills `&Db track_exists_at -> Ok(true)`,
// `tracks_by_fingerprint -> Ok(vec![])`, and `retarget_track -> Ok(())`.
#[test]
fn ingest_unit_db_path_retargets_orphan() {
    let db = Db::open_in_memory().unwrap();
    let fp = "b".repeat(64);
    let orphan = "/gone/missing-orphan.flac";
    let id = db
        .upsert_track(&NewTrack {
            backing_path: std::path::PathBuf::from(orphan),
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 10,
            backing_size: 10,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();
    db.set_track_checksums(id, ChecksumWrite::Set(&fp), ChecksumWrite::Keep)
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let new_path = dir.path().join("here.flac");
    let unit = unit_of(&new_path, Some(fp.clone()));
    let stamp = unit.stamp;
    ingest_unit(&db, unit, MatchStrictness::Auto, WritePolicy::Full, &|_| {
        false
    })
    .unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1, "orphan retargeted, not duplicated");
    assert_eq!(tracks[0].id, id, "retarget keeps the id");
    assert_eq!(tracks[0].backing_path, new_path);
    // Retarget must refresh the stamp + audio bounds too, not just the path — the
    // orphan was inserted with mtime/ctime 0 and audio_length 10, so a path-only
    // regression would leave these stale.
    assert_eq!(tracks[0].backing_size, 10);
    assert_eq!(tracks[0].backing_mtime_ns, stamp.mtime_ns);
    assert_eq!(tracks[0].backing_ctime_ns, stamp.ctime_ns);
    assert_eq!(tracks[0].bounds.audio_offset(), 0);
    assert_eq!(tracks[0].bounds.audio_length(), 0);
    assert_eq!(tracks[0].fingerprint.as_deref(), Some(fp.as_str()));
}

// A candidate whose backing path can't be statted with a NON-NotFound error
// must NOT be treated as a missing move source — it stays a real (present-or-
// inaccessible) row, so the new unit inserts fresh instead of stealing its id.
// Kills the copy-vs-move filter's match-guard `... == NotFound with true` mutant
// (which would treat every stat error, not just NotFound, as missing).
#[test]
fn ingest_unit_db_path_skips_unstatable_candidate() {
    let db = Db::open_in_memory().unwrap();
    let fp = "c".repeat(64);
    // backing_path has a regular file as a path component, so metadata() returns
    // a non-NotFound error (ENOTDIR / NotADirectory), not NotFound.
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("not_a_dir");
    std::fs::write(&blocker, b"x").unwrap();
    let bad_path = blocker.join("under_a_file.flac");
    // Sanity: the candidate path is unstatable for a reason other than NotFound.
    let kind = std::fs::metadata(&bad_path).unwrap_err().kind();
    assert_ne!(
        kind,
        std::io::ErrorKind::NotFound,
        "must be a non-NotFound error"
    );

    let id = db
        .upsert_track(&NewTrack {
            backing_path: bad_path,
            format: Format::Flac,
            audio_offset: 0,
            audio_length: 10,
            backing_size: 10,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();
    db.set_track_checksums(id, ChecksumWrite::Set(&fp), ChecksumWrite::Keep)
        .unwrap();

    let unit = unit_of(&dir.path().join("new.flac"), Some(fp));
    ingest_unit(&db, unit, MatchStrictness::Auto, WritePolicy::Full, &|_| {
        false
    })
    .unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(
        tracks.len(),
        2,
        "unstatable candidate must not be retargeted"
    );
}

/// #746: a structural refresh restores what the file declares about its own
/// picture through a plain `Db` sink too, not only the pipeline's bulk writer.
#[test]
fn refresh_structural_into_restores_the_files_picture_metadata_through_a_db() {
    let db = Db::open_in_memory().unwrap();
    let stamp = BackingStamp {
        size: 10,
        mtime_ns: 1,
        ctime_ns: 1,
        ino: None,
    };
    let probed = |mime: &str, depth: u32| Probed {
        skipped: Skipped::default(),
        outside_audio: [0; 32],
        format: Format::Flac,
        audio_offset: 4,
        audio_length: 6,
        tags: Vec::new(),
        pictures: vec![EmbeddedPicture {
            mime: mime.into(),
            picture_type: PictureType::new(3).unwrap(),
            description: String::new(),
            width: 8,
            height: 8,
            depth,
            colors: 0,
            data: vec![7, 7, 7],
        }],
        binary_tags: Vec::new(),
        structural_blocks: Vec::new(),
    };
    let path = Path::new("/m/a.flac");
    ingest_into(
        &db,
        path,
        stamp,
        probed("image/png", 0),
        ChecksumWrite::Keep,
        ChecksumWrite::Keep,
    )
    .unwrap();
    let id = db.list_tracks().unwrap()[0].id;

    refresh_structural_into(
        &db,
        path,
        stamp,
        probed("image/jpeg", 24),
        ChecksumWrite::Keep,
        ChecksumWrite::Keep,
    )
    .unwrap();

    let link = &db.get_track_art(id).unwrap()[0];
    assert_eq!((link.mime.as_str(), link.depth), ("image/jpeg", 24));
}

#[test]
fn refresh_structural_into_preserves_tags_and_art() {
    let db = Db::open_in_memory().unwrap();
    let stamp = BackingStamp {
        size: 10,
        mtime_ns: 1,
        ctime_ns: 1,
        ino: None,
    };
    let seeded = Probed {
        skipped: Skipped::default(),
        outside_audio: [0; 32],
        format: Format::Flac,
        audio_offset: 4,
        audio_length: 6,
        tags: vec![("title".into(), "Original".into())],
        pictures: vec![EmbeddedPicture {
            mime: "image/jpeg".into(),
            picture_type: PictureType::new(3).unwrap(),
            description: "Original art".into(),
            width: 1,
            height: 1,
            depth: 0,
            colors: 0,
            data: vec![1, 2, 3],
        }],
        binary_tags: vec![EmbeddedBinaryTag {
            key: "APPLICATION".into(),
            payload: vec![1, 2, 3],
        }],
        structural_blocks: vec![("STREAMINFO".into(), vec![1, 2, 3])],
    };
    ingest_into(
        &db,
        Path::new("/m/a.flac"),
        stamp,
        seeded,
        ChecksumWrite::Keep,
        ChecksumWrite::Keep,
    )
    .unwrap();
    let id = db.list_tracks().unwrap()[0].id;

    let changed = Probed {
        skipped: Skipped::default(),
        outside_audio: [0; 32],
        format: Format::Flac,
        audio_offset: 8,
        audio_length: 12,
        tags: vec![("title".into(), "CLOBBERED".into())],
        pictures: vec![EmbeddedPicture {
            mime: "image/jpeg".into(),
            picture_type: PictureType::new(3).unwrap(),
            description: "Changed art".into(),
            width: 2,
            height: 2,
            depth: 0,
            colors: 0,
            data: vec![9, 9, 9],
        }],
        binary_tags: vec![EmbeddedBinaryTag {
            key: "APPLICATION".into(),
            payload: vec![9, 9, 9, 9, 9],
        }],
        structural_blocks: vec![("STREAMINFO".into(), vec![9, 9, 9])],
    };
    let stamp2 = BackingStamp {
        size: 20,
        mtime_ns: 2,
        ctime_ns: 2,
        ino: None,
    };
    refresh_structural_into(
        &db,
        Path::new("/m/a.flac"),
        stamp2,
        changed,
        ChecksumWrite::Keep,
        ChecksumWrite::Keep,
    )
    .unwrap();

    let track = &db.list_tracks().unwrap()[0];
    assert_eq!(track.id, id, "same row upserted, not replaced");
    assert_eq!(track.bounds.audio_offset(), 8, "Layer A bounds refreshed");
    assert_eq!(track.bounds.audio_length(), 12, "Layer A bounds refreshed");
    assert_eq!(track.backing_size, 20, "Layer A stamp refreshed");
    assert_eq!(track.backing_mtime_ns, 2);
    assert_eq!(track.backing_ctime_ns, 2);

    let tags = db.get_tags(id).unwrap();
    assert_eq!(tags, vec![Tag::new("title", "Original", 0)]);

    let structural = db.get_structural_blocks(id).unwrap();
    assert_eq!(
        structural,
        vec![musefs_db::StructuralBlock {
            kind: "STREAMINFO".into(),
            ordinal: 0,
            body: vec![9, 9, 9],
        }]
    );

    let art = db.get_track_art(id).unwrap();
    assert_eq!(art.len(), 1);
    assert_eq!(art[0].description, "Original art");
    assert_eq!(art[0].ordinal, 0);

    // Curated binary tags survive untouched: the original 3-byte APPLICATION
    // payload, not the 5-byte one in `changed`.
    let binary = db.get_binary_tags(id).unwrap();
    assert_eq!(binary.len(), 1, "binary tag preserved");
    assert_eq!(binary[0].key, "APPLICATION");
    assert_eq!(
        binary[0].byte_len, 3,
        "original binary payload kept, not rewritten"
    );
}

#[test]
fn fingerprint_changes_with_picture_description() {
    let (one, other) = (tagged_files("Aaaa", "front"), tagged_files("Aaaa", "rear!"));
    for ((name, one), (_, other)) in one.iter().zip(&other) {
        // An M4A's cover has no description.
        if *name == "a.m4a" {
            continue;
        }
        assert_eq!(scan_one(name, one).2, ["front"], "{name}");
        assert_the_tag_is_in_the_fingerprint(name, one, other);
    }
}

// --- #690: checksums come from the probe's descriptor, inside its sandwich ---

/// The point of `full_file_hash` taking a `&File`: once the caller has stamped
/// this inode the hash describes it, not whatever later takes its name.
/// Reopening the pathname is how a row came to pair one generation's stamp,
/// geometry and tags with another generation's hash (#690).
#[test]
fn full_file_hash_follows_the_descriptor_not_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.bin");
    std::fs::write(&path, b"abc").unwrap();
    let held = std::fs::File::open(&path).unwrap();

    // Replace the name with different content, atomically, the way an external
    // tool rewriting a file in place does.
    let other = dir.path().join("g.bin");
    std::fs::write(&other, b"zzz").unwrap();
    std::fs::rename(&other, &path).unwrap();

    assert_eq!(
        full_file_hash(&held).unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        "sha256(\"abc\") — the descriptor's bytes, not the path's"
    );
}

/// The retarget confirm decides an identity question, so it must refuse to
/// answer rather than compare a hash of bytes the probe never stamped (#690).
#[test]
fn hash_confirm_refuses_a_file_that_no_longer_matches_the_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.bin");
    std::fs::write(&path, b"abc").unwrap();
    let stamp = BackingStamp::from_metadata(&std::fs::metadata(&path).unwrap());
    assert_eq!(
        hash_confirm(&path, stamp).unwrap().as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
        "the stamped file confirms"
    );

    // The file moves on; the stamp the probe committed to no longer describes it.
    std::fs::write(&path, b"abcd").unwrap();
    assert_eq!(
        hash_confirm(&path, stamp).unwrap(),
        None,
        "a changed file must not be confirmed against a stale stamp"
    );
}

/// #757: the retarget confirm compares against the stamp the probe recorded, so
/// it has to record the same way — as that stamp says, without asking the
/// filesystem again. Otherwise every confirm where no inode is recorded would
/// compare a stamp without an inode against one with, and refuse. No seam: the
/// filesystem this runs on may keep inode numbers, and the confirm must accept
/// the stamp anyway.
#[test]
fn hash_confirm_accepts_a_stamp_recorded_without_the_inode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.bin");
    std::fs::write(&path, b"abc").unwrap();
    let stamp = BackingStamp::from_metadata(&std::fs::metadata(&path).unwrap()).recordable(false);
    assert_eq!(
        hash_confirm(&path, stamp).unwrap().as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
        "a file stamped where no inode is kept still confirms"
    );
}

/// #757: a probe records the inode it read, except on a filesystem that keeps
/// none, where it records nothing — and does not read the file as raced for it.
#[test]
fn probe_records_the_inode_only_where_the_filesystem_keeps_one() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.m4a");
    std::fs::write(&path, mp4_with_covr(13, &[0xFF; 8])).unwrap();
    let recorded_ino = || match probe_file(
        &path,
        0,
        ChecksumTier::Fingerprint,
        &InodeKeeping::default(),
    )
    .unwrap()
    {
        ProbeOutcome::Probed(_, stamp, _) => stamp.ino,
        other => panic!("expected Probed, got {other:?}"),
    };

    // Decided the way a scan decides it, for the filesystem this test runs on.
    let expected = crate::freshness::filesystem_keeps_inodes_for_test(dir.path())
        .then(|| std::fs::metadata(&path).unwrap().ino());
    assert_eq!(
        recorded_ino(),
        expected,
        "the inode is recorded exactly where the filesystem keeps inode numbers"
    );
    let _fat = crate::freshness::pretend_no_inodes();
    assert_eq!(
        recorded_ino(),
        None,
        "a filesystem that renumbers files on every mount gets none"
    );
}

/// A checksum the tier asked for and could not produce fails that file under
/// its own reason, instead of committing a row one tier below what the flag
/// promised behind a warn nothing counted (#690). Being in `SkipReason::FAILED`
/// is what puts it in `ScanStats::failed` and so in the exit-2 contract.
#[test]
fn a_checksum_that_cannot_be_produced_fails_the_file() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("p");
    let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    #[expect(unsafe_code, reason = "libc::mkfifo FFI; no std equivalent")]
    let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo");
    // A FIFO's read end opens without a writer under O_NONBLOCK, and `pread` on
    // it fails with ESPIPE — the shape of any I/O error the checksum reads can
    // hit on a descriptor the probe already opened and parsed successfully.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    let probed = Probed {
        skipped: Skipped::default(),
        outside_audio: [0; 32],
        format: Format::Flac,
        audio_offset: 0,
        audio_length: 4096,
        tags: Vec::new(),
        pictures: Vec::new(),
        binary_tags: Vec::new(),
        structural_blocks: Vec::new(),
    };

    let err = checksums_of(&f, &probed, ChecksumTier::Full).expect_err("pread on a FIFO fails");
    assert_eq!(checksum_failure(&fifo, &err).reason, SkipReason::Checksum);
    assert!(
        SkipReason::FAILED.contains(&SkipReason::Checksum),
        "a checksum failure must count in ScanStats::failed"
    );
    // The `none` tier asks for nothing, so it has nothing to fail on.
    assert_eq!(
        checksums_of(&f, &probed, ChecksumTier::None).unwrap(),
        Checksums::default()
    );
}

/// #690's routing end to end, which the test above checks only in pieces: a
/// file that parses and then cannot be hashed leaves `probe_file` as a
/// `Checksum` failure carrying its stamp, and a scan counts it in
/// `ScanStats::failed` — the number the CLI turns into exit status 2 — with no
/// row written for it.
#[test]
fn a_file_that_parses_and_cannot_be_hashed_fails_the_scan_for_that_file() {
    crate::warn_limit::log_capture::install();
    let dir = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(dir.path())
        .unwrap()
        .join("checksum-fault.m4a");
    std::fs::write(&path, mp4_with_covr(13, &[0xFF; 8])).unwrap();

    struct FaultGuard<'a>(&'a Path);
    impl Drop for FaultGuard<'_> {
        fn drop(&mut self) {
            set_checksum_fault(self.0, false);
        }
    }
    set_checksum_fault(&path, true);
    let _guard = FaultGuard(&path);

    match probe_file(&path, WINDOW, ChecksumTier::Full, &InodeKeeping::default()).unwrap() {
        ProbeOutcome::Failed(f) => {
            assert_eq!(f.reason, SkipReason::Checksum);
            assert!(f.message.contains("checksum failed"), "{}", f.message);
            assert!(f.stamp.is_some(), "the verdict came from a held file");
        }
        other => panic!("expected a checksum failure, got {other:?}"),
    }

    let db = Db::open_in_memory().unwrap();
    let stats = scan_directory_with(
        &db,
        dir.path(),
        &ScanOptions {
            checksum: ChecksumTier::Full,
            ..ScanOptions::default()
        },
    )
    .unwrap();
    assert_eq!((stats.scanned, stats.failed), (0, 1), "{stats:?}");
    assert!(db.list_tracks().unwrap().is_empty(), "nothing is stored");

    // A preview of a prune fails where the prune does, on a row that lacks its hash.
    set_checksum_fault(&path, false);
    assert_eq!(scan_directory(&db, dir.path()).unwrap().scanned, 1);
    set_checksum_fault(&path, true);
    let opts = ScanOptions {
        checksum: ChecksumTier::Full,
        prune: true,
        ..ScanOptions::default()
    };
    let (preview, tracks) =
        crate::preview_prune(&db, dir.path(), &opts, &mut crate::Previewed::default()).unwrap();
    assert!(tracks.is_empty());
    assert_eq!((preview.updated, preview.failed), (0, 1), "{preview:?}");
    let pruned = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
    assert_eq!(preview, pruned);
    let logged = crate::warn_limit::log_capture::messages_containing("checksum-fault.m4a");
    assert!(
        logged.iter().any(|m| m.contains("checksum failed")),
        "{logged:?}"
    );
}

/// The `&Db` sink's known-path arm: a unit whose path already has a row must be
/// upserted through `ingest_into`, and a pass that computed no full hash over
/// unchanged bytes must leave the stored one alone (#689). "Unchanged" needs the
/// row's inode recorded: an unrecorded one cannot vouch for the hash, which
/// `tests/checksums.rs` covers from the other side.
///
/// Also the only coverage of `<&Db>::existing_track` returning a row — the
/// other `&Db` ingest tests all use paths the store has never seen, so a sink
/// that always answers "no row here" is invisible to them.
#[test]
fn ingest_unit_db_path_keeps_the_hash_of_unchanged_bytes() {
    let db = Db::open_in_memory().unwrap();
    let fp = "a".repeat(64);
    let hash = "d".repeat(64);
    let dir = tempfile::tempdir().unwrap();
    let unit = unit_of(&dir.path().join("exists.flac"), Some(fp.clone()));
    let id = db
        .upsert_track(&NewTrack {
            backing_path: unit.abs_path.clone(),
            format: unit.probed.format,
            audio_offset: unit.probed.audio_offset,
            audio_length: unit.probed.audio_length,
            backing_size: unit.stamp.size,
            backing_mtime_ns: unit.stamp.mtime_ns,
            backing_ctime_ns: unit.stamp.ctime_ns,
            backing_ino: unit.stamp.ino,
        })
        .unwrap();
    db.set_track_checksums(id, ChecksumWrite::Keep, ChecksumWrite::Set(&hash))
        .unwrap();

    // The unit carries a fingerprint but no content hash, over bytes the row
    // already describes.
    ingest_unit(&db, unit, MatchStrictness::Auto, WritePolicy::Full, &|_| {
        false
    })
    .unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(
        tracks.len(),
        1,
        "the known path is upserted, not duplicated"
    );
    assert_eq!(tracks[0].id, id, "same row");
    assert_eq!(tracks[0].fingerprint.as_deref(), Some(fp.as_str()));
    assert_eq!(
        tracks[0].content_hash.as_deref(),
        Some(hash.as_str()),
        "an unchanged file's hash is still true of it"
    );
}

/// The message names the ceiling only for a file that has more than was looked at.
#[test]
fn a_file_with_no_metadata_is_told_why() {
    let why = |len| unparseable(Path::new("/m/a.mp3"), len).message;
    let all_read = "skipping /m/a.mp3: no parseable audio metadata";
    assert_eq!(why(10), all_read);
    assert_eq!(why(MAX_PROBE_BYTES), all_read);
    assert_eq!(
        why(MAX_PROBE_BYTES + 1),
        format!("skipping /m/a.mp3: no parseable metadata within first {MAX_PROBE_BYTES} bytes")
    );
}

/// A file that could be either of two that are gone is a new one, and the log says why.
/// A file that is like none that is gone says nothing.
#[test]
fn an_ambiguous_match_is_logged() {
    crate::warn_limit::log_capture::install();
    let db = Db::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let fp = "e".repeat(64);
    let ingest = |name: &str| {
        let path = dir.path().join(name);
        let unit = unit_of(&path, Some(fp.clone()));
        ingest_unit(&db, unit, MatchStrictness::Auto, WritePolicy::Full, &|_| {
            false
        })
        .unwrap();
        let about = format!("ambiguous fingerprint match for {} ", path.display());
        crate::warn_limit::log_capture::messages_containing(&about)
    };
    assert_eq!(ingest("first.flac"), Vec::<String>::new());
    for gone in ["/gone/ambiguous-1.flac", "/gone/ambiguous-2.flac"] {
        let id = db
            .upsert_track(&NewTrack {
                backing_path: std::path::PathBuf::from(gone),
                format: Format::Flac,
                audio_offset: 0,
                audio_length: 10,
                backing_size: 10,
                backing_mtime_ns: 0,
                backing_ctime_ns: 0,
                backing_ino: None,
            })
            .unwrap();
        db.set_track_checksums(id, ChecksumWrite::Set(&fp), ChecksumWrite::Keep)
            .unwrap();
    }
    let said = ingest("second.flac");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("(2 missing candidates)"), "{said:?}");
}
