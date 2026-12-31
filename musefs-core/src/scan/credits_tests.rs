//! Credits of an MP3 or a WAV (#937): what a scan stores of them, and what is served.

use super::*;
use musefs_db::{Db, Tag};
use musefs_format::fuzz_check::fixtures;

const SPLIT: &[u8] = b"\0producer\0Ann\0";
const MUSICIANS: &[u8] = b"\0guitar\0Bo\0";
/// A producer without a name, which text cannot hold.
const UNSPLIT: &[u8] = b"\0producer\0\0";
const UNSPLIT_MUSICIANS: &[u8] = b"\0guitar\0\0";

fn syncsafe(n: u32) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| u8::try_from((n >> shift) & 0x7F).unwrap())
}

fn id3(frames: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, payload) in frames {
        body.extend_from_slice(id.as_bytes());
        body.extend_from_slice(&syncsafe(u32::try_from(payload.len()).unwrap()));
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(payload);
    }
    let len = syncsafe(u32::try_from(body.len()).unwrap());
    [&b"ID3\x04\0\0"[..], &len, &body].concat()
}

pub(super) fn mp3_with(frames: &[(&str, &[u8])]) -> Vec<u8> {
    let plain = fixtures::mp3();
    let bounds = mp3::locate_audio(&plain).unwrap();
    [&id3(frames), &plain[usize_from(bounds.audio_offset)..]].concat()
}

/// A WAV with one tag in front of it and one in its `id3 ` chunk.
pub(super) fn wav_with(front: &[(&str, &[u8])], chunk: &[(&str, &[u8])]) -> Vec<u8> {
    let mut wav = fixtures::wav(&[1, 2, 3, 4]);
    let mut tag = id3(chunk);
    tag.resize(tag.len().next_multiple_of(2), 0);
    wav.extend_from_slice(b"id3 ");
    wav.extend_from_slice(&u32::try_from(tag.len()).unwrap().to_le_bytes());
    wav.extend_from_slice(&tag);
    let form = u32::try_from(wav.len() - 8).unwrap();
    wav[4..8].copy_from_slice(&form.to_le_bytes());
    [id3(front), wav].concat()
}

struct Scanned {
    db: Db,
    track: i64,
    dir: tempfile::TempDir,
}

fn scanned(name: &str, bytes: &[u8]) -> Scanned {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(name), bytes).unwrap();
    let db = Db::open_in_memory().unwrap();
    let stats = crate::scan_directory(&db, dir.path()).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0));
    let track = db.list_tracks().unwrap().remove(0).id;
    Scanned { db, track, dir }
}

impl Scanned {
    fn text(&self) -> Vec<(String, String)> {
        let tags = self.db.get_tags(self.track).unwrap();
        tags.into_iter().map(|t| (t.key, t.value)).collect()
    }

    /// The credits and custom tags of the served file, as the frames they are in.
    fn served(&self) -> Vec<(String, Vec<u8>)> {
        let resolved = crate::HeaderCache::new(crate::Mode::Synthesis)
            .resolve(&self.db, self.track)
            .unwrap();
        let file = crate::read_at(&resolved, &self.db, 0, resolved.total_len).unwrap();
        let at = file.windows(5).position(|w| w == b"ID3\x04\0").unwrap();
        let mut rest = &file[at + 10..];
        let mut frames = Vec::new();
        while rest[0] == b'T' {
            let len = rest[4..8].iter().fold(0, |n, &b| (n << 7) | usize::from(b));
            let id = String::from_utf8(rest[..4].to_vec()).unwrap();
            frames.push((id, rest[10..10 + len].to_vec()));
            rest = &rest[10 + len..];
        }
        frames.retain(|(id, _)| ["TIPL", "TMCL", "TXXX"].contains(&&**id));
        frames.sort();
        frames
    }
}

fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(k, v): &(&str, &str)| ((*k).to_string(), (*v).to_string());
    of.iter().map(owned).collect()
}

fn frames(of: &[(&str, &[u8])]) -> Vec<(String, Vec<u8>)> {
    let owned = |(k, v): &(&str, &[u8])| ((*k).to_string(), v.to_vec());
    of.iter().map(owned).collect()
}

