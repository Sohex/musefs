use super::*;
use std::io::{Seek, Write};

fn build_wav() -> Vec<u8> {
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&1u16.to_le_bytes());
    fmt.extend_from_slice(&1u16.to_le_bytes());
    fmt.extend_from_slice(&44_100u32.to_le_bytes());
    fmt.extend_from_slice(&88_200u32.to_le_bytes());
    fmt.extend_from_slice(&2u16.to_le_bytes());
    fmt.extend_from_slice(&16u16.to_le_bytes());

    let data = vec![0u8; 16];
    let mut body = Vec::new();
    for (id, payload) in [(b"fmt ", &fmt), (b"data", &data)] {
        body.extend_from_slice(id);
        body.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
        body.extend_from_slice(payload);
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(&body);
    out
}

#[test]
fn probe_detects_wav() {
    let bytes = build_wav();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("song.wav");
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();

    let probed = probe_full(&path, &bytes).expect("wav should probe");
    assert_eq!(probed.format, Format::Wav);
    assert_eq!(probed.audio_length, 16);
}

/// #770: a big-endian RIFX file is ingested, and served as RIFX. The serve path
/// learns the byte order from the backing file's own front (`read_structure`
/// over `[0, audio_offset)`), so nothing about it is stored.
#[test]
fn rifx_wav_scans_and_serves_as_rifx() {
    use musefs_format::fuzz_check::fixtures;
    use musefs_format::wav::ByteOrder;

    let bytes = fixtures::wav_in(&[0x0102, -2, 300, i16::MIN, i16::MAX, 7], ByteOrder::Big);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.wav");
    std::fs::write(&path, &bytes).unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    let stats = crate::scan_directory(&db, &path).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0));
    let track = db.list_tracks().unwrap().remove(0);
    assert_eq!(track.format, Format::Wav);
    db.replace_tags(track.id, &[musefs_db::Tag::new("title", "Big Endian", 0)])
        .unwrap();

    let resolved = crate::HeaderCache::new(crate::Mode::Synthesis)
        .resolve(&db, track.id)
        .unwrap();
    let out = crate::read_at(&resolved, &db, 0, resolved.total_len).unwrap();

    assert_eq!(&out[0..4], b"RIFX");
    let range = |b: &wav::WavBounds| {
        usize_from(b.audio_offset)..usize_from(b.audio_offset + b.audio_length)
    };
    let source = wav::locate_audio(&bytes).unwrap();
    let served = wav::locate_audio(&out).unwrap();
    assert_eq!(&out[range(&served)], &bytes[range(&source)]);
    assert_eq!(
        wav::read_structure(&out).unwrap(),
        wav::read_structure(&bytes).unwrap()
    );
    assert!(
        wav::read_tags(&out).contains(&("title".to_string(), "Big Endian".to_string())),
        "{:?}",
        wav::read_tags(&out)
    );
}

/// `fmt ` plus a `LIST('wavl')` of `data_len` bytes of `data` and a `slnt`
/// (#769), with no top-level `data` chunk. With `payload` false, only the front
/// up to the inner `data` header is returned, for a caller to extend sparsely.
fn wavl_wav(data_len: u32, payload: bool) -> Vec<u8> {
    let fmt = &build_wav()[12..36]; // the `fmt ` chunk, header included
    let list_len = 4 + 8 + data_len + 8 + 4;
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(4 + 24 + 8 + list_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(fmt);
    out.extend_from_slice(b"LIST");
    out.extend_from_slice(&list_len.to_le_bytes());
    out.extend_from_slice(b"wavl");
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    if payload {
        out.extend(std::iter::repeat_n(0x11u8, usize_from(u64::from(data_len))));
        out.extend_from_slice(b"slnt");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&1_000u32.to_le_bytes());
    }
    out
}

