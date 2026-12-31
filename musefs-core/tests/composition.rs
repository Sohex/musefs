//! Files whose metadata lives in several representations at once (#777).
//!
//! A format can allow two homes for one value: two ID3v2 tags, a Vorbis comment
//! and a leading ID3 tag, INFO and an `id3 ` chunk, `ilst` and keyed metadata.
//! Each works alone, and a file holding both round-trips "fine" while it keeps
//! both, because nothing edits one and looks for the old value in the other.
//!
//! So every fixture here declares what the store must hold and which values lose,
//! and [`check`] then edits each key and each class of metadata in turn. After
//! every edit no superseded value may be left anywhere in the served file, the
//! served file must scan back to the edited store, and the audio must be
//! untouched. A new representation adds a fixture, not a test of its own.
//!
//! [`emit_composition_fixtures`] writes the edited files out for mutagen to read
//! (`tests/interop/test_composition.py`).

use std::path::Path;

use musefs_core::{HeaderCache, Mode, read_at, scan_directory};
use musefs_db::{BinaryTag, Db, NewArt, Tag, TrackArt};
use musefs_format::fuzz_check::fixtures::{MP3_FIXTURE_AUDIO, ape_tag};

type Rows = Vec<(String, String)>;

struct Fixture {
    name: String,
    ext: &'static str,
    file: Vec<u8>,
    audio: Vec<u8>,
    /// Every text row the scan must store, by key, values in order.
    rows: Rows,
    /// The binary rows' keys, in order.
    binary: Vec<&'static str>,
    /// Each picture's type, description and bytes, in order.
    pictures: Vec<(u32, &'static str, Vec<u8>)>,
    /// Values another representation overrides. They reach neither the store
    /// nor any served file.
    losers: Vec<&'static str>,
}

/// What a store holds for its one track.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Contents {
    rows: Rows,
    binary: Vec<(String, Vec<u8>)>,
    pictures: Vec<(u32, String, Vec<u8>)>,
    structural: Vec<(String, Vec<u8>)>,
}

/// Rows with keys lowercased, as a format may respell them, and grouped by key. The
/// sort is stable, so a key's values keep their order; where two spellings share a
/// key, the lowercase one, which a built-in field is stored under, comes first.
fn normalized(rows: impl IntoIterator<Item = (String, String)>) -> Rows {
    let mut rows: Rows = rows.into_iter().collect();
    rows.sort_by_key(|(k, _)| (k.to_lowercase(), *k != k.to_lowercase()));
    for (key, _) in &mut rows {
        *key = key.to_lowercase();
    }
    rows
}

fn rows(pairs: &[(&str, &str)]) -> Rows {
    normalized(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
    )
}

/// Scan `bytes` as the only file of a library.
fn scan(bytes: &[u8], ext: &str, context: &str) -> (tempfile::TempDir, Db, i64) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(format!("a.{ext}")), bytes).unwrap();
    let db = Db::open_in_memory().unwrap();
    let stats = scan_directory(&db, dir.path()).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0), "{context}: scans");
    let id = db.list_tracks().unwrap()[0].id;
    (dir, db, id)
}

/// The text rows under their keys as stored, which is how a writer edits them:
/// `id3:COMM:eng:` names a frame, and its lowercase does not.
fn stored_rows(db: &Db, id: i64) -> Rows {
    let tags = db.get_tags(id).unwrap();
    tags.into_iter().map(|t| (t.key, t.value)).collect()
}

fn contents(db: &Db, id: i64) -> Contents {
    let mut binary: Vec<(String, Vec<u8>)> = db
        .get_binary_tags(id)
        .unwrap()
        .into_iter()
        .map(|b| {
            let len = usize::try_from(b.byte_len).unwrap();
            let payload = db.read_binary_tag_chunk(b.rowid, 0, len).unwrap();
            (b.key, payload)
        })
        .collect();
    binary.sort();
    Contents {
        rows: normalized(stored_rows(db, id)),
        binary,
        pictures: db
            .get_track_art(id)
            .unwrap()
            .into_iter()
            .map(|a| {
                let data = db.get_art(a.art_id).unwrap().unwrap().data;
                (a.picture_type, a.description, data)
            })
            .collect(),
        structural: db
            .get_structural_blocks(id)
            .unwrap()
            .into_iter()
            .map(|b| (b.kind, b.body))
            .collect(),
    }
}

fn serve(db: &Db, id: i64) -> Vec<u8> {
    let resolved = HeaderCache::new(Mode::Synthesis).resolve(db, id).unwrap();
    read_at(&resolved, db, 0, resolved.total_len).unwrap()
}

fn set_rows(db: &Db, id: i64, rows: &Rows) {
    let mut tags: Vec<Tag> = Vec::new();
    for (key, value) in rows {
        let ordinal = tags.iter().filter(|t| t.key == *key).count() as u64;
        tags.push(Tag::new(key, value, ordinal));
    }
    db.replace_tags(id, &tags).unwrap();
}

/// Is `value` anywhere in `bytes`, as UTF-8 or as either order of UTF-16?
fn holds(bytes: &[u8], value: &[u8]) -> bool {
    let wide = |order: fn(u16) -> [u8; 2]| -> Vec<u8> {
        value.iter().flat_map(|&b| order(u16::from(b))).collect()
    };
    [
        value.to_vec(),
        wide(u16::to_le_bytes),
        wide(u16::to_be_bytes),
    ]
    .iter()
    .any(|needle| bytes.windows(needle.len()).any(|w| w == needle))
}

/// A replacement for `value` of the same kind: a number stays a small number, so
/// the slots only a number fits (`POPM`, `trkn`, `tmpo`) can carry it.
fn replacement(value: &str) -> String {
    if is_searchable(value) {
        "Edited Value".to_string()
    } else if value == "1" {
        "0".to_string()
    } else {
        "9".to_string()
    }
}

