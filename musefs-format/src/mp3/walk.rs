//! Walking an `ID3v2` tag's frames, with everything between a frame and its plain
//! contents undone: unsynchronisation, extended headers, and the grouping and
//! data-length bytes that frame flags add (#815).
//!
//! The walk bounds every frame by the tag that holds it, so nothing a size field
//! declares is ever allocated for. A frame that cannot be read is passed over by
//! itself, with a note of why.

use std::borrow::Cow;

use crate::id3v2;
use crate::skipped::Skipped;

/// The most frames read out of a tag. The `id3` crate compares each frame it is
/// given with all those before it: 40,000 of them, under 1 MiB, take it 17 seconds.
/// Real tags hold tens.
const MAX_FRAMES: usize = 4096;

/// Call `visit` with the id and plain contents of every frame in the `ID3v2` tag at
/// the front of `data`. Returns why each frame that could not be read was passed
/// over, `visit`'s own refusals included.
pub(super) fn walk(data: &[u8], visit: impl FnMut(&[u8], &[u8]) -> Result<(), String>) -> Skipped {
    let whole = |why: &str| {
        let mut skipped = Skipped::default();
        skipped.add(|| format!("the ID3 tag: {why}"));
        skipped
    };
    let Ok(Some(tag_end)) = id3v2::body_end(data) else {
        return Skipped::default();
    };
    if !id3v2::frames_are_parseable(data) {
        return whole(&format!("version 2.{} is not known", data[3]));
    }
    let Some(body) = data.get(id3v2::HEADER_LEN..tag_end) else {
        return whole("it is cut short");
    };
    let (major, flags) = (data[3], data[5]);
    // v2.2 has compression here, and says to ignore a tag that uses it (§3.1).
    if major == 2 && flags & 0x40 != 0 {
        return whole("it is compressed");
    }
    let unsynchronised = flags & 0x80 != 0;
    // Up to v2.3 it covers all that follows the header; in v2.4 each frame alone.
    let body = if unsynchronised && major < 4 {
        resynchronised(body)
    } else {
        body.into()
    };
    let Some(start) = frames_start(data, &body) else {
        return whole("its extended header is malformed");
    };
    walk_frames(&body[start..], major, unsynchronised, true, visit)
}

/// Where the frames begin in `body`, all that follows the header of `tag`.
fn frames_start(tag: &[u8], body: &[u8]) -> Option<usize> {
    if tag[5] & 0x40 == 0 {
        return Some(0);
    }
    // Some taggers set the flag and write no extended header. Its size field is
    // never four letters or digits: it would be longer than any tag.
    let first = body.get(..4)?;
    if first.iter().all(|&b| is_id_byte(b)) {
        return Some(0);
    }
    if tag[3] == 4 {
        return id3v2::extended_header_len(tag, id3v2::HEADER_LEN + body.len());
    }
    // v2.3's size leaves itself out, and covers flags and a padding size (§3.2).
    let size = u32::from_be_bytes(first.try_into().ok()?) as usize;
    let end = size.checked_add(4)?;
    (size >= 6 && end <= body.len()).then_some(end)
}