#[test]
fn scan_refuses_a_wavl_waveform_by_name() {
    // #769: no mainstream decoder plays a LIST('wavl') waveform, so the scan
    // refuses it, and tells the operator why rather than calling it unparseable.
    crate::warn_limit::log_capture::install();
    let bytes = wavl_wav(16, true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wavl-scan.wav");
    std::fs::write(&path, &bytes).unwrap();

    assert!(probe_full(&path, &bytes).is_none());
    match probe_file(
        &path,
        WINDOW,
        ChecksumTier::Fingerprint,
        &crate::freshness::InodeKeeping::default(),
    )
    .unwrap()
    {
        ProbeOutcome::Failed(f) => {
            assert_eq!(f.reason, SkipReason::Unsupported);
            assert!(f.message.contains("LIST('wavl')"), "{}", f.message);
        }
        other => panic!("expected an unsupported refusal, got {other:?}"),
    }

    let db = musefs_db::Db::open_in_memory().unwrap();
    let stats = crate::scan_directory(&db, &path).unwrap();
    assert_eq!((stats.scanned, stats.failed), (0, 1));
    let logged = crate::warn_limit::log_capture::messages_containing("wavl-scan.wav");
    assert_eq!(logged.len(), 1, "one skip, one line: {logged:?}");
    assert!(logged[0].contains("LIST('wavl')"), "{}", logged[0]);
}

#[test]
fn an_oversize_wavl_waveform_is_refused_by_name_too() {
    // Past the probe ceiling the bounded parse never completes and the probe
    // falls back to trusting the front's headers. That fallback must refuse the
    // wavl list by name as well, not call the file unparseable.
    use std::io::Write;
    let data_len = u32::try_from(MAX_PROBE_BYTES + (16 << 20)).unwrap();
    let front = wavl_wav(data_len, false);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long-wavl.wav");
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(&front).unwrap();
    f.set_len(front.len() as u64 + u64::from(data_len) + 12)
        .unwrap();
    drop(f);

    match probe_file(
        &path,
        WINDOW,
        ChecksumTier::Fingerprint,
        &crate::freshness::InodeKeeping::default(),
    )
    .unwrap()
    {
        ProbeOutcome::Failed(f) => {
            assert_eq!(f.reason, SkipReason::Unsupported);
            assert!(f.message.contains("LIST('wavl')"), "{}", f.message);
        }
        other => panic!("expected an unsupported refusal, got {other:?}"),
    }
}

/// Tags on both sides of the audio are read however large the file, and the audio is not.
#[test]
fn tags_behind_audio_past_the_probe_ceiling_are_read() {
    let info = |id: &[u8; 4], value: &[u8; 4]| {
        let mut list = b"LIST\x10\0\0\0INFO".to_vec();
        list.extend_from_slice(id);
        list.extend_from_slice(&4u32.to_le_bytes());
        list.extend_from_slice(value);
        list
    };
    let scan = |data_len: u32| {
        let front = build_wav();
        let (header, data) = (&front[..36], &front[36..40]);
        assert_eq!(data, b"data");
        let head = [header, &info(b"INAM", b"Head"), data].concat();
        let tail = info(b"IART", b"Tail");
        let total = head.len() + 4 + data_len as usize + tail.len();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.wav");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&head).unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();
        let end = f.stream_position().unwrap() + u64::from(data_len);
        f.seek(std::io::SeekFrom::Start(end)).unwrap();
        f.write_all(&tail).unwrap();
        f.seek(std::io::SeekFrom::Start(4)).unwrap();
        f.write_all(&u32::try_from(total - 8).unwrap().to_le_bytes())
            .unwrap();
        drop(f);

        let db = musefs_db::Db::open_in_memory().unwrap();
        let stats = crate::scan_directory(&db, &path).unwrap();
        assert_eq!((stats.scanned, stats.failed), (1, 0));
        let track = db.list_tracks().unwrap().remove(0);
        assert_eq!(track.bounds.audio_length(), u64::from(data_len));
        let tags = db.get_tags(track.id).unwrap();
        tags.into_iter().map(|t| t.value).collect::<Vec<_>>()
    };
    assert_eq!(scan(1 << 20), ["Tail", "Head"], "within the ceiling");
    let past = u32::try_from(MAX_PROBE_BYTES + (1 << 20)).unwrap();
    assert_eq!(scan(past), ["Tail", "Head"], "past it");
}

/// A mislabelled `.ogg` holding RIFF/WAVE bytes stays unparseable, however long the Ogg arm
/// widens its window over it.
#[test]
fn an_oversize_non_wav_holding_riff_bytes_is_not_taken_for_a_wav() {
    use std::io::Write;
    let data_len = u32::try_from(MAX_PROBE_BYTES + (16 << 20)).unwrap();
    let fmt = &build_wav()[12..36]; // the `fmt ` chunk, header included
    let mut front = b"RIFF".to_vec();
    front.extend_from_slice(&(4 + 24 + 8 + data_len).to_le_bytes());
    front.extend_from_slice(b"WAVE");
    front.extend_from_slice(fmt);
    front.extend_from_slice(b"data");
    front.extend_from_slice(&data_len.to_le_bytes());
    let file_len = front.len() as u64 + u64::from(data_len);

    let dir = tempfile::tempdir().unwrap();
    for name in ["long-riff.ogg", "long-riff.wav"] {
        let path = dir.path().join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&front).unwrap();
        f.set_len(file_len).unwrap();
    }

    match probe_file(
        &dir.path().join("long-riff.ogg"),
        WINDOW,
        ChecksumTier::None,
        &crate::freshness::InodeKeeping::default(),
    )
    .unwrap()
    {
        ProbeOutcome::Failed(f) => assert_eq!(f.reason, SkipReason::Unparseable, "{}", f.message),
        other => panic!("a .ogg must not probe as a WAV: {other:?}"),
    }
    // The same bytes named `.wav` are served, so the refusal above is the name's.
    match probe_file(
        &dir.path().join("long-riff.wav"),
        WINDOW,
        ChecksumTier::None,
        &crate::freshness::InodeKeeping::default(),
    )
    .unwrap()
    {
        ProbeOutcome::Probed(p, _, _) => assert_eq!(p.format, Format::Wav),
        other => panic!("expected the .wav to probe, got {other:?}"),
    }
}