#[test]
fn credits_are_text_in_the_store_and_frames_in_the_file() {
    for (name, bytes) in [
        ("a.mp3", mp3_with(&[("TIPL", SPLIT), ("TMCL", MUSICIANS)])),
        (
            "a.wav",
            wav_with(&[], &[("TIPL", SPLIT), ("TMCL", MUSICIANS)]),
        ),
    ] {
        let s = scanned(name, &bytes);
        assert_eq!(
            s.text(),
            pairs(&[("performer", "Bo (guitar)"), ("producer", "Ann")])
        );
        assert_eq!(
            s.served(),
            frames(&[
                ("TIPL", b"\x03producer\0Ann\0"),
                ("TMCL", b"\x03guitar\0Bo\0")
            ])
        );
        // Edited, and removed.
        s.db.replace_tags(s.track, &[Tag::new("producer", "Cy", 0)])
            .unwrap();
        assert_eq!(s.served(), frames(&[("TIPL", b"\x03producer\0Cy\0")]));
    }
}

#[test]
fn a_custom_tag_stays_beside_the_credit_of_its_name() {
    let custom = |name: &str| [b"\x03", name.as_bytes(), b"\0Bob"].concat();
    let s = scanned(
        "a.mp3",
        &mp3_with(&[("TIPL", SPLIT), ("TXXX", &custom("PRODUCER"))]),
    );
    assert_eq!(s.text(), pairs(&[("PRODUCER", "Bob"), ("producer", "Ann")]));
    let kept = [
        ("TIPL", &b"\x03producer\0Ann\0"[..]),
        ("TXXX", &custom("PRODUCER")),
    ];
    assert_eq!(s.served(), frames(&kept));
    // The store could not tell this one from the credit.
    let s = scanned(
        "a.mp3",
        &mp3_with(&[("TIPL", SPLIT), ("TXXX", &custom("producer"))]),
    );
    assert_eq!(s.text(), pairs(&[("producer", "Bob")]));
    assert_eq!(
        s.served(),
        frames(&[("TIPL", SPLIT), ("TXXX", &custom("producer"))])
    );
}

/// The frames can be in two tags, and what does not fit in text keeps both.
#[test]
fn a_wav_with_credits_in_two_tags_keeps_both_frames_or_neither() {
    let bad = ("TIPL", UNSPLIT);
    let musicians = ("TMCL", MUSICIANS);
    let bad_musicians = ("TMCL", UNSPLIT_MUSICIANS);
    let good = ("TIPL", SPLIT);
    for (one, other) in [(bad, musicians), (good, bad_musicians)] {
        for (front, chunk) in [(one, other), (other, one)] {
            let s = scanned("a.wav", &wav_with(&[front], &[chunk]));
            assert_eq!(s.text(), [], "{front:?} {chunk:?}");
            assert_eq!(s.served(), frames(&[one, other]), "{front:?} {chunk:?}");
        }
    }
    // Both fit.
    let s = scanned("a.wav", &wav_with(&[good], &[musicians]));
    assert_eq!(
        s.text(),
        pairs(&[("performer", "Bo (guitar)"), ("producer", "Ann")])
    );
}

#[test]
fn a_frame_in_the_chunk_of_a_wav_replaces_the_one_in_front() {
    // The first does not fit in text, and does not count. Nor do its other credits.
    for front in [UNSPLIT, b"\0engineer\0Old\0"] {
        let s = scanned("a.wav", &wav_with(&[("TIPL", front)], &[("TIPL", SPLIT)]));
        assert_eq!(s.text(), pairs(&[("producer", "Ann")]));
        assert_eq!(s.served(), frames(&[("TIPL", b"\x03producer\0Ann\0")]));
    }
}

#[test]
fn an_id3_tag_in_front_of_a_flac_gives_no_credits() {
    let tag = id3(&[("TIT2", b"\0title"), ("TIPL", SPLIT), ("TMCL", MUSICIANS)]);
    let s = scanned("a.flac", &[tag, fixtures::flac(&[7; 64])].concat());
    let keys: Vec<_> = s.text().into_iter().map(|(k, _)| k).collect();
    assert!(keys.contains(&"title".to_string()), "{keys:?}");
    assert!(
        !keys.iter().any(|k| k == "producer" || k == "performer"),
        "{keys:?}"
    );
}