/// Walk `frames`, laid end to end up to padding or the end. `unsynchronised` is the
/// v2.4 tag's flag, which says that every frame is.
///
/// `reads_text` says that `visit` reads every `T***` frame as text, whatever it is
/// called, and so knows it.
pub(super) fn walk_frames(
    frames: &[u8],
    major: u8,
    unsynchronised: bool,
    reads_text: bool,
    mut visit: impl FnMut(&[u8], &[u8]) -> Result<(), String>,
) -> Skipped {
    let mut skipped = Skipped::default();
    let id_len = if major == 2 { 3 } else { 4 };
    let header_len = if major == 2 { 6 } else { 10 };
    let mut rest = frames;
    let mut count = 0;
    // A NUL where an id would be is padding.
    while rest.len() >= header_len && rest[0] != 0 {
        count += 1;
        if count > MAX_FRAMES {
            skipped.add(|| format!("all after the first {MAX_FRAMES} frames"));
            break;
        }
        let (header, after) = rest.split_at(header_len);
        let id = &header[..id_len];
        let len = match major {
            2 => u32::from_be_bytes([0, header[3], header[4], header[5]]) as usize,
            3 => u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize,
            _ => len_v24(&header[4..8], after),
        };
        let Some((raw, next)) = after.split_at_checked(len) else {
            skipped.add(|| {
                format!(
                    "{} and all after it: it is longer than the tag",
                    id.escape_ascii()
                )
            });
            break;
        };
        rest = next;
        // The frame's writer says to drop it from a tag that is changed by a program
        // that does not know it (v2.3 §3.3.1, v2.4 §4.1.1).
        let discarded = match major {
            2 => false,
            3 => header[8] & 0x80 != 0,
            _ => header[8] & 0x40 != 0,
        };
        if discarded && !(is_defined(id) || reads_text && id[0] == b'T') {
            continue;
        }
        let contents = if major == 2 {
            Ok(raw.into())
        } else {
            contents(raw, major, header[9], unsynchronised).map_err(str::to_string)
        };
        if let Err(why) = contents.and_then(|contents| visit(id, &contents)) {
            skipped.add(|| format!("{}: {why}", id.escape_ascii()));
        }
    }
    skipped
}

/// The length a v2.4 frame header's size field `raw` gives, of a frame whose
/// contents begin at `after`. It is synchsafe, but iTunes long wrote it as v2.3's
/// plain number. The two differ from 128 bytes on, and only the right one leads to
/// another frame, padding or the end of the tag.
fn len_v24(raw: &[u8], after: &[u8]) -> usize {
    let plain = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    let leads_on = |len: usize| match after.get(len..) {
        None => false,
        Some(next) => match next.first_chunk::<4>() {
            Some(id) => id[0] == 0 || id.iter().all(|&b| is_id_byte(b)),
            None => next.iter().all(|&b| b == 0),
        },
    };
    if raw.iter().any(|&b| b & 0x80 != 0) {
        return plain;
    }
    let synchsafe = id3v2::synchsafe_decode(raw) as usize;
    if !leads_on(synchsafe) && leads_on(plain) {
        plain
    } else {
        synchsafe
    }
}

/// Does ID3v2.3, v2.4 or its chapter addendum define a frame of this id?
fn is_defined(id: &[u8]) -> bool {
    const TEXTS: [&[u8; 4]; 52] = [
        b"TALB", b"TBPM", b"TCOM", b"TCON", b"TCOP", b"TDAT", b"TDEN", b"TDLY", b"TDOR", b"TDRC",
        b"TDRL", b"TDTG", b"TENC", b"TEXT", b"TFLT", b"TIME", b"TIPL", b"TIT1", b"TIT2", b"TIT3",
        b"TKEY", b"TLAN", b"TLEN", b"TMCL", b"TMED", b"TMOO", b"TOAL", b"TOFN", b"TOLY", b"TOPE",
        b"TORY", b"TOWN", b"TPE1", b"TPE2", b"TPE3", b"TPE4", b"TPOS", b"TPRO", b"TPUB", b"TRCK",
        b"TRDA", b"TRSN", b"TRSO", b"TSIZ", b"TSOA", b"TSOP", b"TSOT", b"TSRC", b"TSSE", b"TSST",
        b"TXXX", b"TYER",
    ];
    const OTHERS: [&[u8; 4]; 42] = [
        b"AENC", b"APIC", b"ASPI", b"CHAP", b"COMM", b"COMR", b"CTOC", b"ENCR", b"EQU2", b"EQUA",
        b"ETCO", b"GEOB", b"GRID", b"IPLS", b"LINK", b"MCDI", b"MLLT", b"OWNE", b"PCNT", b"POPM",
        b"POSS", b"PRIV", b"RBUF", b"RVA2", b"RVAD", b"RVRB", b"SEEK", b"SIGN", b"SYLT", b"SYTC",
        b"UFID", b"USER", b"USLT", b"WCOM", b"WCOP", b"WOAF", b"WOAR", b"WOAS", b"WORS", b"WPAY",
        b"WPUB", b"WXXX",
    ];
    TEXTS.iter().chain(&OTHERS).any(|&defined| id == defined)
}

