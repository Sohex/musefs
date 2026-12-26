//! Where an MP3's audio ends: the tags that trail it (#768).
//!
//! ID3v2.4 lets a tag follow the audio, and it is "REQUIRED to add a footer to
//! an appended tag", a footer that exists "to speed up the process of locating
//! an ID3v2 tag when searching from the end of a file" (ID3v2.4.0 structure
//! §3.4, <https://id3.org/id3v2.4.0-structure>). §5 tells a reader to "look for
//! a tag footer, scanning from the back of the file", and puts an appended tag
//! "before tags from other tagging systems", such as ID3v1's 128-byte trailer.
//! This module is that backwards scan.

use crate::appended::ID3V1_LEN;
use crate::convert::usize_from;
use crate::error::{FormatError, Result};
use crate::id3v2;
use crate::probe::Extent;

use super::frame;

/// One tag trailing an MP3's audio: its extent in the file, and whether it is an
/// ID3v2 tag, whose contents are ingested, or an ID3v1 trailer, which is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Trailing {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) id3v2: bool,
}

/// The tags at the end of an MP3, as [`locate_trailer`] found them, for
/// [`super::locate_audio_bounded`] to end the audio by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp3Trailer {
    /// Nearest the end of the file first.
    pub(super) tags: Vec<Trailing>,
}

/// Walk the tags trailing an MP3's audio, backwards from the end of the file:
/// appended ID3v2.4 tags, each found by a footer that agrees with its header
/// (see `id3v2::appended_tag_start`), and at most one ID3v1 trailer, either
/// after them, where §5 places it, or before them, where a writer appending at
/// end of file leaves it.
///
/// `tail` is the file's last `tail.len()` bytes, and `file_len` its size. The
/// walk does not know where the audio begins, so it reports every tag it can
/// see; [`super::locate_audio_bounded`] keeps only those after the frame sync.
///
/// Audio may hold the very bytes a tag opens with. So where a run of frames ends just where
/// the tag would, having begun before it, there is no tag (#857). Nor is one of `ID3v1`,
/// which is told by three bytes alone, where a run ends within it and then only one byte is
/// repeated, or where the rest does not read as text, unless a run ends where it starts.
///
/// `NeedMore { up_to }` counts back from the end of the file: retry with the
/// file's last `up_to` bytes, which is always more than `tail` holds. More than
/// `id3v2::MAX_APPENDED_TAGS` appended tags, or a `tail` longer than the file,
/// is `Malformed`.
pub fn locate_trailer(tail: &[u8], file_len: u64) -> Result<Extent<Mp3Trailer>> {
    let tail_start = file_len
        .checked_sub(tail.len() as u64)
        .ok_or(FormatError::Malformed)?;
    let mut tags = Vec::new();
    let mut end = file_len;
    let mut appended = 0;
    let mut id3v1_seen = false;
    loop {
        match id3v2::appended_tag_start(tail, tail_start, end) {
            Extent::NeedMore { up_to } => return Ok(Extent::NeedMore { up_to }),
            Extent::Complete(Some(start)) => {
                match is_audio(tail, file_len, start, end) {
                    Extent::NeedMore { up_to } => return Ok(Extent::NeedMore { up_to }),
                    Extent::Complete(true) => break,
                    Extent::Complete(false) => {}
                }
                if appended == id3v2::MAX_APPENDED_TAGS {
                    return Err(FormatError::Malformed);
                }
                appended += 1;
                tags.push(Trailing {
                    start,
                    end,
                    id3v2: true,
                });
                end = start;
                continue;
            }
            Extent::Complete(None) => {}
        }
        // No footer ends here. One ID3v1 trailer may, with more appended tags in
        // front of it.
        let Some(start) = end.checked_sub(ID3V1_LEN).filter(|_| !id3v1_seen) else {
            break;
        };
        let Some(offset) = start.checked_sub(tail_start) else {
            return Ok(Extent::NeedMore {
                up_to: file_len - start,
            });
        };
        if !tail[usize_from(offset)..].starts_with(b"TAG") {
            break;
        }
        match is_audio(tail, file_len, start, end) {
            Extent::NeedMore { up_to } => return Ok(Extent::NeedMore { up_to }),
            Extent::Complete(true) => break,
            Extent::Complete(false) => {}
        }
        id3v1_seen = true;
        tags.push(Trailing {
            start,
            end,
            id3v2: false,
        });
        end = start;
    }
    Ok(Extent::Complete(Mp3Trailer { tags }))
}

