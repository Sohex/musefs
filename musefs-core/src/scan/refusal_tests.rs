//! What the scan says of a file it refuses for its shape, and of one it can read only
//! in part.

use super::*;
use crate::warn_limit::log_capture;

fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap().to_le_bytes();
    [&id[..], &len, payload].concat()
}

fn riff(magic: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
    let body = [&b"WAVE"[..], &chunks.concat()].concat();
    let len = u32::try_from(body.len()).unwrap().to_le_bytes();
    [&magic[..], &len, &body].concat()
}

fn fmt() -> Vec<u8> {
    chunk(
        b"fmt ",
        b"\x01\0\x01\0\x44\xAC\0\0\x88\x58\x01\0\x02\0\x10\0",
    )
}

pub(super) fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(8 + payload.len()).unwrap().to_be_bytes();
    [&len[..], kind, payload].concat()
}

/// An `M4A` of the boxes before `mdat`'s and after it, with a track as the scan wants.
pub(super) fn m4a(before: &[u8], after: &[u8]) -> Vec<u8> {
    let hdlr = [&[0; 8][..], b"soun", &[0; 12]].concat();
    let stbl = bx(b"stbl", &bx(b"stco", &[0, 0, 0, 0, 0, 0, 0, 0]));
    let mdia = [bx(b"hdlr", &hdlr), bx(b"minf", &stbl)].concat();
    let moov = bx(b"moov", &bx(b"trak", &bx(b"mdia", &mdia)));
    [before, &moov, &bx(b"mdat", b"AUDIO"), after].concat()
}

/// A tag of v2.3 with `frames`: id, second flag byte and contents.
fn id3(frames: &[(&[u8; 4], u8, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, flags, contents) in frames {
        body.extend_from_slice(*id);
        body.extend_from_slice(&u32::try_from(contents.len()).unwrap().to_be_bytes());
        body.extend_from_slice(&[0, *flags]);
        body.extend_from_slice(contents);
    }
    let len = u8::try_from(body.len()).unwrap();
    [&b"ID3\x03\0\0\0\0"[..], &[len >> 7, len & 0x7F], &body].concat()
}

const MPEG: [u8; 4] = [0xFF, 0xFB, 0x90, 0];

/// Every format the scan knows and does not serve is refused by name, and its row is
/// one `--prune` removes (#817–#819, #822, #823).
#[test]
fn a_file_of_a_kind_not_served_is_refused_by_name() {
    log_capture::install();
    let ftyp = bx(b"ftyp", b"M4A ");
    let mpeg = |tag: &[u8]| [tag, &MPEG].concat();
    let cases = [
        ("adts.mp3", vec![0xFF, 0xF1, 0x50, 0x80], "ADTS", mpeg(b"")),
        (
            "order.wav",
            riff(b"RIFF", &[chunk(b"data", &[0; 4]), fmt()]),
            "fmt",
            riff(b"RIFF", &[fmt(), chunk(b"data", &[0; 4])]),
        ),
        (
            "long.wav",
            riff(
                b"RF64",
                &[chunk(b"ds64", &[0; 28]), fmt(), chunk(b"data", b"")],
            ),
            "RF64",
            riff(b"RIFF", &[fmt(), chunk(b"data", &[0; 4])]),
        ),
        (
            "mdats.m4a",
            m4a(&ftyp, &bx(b"mdat", b"X")),
            "`mdat`",
            m4a(&ftyp, b""),
        ),
        (
            "fragment.m4a",
            m4a(&ftyp, &bx(b"moof", b"")),
            "fragmented",
            m4a(&ftyp, b""),
        ),
        ("old.m4a", m4a(b"", b""), "`ftyp`", m4a(&ftyp, b"")),
    ];
    for (name, refused, why, served) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("kind-{name}"));
        std::fs::write(&path, &served).unwrap();
        let db = musefs_db::Db::open_in_memory().unwrap();
        assert_eq!(crate::scan_directory(&db, dir.path()).unwrap().scanned, 1);

        std::fs::write(&path, &refused).unwrap();
        assert!(probe_full(&path, &refused).is_none(), "{name}");
        let prune = ScanOptions {
            prune: true,
            ..ScanOptions::default()
        };
        let (preview, tracks) =
            crate::preview_prune(&db, dir.path(), &prune, &mut crate::Previewed::default())
                .unwrap();
        assert_eq!(db.list_tracks().unwrap().len(), 1, "{name}");
        let path = std::fs::canonicalize(&path).unwrap();
        assert_eq!(tracks.len(), 1, "{name}");
        assert_eq!(tracks[0].path, path, "{name}");
        assert!(tracks[0].reason.to_string().contains(why), "{name}");
        let stats = crate::revalidate_with(&db, dir.path(), &prune).unwrap();
        assert_eq!(preview, stats, "{name}");
        assert_eq!((stats.failed, stats.pruned), (1, 1), "{name}");
        let logged = log_capture::messages_containing(&format!("kind-{name}"));
        assert!(logged.iter().any(|m| m.contains(why)), "{name}: {logged:?}");
    }
}