/// A stored WAV later rewritten as LIST('wavl') can no longer be refreshed, so
/// it fails every revalidate. Like a stored chained Ogg (#747), `--prune` is
/// what removes its row, and only when asked.
#[test]
fn revalidate_prunes_a_stored_wav_rewritten_as_wavl_only_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rewritten.wav");
    std::fs::write(&path, build_wav()).unwrap();
    let db = musefs_db::Db::open_in_memory().unwrap();
    assert_eq!(crate::scan_directory(&db, dir.path()).unwrap().scanned, 1);

    std::fs::write(&path, wavl_wav(16, true)).unwrap();
    let stats = crate::revalidate(&db, dir.path()).unwrap();
    assert_eq!((stats.failed, stats.pruned), (1, 0));
    assert_eq!(db.list_tracks().unwrap().len(), 1, "kept unasked");

    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let stats = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
    assert_eq!((stats.failed, stats.pruned), (1, 1));
    assert!(db.list_tracks().unwrap().is_empty());
}

#[test]
fn scan_single_wav_file_ingests_it() {
    let bytes = build_wav();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("single.wav");
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();

    let db = musefs_db::Db::open_in_memory().unwrap();
    let stats = crate::scan_directory(&db, &path).unwrap();
    assert_eq!(stats.scanned, 1);
    assert_eq!(stats.skipped, 0);
}

/// A disk that fails says nothing about the file, so that is an error and no verdict.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_read_is_no_verdict_on_the_file() {
    // Nothing is mapped at its start, and reading there fails with EIO.
    let failing = std::fs::File::open("/proc/self/mem").unwrap();
    for name in ["x.wav", "x.m4a", "x.mp3", "x.flac", "x.ogg"] {
        let err = probe_body(Path::new(name), &failing, 1 << 20, WINDOW).err();
        assert_eq!(err.and_then(|e| e.raw_os_error()), Some(5), "{name}");
    }
    // Nor is one by way of the whole probe. A folder opens and does not read.
    let dir = tempfile::tempdir().unwrap();
    for name in ["x.wav", "x.m4a", "x.mp3", "x.flac", "x.ogg"] {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        for n in 0..20 {
            std::fs::write(path.join(format!("so that it has a size {n}")), "").unwrap();
        }
        let err = probe_file(&path, WINDOW, ChecksumTier::None, &InodeKeeping::default()).err();
        assert!(err.is_some(), "{name}");
    }
}

/// One that is cut short while it is read is read again, whatever the format. One that was
/// too short all along has a verdict.
#[test]
fn a_file_cut_short_during_the_probe_is_read_again() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["x.wav", "x.m4a", "x.mp3", "x.flac", "x.ogg"] {
        let path = dir.path().join(name);
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        let cut = path.clone();
        set_after_s1_hook(move || {
            let file = std::fs::File::options().write(true).open(&cut).unwrap();
            file.set_len(5).unwrap();
        });
        let inodes = InodeKeeping::default();
        let raced = probe_file(&path, WINDOW, ChecksumTier::None, &inodes);
        clear_after_s1_hook();
        assert!(
            matches!(raced, Ok(ProbeOutcome::Raced)),
            "{name}: {raced:?}"
        );
        let settled = probe_file(&path, WINDOW, ChecksumTier::None, &inodes);
        assert!(
            matches!(settled, Ok(ProbeOutcome::Failed(_))),
            "{name}: {settled:?}"
        );
    }
}
