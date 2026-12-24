//! Tags and padding that a format has no place for, around audio that is otherwise
//! sound (#807, #808, #809): what is stepped over, and what still refuses a file.
//! What becomes of the tags' values is `composition.rs`'s to check.

mod common;

use musefs_core::{ScanOptions, scan_directory_full_oracle, scan_directory_with};
use musefs_db::Db;
use musefs_format::fuzz_check::fixtures::{
    ape_tag, ape_tag_without_header, close_flac_frame, flac, flac_frame, id3v1_trailer,
    id3v24_text_tag, m4a, m4a_keyed_moov_last, ogg_flac, ogg_opus, ogg_vorbis, wav,
};
use musefs_format::ogg::page_test_support::lace_packet_pub;

/// What each probe makes of `bytes`: the audio's offset and length, or `None` for a
/// file that is refused. The windowed probe and the whole-file one have to agree.
fn probe(bytes: &[u8], ext: &str) -> Option<(u64, u64)> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(format!("a.{ext}")), bytes).unwrap();
    let bounds = |db: &Db| {
        let tracks = db.list_tracks().unwrap();
        tracks
            .first()
            .map(|t| (t.bounds.audio_offset(), t.bounds.audio_length()))
    };
    let whole = Db::open_in_memory().unwrap();
    scan_directory_full_oracle(&whole, dir.path()).unwrap();
    for window in [1, 64, 1 << 16] {
        let windowed = Db::open_in_memory().unwrap();
        let mut options = ScanOptions::default();
        options.window = window;
        scan_directory_with(&windowed, dir.path(), &options).unwrap();
        assert_eq!(bounds(&windowed), bounds(&whole), "window {window}, {ext}");
    }
    bounds(&whole)
}

fn id3() -> Vec<u8> {
    id3v24_text_tag(&[("title", "Stale")])
}

/// A 417-byte MPEG-1 layer III frame.
fn frame() -> Vec<u8> {
    [&[0xFF, 0xFB, 0x90, 0x00][..], &[0xAB; 413]].concat()
}

/// `front` before the audio of an MP3, scanned: is it stepped over whole?
fn mp3_opens_after(front: &[u8], audio: &[u8]) -> bool {
    let found = probe(&[front, audio].concat(), "mp3");
    if let Some(found) = found {
        assert_eq!(found, (front.len() as u64, audio.len() as u64));
    }
    found.is_some()
}

#[test]
fn an_mp3_opens_after_padding_and_tags() {
    let audio = frame().repeat(3);
    let ape = ape_tag("Title", "Stale");
    for front in [
        vec![0],
        vec![0; 4_000],
        ape.clone(),
        [id3(), vec![0; 4_000]].concat(),
        [id3(), ape.clone()].concat(),
        [ape.clone(), id3()].concat(),
        [vec![0; 3], ape.clone(), vec![0; 100_000], id3(), vec![0; 9]].concat(),
        // The most padding there may be, in two parts.
        [vec![0; 1 << 19], id3(), vec![0; 1 << 19]].concat(),
    ] {
        assert!(mp3_opens_after(&front, &audio), "{} bytes", front.len());
    }
    // One frame, with nothing after it to compare with, or with an ID3v1 tag.
    assert!(mp3_opens_after(&[0; 10], &frame()));
    let tagged = [vec![0; 10], frame(), id3v1_trailer()].concat();
    assert_eq!(probe(&tagged, "mp3"), Some((10, 417)));
}

#[test]
fn what_follows_padding_has_to_be_an_mpeg_stream() {
    let other_rate = [&[0xFF, 0xFB, 0x94, 0x00][..], &[0xAB; 380]].concat();
    for (audio, what) in [
        (vec![], "nothing"),
        (vec![0xFF, 0xFB], "a bare sync"),
        (frame()[..416].to_vec(), "a frame cut short"),
        ([frame(), vec![0xAB; 3]].concat(), "less than a header"),
        ([frame(), vec![0xAB; 600]].concat(), "one frame and noise"),
        ([frame(), other_rate].concat(), "frames of two streams"),
        ([&[0xFF, 0xF1, 0x50, 0x80][..], &[0; 900]].concat(), "AAC"),
        (b"RIFF".repeat(300), "another format"),
    ] {
        assert!(!mp3_opens_after(&[0; 16], &audio), "{what}");
    }
    // Without anything to step over, a sync is enough, as it always was.
    assert!(mp3_opens_after(&[], &[0xFF, 0xFB, 0x90, 0x00]));
    assert!(mp3_opens_after(&id3(), &[0xFF, 0xFB, 0x90, 0x00]));
}

#[test]
fn padding_and_ape_tags_have_to_be_whole_and_bounded() {
    let audio = frame().repeat(3);
    assert!(!mp3_opens_after(&vec![0; (1 << 20) + 1], &audio));
    let ape = ape_tag("Title", "Stale");
    let mut disagrees = ape.clone();
    let footer_size = ape.len() - 20;
    disagrees[footer_size] += 1;
    for (front, what) in [
        (disagrees, "a footer that disagrees"),
        (ape[..ape.len() - 1].to_vec(), "a tag cut short"),
        (ape_tag_without_header("Title", "Stale"), "no header"),
        (b"APETAGEX".to_vec(), "a bare magic"),
        ([ape.clone(), b"x".to_vec()].concat(), "junk after a tag"),
    ] {
        assert!(!mp3_opens_after(&front, &audio), "{what}");
    }
    // At the very end of the file.
    for file in [b"APETAGEX".to_vec(), ape[..40].to_vec(), ape, vec![0; 90]] {
        assert_eq!(probe(&file, "mp3"), None);
    }
}