/// A row that 1.3.0 stored for such a file, unchanged since, is refused by every pass,
/// as nothing gives it the values a probe would have.
#[test]
fn an_unchanged_file_not_served_is_refused_by_every_revalidate() {
    let dir = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(dir.path()).unwrap().join("adts.mp3");
    std::fs::write(&path, [0xFF, 0xF1, 0x50, 0x80]).unwrap();
    let stamp = BackingStamp::from_metadata(&std::fs::metadata(&path).unwrap());
    let db = musefs_db::Db::open_in_memory().unwrap();
    db.upsert_track(&musefs_db::NewTrack {
        backing_path: path.clone(),
        format: Format::Mp3,
        audio_offset: 0,
        audio_length: 4,
        backing_size: stamp.size,
        backing_mtime_ns: stamp.mtime_ns,
        backing_ctime_ns: stamp.ctime_ns,
        backing_ino: None,
    })
    .unwrap();
    let mut opts = ScanOptions::default();
    for _ in 0..2 {
        let stats = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
        assert_eq!((stats.failed, stats.unchanged), (1, 0));
        let (_, tracks) =
            crate::preview_prune(&db, dir.path(), &opts, &mut crate::Previewed::default()).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].path, path);
    }
    opts.prune = true;
    let stats = crate::revalidate_with(&db, dir.path(), &opts).unwrap();
    assert_eq!((stats.failed, stats.pruned), (1, 1));
}

/// A file read in part that the store then rejects is not stored with problems.
#[test]
fn a_rejected_file_is_not_also_stored_in_part() {
    log_capture::install();
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("m.db");
    let db = musefs_db::Db::open(&store).unwrap();
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER t BEFORE INSERT ON tags WHEN NEW.value = 'poison' \
             BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .unwrap();
    for (name, title) in [("part-kept", &b"\0kept"[..]), ("part-poison", b"\0poison")] {
        let tag = id3(&[(b"TIT2", 0, title), (b"TPE1", 0x80, b"\0\0\0\x01x")]);
        let file = dir.path().join(format!("{name}.mp3"));
        std::fs::write(file, [&tag[..], &MPEG].concat()).unwrap();
    }
    let stats = crate::scan_directory(&db, dir.path()).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 1));
    let in_part = |name: &str| {
        log_capture::messages_containing(name)
            .iter()
            .filter(|m| m.contains("TPE1"))
            .count()
    };
    assert_eq!(in_part("part-kept.mp3"), 1);
    assert_eq!(in_part("part-poison.mp3"), 0);
}

/// A file that does not parse may be a download in progress: a prune leaves its row, and
/// only one whose file is gone is listed. The preview asks for a prune itself.
#[test]
fn a_file_that_only_fails_to_parse_is_not_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let wav = riff(b"RIFF", &[fmt(), chunk(b"data", b"abcd")]);
    let files = [
        ("a.m4a", m4a(&bx(b"ftyp", b"M4A "), b"")),
        ("big.wav", wav.clone()),
        ("gone.wav", wav),
    ];
    for (name, bytes) in files {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let db = musefs_db::Db::open_in_memory().unwrap();
    assert_eq!(crate::scan_directory(&db, dir.path()).unwrap().scanned, 3);

    std::fs::remove_file(dir.path().join("gone.wav")).unwrap();
    std::fs::write(dir.path().join("a.m4a"), b"half of a file").unwrap();
    // Past the probe ceiling, where a WAV is judged by its front.
    let big = std::fs::File::create(dir.path().join("big.wav")).unwrap();
    big.set_len(MAX_PROBE_BYTES + 1).unwrap();

    let opts = ScanOptions::default();
    let (stats, tracks) =
        crate::preview_prune(&db, dir.path(), &opts, &mut crate::Previewed::default()).unwrap();
    assert_eq!((stats.failed, stats.pruned), (2, 1));
    assert!(tracks[0].path.ends_with("gone.wav"));
    assert_eq!(tracks[0].reason, crate::PruneReason::Gone);
    let prune = ScanOptions {
        prune: true,
        ..opts
    };
    crate::revalidate_with(&db, dir.path(), &prune).unwrap();
    assert_eq!(db.list_tracks().unwrap().len(), 2);
}

