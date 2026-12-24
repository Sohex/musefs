//! Audio made of the very bytes musefs searches files for: tag openings, page
//! captures, frame headers, chunk names (#812). Samples stored uncompressed can hold
//! any of them, so none may be taken for what it looks like, nor cost a read anything.
//!
//! Compressed audio does not keep such bytes, which is why these files are built by
//! hand and not by an encoder.

mod common;

use musefs_core::{HeaderCache, Mode, read_at, scan_directory, scan_directory_full_oracle};
use musefs_db::{Db, Tag};
use musefs_format::fuzz_check::fixtures::{
    close_flac_frame, flac, flac_frame, id3v1_trailer, id3v24_text_tag, m4a, m4a_keyed_moov_last,
    ogg_flac, wav,
};
use musefs_format::ogg::page_test_support::lace_packet_pub;
use musefs_format::ogg::{parse_page, verify_page_crc};

/// The serial of [`ogg_flac`].
const SERIAL: u32 = 0x7777;
/// Pages in an Ogg file here, and frames in an MP3.
const PIECES: u32 = 24;

fn signatures() -> Vec<(&'static str, Vec<u8>)> {
    let page = lace_packet_pub(SERIAL, 9, false, 960, b"audio").0;
    let mut broken_page = page.clone();
    broken_page[22] ^= 1;
    let other_stream = lace_packet_pub(1, 0, true, 0, b"audio").0;
    let page_and_tag = [page.clone(), id3v1_trailer()].concat();
    let mut riff = wav(&[1, 2]);
    riff.truncate(44);
    vec![
        ("ID3v1", id3v1_trailer()),
        ("TAG", b"TAG".to_vec()),
        ("ID3v2", b"ID3\x04\0\0\0\0\0\x05".to_vec()),
        ("ID3v2 footer", b"3DI\x04\0\0\0\0\0\x05".to_vec()),
        ("a whole ID3v2 tag", id3v24_text_tag(&[("title", "Stale")])),
        ("APE", b"APETAGEX\xD0\x07\0\0\x20\0\0\0".to_vec()),
        ("Ogg capture", b"OggS".to_vec()),
        ("Ogg page opening", b"OggS\0\0".to_vec()),
        ("Ogg page", page),
        ("Ogg page with a wrong CRC", broken_page),
        ("Ogg page of another stream", other_stream),
        ("Ogg page and an ID3v1 tag", page_and_tag),
        ("FLAC marker", b"fLaC".to_vec()),
        ("FLAC frame header", flac_frame(0)[..6].to_vec()),
        ("FLAC frame", flac_frame(9)),
        ("MPEG frame header", vec![0xFF, 0xFB, 0x90, 0x00]),
        ("RIFF", riff),
        (
            "MP4 boxes",
            b"\0\0\0\x08moov\0\0\0\x08mdat\0\0\0\x08udta".to_vec(),
        ),
    ]
}

/// `len` bytes of `signature` over and over, one of them opening `from_end` before the
/// end: where a tag at the end of a file would.
fn filled(signature: &[u8], len: usize, from_end: usize) -> Vec<u8> {
    let skip = signature.len() - (len - from_end) % signature.len();
    let bytes = signature.iter().copied().cycle().skip(skip);
    bytes.take(len).collect()
}

/// Files of each format whose audio is `signature`: extension, file and audio.
fn files(signature: &[u8], from_end: usize) -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    let samples = filled(signature, 40_000, from_end);
    let pairs = samples.as_chunks::<2>().0;
    let pcm: Vec<i16> = pairs.iter().map(|&b| i16::from_le_bytes(b)).collect();

    // The frame's own CRC takes the last two bytes.
    let inside = filled(signature, 40_000, from_end.saturating_sub(2));
    let frame = close_flac_frame([&flac_frame(0)[..6], &inside].concat());

    // The last frame is noise: its tail would be an ID3v1 tag, not one's lookalike.
    let mpeg = |body: &[u8]| [&[0xFF, 0xFB, 0x90, 0x00][..], body].concat();
    let mut mp3 = mpeg(&filled(signature, 413, from_end)).repeat(PIECES as usize);
    mp3.extend(mpeg(&[0xAB; 413]));

    let mut ogg = ogg_flac();
    let mut at = 0;
    let mut next = 0;
    while at < ogg.len() {
        let page = parse_page(&ogg, at).unwrap();
        next = page.seq;
        if page.granule == 960 {
            break;
        }
        at += page.total_len();
    }
    ogg.truncate(at);
    let packet = filled(signature, 9_000, from_end);
    let pages: Vec<u8> = (next..next + PIECES)
        .flat_map(|seq| lace_packet_pub(SERIAL, seq, false, 960, &packet).0)
        .collect();
    ogg.extend_from_slice(&pages);

    vec![
        ("wav", wav(&pcm), samples.clone()),
        ("flac", flac(&frame), frame),
        ("m4a", m4a(&samples), samples.clone()),
        ("m4a", m4a_keyed_moov_last(&samples), samples),
        ("mp3", mp3.clone(), mp3),
        ("oga", ogg, pages),
    ]
}