/// Are the bytes from `start` to `end`, which look like a tag, the end of audio frames?
/// The answer goes by the same bytes however much of the file `tail` holds, or asks for
/// them: `up_to` counts back from the end of the file.
fn is_audio(tail: &[u8], file_len: u64, start: u64, end: u64) -> Extent<bool> {
    let from = end.saturating_sub(frame::SEARCH_LEN);
    // One that long does not come about by chance.
    if start <= from {
        return Extent::Complete(false);
    }
    // The frame that runs into it may be the first of several, and as long as any.
    let from = from.min(start.saturating_sub(frame::LONGEST as u64));
    let tail_start = file_len - tail.len() as u64;
    let Some(skip) = from.checked_sub(tail_start) else {
        return Extent::NeedMore {
            up_to: file_len - from,
        };
    };
    let audio = &tail[usize_from(skip)..usize_from(end - tail_start)];
    let start = usize_from(start - from);
    if frame::runs_through(audio, start) {
        return Extent::Complete(true);
    }
    let (before, tag) = audio.split_at(start);
    if !tag.starts_with(b"TAG") || frame::runs_through(before, start) {
        return Extent::Complete(false);
    }
    // What pads the last frame is one byte over and over. A frame can hold such text as well:
    // an encoder fills up those of a constant bitrate, often with `U`.
    let padding = tag
        .iter()
        .rev()
        .take_while(|b| tag.last() == Some(b))
        .count();
    let last = (audio.len() - padding).max(start + 4);
    let ends_within = || (last..audio.len()).any(|end| frame::runs_through(&audio[..end], start));
    Extent::Complete(!reads_as_text(tag) || ends_within())
}

