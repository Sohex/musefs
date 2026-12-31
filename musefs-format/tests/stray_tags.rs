//! Tags where a format has no place for them (#807, #809): what the format layer
//! makes of the file behind or in front of one.

use musefs_format::fuzz_check::fixtures::{
    ape_tag, id3v1_trailer, id3v24_text_tag, m4a, ogg_flac, ogg_opus, ogg_vorbis, wav_in,
};
use musefs_format::ogg::page_test_support::lace_packet_pub;
use musefs_format::wav::ByteOrder;
use musefs_format::{Extent, FormatError, mp3, mp4, ogg, wav};

fn id3() -> Vec<u8> {
    id3v24_text_tag(&[("title", "Stale")])
}

/// Every parse of an Ogg file counts from the start of the file.
#[test]
fn an_ogg_stream_parses_the_same_behind_tags() {
    for file in [ogg_opus(), ogg_vorbis(), ogg_flac()] {
        let plain = ogg::read_header(&file).unwrap();
        let bounds = ogg::locate_audio(&file).unwrap();
        for front in [id3(), [id3(), id3()].concat()] {
            let shift = front.len() as u64;
            for end in [vec![], id3v1_trailer()] {
                let behind = [front.clone(), file.clone(), end].concat();
                let mut header = ogg::read_header(&behind).unwrap();
                assert_eq!(header.audio_offset, plain.audio_offset + shift);
                header.audio_offset -= shift;
                assert_eq!(header, plain);
                let found = ogg::locate_audio(&behind).unwrap();
                assert_eq!(found.audio_offset, bounds.audio_offset + shift);
                assert_eq!(found.audio_length, bounds.audio_length);
                assert_eq!(ogg::read_tags(&behind), ogg::read_tags(&file));
            }
        }
    }
}

#[test]
fn an_ogg_probe_asks_for_the_whole_tag() {
    let tag = id3v24_text_tag(&[("title", &"x".repeat(300_000))]);
    let file = [tag.clone(), ogg_opus()].concat();
    let len = file.len() as u64;
    let asks = |prefix: &[u8], file_len| ogg::read_metadata_bounded(prefix, file_len);
    let up_to = tag.len() as u64;
    assert_eq!(asks(&file[..64], len), Ok(Extent::NeedMore { up_to }));
    assert!(matches!(asks(&file, len), Ok(Extent::Complete(_))));
    // To the last byte of the file, which holds no stream then, and past it.
    assert_eq!(asks(&file[..64], up_to), Ok(Extent::NeedMore { up_to }));
    assert_eq!(asks(&file[..64], up_to - 1), Err(FormatError::Malformed));
    assert_eq!(
        ogg::locate_audio(&tag[..100]).unwrap_err(),
        FormatError::Malformed
    );
}

#[test]
fn an_id3v1_tag_is_dropped_only_behind_an_id3v2_tag_and_a_page() {
    let file = ogg_opus();
    let plain = ogg::locate_audio(&file).unwrap();
    let length = |parts: &[&[u8]]| ogg::locate_audio(&parts.concat()).unwrap().audio_length;
    let v1 = id3v1_trailer();
    assert_eq!(length(&[&id3(), &file, &v1]), plain.audio_length);
    assert_eq!(length(&[&file, &v1]), plain.audio_length + 128);
    let other = [7; 128];
    assert_eq!(length(&[&id3(), &file, &other]), plain.audio_length + 128);
    // Behind a page cut short, it may as well be audio.
    let cut = &file[..file.len() - 1];
    assert_eq!(length(&[&id3(), cut, &v1]), plain.audio_length + 127);
    // With no audio at all.
    let headers = &file[..usize::try_from(plain.audio_offset).unwrap()];
    assert_eq!(length(&[&id3(), headers, &v1]), 0);
}