/// Is `value` distinctive enough that finding its bytes means it survived? A
/// number or a date is not: `9` turns up in any file.
fn is_searchable(value: &str) -> bool {
    !value
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'/' | b'-'))
}

/// The four bytes each `stco` chunk offset points at, across every track.
fn chunk_targets(file: &[u8]) -> Vec<Vec<u8>> {
    file.windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"stco")
        .map(|(at, _)| {
            let entry: [u8; 4] = file[at + 12..at + 16].try_into().unwrap();
            let chunk = usize::try_from(u32::from_be_bytes(entry)).unwrap();
            file[chunk..chunk + 4].to_vec()
        })
        .collect()
}

/// Serve the store in `db`, and hold the served file to the oracle: none of
/// `gone` is in it, it scans back to exactly `db`'s contents, and its audio is
/// the source's.
fn check_served(f: &Fixture, db: &Db, id: i64, gone: &[Vec<u8>], step: &str) {
    let context = format!("{}: {step}", f.name);
    let served = serve(db, id);
    let (_dir, again, again_id) = scan(&served, f.ext, &context);
    let mut scanned = contents(&again, again_id);
    if f.ext == "opus" {
        // Serving pads a description to suit the base64 after it.
        for (_, description, _) in &mut scanned.pictures {
            description.truncate(description.trim_end().len());
        }
    }
    assert_eq!(
        scanned,
        contents(db, id),
        "{context}: the served file scans back to the store"
    );

    let bounds = again.list_tracks().unwrap()[0].bounds;
    let from = usize::try_from(bounds.audio_offset()).unwrap();
    let to = from + usize::try_from(bounds.audio_length()).unwrap();
    let audio = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        if f.ext == "opus" {
            mask_renumbering(&mut bytes);
        }
        bytes
    };
    assert_eq!(
        audio(&served[from..to]),
        audio(&f.audio),
        "{context}: audio"
    );
    if f.ext == "m4a" {
        assert_eq!(
            chunk_targets(&served),
            chunk_targets(&f.file),
            "{context}: every track's chunks are where its offsets point"
        );
    }

    let metadata = [&served[..from], &served[to..]].concat();
    for value in f.losers.iter().map(|l| l.as_bytes()) {
        assert!(
            !holds(&metadata, value),
            "{context}: overridden {:?} is still in the served file",
            String::from_utf8_lossy(value)
        );
    }
    for value in gone {
        assert!(
            !holds(&metadata, value),
            "{context}: stale {:?} is still in the served file",
            String::from_utf8_lossy(value)
        );
    }
}

/// Blank what serving an Ogg page changes: its sequence number and CRC.
fn mask_renumbering(pages: &mut [u8]) {
    let mut at = 0;
    while at < pages.len() {
        assert!(pages[at..].starts_with(b"OggS"), "no page at {at}");
        pages[at + 18..at + 26].fill(0);
        let segments = usize::from(pages[at + 26]);
        let table = &pages[at + 27..at + 27 + segments];
        let payload: usize = table.iter().map(|&b| usize::from(b)).sum();
        at += 27 + segments + payload;
    }
}

fn stale(rows: &[(String, String)]) -> Vec<Vec<u8>> {
    rows.iter()
        .filter(|(_, v)| is_searchable(v))
        .map(|(_, v)| v.clone().into_bytes())
        .collect()
}

fn link_one_picture(db: &Db, id: i64, data: &[u8]) {
    let art_id = db
        .upsert_art(&NewArt {
            data: data.to_vec(),
        })
        .unwrap();
    let link = TrackArt {
        art_id,
        picture_type: 3,
        description: String::new(),
        mime: "image/png".to_string(),
        width: None,
        height: None,
        depth: 0,
        colors: 0,
        ordinal: 0,
    };
    db.set_track_art(id, &[link]).unwrap();
}

/// The shared oracle: see the module documentation.
fn check(f: &Fixture) {
    let (_dir, db, id) = scan(&f.file, f.ext, &f.name);
    let scanned = contents(&db, id);
    assert_eq!(scanned.rows, normalized(f.rows.clone()), "{}: rows", f.name);
    let keys: Vec<&str> = scanned.binary.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, f.binary, "{}: binary rows", f.name);
    let pictures: Vec<(u32, &str, Vec<u8>)> = scanned
        .pictures
        .iter()
        .map(|(t, d, data)| (*t, d.as_str(), data.clone()))
        .collect();
    assert_eq!(pictures, f.pictures, "{}: pictures", f.name);
    check_served(f, &db, id, &[], "unedited");

    // One text key at a time.
    let stored = stored_rows(&db, id);
    let mut keys: Vec<&String> = stored.iter().map(|(k, _)| k).collect();
    keys.dedup();
    for key in keys {
        let (_dir, db, id) = scan(&f.file, f.ext, &f.name);
        let (old, mut edited): (Rows, Rows) = stored.iter().cloned().partition(|(k, _)| k == key);
        edited.push((key.clone(), replacement(&old[0].1)));
        set_rows(&db, id, &edited);
        assert_eq!(contents(&db, id).binary, scanned.binary);
        check_served(f, &db, id, &stale(&old), &format!("edit {key}"));
    }

    // One class at a time. `check_served` compares all of them, so each edit
    // also proves the other two survive byte for byte.
    let (_dir, db, id) = scan(&f.file, f.ext, &f.name);
    db.replace_tags(id, &[]).unwrap();
    check_served(f, &db, id, &stale(&scanned.rows), "remove all text");

    let (_dir, db, id) = scan(&f.file, f.ext, &f.name);
    link_one_picture(&db, id, b"\x89PNG\r\n\x1a\nedited picture");
    let old: Vec<Vec<u8>> = scanned.pictures.iter().map(|p| p.2.clone()).collect();
    check_served(f, &db, id, &old, "replace the pictures");

    let (_dir, db, id) = scan(&f.file, f.ext, &f.name);
    db.set_track_art(id, &[]).unwrap();
    check_served(f, &db, id, &old, "remove the pictures");

    let (_dir, db, id) = scan(&f.file, f.ext, &f.name);
    db.set_binary_tags(id, &[]).unwrap();
    let old: Vec<Vec<u8>> = scanned.binary.iter().map(|b| b.1.clone()).collect();
    check_served(f, &db, id, &old, "remove the binary tags");

    if let Some((key, payload)) = scanned.binary.first() {
        let (_dir, db, id) = scan(&f.file, f.ext, &f.name);
        let mut edited = payload.clone();
        edited.extend_from_slice(b" edited");
        let rest = scanned.binary[1..].iter().cloned();
        let tags: Vec<BinaryTag> = std::iter::once((key.clone(), edited))
            .chain(rest)
            .enumerate()
            .map(|(i, (key, payload))| BinaryTag {
                key,
                payload,
                ordinal: i as u64,
            })
            .collect();
        db.set_binary_tags(id, &tags).unwrap();
        check_served(f, &db, id, &[], "edit a binary tag");
    }
}