/// Are the title, artist, album, year and comment of an `ID3v1` tag text, as far as the first
/// NUL of each? There is no saying in which encoding, but none has control characters. Of
/// 128 bytes of audio, one in a million or so would pass.
fn reads_as_text(tag: &[u8]) -> bool {
    [3..33, 33..63, 63..93, 93..97, 97..127]
        .into_iter()
        .filter_map(|field| tag.get(field))
        .flat_map(|field| field.iter().take_while(|b| **b != 0))
        .all(|b| *b >= b' ' || b"\t\n\r".contains(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz_check::fixtures::{id3v1_trailer, id3v24_text_tag, with_id3v24_footer};

    fn appended(title: &str) -> Vec<u8> {
        with_id3v24_footer(&id3v24_text_tag(&[("title", title)]))
    }

    fn whole(file: &[u8]) -> Result<Vec<Trailing>> {
        match locate_trailer(file, file.len() as u64)? {
            Extent::Complete(t) => Ok(t.tags),
            Extent::NeedMore { up_to } => panic!("a whole file asked for {up_to} bytes"),
        }
    }

    fn id3v2(start: usize, end: usize) -> Trailing {
        Trailing {
            start: start as u64,
            end: end as u64,
            id3v2: true,
        }
    }

    fn id3v1(start: usize) -> Trailing {
        Trailing {
            start: start as u64,
            end: (start + 128) as u64,
            id3v2: false,
        }
    }

    const AUDIO: &[u8] = &[0xFF, 0xFB, 0x90, 0x00];

    #[test]
    fn a_file_with_nothing_at_its_end_has_no_trailer() {
        assert_eq!(whole(AUDIO).unwrap(), vec![]);
        assert_eq!(whole(&[0x41; 300]).unwrap(), vec![]);
        assert_eq!(whole(&[]).unwrap(), vec![]);
    }

    #[test]
    fn tags_are_listed_nearest_the_end_first_with_their_extents() {
        let tag = appended("Back");
        let mut file = AUDIO.to_vec();
        file.extend(&tag);
        file.extend(appended("Last"));
        file.extend(id3v1_trailer());
        let a = AUDIO.len();
        let b = a + tag.len();
        let v1 = file.len() - 128;
        assert_eq!(
            whole(&file).unwrap(),
            vec![id3v1(v1), id3v2(b, v1), id3v2(a, b)]
        );
    }

    #[test]
    fn an_id3v1_trailer_may_precede_the_appended_tags() {
        let mut file = AUDIO.to_vec();
        file.extend(id3v1_trailer());
        let v1_end = file.len();
        file.extend(appended("Back"));
        assert_eq!(
            whole(&file).unwrap(),
            vec![id3v2(v1_end, file.len()), id3v1(AUDIO.len())]
        );
    }

    #[test]
    fn only_one_id3v1_trailer_is_recognised() {
        let mut file = AUDIO.to_vec();
        file.extend(id3v1_trailer());
        file.extend(id3v1_trailer());
        assert_eq!(whole(&file).unwrap(), vec![id3v1(AUDIO.len() + 128)]);
    }

    #[test]
    fn the_appended_run_is_capped() {
        let tag = with_id3v24_footer(&id3v24_text_tag(&[]));
        let mut at_cap = AUDIO.to_vec();
        for _ in 0..id3v2::MAX_APPENDED_TAGS {
            at_cap.extend(&tag);
        }
        assert_eq!(whole(&at_cap).unwrap().len(), id3v2::MAX_APPENDED_TAGS);
        at_cap.extend(&tag);
        assert_eq!(whole(&at_cap), Err(FormatError::Malformed));
    }

    #[test]
    fn a_tail_longer_than_the_file_is_malformed() {
        assert_eq!(locate_trailer(&[0; 11], 10), Err(FormatError::Malformed));
    }

    /// A frame of `len` bytes whose last ones are `tail`.
    fn mpeg(header: [u8; 4], len: usize, tail: &[u8]) -> Vec<u8> {
        let mut frame = header.to_vec();
        frame.resize(len - tail.len(), 0xAA);
        frame.extend(tail);
        frame
    }

    /// A frame that begins in the tag does not run through it.
    #[test]
    fn frames_inside_a_tag_do_not_make_it_audio() {
        // 8 kbit/s at 24 kHz takes 24 bytes.
        let frames = mpeg([0xFF, 0xF3, 0x14, 0], 24, &[]).repeat(2);
        for front in [1000, 40_000] {
            let mut file = vec![0; front - 834];
            file.extend(mpeg([0xFF, 0xFB, 0x90, 0], 417, &[]).repeat(2));
            file.extend(id3v1_trailer());
            let inside = file.len() - frames.len();
            file[inside..].copy_from_slice(&frames);
            assert_eq!(whole(&file).unwrap(), vec![id3v1(front)]);
        }
    }

    /// #857: what a tag would begin with, inside a frame that ends where it would.
    #[test]
    fn a_tag_that_a_frame_runs_through_is_audio() {
        let v1 = id3v1_trailer();
        let v2 = appended("Back");
        for (header, len, what) in [
            ([0xFF, 0xFB, 0x90, 0], 417, "128k"),
            ([0xFF, 0xFB, 0x92, 0], 418, "128k, padded"),
            ([0xFF, 0xF5, 0xE8, 0], 1440, "MPEG-2 layer II, 160k, 16 kHz"),
            ([0xFF, 0xFB, 0x00, 0], 626, "free format"),
            ([0xFF, 0xFB, 0x02, 0], 627, "free format, padded"),
            ([0xFF, 0xFF, 0x00, 0], 624, "layer I, free format"),
            ([0xFF, 0xFF, 0x02, 0], 628, "layer I, free format, padded"),
            (
                [0xFF, 0xE3, 0x08, 0],
                5760,
                "free format, as long as they come",
            ),
        ] {
            // Before it one without padding, which a real stream alternates.
            let mut unpadded = header;
            unpadded[2] &= !2;
            let slot = if header[1] & 6 == 6 { 4 } else { 1 };
            let before = len - slot * usize::from(header[2] >> 1 & 1);
            for tag in [&v1, &v2] {
                let frame = mpeg(header, len, tag);
                let chain = [mpeg(unpadded, before, &[]), frame.clone()].concat();
                assert_eq!(whole(&chain).unwrap(), vec![], "{what}");
                // The other way round as well.
                let padded = mpeg(header, len, &[]);
                let turned = [padded, mpeg(unpadded, before, tag)].concat();
                assert_eq!(whole(&turned).unwrap(), vec![], "{what}, first");
                // Followed by a tag of its own, that is the only one.
                let tagged = [&chain[..], &v1].concat();
                assert_eq!(whole(&tagged).unwrap(), vec![id3v1(chain.len())], "{what}");
                // However much of the file is in front, the same is read of it.
                let long = [vec![0; 40_000], chain.clone()].concat();
                assert_eq!(whole(&long).unwrap(), vec![], "{what}");
                let mut have = 138;
                while let Extent::NeedMore { up_to } =
                    locate_trailer(&long[long.len() - have..], long.len() as u64).unwrap()
                {
                    assert!(up_to > have as u64 && up_to <= frame::SEARCH_LEN);
                    have = usize_from(up_to);
                }

                // Not if the frame ends anywhere else, or nothing leads up to it.
                for cut in [1, 4] {
                    let mut short = chain.clone();
                    short.drain(before + 4..before + 4 + cut);
                    // Free format has no length of its own to be wrong about, only the
                    // one before it.
                    assert_eq!(whole(&short).unwrap().len(), 1, "{what} less {cut}");
                }
                let alone = [&[0xAA; 3000][..], &frame].concat();
                assert_eq!(whole(&alone).unwrap().len(), 1, "{what} alone");
                let mut other = chain.clone();
                other[2] ^= 0x04;
                assert_eq!(whole(&other).unwrap().len(), 1, "{what}, another rate");
            }
        }
    }

    /// The last frame need not end where the file does.
    #[test]
    fn a_tag_that_a_frame_runs_through_is_audio_whatever_is_behind_the_frame() {
        let header = [0xFF, 0xFB, 0x90, 0];
        let named = |rest: &[u8]| {
            let mut tag = [&b"TAG"[..], rest].concat();
            tag.resize(128, 0);
            tag
        };
        let padded = |behind: &[u8]| behind.iter().all(|b| *b == behind[0]);
        for behind in [&[0][..], &[0; 40], &[0x55], &[0xFF; 3], b"\r\n", &[7; 20]] {
            for (inside, audio) in [
                (&[0xAA, 0x01, 0xFF][..], true),
                (&[0; 1][..], padded(behind)),
                (b"Title", padded(behind)),
                (&[b'U'; 125], padded(behind)),
            ] {
                let mut last = mpeg(header, 417, &named(inside)[..128 - behind.len()]);
                last.extend(behind);
                let file = [mpeg(header, 417, &[]).repeat(3), last].concat();
                let start = file.len() - 128;
                assert!(file[start..].starts_with(b"TAG"));
                let expected = if audio { vec![] } else { vec![id3v1(start)] };
                assert_eq!(whole(&file).unwrap(), expected, "{behind:?} {inside:?}");
            }
        }
        // Whatever it holds, what frames lead up to and do not run into is a tag.
        for inside in [&[1, 2, 3][..], &[0], b"Title", "Ti\u{e9}\r\n".as_bytes()] {
            let file = [mpeg(header, 417, &[]).repeat(3), named(inside)].concat();
            assert_eq!(whole(&file).unwrap(), vec![id3v1(3 * 417)], "{inside:?}");
        }
        // Where none do, as behind one that was cut short, text is one.
        for (inside, tag) in [(&[1, 2, 3][..], false), (b"Title", true), (&[0], true)] {
            let mut cut = mpeg(header, 417, &[]).repeat(3);
            cut.truncate(3 * 417 - 150);
            let start = cut.len();
            let file = [cut, named(inside)].concat();
            let expected = if tag { vec![id3v1(start)] } else { vec![] };
            assert_eq!(whole(&file).unwrap(), expected, "{inside:?}");
        }
        for at in [3, 32, 33, 62, 63, 92, 93, 96, 97, 126] {
            let mut tag = named(&[b' '; 125]);
            assert!(reads_as_text(&tag));
            tag[at] = 0x1F;
            assert!(!reads_as_text(&tag), "{at}");
        }
        // The track number of ID3v1.1, and the genre.
        let mut tag = named(&[b'a'; 122]);
        tag[126..].copy_from_slice(&[7, 9]);
        assert!(reads_as_text(&tag));
    }

    /// Frames can be shorter than a tag, so that several end in what looks like one.
    #[test]
    fn a_tag_that_a_run_of_short_frames_goes_through_is_audio() {
        let v1 = id3v1_trailer();
        for (header, len, what) in [
            ([0xFF, 0xFB, 0x10, 0], 104, "32k, 44.1 kHz"),
            ([0xFF, 0xF3, 0x14, 0], 24, "MPEG-2, 8k, 24 kHz"),
            ([0xFF, 0xFF, 0x12, 0], 36, "layer I, 32k, padded"),
            ([0xFF, 0xFB, 0x00, 0], 60, "free format"),
        ] {
            let frames = mpeg(header, len, &[]).repeat(20);
            for front in [0, 40_000] {
                let mut file = [vec![0; front], frames.clone()].concat();
                let start = file.len() - 128;
                // Where the tag would open is in the middle of a frame.
                assert_ne!((start - front) % len, 0, "{what}");
                let headers: Vec<_> = (0..20).map(|n| front + n * len).collect();
                assert!(headers.iter().all(|h| h + 4 <= start || *h >= start + 3));
                file[start..start + 3].copy_from_slice(b"TAG");
                assert_eq!(whole(&file).unwrap(), vec![], "{what} after {front}");

                // One of another stream among those in the tag, and the run is broken. Free
                // format states no length: every other frame makes a run of twice as long.
                if header[2] >> 4 == 0 {
                    continue;
                }
                let last = file.len() - len;
                file[last + 1] ^= 0x10;
                // Then the bytes tell: these are no text.
                assert_eq!(whole(&file).unwrap(), vec![], "{what}");
                for (at, byte) in file[start + 3..].iter_mut().enumerate() {
                    *byte = b"ab"[at % 2];
                }
                assert_eq!(whole(&file).unwrap(), vec![id3v1(start)], "{what}");
            }
            // A tag of its own behind them is one.
            let file = [&frames[..], &v1].concat();
            assert_eq!(whole(&file).unwrap(), vec![id3v1(frames.len())], "{what}");
        }
    }

    /// The frame that a long tag would begin in may itself be long.
    #[test]
    fn a_long_tag_is_audio_when_a_long_frame_runs_into_it() {
        let tag = with_id3v24_footer(&{
            let mut body = id3v24_text_tag(&[]);
            body.resize(10 + 8000, 0);
            body[6..10].copy_from_slice(&[0, 0, 62, 64]);
            body
        });
        // 6 frames of 1440 bytes, the first of which begins 1000 bytes ahead of the tag.
        let header = [0xFF, 0xF5, 0xE8, 0];
        let len = tag.len() + 1000;
        let mut file = vec![0; 20_000 + len];
        let start = 20_000 + 1000;
        file[start..].copy_from_slice(&tag);
        assert_eq!(whole(&file).unwrap(), vec![id3v2(start, start + tag.len())]);
        let mut at = file.len();
        while at > start {
            at -= 1440;
            file[at..at + 4].copy_from_slice(&header);
        }
        assert!(start - at < 1440);
        assert_eq!(whole(&file).unwrap(), vec![]);
    }

    /// Each `NeedMore` names exactly how far back from the end the next thing
    /// the walk must see begins: the tag's header, then the footer in front of
    /// it, then where an ID3v1 trailer in front of that would start.
    #[test]
    fn a_short_tail_asks_for_exactly_the_bytes_the_walk_needs_next() {
        let mut body = id3v24_text_tag(&[("title", "Wide")]);
        // Too long for a frame to run through, which would have it ask for more.
        body.extend(std::iter::repeat_n(0u8, 20_000));
        let n = u32::try_from(body.len() - 10).unwrap();
        body[6..10].copy_from_slice(&[
            ((n >> 21) & 0x7F) as u8,
            ((n >> 14) & 0x7F) as u8,
            ((n >> 7) & 0x7F) as u8,
            (n & 0x7F) as u8,
        ]);
        let tag = with_id3v24_footer(&body);
        let mut file = vec![0xFF; 1000];
        file.extend(&tag);
        let len = file.len() as u64;
        let from_end = |n: u64| &file[file.len() - usize_from(n)..];

        let mut asked = Vec::new();
        let mut have = 10;
        loop {
            match locate_trailer(from_end(have), len).unwrap() {
                Extent::NeedMore { up_to } => {
                    assert!(up_to > have, "asked for {up_to} bytes, holding {have}");
                    asked.push(up_to);
                    have = up_to;
                }
                Extent::Complete(t) => {
                    assert_eq!(t.tags, vec![id3v2(1000, file.len())]);
                    break;
                }
            }
        }
        let t = tag.len() as u64;
        assert_eq!(asked, vec![t, t + 10, t + 128]);
    }
}
