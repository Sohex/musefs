mod common;

use common::{build_wav, fmt_pcm_16bit_mono};
use id3::{TagLike, Version};
use musefs_format::wav::{read_pictures, read_tags};

/// An `INFO` payload (FourCC + NUL-terminated, word-aligned subchunk values).
fn info_payload(pairs: &[(&[u8; 4], &str)]) -> Vec<u8> {
    let mut p = b"INFO".to_vec();
    for (cc, val) in pairs {
        let mut v = val.as_bytes().to_vec();
        v.push(0x00);
        p.extend_from_slice(*cc);
        p.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
        p.extend_from_slice(&v);
        if v.len() % 2 == 1 {
            p.push(0x00);
        }
    }
    p
}

/// A standalone ID3v2.4 tag (with a picture) built by the id3 crate.
fn id3_payload_with_picture() -> Vec<u8> {
    let mut tag = id3::Tag::new();
    tag.set_title("Id3 Title");
    tag.set_artist("Id3 Artist");
    tag.add_frame(id3::frame::Picture {
        mime_type: "image/png".to_string(),
        picture_type: id3::frame::PictureType::CoverFront,
        description: String::new(),
        data: vec![0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4],
    });
    let mut buf = Vec::new();
    tag.write_to(&mut buf, Version::Id3v24).unwrap();
    buf
}

#[test]
fn reads_info_only() {
    let wav = build_wav(&[
        (b"fmt ", fmt_pcm_16bit_mono()),
        (
            b"LIST",
            info_payload(&[(b"INAM", "Info Title"), (b"IART", "Info Artist")]),
        ),
        (b"data", vec![0u8; 4]),
    ]);
    let tags = read_tags(&wav);
    assert!(tags.contains(&("title".to_string(), "Info Title".to_string())));
    assert!(tags.contains(&("artist".to_string(), "Info Artist".to_string())));
    assert!(read_pictures(&wav).is_empty());
}

#[test]
fn reads_id3_only_including_art() {
    let wav = build_wav(&[
        (b"fmt ", fmt_pcm_16bit_mono()),
        (b"data", vec![0u8; 4]),
        (b"id3 ", id3_payload_with_picture()), // trailing metadata chunk
    ]);
    let tags = read_tags(&wav);
    assert!(tags.contains(&("title".to_string(), "Id3 Title".to_string())));
    let pics = read_pictures(&wav);
    assert_eq!(pics.len(), 1);
    assert_eq!(pics[0].mime, "image/png");
}

#[test]
fn merges_with_id3_winning_and_info_filling_gaps() {
    // id3 has title+artist; INFO has artist (loses) + genre (fills a gap).
    let wav = build_wav(&[
        (b"fmt ", fmt_pcm_16bit_mono()),
        (
            b"LIST",
            info_payload(&[(b"IART", "Info Artist"), (b"IGNR", "Ambient")]),
        ),
        (b"data", vec![0u8; 4]),
        (b"id3 ", id3_payload_with_picture()),
    ]);
    let tags = read_tags(&wav);
    // id3 artist wins; INFO artist is dropped.
    assert!(tags.contains(&("artist".to_string(), "Id3 Artist".to_string())));
    assert!(!tags.contains(&("artist".to_string(), "Info Artist".to_string())));
    // INFO genre fills the gap (no genre in id3).
    assert!(tags.contains(&("genre".to_string(), "Ambient".to_string())));
}

#[test]
fn returns_empty_when_untagged() {
    let wav = build_wav(&[(b"fmt ", fmt_pcm_16bit_mono()), (b"data", vec![0u8; 4])]);
    assert!(read_tags(&wav).is_empty());
    assert!(read_pictures(&wav).is_empty());
}

fn pairs(tags: &[(&str, &str)]) -> Vec<(String, String)> {
    tags.iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

/// `TITLE` and `title` are one field when served, so an ID3 tag with either leaves
/// no gap for INFO to fill.
#[test]
fn an_id3_key_in_another_case_still_wins_over_info() {
    let mut id3 = id3::Tag::new();
    id3.add_frame(id3::frame::ExtendedText {
        description: "TITLE".into(),
        value: "Custom".into(),
    });
    let mut chunk = Vec::new();
    id3.write_to(&mut chunk, Version::Id3v24).unwrap();
    let wav = build_wav(&[
        (b"fmt ", fmt_pcm_16bit_mono()),
        (
            b"LIST",
            info_payload(&[(b"INAM", "Info"), (b"IART", "Artist")]),
        ),
        (b"id3 ", chunk),
        (b"data", vec![0u8; 4]),
    ]);
    assert_eq!(
        read_tags(&wav),
        pairs(&[("TITLE", "Custom"), ("artist", "Artist")])
    );
}

/// #775: a `LIST` of another type ahead of the INFO list does not hide it.
#[test]
fn a_list_of_another_type_does_not_hide_the_info_list() {
    let wav = build_wav(&[
        (b"fmt ", fmt_pcm_16bit_mono()),
        (b"LIST", b"adtllabl\x08\0\0\0\x01\0\0\0cue\0".to_vec()),
        (b"LIST", info_payload(&[(b"INAM", "Info Title")])),
        (b"data", vec![0u8; 4]),
    ]);
    assert_eq!(read_tags(&wav), pairs(&[("title", "Info Title")]));
}

/// #775: a later INFO list replaces every value of a key it carries, and leaves
/// the keys it does not.
#[test]
fn a_later_info_list_replaces_the_keys_it_carries() {
    let wav = build_wav(&[
        (b"fmt ", fmt_pcm_16bit_mono()),
        (
            b"LIST",
            info_payload(&[(b"INAM", "One"), (b"IGNR", "Rock"), (b"IGNR", "Pop")]),
        ),
        (b"data", vec![0u8; 4]),
        (
            b"LIST",
            info_payload(&[(b"IGNR", "Jazz"), (b"IART", "Two")]),
        ),
    ]);
    assert_eq!(
        read_tags(&wav),
        pairs(&[("title", "One"), ("genre", "Jazz"), ("artist", "Two")])
    );
}

/// A blank value replaces the earlier one, as it does in ffmpeg, and is no value
/// itself.
#[test]
fn a_blank_in_a_later_info_list_clears_the_key() {
    let wav = build_wav(&[
        (b"fmt ", fmt_pcm_16bit_mono()),
        (
            b"LIST",
            info_payload(&[(b"INAM", "One"), (b"IART", "Artist")]),
        ),
        (b"data", vec![0u8; 4]),
        (b"LIST", info_payload(&[(b"INAM", "")])),
    ]);
    assert_eq!(read_tags(&wav), pairs(&[("artist", "Artist")]));
}

/// Each list is checked against the keys of the lists after it, not against their
/// entries: pairing these two entry by entry takes minutes.
#[test]
fn large_info_lists_merge_without_pairing_their_entries() {
    let list = |id| info_payload(&vec![(id, "x"); 200_000]);
    let wav = build_wav(&[
        (b"fmt ", fmt_pcm_16bit_mono()),
        (b"LIST", list(b"INAM")),
        (b"LIST", list(b"IART")),
        (b"data", vec![0u8; 4]),
    ]);
    let started = std::time::Instant::now();
    let tags = read_tags(&wav);
    assert_eq!(tags.len(), 400_000);
    assert_eq!((&*tags[0].0, &*tags[399_999].0), ("title", "artist"));
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
}