// ── ID3 ─────────────────────────────────────────────────────────────────────

fn syncsafe(n: usize) -> [u8; 4] {
    let n = u32::try_from(n).unwrap();
    [21, 14, 7, 0].map(|shift| ((n >> shift) & 0x7F) as u8)
}

type Frame = (&'static [u8; 4], Vec<u8>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id3 {
    /// v2.3, which always updates the tags before it.
    V23,
    /// v2.4 without the update flag, which replaces them.
    V24,
    /// v2.4 with it.
    V24Update,
}

fn id3(version: Id3, frames: &[Frame]) -> Vec<u8> {
    let mut body = Vec::new();
    if version == Id3::V24Update {
        body.extend_from_slice(&[0, 0, 0, 6, 0x01, 0x40]);
    }
    for (id, data) in frames {
        body.extend_from_slice(*id);
        body.extend_from_slice(&match version {
            Id3::V23 => u32::try_from(data.len()).unwrap().to_be_bytes(),
            _ => syncsafe(data.len()),
        });
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(data);
    }
    let (major, flags) = match version {
        Id3::V23 => (3, 0),
        Id3::V24 => (4, 0),
        Id3::V24Update => (4, 0x40),
    };
    let mut tag = vec![b'I', b'D', b'3', major, 0, flags];
    tag.extend_from_slice(&syncsafe(body.len()));
    tag.extend(body);
    tag
}

/// `tag` as an appended tag, with a footer (ID3v2.4 structure §3.4).
fn appended(mut tag: Vec<u8>) -> Vec<u8> {
    tag[5] |= 0x10;
    let header = tag[3..10].to_vec();
    tag.extend_from_slice(b"3DI");
    tag.extend_from_slice(&header);
    tag
}

/// Fields of a frame body joined by the NUL that terminates each but the last,
/// after `lead`: the encoding byte, and a language where the frame has one.
fn fields(lead: &[u8], parts: &[&str]) -> Vec<u8> {
    [lead, parts.join("\0").as_bytes()].concat()
}

fn text(id: &'static [u8; 4], value: &str) -> Frame {
    (id, fields(&[0], &[value]))
}

fn txxx(description: &str, value: &str) -> Frame {
    (b"TXXX", fields(&[0], &[description, value]))
}

fn comm(lang: &str, description: &str, value: &str) -> Frame {
    let lead = [&[0], lang.as_bytes()].concat();
    (b"COMM", fields(&lead, &[description, value]))
}

fn uslt(lang: &str, value: &str) -> Frame {
    let lead = [&[0], lang.as_bytes()].concat();
    (b"USLT", fields(&lead, &["", value]))
}

fn apic(picture_type: u8, description: &str, data: &[u8]) -> Frame {
    let mut body = b"\0image/png\0".to_vec();
    body.push(picture_type);
    body.extend_from_slice(description.as_bytes());
    body.push(0);
    body.extend_from_slice(data);
    (b"APIC", body)
}

fn png(label: &str) -> Vec<u8> {
    [b"\x89PNG\r\n\x1a\n", label.as_bytes()].concat()
}

/// One of everything the ID3 reader treats differently, with a `TXXX` named like
/// the opaque frame beside it so text and binary rows share a key.
fn torture_frames() -> Vec<Frame> {
    vec![
        text(b"TIT2", "First Title"),
        text(b"TPE1", "Artist One\0Artist Two"),
        text(b"TALB", "First Album"),
        text(b"TRCK", "3/12"),
        text(b"TSSE", "Some Encoder"),
        txxx("CATALOGNUMBER", "CAT-001"),
        txxx("PRIV", "Text Named PRIV"),
        txxx("MusicBrainz Album Id", "album-mbid"),
        // As Picard writes a track with two artists.
        txxx("MusicBrainz Artist Id", "artist-mbid-one\0artist-mbid-two"),
        comm("eng", "multi", "Comment One\0Comment Two"),
        comm("eng", "", "English Comment"),
        comm("XXX", "", "Plain Comment"),
        comm("eng", "note", "Described Comment"),
        uslt("deu", "Deutscher Text"),
        (b"POPM", b"tagger@example\0\xC8\0\0\0\x07".to_vec()),
        (b"UFID", b"http://musicbrainz.org\0recording-mbid".to_vec()),
        (b"PRIV", b"owner@example\0opaque payload".to_vec()),
        apic(3, "front", &png("shared image")),
        apic(4, "back", &png("shared image")),
    ]
}

fn torture_rows() -> Rows {
    rows(&[
        ("title", "First Title"),
        ("artist", "Artist One"),
        ("artist", "Artist Two"),
        ("album", "First Album"),
        ("tracknumber", "3/12"),
        ("TSSE", "Some Encoder"),
        ("CATALOGNUMBER", "CAT-001"),
        ("PRIV", "Text Named PRIV"),
        ("musicbrainz_albumid", "album-mbid"),
        ("musicbrainz_artistid", "artist-mbid-one"),
        ("musicbrainz_artistid", "artist-mbid-two"),
        ("id3:COMM:eng:multi", "Comment One"),
        ("id3:COMM:eng:multi", "Comment Two"),
        ("id3:COMM:eng:", "English Comment"),
        ("comment", "Plain Comment"),
        ("id3:COMM:eng:note", "Described Comment"),
        ("id3:USLT:deu:", "Deutscher Text"),
        ("rating", "200"),
        ("playcount", "7"),
        ("musicbrainz_trackid", "recording-mbid"),
    ])
}