/// #815, #816, #820: one line for a file, and the rest of what it holds is stored.
#[test]
fn metadata_that_cannot_be_read_is_left_out_and_logged() {
    log_capture::install();
    let tag = id3(&[(b"TPE1", 0x40, b"xx"), (b"TIT2", 0, b"\0Title")]);
    let flac = {
        let comments = b"\0\0\0\0\x02\0\0\0\x08\0\0\0ARTIST=\xE9\x0B\0\0\0TITLE=Title";
        let mut f = b"fLaC\0\0\0\x22".to_vec();
        f.extend([0; 34]);
        f.extend([
            6,
            0,
            0,
            2,
            0,
            0,
            0x84,
            0,
            0,
            u8::try_from(comments.len()).unwrap(),
        ]);
        f.extend_from_slice(comments);
        f.extend([0xFF, 0xF8, 0, 0]);
        f
    };
    let list = [
        &b"INFO"[..],
        &chunk(b"IART", b"\x83\x41"),
        &chunk(b"INAM", b"Title\0"),
    ]
    .concat();
    let cset = chunk(b"CSET", &[0xA4, 3, 0, 0, 0, 0, 0, 0]);
    let wav = riff(
        b"RIFF",
        &[fmt(), cset, chunk(b"LIST", &list), chunk(b"data", &[0; 4])],
    );
    let no_title = id3(&[(b"TPE1", 0x40, b"xx")]);
    for (name, bytes, why) in [
        (
            "a.mp3",
            [&tag[..], &MPEG].concat(),
            &["TPE1: it is encrypted"][..],
        ),
        ("b.wav", wav, &["IART: it is in code page 932"]),
        (
            "c.flac",
            flac.clone(),
            &["ARTIST: it is not UTF-8", "a picture (2 bytes)"],
        ),
        (
            "d.flac",
            [&no_title[..], &flac].concat(),
            &["ARTIST", "TPE1: it is encrypted"],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("partial-{name}");
        std::fs::write(dir.path().join(&name), &bytes).unwrap();
        let db = musefs_db::Db::open_in_memory().unwrap();
        let stats = crate::scan_directory(&db, dir.path()).unwrap();
        assert_eq!((stats.scanned, stats.failed), (1, 0), "{name}");
        let tags = db.get_tags(db.list_tracks().unwrap()[0].id).unwrap();
        let tags: Vec<_> = tags.iter().map(|t| (&*t.key, &*t.value)).collect();
        assert_eq!(tags, [("title", "Title")], "{name}");

        let logged = log_capture::messages_containing(&name);
        assert_eq!(logged.len(), 1, "{logged:?}");
        for why in why {
            assert!(logged[0].contains(why), "{logged:?}");
        }
        // A pass that writes no tags has nothing to say of them.
        let path = dir.path().join(&name);
        let touched = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(touched).unwrap();
        assert_eq!(crate::revalidate(&db, dir.path()).unwrap().updated, 1);
        assert_eq!(log_capture::messages_containing(&name).len(), 1);
    }
}

#[test]
fn a_file_read_whole_has_no_line() {
    let mut skipped = Skipped::default();
    assert_eq!(partial_metadata(Path::new("x.mp3"), &skipped), None);
    skipped.add(|| "TIT2: it is odd".to_string());
    let line = partial_metadata(Path::new("x.mp3"), &skipped).unwrap();
    assert!(
        line.starts_with("x.mp3: ") && line.ends_with(": TIT2: it is odd"),
        "{line}"
    );
}