/// A name that the store makes one of a credit's, and one that it takes for a whole frame.
#[test]
fn a_custom_tag_that_is_stored_under_a_name_of_the_credits_keeps_them_whole() {
    for (name, key) in [("producer\n", "producer"), ("TMCL", "TMCL")] {
        let custom = [b"\x03", name.as_bytes(), b"\0Bob"].concat();
        let s = scanned("a.mp3", &mp3_with(&[("TIPL", SPLIT), ("TXXX", &custom)]));
        assert_eq!(s.text(), pairs(&[(key, "Bob")]));
        assert!(
            s.served().contains(&("TIPL".to_string(), SPLIT.to_vec())),
            "{name:?}"
        );
    }
}

/// It is of what the file has. A store from before has it so, and would lose the edited tags
/// of a file that was moved since if it were another.
#[test]
fn the_fingerprint_of_a_file_is_not_changed_by_what_is_made_of_its_credits() {
    let bytes = mp3_with(&[("TIPL", SPLIT), ("TMCL", MUSICIANS)]);
    let s = scanned("a.mp3", &bytes);
    let probed = probe_full(Path::new("a.mp3"), &bytes).unwrap();
    assert_eq!(probed.binary_tags.len(), 2, "whole");
    let file = std::fs::File::open(s.dir.path().join("a.mp3")).unwrap();
    let of_the_file = fingerprint_of(probed.identity(), &audio_sample(&file, &probed).unwrap());
    let stored = s.db.list_tracks().unwrap().remove(0).fingerprint;
    assert_eq!(stored, Some(of_the_file));
}

/// A file that can be scanned is not refused for its credits.
#[test]
fn credits_over_the_limit_of_a_track_stay_whole() {
    let limit = musefs_db::limits::MAX_TAGS_PER_TRACK;
    let list = |n: usize| [b"\0", b"guitar\0Bo\0".repeat(n).as_slice()].concat();
    let title: (&str, &[u8]) = ("TIT2", b"\0title");
    let s = scanned("a.mp3", &mp3_with(&[title, ("TMCL", &list(limit - 1))]));
    assert_eq!(s.text().len(), limit);
    let s = scanned(
        "a.mp3",
        &mp3_with(&[title, ("TMCL", &list(limit)), ("TIPL", SPLIT)]),
    );
    assert_eq!(s.text(), pairs(&[("title", "title")]));
    assert_eq!(
        s.served(),
        frames(&[("TIPL", SPLIT), ("TMCL", &list(limit))])
    );
}

/// The store is what counts, whatever version scanned it: `arranger` used to be read from a
/// `TXXX:ARRANGER`, and releases before 2.0.0 stored that as `ARRANGER`.
#[test]
fn an_arranger_that_is_in_the_store_is_served_by_its_key() {
    let s = scanned("a.mp3", &mp3_with(&[]));
    let served = |key: &str, text: &[(&str, &str)], binary: &[(&str, &[u8])]| {
        let mut tags = vec![Tag::new(key, "Ann", 0)];
        tags.extend(text.iter().map(|(k, v)| Tag::new(k, v, 0)));
        s.db.replace_tags(s.track, &tags).unwrap();
        let binary: Vec<_> = binary
            .iter()
            .map(|(k, v)| musefs_db::BinaryTag {
                key: (*k).to_string(),
                payload: v.to_vec(),
                ordinal: 0,
            })
            .collect();
        s.db.set_binary_tags(s.track, &binary).unwrap();
        s.served()
    };
    let custom: (&str, &[u8]) = ("TXXX", b"\x03arranger\0Ann");
    assert_eq!(
        served("arranger", &[], &[]),
        frames(&[("TIPL", b"\x03arranger\0Ann\0")])
    );
    assert_eq!(
        served("ARRANGER", &[], &[]),
        frames(&[("TXXX", b"\x03ARRANGER\0Ann")])
    );
    // Any whole frame, of either kind.
    for (stored, as_served) in [("TIPL", "TIPL"), ("IPLS", "TIPL"), ("TMCL", "TMCL")] {
        assert_eq!(
            served("arranger", &[], &[(stored, SPLIT)]),
            frames(&[(as_served, SPLIT), custom])
        );
    }
    let text = [("TIPL", "producer\0Ann")];
    let whole: (&str, &[u8]) = ("TIPL", b"\x03producer\0Ann");
    assert_eq!(served("arranger", &text, &[]), frames(&[whole, custom]));
    assert_eq!(
        served("arranger", &text, &[("TIPL", SPLIT)]),
        frames(&[whole, custom])
    );
}