fn torture_pictures() -> Vec<(u32, &'static str, Vec<u8>)> {
    vec![
        (3, "front", png("shared image")),
        (4, "back", png("shared image")),
    ]
}

fn override_row(rows: &mut Rows, key: &str, value: &str) {
    rows.retain(|(k, _)| k != key);
    rows.push((key.to_string(), value.to_string()));
}

/// The torture tag alone, and with every combination of a second leading tag, an
/// appended tag and an ID3v1 trailer.
fn mp3_fixtures() -> Vec<Fixture> {
    let mut all = Vec::new();
    for (second, back, v1) in (0..8u8).map(|n| (n & 1 != 0, n & 2 != 0, n & 4 != 0)) {
        let mut rows = torture_rows();
        let mut losers = Vec::new();
        let mut file = id3(Id3::V24, &torture_frames());
        if second {
            file.extend(id3(
                Id3::V23,
                &[
                    text(b"TIT2", "Second Title"),
                    text(b"TCOM", "Second Composer"),
                ],
            ));
            override_row(&mut rows, "title", "Second Title");
            override_row(&mut rows, "composer", "Second Composer");
            losers.push("First Title");
        }
        file.extend_from_slice(MP3_FIXTURE_AUDIO);
        if back {
            file.extend(appended(id3(
                Id3::V24Update,
                &[
                    text(b"TALB", "Appended Album"),
                    text(b"TCOM", "Appended Composer"),
                ],
            )));
            override_row(&mut rows, "album", "Appended Album");
            override_row(&mut rows, "composer", "Appended Composer");
            losers.push("First Album");
            if second {
                losers.push("Second Composer");
            }
        }
        if v1 {
            let mut trailer = b"TAGId3v1 Title".to_vec();
            trailer.resize(128, 0);
            file.extend_from_slice(&trailer);
            losers.push("Id3v1 Title");
        }
        all.push(Fixture {
            name: format!("mp3 (second tag {second}, appended {back}, ID3v1 {v1})"),
            ext: "mp3",
            file,
            audio: MP3_FIXTURE_AUDIO.to_vec(),
            rows,
            binary: vec!["PRIV"],
            pictures: torture_pictures(),
            losers,
        });
    }
    all
}

/// Two whole MPEG-1 layer III frames, 128 kbit/s at 44.1 kHz: 417 bytes each.
fn mpeg_frames() -> Vec<u8> {
    let frame = [&[0xFF, 0xFB, 0x90, 0x00][..], &[0xAB; 413]].concat();
    frame.repeat(2)
}

/// Padding and an APE tag between two ID3 tags and the audio (#808).
fn mp3_with_padding_and_an_ape_tag() -> Fixture {
    let mut rows = torture_rows();
    override_row(&mut rows, "title", "Second Title");
    Fixture {
        name: "mp3 (padding and an APE tag in front)".to_string(),
        ext: "mp3",
        file: [
            id3(Id3::V24, &torture_frames()),
            vec![0; 700],
            ape_tag("Title", "Ape Title"),
            id3(Id3::V23, &[text(b"TIT2", "Second Title")]),
            vec![0; 5],
            mpeg_frames(),
        ]
        .concat(),
        audio: mpeg_frames(),
        rows,
        binary: vec!["PRIV"],
        pictures: torture_pictures(),
        losers: vec!["First Title", "Ape Title"],
    }
}

/// `TXXX` frames named after keys a built-in frame owns, each ahead of that frame
/// (#774), and one with no name at all.
fn colliding_frames() -> Vec<Frame> {
    vec![
        txxx("rating", "Five Stars\x00100"),
        txxx("RATING", "Rated Elsewhere"),
        txxx("playcount", "Played Often"),
        txxx("musicbrainz_trackid", "custom-mbid"),
        txxx("MUSICBRAINZ_TRACKID", "mbid-elsewhere"),
        txxx("title", "Custom Title"),
        txxx("", "Undescribed Value"),
        text(b"TIT2", "Frame Title"),
        (b"POPM", b"tagger@example\0\xC8\0\0\0\x07".to_vec()),
        (b"UFID", b"http://musicbrainz.org\0recording-mbid".to_vec()),
    ]
}

fn colliding_rows() -> Rows {
    rows(&[
        ("rating", "200"),
        ("rating", "Five Stars"),
        ("rating", "100"),
        ("RATING", "Rated Elsewhere"),
        ("playcount", "7"),
        ("playcount", "Played Often"),
        ("musicbrainz_trackid", "recording-mbid"),
        ("musicbrainz_trackid", "custom-mbid"),
        ("MUSICBRAINZ_TRACKID", "mbid-elsewhere"),
        ("title", "Frame Title"),
        ("title", "Custom Title"),
        ("id3:TXXX:", "Undescribed Value"),
    ])
}

fn mp3_collisions() -> Fixture {
    Fixture {
        name: "mp3 (TXXX named after built-in frames)".to_string(),
        ext: "mp3",
        file: [
            id3(Id3::V24, &colliding_frames()),
            MP3_FIXTURE_AUDIO.to_vec(),
        ]
        .concat(),
        audio: MP3_FIXTURE_AUDIO.to_vec(),
        rows: colliding_rows(),
        binary: vec![],
        pictures: vec![],
        losers: vec![],
    }
}

#[test]
fn txxx_named_after_built_in_frames() {
    check(&mp3_collisions());
    check(&wav_collisions());
}

#[test]
fn mp3_id3_layouts() {
    check(&mp3_with_padding_and_an_ape_tag());
    for f in mp3_fixtures() {
        check(&f);
    }
}