/// Audio that holds `TAG` just where an ID3v1 tag would start loses none of its bytes,
/// and does not hide a chain.
#[test]
fn a_final_page_that_reads_like_an_id3v1_tag_is_whole() {
    let serial = ogg::read_header(&ogg_opus()).unwrap().serial;
    let mut packet = vec![7; 300];
    packet[172..175].copy_from_slice(b"TAG");
    let last = |serial| lace_packet_pub(serial, 9, false, 0, &packet).0;
    let file = [id3(), ogg_opus(), last(serial)].concat();
    assert!(file[file.len() - 128..].starts_with(b"TAG"));
    let found = ogg::locate_audio(&file).unwrap();
    assert_eq!(found.audio_offset + found.audio_length, file.len() as u64);
    let chained = [id3(), ogg_opus(), last(serial + 1)].concat();
    assert_eq!(
        ogg::locate_audio(&chained).unwrap_err(),
        FormatError::Malformed
    );
}

#[test]
fn a_wav_parses_the_same_behind_tags() {
    for order in [ByteOrder::Little, ByteOrder::Big] {
        let file = wav_in(&[0, 1, -1, 100], order);
        let plain = wav::locate_audio(&file).unwrap();
        // An odd length in front shifts the chunks off their word boundaries.
        for front in [
            id3(),
            [id3(), id3v24_text_tag(&[("title", "Odd12")])].concat(),
        ] {
            let behind = [front.clone(), file.clone()].concat();
            let len = behind.len() as u64;
            let mut found = wav::locate_audio(&behind).unwrap();
            let mut reader = std::io::Cursor::new(&behind);
            let read = wav::read_without_audio(&mut reader, len, len).unwrap();
            assert_eq!(read.bounds, found);
            found.audio_offset -= front.len() as u64;
            assert_eq!(found, plain);
            assert_eq!(wav::read_structure(&behind), wav::read_structure(&file));
            assert_eq!(wav::read_tags(&behind), wav::read_tags(&file));
            assert_eq!(
                wav::locate_audio(&behind[..behind.len() - 1]),
                Err(FormatError::Malformed)
            );
        }
        assert_eq!(wav::locate_audio(&id3()[..12]), Err(FormatError::NotWav));
    }
}

/// A WAV keeps all of a tag in front of it, unlike the formats that have nowhere to
/// put a binary frame.
#[test]
fn a_leading_tag_is_read_whole_for_a_wav() {
    let mut tag = id3v24_text_tag(&[("title", "Stale")]);
    let frame = b"PRIV\0\0\0\x0d\0\0owner\0payload";
    tag.extend_from_slice(frame);
    tag[9] += u8::try_from(frame.len()).unwrap();
    let found = mp3::read_leading(&[tag.clone(), b"RIFF".to_vec()].concat());
    assert_eq!(found.tags, [("title".to_string(), "Stale".to_string())]);
    assert_eq!(found.binary_tags.len(), 1);
    assert_eq!(mp3::read_leading_text(&tag).binary_tags.len(), 0);
}

#[test]
fn an_m4a_parses_the_same_before_tags() {
    let file = m4a(&[9; 32]);
    let plain = mp4::read_structure(&file).unwrap();
    let from = |bytes: &[u8]| {
        let len = bytes.len() as u64;
        mp4::read_structure_from(&mut std::io::Cursor::new(bytes), len)
    };
    for tags in [
        id3(),
        ape_tag("Title", "Stale"),
        id3v1_trailer(),
        [id3(), ape_tag("Title", "Stale"), id3v1_trailer()].concat(),
        // Fewer bytes than a box header have always been ignored.
        vec![1; 7],
    ] {
        let tagged = [file.clone(), tags].concat();
        assert_eq!(mp4::read_structure(&tagged).unwrap(), plain);
        assert_eq!(from(&tagged).unwrap(), plain);
        assert_eq!(mp4::read_tags(&tagged), mp4::read_tags(&file));
    }
    for junk in [
        vec![1; 8],
        [id3(), vec![1; 8]].concat(),
        id3()[..20].to_vec(),
    ] {
        let bad = [file.clone(), junk].concat();
        assert_eq!(mp4::read_structure(&bad), Err(FormatError::NotMp4));
        assert!(from(&bad).is_err());
    }
    assert_eq!(mp4::read_structure(&id3()), Err(FormatError::NotMp4));
}