/// What the pages in `stream` carry. Each is whole and valid, and follows the last.
fn payloads(stream: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut last = None;
    while at < stream.len() {
        let page = parse_page(stream, at).unwrap();
        let end = at + page.total_len();
        assert!(verify_page_crc(&stream[at..end]).unwrap());
        assert!(last.is_none_or(|last| page.seq == last + 1));
        last = Some(page.seq);
        out.extend_from_slice(&stream[at + page.header_len..end]);
        at = end;
    }
    out
}

/// Scan `file`, whose audio is `audio`, retag it, and read it whole and from all over.
fn check(ext: &str, file: &[u8], audio: &[u8], what: &str) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(format!("a.{ext}")), file).unwrap();
    let bounds = |db: &Db| {
        let tracks = db.list_tracks().unwrap();
        assert_eq!(tracks.len(), 1, "{what}: scans");
        let bounds = &tracks[0].bounds;
        let place = (bounds.audio_offset(), bounds.audio_length());
        (tracks[0].id, place)
    };
    let whole = Db::open_in_memory().unwrap();
    scan_directory_full_oracle(&whole, dir.path()).unwrap();
    let db = Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let (id, (offset, length)) = bounds(&db);
    assert_eq!(
        bounds(&whole).1,
        (offset, length),
        "{what}: the probes agree"
    );
    let end = usize::try_from(offset + length).unwrap();
    let stored = &file[usize::try_from(offset).unwrap()..end];
    assert!(stored == audio, "{what}: audio is {offset}+{length}");

    // Long enough for a renumbered Ogg: its header takes more pages than it did.
    let title = "New title".repeat(9_000);
    db.replace_tags(id, &[Tag::new("title", &title, 0)])
        .unwrap();
    let resolved = HeaderCache::new(Mode::Synthesis).resolve(&db, id).unwrap();
    let served = read_at(&resolved, &db, 0, resolved.total_len).unwrap();
    let tail = &served[served.len() - audio.len()..];
    if ext == "oga" {
        assert!(tail != audio, "{what}: not renumbered");
        assert!(payloads(tail) == payloads(audio), "{what}: audio differs");
    } else {
        assert!(tail == audio, "{what}: audio differs");
    }

    // A file resolved afresh remembers no page, so each of these searches for one.
    let total = resolved.total_len;
    for at in (total - audio.len() as u64..total).step_by(audio.len() / 7 + 1) {
        let cold = HeaderCache::new(Mode::Synthesis).resolve(&db, id).unwrap();
        let read = read_at(&cold, &db, at, 700).unwrap();
        let from = usize::try_from(at).unwrap();
        let to = served.len().min(from + 700);
        assert!(read == served[from..to], "{what}: a read at {at} differs");
    }
}

/// Every signature in files of `format`, which are tagged in front too if `behind_id3`.
fn check_format(format: &str, behind_id3: bool) {
    for (name, signature) in signatures() {
        // Where each tag would open, and with a whole signature at the end.
        for from_end in [128, 32, 10, signature.len()] {
            for (ext, file, audio) in files(&signature, from_end) {
                if ext != format {
                    continue;
                }
                let what = format!("{name} in {ext}, {from_end} from the end");
                // An encoder that compressed it would leave nothing to test.
                let held = audio.windows(signature.len()).filter(|w| *w == signature);
                assert!(held.count() > 20, "{what}: not in the file");
                check(ext, &file, &audio, &what);
                if behind_id3 {
                    // Which is what lets a tag at the other end be looked for.
                    let front = id3v24_text_tag(&[("title", "Stale")]);
                    let tagged = [front, file].concat();
                    check(ext, &tagged, &audio, &format!("{what}, tagged"));
                }
            }
        }
    }
}

#[test]
fn wav_audio_that_looks_like_metadata_is_audio() {
    check_format("wav", true);
}

#[test]
fn flac_audio_that_looks_like_metadata_is_audio() {
    check_format("flac", true);
}

#[test]
fn m4a_audio_that_looks_like_metadata_is_audio() {
    check_format("m4a", false);
}

#[test]
fn mp3_audio_that_looks_like_metadata_is_audio() {
    check_format("mp3", true);
}

#[test]
fn ogg_audio_that_looks_like_metadata_is_audio() {
    check_format("oga", true);
}