// ── FLAC ────────────────────────────────────────────────────────────────────

fn flac_block(kind: u8, last: bool, body: &[u8]) -> Vec<u8> {
    let mut out = vec![kind | if last { 0x80 } else { 0 }];
    out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes()[1..]);
    out.extend_from_slice(body);
    out
}

fn vorbis_comments(comments: &[&str]) -> Vec<u8> {
    let len = |n: usize| u32::try_from(n).unwrap().to_le_bytes();
    let mut out = [&len(4)[..], b"test", &len(comments.len())].concat();
    for c in comments {
        out.extend_from_slice(&len(c.len()));
        out.extend_from_slice(c.as_bytes());
    }
    out
}

fn flac_picture(picture_type: u32, description: &str, data: &[u8]) -> Vec<u8> {
    let len = |n: usize| u32::try_from(n).unwrap().to_be_bytes();
    let mut out = picture_type.to_be_bytes().to_vec();
    out.extend_from_slice(&len(9));
    out.extend_from_slice(b"image/png");
    out.extend_from_slice(&len(description.len()));
    out.extend_from_slice(description.as_bytes());
    out.extend_from_slice(&[0; 16]);
    out.extend_from_slice(&len(data.len()));
    out.extend_from_slice(data);
    out
}

/// Three leading ID3 tags in front of a FLAC holding every block musefs keeps.
/// Text and art that only tags 2 and 3 carry are the fallback; what the FLAC
/// defines itself wins over all three.
fn flac_fixture(native_pictures: bool) -> Fixture {
    let mut file = [
        id3(
            Id3::V23,
            &[
                text(b"TIT2", "Id3 Title"),
                text(b"TPE1", "First Fallback Artist"),
            ],
        ),
        id3(
            Id3::V23,
            &[
                text(b"TPE1", "Second Fallback Artist"),
                text(b"TCOM", "Second Fallback Composer"),
                apic(3, "tag two", &png("id3 picture two")),
            ],
        ),
        id3(
            Id3::V23,
            &[
                text(b"TALB", "Third Fallback Album"),
                comm("eng", "", "Id3 Comment"),
                uslt("eng", "Id3 Lyrics"),
                comm("eng", "iTunNORM", "Described Comment"),
                apic(4, "tag three", &png("id3 picture three")),
            ],
        ),
    ]
    .concat();
    let mut streaminfo = vec![0u8; 34];
    streaminfo[..4].copy_from_slice(&[0x10, 0, 0x10, 0]);
    streaminfo[10..14].copy_from_slice(&[0x0A, 0xC4, 0x42, 0xF0]);
    let mut blocks = vec![
        (0, streaminfo),
        (3, vec![0x11; 18]),
        (2, b"testapplication data".to_vec()),
        (5, [&[b'7'; 128][..], &[0; 268]].concat()), // a catalogue number, no tracks
        (
            4,
            vorbis_comments(&[
                "TITLE=Native Title",
                "COMMENT=Native Comment",
                "APPLICATION=Text Named APPLICATION",
                "LABEL=Native Label",
            ]),
        ),
    ];
    if native_pictures {
        blocks.push((6, flac_picture(3, "front", &png("shared image"))));
        blocks.push((6, flac_picture(5, "leaflet", &png("shared image"))));
    }
    file.extend_from_slice(b"fLaC");
    let last = blocks.len() - 1;
    for (i, (kind, body)) in blocks.iter().enumerate() {
        file.extend(flac_block(*kind, i == last, body));
    }
    let audio = [&[0xFF, 0xF8][..], &[0xAB; 512]].concat();
    file.extend_from_slice(&audio);

    let mut losers = vec!["Id3 Title", "First Fallback Artist", "Id3 Comment"];
    if native_pictures {
        losers.extend(["id3 picture two", "id3 picture three"]);
    }
    Fixture {
        name: format!("flac (native pictures {native_pictures})"),
        ext: "flac",
        file,
        audio,
        rows: rows(&[
            ("title", "Native Title"),
            ("comment", "Native Comment"),
            ("APPLICATION", "Text Named APPLICATION"),
            ("LABEL", "Native Label"),
            ("artist", "Second Fallback Artist"),
            ("composer", "Second Fallback Composer"),
            ("album", "Third Fallback Album"),
            ("lyrics", "Id3 Lyrics"),
            ("id3:COMM:eng:iTunNORM", "Described Comment"),
        ]),
        binary: vec!["APPLICATION", "CUESHEET"],
        pictures: if native_pictures {
            vec![
                (3, "front", png("shared image")),
                (5, "leaflet", png("shared image")),
            ]
        } else {
            vec![
                (3, "tag two", png("id3 picture two")),
                (4, "tag three", png("id3 picture three")),
            ]
        },
        losers,
    }
}

#[test]
fn flac_with_leading_id3_tags() {
    check(&flac_fixture(true));
    check(&flac_fixture(false));
}

// ── WAV ─────────────────────────────────────────────────────────────────────

fn riff_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    out
}

fn info_list(items: &[(&[u8; 4], &str)]) -> Vec<u8> {
    let mut body = b"INFO".to_vec();
    for (id, value) in items {
        body.extend(riff_chunk(id, format!("{value}\0").as_bytes()));
    }
    riff_chunk(b"LIST", &body)
}

/// The `fmt ` chunk of 16-bit mono PCM.
fn wav_format() -> Vec<u8> {
    let mut format = Vec::new();
    for field in [1u16, 1] {
        format.extend_from_slice(&field.to_le_bytes());
    }
    for field in [44_100u32, 88_200] {
        format.extend_from_slice(&field.to_le_bytes());
    }
    for field in [2u16, 16] {
        format.extend_from_slice(&field.to_le_bytes());
    }
    riff_chunk(b"fmt ", &format)
}