/// Offsets count from the start of the file, tags included.
#[test]
fn an_ogg_or_wav_behind_id3_tags_keeps_its_offsets() {
    let large = id3v24_text_tag(&[("title", &"x".repeat(200_000))]);
    for (file, ext) in [
        (ogg_opus(), "opus"),
        (ogg_vorbis(), "ogg"),
        (ogg_flac(), "oga"),
        (wav(&[0, 1, -1, 100]), "wav"),
    ] {
        let (offset, length) = probe(&file, ext).unwrap();
        for front in [id3(), [id3(), id3()].concat(), large.clone()] {
            let behind = [front.clone(), file.clone()].concat();
            let moved = Some((offset + front.len() as u64, length));
            assert_eq!(probe(&behind, ext), moved, "{ext}");
            // Whatever took the file for an MP3 may have left an ID3v1 tag too.
            let both = [behind.clone(), id3v1_trailer()].concat();
            assert_eq!(probe(&both, ext), moved, "{ext} with an ID3v1 tag");
            // The tag runs past the end of the file.
            assert_eq!(probe(&behind[..front.len() - 1], ext), None, "{ext}");
            assert_eq!(probe(&front, ext), None, "{ext}: nothing but tags");
        }
        // Without a tag in front, an ID3v1 tag stays where it was: in the audio of an
        // Ogg file, and outside a WAV's container.
        let (_, trailed) = probe(&[file.clone(), id3v1_trailer()].concat(), ext).unwrap();
        let in_audio = if ext == "wav" { 0 } else { 128 };
        assert_eq!(trailed, length + in_audio, "{ext}");
    }
}

/// An ID3v1 tag at the end must not hide that a file is chained (#722).
#[test]
fn a_chained_ogg_between_id3_tags_is_still_refused() {
    let first = ogg_opus();
    let mut second = ogg_vorbis();
    assert_ne!(first[14..18], second[14..18], "two serials");
    second.splice(0..0, first);
    assert_eq!(probe(&second, "opus"), None);
    let tagged = [id3(), second.clone(), id3v1_trailer()].concat();
    assert_eq!(probe(&tagged, "opus"), None);
    // With `TAG` in its last page, just where an ID3v1 tag would start.
    let mut packet = vec![7; 300];
    packet[172..175].copy_from_slice(b"TAG");
    let page = lace_packet_pub(0x4321, 9, false, 0, &packet).0;
    let tagged = [id3(), ogg_opus(), page].concat();
    assert_eq!(probe(&tagged, "opus"), None);
    // With a last page as long as one can be with a whole packet in it.
    let page = lace_packet_pub(0x4321, 9, false, 0, &vec![7; 65_024]).0;
    assert_eq!(page.len(), 65_306);
    let tagged = [id3(), ogg_opus(), page, id3v1_trailer()].concat();
    assert_eq!(probe(&tagged, "opus"), None);
}

/// A FLAC behind an ID3v2 tag may have an ID3v1 tag too, which is told from audio that
/// holds `TAG` in its place by the frame that ends in front of it.
#[test]
fn a_flac_loses_an_id3v1_tag_and_no_audio() {
    let mut last = flac_frame(0);
    last.truncate(6);
    last.extend(vec![0x55; 100_000]);
    let n = last.len();
    last[n - 126..n - 123].copy_from_slice(b"TAG");
    let audio = close_flac_frame(last);
    let file = [id3(), flac(&audio)].concat();
    let start = (file.len() - audio.len()) as u64;
    let whole = Some((start, audio.len() as u64));
    assert_eq!(probe(&file, "flac"), whole);
    assert_eq!(probe(&[file, id3v1_trailer()].concat(), "flac"), whole);
    // Behind a frame longer than is searched for, the tag stays, whichever probe looks.
    let audio = flac_frame(3 << 20);
    let file = [id3(), flac(&audio), id3v1_trailer()].concat();
    let kept = Some((start, audio.len() as u64 + 128));
    assert_eq!(probe(&file, "flac"), kept);
}

#[test]
fn an_m4a_scans_with_tags_appended_and_not_with_anything_else() {
    for file in [m4a(&[9; 64]), m4a_keyed_moov_last(&[9; 64])] {
        let plain = probe(&file, "m4a");
        assert!(plain.is_some());
        let bare = ape_tag_without_header("Title", "Stale");
        let tags = [id3(), ape_tag("Title", "Stale"), bare, id3v1_trailer()];
        for tag in &tags {
            let tagged = [file.clone(), tag.clone()].concat();
            assert_eq!(probe(&tagged, "m4a"), plain);
            // Cut short, or with something after it.
            assert_eq!(probe(&tagged[..tagged.len() - 1], "m4a"), None);
            assert_eq!(probe(&[tagged, vec![1; 9]].concat(), "m4a"), None);
        }
        // The last box is what is cut short, and takes the tag's first byte. (The APE
        // tag with no header goes on with zeros, which is a box to the end of the file.)
        for tag in [&tags[0], &tags[1], &tags[3]] {
            let cut = &file[..file.len() - 1];
            assert_eq!(probe(&[cut, tag.as_slice()].concat(), "m4a"), None);
        }
        let all = [file.clone(), tags.concat()].concat();
        assert_eq!(probe(&all, "m4a"), plain);
    }
}