fn is_id_byte(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}

/// A frame's contents out of its `raw` bytes, given the second byte of its flags.
/// (The first says what to do with the frame when a tag or file is altered.)
fn contents(
    raw: &[u8],
    major: u8,
    flags: u8,
    unsynchronised: bool,
) -> Result<Cow<'_, [u8]>, &'static str> {
    let (compressed, encrypted, grouped, known) = if major == 3 {
        (0x80, 0x40, 0x20, 0xE0)
    } else {
        (0x08, 0x04, 0x40, 0x4F)
    };
    if flags & !known != 0 {
        return Err("it has a flag ID3 does not define");
    }
    if flags & encrypted != 0 {
        return Err("it is encrypted");
    }
    if flags & compressed != 0 {
        return Err("it is compressed");
    }
    // One byte for the group, then v2.4's data length.
    let mut added = usize::from(flags & grouped != 0);
    if major == 4 && flags & 0x01 != 0 {
        added += 4;
    }
    let contents = raw.get(added..).ok_or("it is too short for its flags")?;
    Ok(if major == 4 && (unsynchronised || flags & 0x02 != 0) {
        resynchronised(contents)
    } else {
        contents.into()
    })
}

/// Undo unsynchronisation: a NUL was put after every `$FF` that a frame sync, or a
/// NUL of the original's own, would otherwise follow. `data` that still holds a sync
/// was never unsynchronised, whatever its flag says, and is returned as it is.
fn resynchronised(data: &[u8]) -> Cow<'_, [u8]> {
    if !data.contains(&0xFF) || data.windows(2).any(|w| w[0] == 0xFF && w[1] >= 0xE0) {
        return data.into();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut after_ff = false;
    for &b in data {
        if !(after_ff && b == 0) {
            out.push(b);
        }
        after_ff = b == 0xFF;
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tag of `major` with header flags `flags`, holding `body` as it is.
    fn tag(major: u8, flags: u8, body: &[u8]) -> Vec<u8> {
        let len = u32::try_from(body.len()).unwrap();
        let mut v = vec![b'I', b'D', b'3', major, 0, flags];
        v.extend_from_slice(&crate::mp3::syncsafe(len));
        v.extend_from_slice(body);
        v
    }

    /// A v2.3 or v2.4 frame that says it is `size` long, by the bytes of `size`.
    fn sized(id: &[u8], size: [u8; 4], flags: u8, raw: &[u8]) -> Vec<u8> {
        [id, &size, &[0, flags], raw].concat()
    }

    fn v23(id: &[u8], flags: u8, raw: &[u8]) -> Vec<u8> {
        let size = u32::try_from(raw.len()).unwrap().to_be_bytes();
        sized(id, size, flags, raw)
    }

    fn v24(id: &[u8], flags: u8, raw: &[u8]) -> Vec<u8> {
        let size = crate::mp3::syncsafe(u32::try_from(raw.len()).unwrap());
        sized(id, size, flags, raw)
    }

    type Read = (Vec<(String, Vec<u8>)>, Vec<String>);

    fn read(tag: &[u8]) -> Read {
        let mut frames = Vec::new();
        let skipped = walk(tag, |id, body| {
            frames.push((id.escape_ascii().to_string(), body.to_vec()));
            Ok(())
        });
        (frames, skipped.all())
    }

    /// `read`, given that nothing was skipped.
    fn frames(tag: &[u8]) -> Vec<(String, Vec<u8>)> {
        let (frames, skipped) = read(tag);
        assert!(skipped.is_empty(), "{skipped:?}");
        frames
    }

    fn one(id: &str, body: &[u8]) -> Vec<(String, Vec<u8>)> {
        vec![(id.to_string(), body.to_vec())]
    }

    #[test]
    fn frames_are_read_up_to_padding_or_the_end() {
        for padding in [&[][..], &[0], &[0; 30]] {
            let body = [&v23(b"TIT2", 0, b"ab")[..], &v23(b"PRIV", 0, b""), padding].concat();
            let two = [one("TIT2", b"ab"), one("PRIV", b"")].concat();
            assert_eq!(frames(&tag(3, 0, &body)), two);
            assert_eq!(frames(&tag(4, 0, &body)), two);
        }
        let body = [&b"TT2\0\0\x02ab"[..], b"UFI\0\0\x01c", &[0; 7]].concat();
        let two = [one("TT2", b"ab"), one("UFI", b"c")].concat();
        assert_eq!(frames(&tag(2, 0, &body)), two);
        // A trailing part of a header is not one; and an empty tag has no frame.
        assert_eq!(frames(&tag(3, 0, b"TIT2\0\0\0\0\0")), []);
        assert_eq!(frames(&tag(3, 0, b"")), []);
    }

    #[test]
    fn what_is_not_a_readable_tag_gives_no_frames() {
        let whole = tag(3, 0, &v23(b"TIT2", 0, b"ab"));
        assert_eq!(read(b"no tag"), (vec![], vec![]));
        let mut unknown = whole.clone();
        unknown[3] = 5;
        let why = |s: &str| vec![format!("the ID3 tag: {s}")];
        assert_eq!(read(&unknown), (vec![], why("version 2.5 is not known")));
        let cut = &whole[..whole.len() - 1];
        assert_eq!(read(cut), (vec![], why("it is cut short")));
        let compressed = tag(2, 0x40, b"TT2\0\0\x02ab");
        assert_eq!(read(&compressed), (vec![], why("it is compressed")));
    }

    /// Nothing is allocated for a size: what a frame declares is only compared.
    #[test]
    fn a_frame_longer_than_its_tag_ends_the_walk() {
        let good = v23(b"TIT2", 0, b"ab");
        for size in [3, 0x7FFF_FFFF, u32::MAX] {
            let long = sized(b"TPE1", size.to_be_bytes(), 0, b"cd");
            let (frames, skipped) = read(&tag(3, 0, &[&good[..], &long].concat()));
            assert_eq!(frames, one("TIT2", b"ab"));
            assert_eq!(
                skipped,
                ["TPE1 and all after it: it is longer than the tag"]
            );
        }
        let exact = sized(b"TPE1", 2u32.to_be_bytes(), 0, b"cd");
        assert_eq!(frames(&tag(3, 0, &exact)), one("TPE1", b"cd"));
        let (_, skipped) = read(&tag(2, 0, b"TT2\xFF\xFF\xFFab"));
        assert_eq!(skipped.len(), 1);
        // A v2.3 size is a plain number, whatever its contents look like.
        let letters = [b'A'; 257];
        let v23_tag = tag(3, 0, &v23(b"PRIV", 0, &letters));
        assert_eq!(frames(&v23_tag), one("PRIV", &letters));
    }

    #[test]
    fn the_number_of_frames_read_is_bounded() {
        let body = |n: usize| v23(b"WXXX", 0, b"").repeat(n);
        let (all, skipped) = read(&tag(3, 0, &body(MAX_FRAMES)));
        assert_eq!((all.len(), skipped.len()), (MAX_FRAMES, 0));
        let (most, skipped) = read(&tag(3, 0, &body(MAX_FRAMES + 9)));
        assert_eq!(most.len(), MAX_FRAMES);
        assert_eq!(skipped, ["all after the first 4096 frames"]);
    }

    /// The first flag byte says so, of frames this program does not know.
    #[test]
    fn a_frame_to_discard_from_a_changed_tag_is() {
        let with = |mut frame: Vec<u8>, status: u8| {
            frame[8] = status;
            frame
        };
        for (major, discard, others) in [(3, 0x80, 0x60), (4, 0x40, 0x30)] {
            for id in [
                b"XABC", b"WABC", b"PRIV", b"USER", b"TIT2", b"TABC", b"WXXX", b"CHAP",
            ] {
                let name = std::str::from_utf8(id).unwrap();
                let read = |status| frames(&tag(major, 0, &with(v23(id, 0, b"ab"), status)));
                assert_eq!(read(others), one(name, b"ab"), "{name}");
                let left = if matches!(id, b"XABC" | b"WABC") {
                    vec![]
                } else {
                    one(name, b"ab")
                };
                assert_eq!(read(discard), left, "{name}");
            }
        }
        // Those after it are read.
        let body = [with(v23(b"XABC", 0, b"1"), 0x80), v23(b"PRIV", 0, b"2")].concat();
        assert_eq!(frames(&tag(3, 0, &body)), one("PRIV", b"2"));
    }

    /// A refusal is of one frame, and says which.
    #[test]
    fn a_refused_frame_costs_no_other() {
        let body = [
            v23(b"AAAA", 0, b"1"),
            v23(b"BBBB", 0, b"2"),
            v23(b"CCCC", 0, b"3"),
        ];
        let mut seen = Vec::new();
        let skipped = walk(&tag(3, 0, &body.concat()), |id, _| {
            if id == b"BBBB" {
                return Err("no".to_string());
            }
            seen.push(id.to_vec());
            Ok(())
        });
        assert_eq!(seen, [b"AAAA", b"CCCC"]);
        assert_eq!(skipped, ["BBBB: no"]);
    }

    #[test]
    fn extended_headers_are_stepped_over() {
        let frame = v23(b"TIT2", 0, b"ab");
        let v23_ext = |size: u32, rest: usize| {
            let head = [&size.to_be_bytes()[..], &vec![0; rest]].concat();
            tag(3, 0x40, &[&head[..], &frame].concat())
        };
        // With and without a checksum. The size leaves itself out.
        assert_eq!(frames(&v23_ext(6, 6)), one("TIT2", b"ab"));
        assert_eq!(frames(&v23_ext(10, 10)), one("TIT2", b"ab"));
        // v2.4's counts itself.
        let v24_tag = tag(4, 0x40, &[&[0, 0, 0, 6, 1, 0][..], &frame].concat());
        assert_eq!(frames(&v24_tag), one("TIT2", b"ab"));
        // The flag with no header after it, which some taggers write.
        for major in [3, 4] {
            assert_eq!(frames(&tag(major, 0x40, &frame)), one("TIT2", b"ab"));
        }
        // One that ends the tag, and those that cannot be right.
        let all = tag(3, 0x40, &[0, 0, 0, 6, 0, 0, 0, 0, 0, 0]);
        assert_eq!(frames(&all), []);
        for bad in [
            v23_ext(5, 6),
            v23_ext(100, 6),
            v23_ext(u32::MAX, 6),
            tag(3, 0x40, &[0, 0, 0]),
            tag(4, 0x40, &[&[0, 0, 0, 5, 1, 0][..], &frame].concat()),
            // By one byte longer than the tag.
            tag(4, 0x40, &[&[0, 0, 0, 19, 1, 0][..], &frame].concat()),
        ] {
            let why = "the ID3 tag: its extended header is malformed";
            assert_eq!(read(&bad), (vec![], vec![why.to_string()]));
        }
    }

    #[test]
    fn unsynchronisation_is_undone() {
        // $FF $E0, $FF $00 and a final $FF, as they are and as they are written.
        let plain = [1, 0xFF, 0xE0, 0xFF, 0, 0xFF];
        let written = [1, 0xFF, 0, 0xE0, 0xFF, 0, 0, 0xFF, 0];
        let apic = |raw: &[u8]| [v24(b"PRIV", 0, raw), v24(b"TIT2", 0, b"x")].concat();
        let both = [one("PRIV", &plain), one("TIT2", b"x")].concat();

        // v2.4: by frame, by the tag's flag or by the frame's own.
        assert_eq!(frames(&tag(4, 0x80, &apic(&written))), both);
        let by_frame = tag(4, 0, &v24(b"PRIV", 0x02, &written));
        assert_eq!(frames(&by_frame), one("PRIV", &plain));
        let unflagged = tag(4, 0, &v24(b"PRIV", 0, &written));
        assert_eq!(frames(&unflagged), one("PRIV", &written));

        // Before that the whole tag, sizes counting the bytes as they were.
        let mut body = v23(b"PRIV", 0, &plain);
        let at = body.len() - plain.len();
        body.splice(at.., written);
        body.extend(v23(b"TIT2", 0, b"x"));
        assert_eq!(frames(&tag(3, 0x80, &body)), both);
        let body = [&b"PIC\0\0\x06"[..], &written, b"TT2\0\0\x01x"].concat();
        let both = [one("PIC", &plain), one("TT2", b"x")].concat();
        assert_eq!(frames(&tag(2, 0x80, &body)), both);

        // Flagged, and still holding a frame sync: it was never done.
        let not_done = [0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0];
        for (major, frame) in [
            (3, v23(b"APIC", 0, &not_done)),
            (4, v24(b"APIC", 0, &not_done)),
        ] {
            assert_eq!(frames(&tag(major, 0x80, &frame)), one("APIC", &not_done));
        }
        // $FF $DF is none.
        assert_eq!(
            &*resynchronised(&[0xFF, 0, 0xDF, 0xFF, 0xDF]),
            [0xFF, 0xDF, 0xFF, 0xDF]
        );
    }

    #[test]
    fn what_frame_flags_add_is_taken_off() {
        for (tag, contents) in [
            (tag(3, 0, &v23(b"PRIV", 0x20, b"gab")), &b"ab"[..]),
            (tag(3, 0, &v23(b"PRIV", 0x20, b"g")), b""),
            (tag(4, 0, &v24(b"PRIV", 0x40, b"gab")), b"ab"),
            (tag(4, 0, &v24(b"PRIV", 0x01, b"\0\0\0\x02ab")), b"ab"),
            (tag(4, 0, &v24(b"PRIV", 0x41, b"g\0\0\0\x02ab")), b"ab"),
            (
                tag(4, 0, &v24(b"PRIV", 0x43, b"g\0\0\0\x02\xFF\0b")),
                b"\xFFb",
            ),
        ] {
            assert_eq!(frames(&tag), one("PRIV", contents));
        }
        for (tag, why) in [
            (
                tag(3, 0, &v23(b"PRIV", 0x80, b"\0\0\0\x01a")),
                "it is compressed",
            ),
            (tag(3, 0, &v23(b"PRIV", 0x40, b"ma")), "it is encrypted"),
            (
                tag(4, 0, &v24(b"PRIV", 0x09, b"\0\0\0\x01a")),
                "it is compressed",
            ),
            (tag(4, 0, &v24(b"PRIV", 0x04, b"ma")), "it is encrypted"),
            (
                tag(3, 0, &v23(b"PRIV", 0x01, b"a")),
                "it has a flag ID3 does not define",
            ),
            (
                tag(4, 0, &v24(b"PRIV", 0x80, b"a")),
                "it has a flag ID3 does not define",
            ),
            (
                tag(3, 0, &v23(b"PRIV", 0x20, b"")),
                "it is too short for its flags",
            ),
            (
                tag(4, 0, &v24(b"PRIV", 0x01, b"abc")),
                "it is too short for its flags",
            ),
        ] {
            assert_eq!(read(&tag), (vec![], vec![format!("PRIV: {why}")]));
        }
    }

    /// iTunes wrote v2.4 frame sizes as plain numbers.
    #[test]
    fn v2_4_frame_sizes_are_read_either_way() {
        let next = v24(b"TIT2", 0, b"x");
        for len in [1usize, 127, 128, 200, 300, 0x4000] {
            let raw = vec![b'.'; len];
            let size = u32::try_from(len).unwrap();
            for written in [crate::mp3::syncsafe(size), size.to_be_bytes()] {
                let frame = sized(b"APIC", written, 0, &raw);
                let want = one("APIC", &raw);
                assert_eq!(frames(&tag(4, 0, &frame)), want, "{len} at the end");
                let padded = [&frame[..], &[0; 3]].concat();
                assert_eq!(frames(&tag(4, 0, &padded)), want, "{len} and padding");
                let followed = [&frame[..], &next].concat();
                let want = [want, one("TIT2", b"x")].concat();
                assert_eq!(frames(&tag(4, 0, &followed)), want, "{len} and a frame");
            }
        }
        // Where neither leads on, it is what the version says.
        assert_eq!(len_v24(&[0, 0, 1, 0], &[b'.'; 300]), 128);
        // Where both do, too.
        assert_eq!(len_v24(&[0, 0, 1, 0], &[0; 300]), 128);
    }
}