/// The colliding frames in a WAV's `id3 ` chunk, beside an INFO title they beat.
fn wav_collisions() -> Fixture {
    let audio = vec![7; 64];
    let body = [
        b"WAVE".to_vec(),
        wav_format(),
        info_list(&[(b"INAM", "Info Title")]),
        riff_chunk(b"id3 ", &id3(Id3::V24, &colliding_frames())),
        riff_chunk(b"data", &audio),
    ]
    .concat();
    Fixture {
        name: "wav (TXXX named after built-in frames)".to_string(),
        ext: "wav",
        file: riff_chunk(b"RIFF", &body),
        audio,
        rows: colliding_rows(),
        binary: vec![],
        pictures: vec![],
        losers: vec!["Info Title"],
    }
}

/// An `adtl` list ahead of two INFO lists, and the ID3 torture tag. INFO and ID3
/// disagree on `title`, the two INFO lists on `genre`.
fn wav_fixture() -> Fixture {
    let audio: Vec<u8> = (0..=255).collect();
    let labels = [&b"adtl"[..], &riff_chunk(b"labl", b"\x01\0\0\0cue label\0")].concat();
    let body = [
        b"WAVE".to_vec(),
        wav_format(),
        riff_chunk(b"LIST", &labels),
        info_list(&[
            (b"INAM", "Info Title"),
            (b"IGNR", "First Info Genre"),
            (b"ICRD", "1999-12-31"),
        ]),
        riff_chunk(b"data", &audio),
        info_list(&[(b"IGNR", "Second Info Genre")]),
        riff_chunk(b"id3 ", &id3(Id3::V24, &torture_frames())),
    ]
    .concat();
    let mut rows = torture_rows();
    override_row(&mut rows, "genre", "Second Info Genre");
    override_row(&mut rows, "date", "1999-12-31");
    Fixture {
        name: "wav".to_string(),
        ext: "wav",
        file: riff_chunk(b"RIFF", &body),
        audio,
        rows,
        binary: vec!["PRIV"],
        pictures: torture_pictures(),
        losers: vec!["Info Title", "First Info Genre"],
    }
}

/// ID3 tags in front of a WAV (#809), and one behind it. The WAV's own metadata wins,
/// and theirs fills in the rest, binary frames included.
fn wav_with_leading_id3_tags() -> Fixture {
    let audio = vec![7; 64];
    let body = [
        b"WAVE".to_vec(),
        wav_format(),
        info_list(&[(b"IART", "Info Artist")]),
        riff_chunk(b"data", &audio),
        riff_chunk(b"id3 ", &id3(Id3::V24, &[text(b"TIT2", "Chunk Title")])),
    ]
    .concat();
    let mut rows = torture_rows();
    override_row(&mut rows, "title", "Chunk Title");
    override_row(&mut rows, "artist", "Info Artist");
    override_row(&mut rows, "album", "Second Album");
    let mut trailer = b"TAGId3v1 Title".to_vec();
    trailer.resize(128, 0);
    Fixture {
        name: "wav (ID3 tags in front)".to_string(),
        ext: "wav",
        file: [
            id3(Id3::V24, &torture_frames()),
            id3(Id3::V23, &[text(b"TALB", "Second Album")]),
            riff_chunk(b"RIFF", &body),
            trailer,
        ]
        .concat(),
        audio,
        rows,
        binary: vec!["PRIV"],
        pictures: torture_pictures(),
        losers: vec![
            "First Title",
            "Artist One",
            "Artist Two",
            "First Album",
            "Id3v1 Title",
        ],
    }
}

#[test]
fn wav_with_info_lists_and_an_id3_chunk() {
    check(&wav_fixture());
    check(&wav_with_leading_id3_tags());
}

// ── Ogg ─────────────────────────────────────────────────────────────────────

/// ID3 tags in front of an Opus stream (#809), and the ID3v1 tag that comes with them
/// behind it. The rules are a FLAC's.
fn opus_with_leading_id3_tags(native_picture: bool) -> Fixture {
    use musefs_format::ogg::page_test_support::{
        build_header_pub, lace_packet_pub, vorbis_body_with,
    };
    let mut comments = vec![("TITLE", "Native Title"), ("COMMENT", "Native Comment")];
    let picture = base64(&flac_picture(3, "leaflet", &png("native image")));
    if native_picture {
        comments.push(("METADATA_BLOCK_PICTURE", &picture));
    }
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
    let tags = [&b"OpusTags"[..], &vorbis_body_with(&comments)].concat();
    let (header, pages) = build_header_pub(0x1234, &[head, &tags]);
    let audio = [
        lace_packet_pub(0x1234, pages, false, 960, &[0xAB; 400]).0,
        lace_packet_pub(0x1234, pages + 1, false, 1920, &[0xCD; 300]).0,
    ]
    .concat();
    let mut trailer = b"TAGId3v1 Title".to_vec();
    trailer.resize(128, 0);
    let mut losers = vec!["Id3 Title", "First Fallback Artist", "Id3 Comment"];
    losers.push("Id3v1 Title");
    if native_picture {
        losers.push("id3 picture");
    }
    Fixture {
        name: format!("opus (ID3 tags in front, native picture {native_picture})"),
        ext: "opus",
        file: [
            id3(
                Id3::V23,
                &[
                    text(b"TIT2", "Id3 Title"),
                    text(b"TPE1", "First Fallback Artist"),
                    apic(4, "tag one", &png("id3 picture")),
                ],
            ),
            id3(
                Id3::V23,
                &[
                    text(b"TPE1", "Second Fallback Artist"),
                    comm("eng", "", "Id3 Comment"),
                ],
            ),
            header,
            audio.clone(),
            trailer,
        ]
        .concat(),
        audio,
        rows: rows(&[
            ("title", "Native Title"),
            ("comment", "Native Comment"),
            ("artist", "Second Fallback Artist"),
        ]),
        binary: vec![],
        pictures: if native_picture {
            vec![(3, "leaflet", png("native image"))]
        } else {
            vec![(4, "tag one", png("id3 picture"))]
        },
        losers,
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let word = (0..3).fold(0, |w, i| w << 8 | u32::from(*chunk.get(i).unwrap_or(&0)));
        for i in 0..4 {
            out.push(if i > chunk.len() {
                '='
            } else {
                char::from(ALPHABET[(word >> (18 - 6 * i) & 63) as usize])
            });
        }
    }
    out
}

#[test]
fn opus_behind_id3_tags() {
    check(&opus_with_leading_id3_tags(true));
    check(&opus_with_leading_id3_tags(false));
}

// ── MP4 ─────────────────────────────────────────────────────────────────────

fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(8 + payload.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn full_atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    atom(kind, &[&[0; 4], payload].concat())
}

fn data(type_code: u32, value: &[u8]) -> Vec<u8> {
    atom(
        b"data",
        &[&type_code.to_be_bytes()[..], &[0; 4], value].concat(),
    )
}

/// UTF-8 `data` with a code for the language it is in.
fn localized(locale: u32, value: &[u8]) -> Vec<u8> {
    let parts = [&1u32.to_be_bytes()[..], &locale.to_be_bytes(), value];
    atom(b"data", &parts.concat())
}

fn freeform(name: &str, type_code: u32, value: &[u8]) -> Vec<u8> {
    atom(
        b"----",
        &[
            full_atom(b"mean", b"com.apple.iTunes"),
            full_atom(b"name", name.as_bytes()),
            data(type_code, value),
        ]
        .concat(),
    )
}

/// QuickTime keyed metadata: a `keys` table, and an `ilst` indexed into it.
fn keyed_meta(items: &[(&str, &str)]) -> Vec<u8> {
    let mut keys = u32::try_from(items.len()).unwrap().to_be_bytes().to_vec();
    let mut list = Vec::new();
    for (i, (name, value)) in items.iter().enumerate() {
        keys.extend(atom(b"mdta", name.as_bytes()));
        let index = u32::try_from(i + 1).unwrap().to_be_bytes();
        list.extend(atom(&index, &data(1, value.as_bytes())));
    }
    let handler = [&[0; 4], &b"mdta"[..], &[0; 13]].concat();
    atom(
        b"meta",
        &[
            full_atom(b"hdlr", &handler),
            full_atom(b"keys", &keys),
            atom(b"ilst", &list),
        ]
        .concat(),
    )
}

fn track(handler: &[u8; 4], chunk: usize) -> Vec<u8> {
    let offset = u32::try_from(chunk).unwrap().to_be_bytes();
    let media_header = [&[0; 8][..], &1000u32.to_be_bytes(), &[0; 8]].concat();
    // One `mp4a` sample entry, for mutagen's stream-info parser.
    let entry = [
        &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0][..],
        &[0, 2, 0, 16, 0, 0, 0, 0, 0xAC, 0x44, 0, 0],
        &atom(b"free", b""),
    ]
    .concat();
    let one = 1u32.to_be_bytes();
    let tables = [
        full_atom(b"stsd", &[&one[..], &atom(b"mp4a", &entry)].concat()),
        full_atom(b"stco", &[one, offset].concat()),
    ]
    .concat();
    let media = [
        full_atom(b"mdhd", &media_header),
        full_atom(b"hdlr", &[&[0; 4], &handler[..], &[0; 13]].concat()),
        atom(b"minf", &atom(b"stbl", &tables)),
    ]
    .concat();
    atom(b"trak", &atom(b"mdia", &media))
}

/// `ilst` atoms, freeforms and covers, a chapter track and `chpl`, and keyed
/// metadata that disagrees with the `ilst` on `artist`.
fn mp4_fixture(moov_first: bool) -> Fixture {
    let audio: Vec<u8> = (0..=255).rev().collect();
    let list = [
        atom(b"\xa9nam", &data(1, b"Atom Title")),
        atom(b"\xa9ART", &data(1, b"Atom Artist")),
        atom(b"cpil", &data(21, &[1])),
        atom(b"stik", &data(21, &[2])),
        atom(b"\xa9nrt", &data(1, b"Atom Narrator")),
        atom(b"\xa9pub", &data(1, b"Atom Publisher")),
        atom(b"desc", &data(1, b"Atom Summary")),
        atom(b"ldes", &data(1, b"Atom Description")),
        atom(b"\xa9mvn", &data(1, b"Atom Series")),
        atom(b"\xa9mvi", &data(21, &[0, 3])),
        atom(b"rtng", &data(21, &[4])),
        atom(b"soar", &data(1, b"Atom Sort")),
        atom(
            b"sdes",
            &[
                localized(0x15C7, b"In English"),
                localized(0x1A41, b"En fran\xc3\xa7ais"),
            ]
            .concat(),
        ),
        freeform("LABEL", 1, b"Freeform Label"),
        // Named after the number atoms below, holding what those cannot (#776).
        freeform("bpm", 1, b"about 119.98"),
        freeform("BPM", 1, b"fast"),
        freeform("tracknumber", 1, b"Side A3"),
        atom(b"trkn", &data(0, &[0, 0, 0, 3, 0, 12, 0, 0])),
        atom(b"tmpo", &data(21, &[0, 120])),
        freeform("OPAQUE", 0, b"\x01\x02opaque payload"),
        atom(
            b"covr",
            &[data(14, &png("cover one")), data(14, &png("cover two"))].concat(),
        ),
    ]
    .concat();
    let handler = [&[0; 4], &b"mdirappl"[..], &[0; 9]].concat();
    let meta = [full_atom(b"hdlr", &handler), atom(b"ilst", &list)].concat();
    let chapters = [&[0, 1][..], &[0; 8], &[11], b"Chapter One"].concat();
    let user_data = [full_atom(b"meta", &meta), full_atom(b"chpl", &chapters)].concat();
    let movie_header = [&[0; 8][..], &1000u32.to_be_bytes(), &[0; 84]].concat();
    let moov = |chunks: usize| {
        let children = [
            full_atom(b"mvhd", &movie_header),
            track(b"soun", chunks),
            track(b"text", chunks + 8),
            atom(b"udta", &user_data),
            keyed_meta(&[
                ("com.apple.quicktime.artist", "Keyed Artist"),
                ("com.apple.quicktime.comment", "Keyed Comment"),
            ]),
        ];
        atom(b"moov", &children.concat())
    };
    let head = atom(b"ftyp", b"M4A isom");
    let payload = atom(b"mdat", &audio);
    let file = if moov_first {
        let chunks = head.len() + moov(0).len() + 8;
        [head, moov(chunks), payload].concat()
    } else {
        let chunks = head.len() + 8;
        [head, payload, moov(chunks)].concat()
    };
    Fixture {
        name: format!("m4a (moov first {moov_first})"),
        ext: "m4a",
        file,
        audio,
        rows: rows(&[
            ("title", "Atom Title"),
            ("artist", "Atom Artist"),
            ("tracknumber", "3/12"),
            ("tracknumber", "Side A3"),
            ("bpm", "120"),
            ("bpm", "about 119.98"),
            ("BPM", "fast"),
            ("compilation", "1"),
            ("itunesmediatype", "2"),
            ("artistsort", "Atom Sort"),
            ("mp4:©nrt", "Atom Narrator"),
            ("mp4:©pub", "Atom Publisher"),
            ("mp4:desc", "Atom Summary"),
            ("mp4:ldes", "Atom Description"),
            ("mp4:©mvn", "Atom Series"),
            ("LABEL", "Freeform Label"),
            ("comment", "Keyed Comment"),
        ]),
        binary: vec![
            "----:com.apple.iTunes:OPAQUE",
            "mp4:rtng",
            "mp4:sdes",
            "mp4:©mvi",
        ],
        pictures: vec![(3, "", png("cover one")), (3, "", png("cover two"))],
        losers: vec!["Keyed Artist"],
    }
}

/// Every kind of tag appended to an M4A (#807). None is read: a player takes an M4A's
/// tags from its boxes.
fn mp4_with_appended_tags(moov_first: bool) -> Fixture {
    let mut f = mp4_fixture(moov_first);
    let mut trailer = b"TAGId3v1 Title".to_vec();
    trailer.resize(128, 0);
    for tag in [
        id3(Id3::V23, &[text(b"TIT2", "Id3 Title")]),
        appended(id3(Id3::V24, &[text(b"TCOM", "Id3 Composer")])),
        ape_tag("Title", "Ape Title"),
        trailer,
    ] {
        f.file.extend(tag);
    }
    f.name = format!("m4a (tags appended, moov first {moov_first})");
    f.losers
        .extend(["Id3 Title", "Id3 Composer", "Ape Title", "Id3v1 Title"]);
    f
}

#[test]
fn mp4_with_keyed_metadata_and_chapters() {
    for moov_first in [true, false] {
        check(&mp4_fixture(moov_first));
        check(&mp4_with_appended_tags(moov_first));
    }
}

// ── mutagen ─────────────────────────────────────────────────────────────────

/// Every fixture with all its text edited, and a manifest of the values mutagen
/// must and must not find.
#[test]
#[ignore = "interop fixture emitter; run explicitly with MUSEFS_INTEROP_DIR set"]
fn emit_composition_fixtures() {
    let dir = std::env::var("MUSEFS_INTEROP_DIR").expect("set MUSEFS_INTEROP_DIR");
    let dir = Path::new(&dir).join("composition");
    std::fs::create_dir_all(&dir).unwrap();
    let mut manifest = Vec::new();
    let fixtures = mp3_fixtures().into_iter().chain([
        mp3_collisions(),
        wav_collisions(),
        flac_fixture(true),
        flac_fixture(false),
        wav_fixture(),
        mp4_fixture(true),
        mp4_fixture(false),
        mp3_with_padding_and_an_ape_tag(),
        wav_with_leading_id3_tags(),
        opus_with_leading_id3_tags(true),
        opus_with_leading_id3_tags(false),
        mp4_with_appended_tags(true),
        mp4_with_appended_tags(false),
    ]);
    for (n, f) in fixtures.enumerate() {
        let (_backing, db, id) = scan(&f.file, f.ext, &f.name);
        if f.ext == "m4a" {
            // As they are, for mutagen to compare the two.
            std::fs::write(dir.join(format!("{n}.original.m4a")), &f.file).unwrap();
            std::fs::write(dir.join(format!("{n}.unedited.m4a")), serve(&db, id)).unwrap();
        }
        let old = stored_rows(&db, id);
        let edited: Rows = old
            .iter()
            .enumerate()
            .map(|(i, (key, value))| {
                let value = if is_searchable(value) {
                    format!("Edited {i} Value")
                } else {
                    replacement(value)
                };
                (key.clone(), value)
            })
            .collect();
        set_rows(&db, id, &edited);
        let file = format!("{n}.{}", f.ext);
        std::fs::write(dir.join(&file), serve(&db, id)).unwrap();
        let quoted = |values: &mut dyn Iterator<Item = &str>| -> String {
            let all: Vec<String> = values.map(|v| format!("{v:?}")).collect();
            all.join(", ")
        };
        let searchable = |rows: &Rows| -> Vec<String> {
            let values = rows.iter().map(|(_, v)| v.clone());
            values.filter(|v| is_searchable(v)).collect()
        };
        let (gone, present) = (searchable(&old), searchable(&edited));
        manifest.push(format!(
            "{{\"file\": {file:?}, \"name\": {:?}, \"gone\": [{}], \"present\": [{}]}}",
            f.name,
            quoted(
                &mut gone
                    .iter()
                    .map(String::as_str)
                    .chain(f.losers.iter().copied())
            ),
            quoted(&mut present.iter().map(String::as_str)),
        ));
    }
    let json = format!("[{}]\n", manifest.join(",\n"));
    std::fs::write(dir.join("manifest.json"), json).unwrap();
}
