//! The MPEG audio frame header (ISO/IEC 11172-3 §2.4.1.3, 13818-3 §2.4.2.3), as far
//! as it takes to find where the next frame begins.

use std::ops::RangeInclusive;

use crate::convert::usize_from;

/// Bytes in a frame header.
pub(super) const HEADER_LEN: usize = 4;

/// Bitrates in kbit/s by index, from index 1.
const V1_LAYER1: [u64; 14] = [
    32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
];
const V1_LAYER2: [u64; 14] = [
    32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
];
const V1_LAYER3: [u64; 14] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];
const V2_LAYER1: [u64; 14] = [
    32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
];
const V2_LAYER23: [u64; 14] = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

/// Sample rates in Hz of MPEG-1; MPEG-2 halves them, and MPEG-2.5 again.
const SAMPLE_RATES: [u64; 3] = [44_100, 48_000, 32_000];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Header {
    /// What every frame of a stream shares: the version, layer and sample rate bits.
    pub(super) stream: [u8; 2],
    /// Bytes from this header to the next.
    pub(super) frame_len: u64,
}

/// Is this the start of an ADTS frame (ISO/IEC 13818-7 §6.2), which holds AAC? It has
/// a sync of its own, twelve bits, and zeros where MPEG audio has its layer.
pub(super) fn is_adts(bytes: &[u8]) -> bool {
    matches!(bytes, [0xFF, b1, ..] if b1 & 0xF6 == 0xF0)
}

/// Can a frame header start with the first three of `bytes`? Every field in them
/// must hold a value the standard does not reserve or forbid: the version, the layer,
/// the bitrate and the sample rate. A free-format header, which [`parse`] refuses for
/// stating no length, is one. Where the file has just two bytes, the third is not
/// asked for.
pub(super) fn may_open(bytes: &[u8]) -> bool {
    let &[0xFF, b1, ref rest @ ..] = bytes else {
        return false;
    };
    b1 & 0xE0 == 0xE0
        && b1 >> 3 & 3 != 1
        && b1 >> 1 & 3 != 0
        && rest
            .first()
            .is_none_or(|b2| b2 >> 4 != 0xF && b2 >> 2 & 3 != 3)
}

/// The longest frame looked for: 5,760 bytes is one at 640 kbit/s and 8 kHz, the most
/// that LAME makes in free format. With a stated length 2,881 are the most.
pub(super) const LONGEST: usize = 6 * 1024;

/// How far back from its end [`runs_through`] looks at the audio at least: two frames.
pub(super) const SEARCH_LEN: u64 = 2 * LONGEST as u64;

/// Is there a run of frames that starts before `before` and ends exactly where `audio`
/// does, each beginning where the one before it ends and all of one stream?
///
/// It takes two frames, wherever `before` is among them: a second one is what tells a
/// header from bytes that look like one. In a file that ends in a tag, some 1 in 700 last
/// frames hold four bytes that would do. Frames can be far shorter than a tag, so more than
/// one may lie inside it.
pub(super) fn runs_through(audio: &[u8], before: usize) -> bool {
    runs_to(audio, before, audio.len()..=audio.len())
}

/// The same for a run that ends at any of `ends`. It takes one pass for them all.
pub(super) fn runs_to(audio: &[u8], before: usize, ends: RangeInclusive<usize>) -> bool {
    // By where a frame starts, the stream of a run from there to an end.
    let mut runs: Vec<Option<[u8; 2]>> = vec![None; audio.len()];
    for at in (0..audio.len()).rev() {
        let Some(header) = parse(&audio[at..]) else {
            continue;
        };
        let next = at + usize_from(header.frame_len);
        let goes_on = runs.get(next) == Some(&Some(header.stream));
        if goes_on && at < before {
            return true;
        }
        if goes_on || ends.contains(&next) {
            runs[at] = Some(header.stream);
        }
    }
    (ends.start().saturating_sub(LONGEST)..*ends.end())
        .filter(|&last| parse_free(&audio[last..]).is_some())
        .any(|last| (ends.clone()).any(|end| free_runs_through(&audio[..end], last, before)))
}

/// The same for frames that state no length, of which the last starts at `last`: they are
/// all of one length, but for their padding.
fn free_runs_through(audio: &[u8], last: usize, before: usize) -> bool {
    let Some((stream, padding)) = audio.get(last..).and_then(parse_free) else {
        return false;
    };
    let unpadded = (audio.len() - last).saturating_sub(padding);
    if unpadded <= HEADER_LEN {
        return false;
    }
    let mut starts = vec![last];
    while !starts.is_empty() {
        let mut earlier = Vec::new();
        for at in starts {
            for padding in [0, slot(stream)] {
                let start = at.checked_sub(unpadded);
                let Some(start) = start.and_then(|start| start.checked_sub(padding)) else {
                    continue;
                };
                if parse_free(&audio[start..]) == Some((stream, padding)) {
                    if start < before {
                        return true;
                    }
                    earlier.push(start);
                }
            }
        }
        earlier.dedup();
        starts = earlier;
    }
    false
}

/// The bytes of a frame's padding, by the stream.
fn slot(stream: [u8; 2]) -> usize {
    if stream[0] >> 1 & 3 == 3 { 4 } else { 1 }
}

/// What a free-format header, one that states no bitrate, has of [`Header::stream`],
/// and the length of its padding.
fn parse_free(bytes: &[u8]) -> Option<([u8; 2], usize)> {
    let &[_, b1, b2, _] = bytes.first_chunk::<HEADER_LEN>()?;
    let stream = stream_of(b1, b2);
    let padding = slot(stream) * usize::from(b2 >> 1 & 1);
    (may_open(bytes) && b2 >> 4 == 0).then_some((stream, padding))
}

fn stream_of(b1: u8, b2: u8) -> [u8; 2] {
    [b1 & 0x1E, b2 & 0x0C]
}

/// Parse a frame header, or `None` where the bytes are not one that states its
/// frame's length.
pub(super) fn parse(bytes: &[u8]) -> Option<Header> {
    let &[sync, b1, b2, _] = bytes.first_chunk::<HEADER_LEN>()?;
    if sync != 0xFF || b1 & 0xE0 != 0xE0 {
        return None;
    }
    let rate_shift = match b1 >> 3 & 3 {
        0 => 2, // MPEG-2.5
        2 => 1, // MPEG-2
        3 => 0, // MPEG-1
        _ => return None,
    };
    let v1 = rate_shift == 0;
    let (bitrates, layer1, samples_over_8) = match (b1 >> 1 & 3, v1) {
        (3, true) => (V1_LAYER1, true, 48),
        (3, false) => (V2_LAYER1, true, 48),
        (2, true) => (V1_LAYER2, false, 144),
        (1, true) => (V1_LAYER3, false, 144),
        (2, false) => (V2_LAYER23, false, 144),
        (1, false) => (V2_LAYER23, false, 72),
        _ => return None,
    };
    let bitrate = *bitrates.get(usize::from(b2 >> 4).checked_sub(1)?)? * 1000;
    let sample_rate = SAMPLE_RATES.get(usize::from(b2 >> 2 & 3))? >> rate_shift;
    let padding = u64::from(b2 >> 1 & 1);
    // Layer I counts in slots of four bytes, and its padding is one slot.
    let frame_len = if layer1 {
        (samples_over_8 / 4 * bitrate / sample_rate + padding) * 4
    } else {
        samples_over_8 * bitrate / sample_rate + padding
    };
    Some(Header {
        stream: stream_of(b1, b2),
        frame_len,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One pass for many ends finds what one for each does.
    #[test]
    fn a_run_to_any_of_some_ends_is_one_to_one_of_them() {
        // Frames of 24 bytes, and of free format, 100 bytes long.
        for (header, len) in [([0xFF, 0xF3, 0x14, 0], 24), ([0xFF, 0xFB, 0x00, 0], 100)] {
            let mut frame = header.to_vec();
            frame.resize(len, 0xAA);
            for frames in 1..5 {
                let mut audio = vec![0; 30];
                audio.extend(frame.repeat(frames));
                audio.extend([0x55; 40]);
                let whole = 30 + frames * len;
                for before in [0, 30, 31, 30 + len, whole] {
                    for (from, to) in [(0, 40), (39, 40), (40, 40), (40, 60), (41, 60), (60, 80)] {
                        let ends = whole - 40 + from..=(whole - 40 + to).min(audio.len());
                        let each = (ends.clone()).any(|end| runs_through(&audio[..end], before));
                        let what = format!("{header:?} {frames} {before} {ends:?}");
                        assert_eq!(runs_to(&audio, before, ends), each, "{what}");
                    }
                }
            }
        }
        // It is not always no.
        let mut audio = [&[0xFF, 0xF3, 0x14, 0][..], &[0xAA; 20]].concat().repeat(2);
        audio.extend([0x55; 40]);
        assert!(runs_to(&audio, 1, 48..=60));
        assert!(!runs_to(&audio, 1, 49..=60));
    }

    /// Frame lengths worked out by hand from the standard's formula.
    #[test]
    fn frame_lengths_match_the_standard() {
        for (header, len, what) in [
            (
                [0xFF, 0xFB, 0x90, 0],
                417,
                "MPEG-1 layer III, 128k, 44.1 kHz",
            ),
            ([0xFF, 0xFB, 0x92, 0], 418, "the same, padded"),
            (
                [0xFF, 0xFA, 0xE4, 0],
                960,
                "MPEG-1 layer III with a CRC, 320k, 48 kHz",
            ),
            ([0xFF, 0xFD, 0x18, 0], 144, "MPEG-1 layer II, 32k, 32 kHz"),
            ([0xFF, 0xFD, 0xA4, 0], 576, "MPEG-1 layer II, 192k, 48 kHz"),
            ([0xFF, 0xFF, 0x10, 0], 32, "MPEG-1 layer I, 32k, 44.1 kHz"),
            (
                [0xFF, 0xFF, 0xE6, 0],
                452,
                "MPEG-1 layer I, 448k, 48 kHz, padded",
            ),
            (
                [0xFF, 0xF3, 0x80, 0],
                208,
                "MPEG-2 layer III, 64k, 22.05 kHz",
            ),
            ([0xFF, 0xF5, 0x84, 0], 384, "MPEG-2 layer II, 64k, 24 kHz"),
            ([0xFF, 0xF7, 0xE8, 0], 768, "MPEG-2 layer I, 256k, 16 kHz"),
            ([0xFF, 0xE3, 0x18, 0], 72, "MPEG-2.5 layer III, 8k, 8 kHz"),
        ] {
            assert_eq!(parse(&header).map(|h| h.frame_len), Some(len), "{what}");
        }
    }

    #[test]
    fn a_header_that_states_no_length_is_refused() {
        for (header, what) in [
            ([0xFE, 0xFB, 0x90, 0], "no sync"),
            ([0xFF, 0xDB, 0x90, 0], "half a sync"),
            ([0xFF, 0xEB, 0x90, 0], "reserved version"),
            ([0xFF, 0xF9, 0x90, 0], "reserved layer, as ADTS AAC has"),
            ([0xFF, 0xFB, 0x00, 0], "free format"),
            ([0xFF, 0xFB, 0xF0, 0], "bad bitrate"),
            ([0xFF, 0xFB, 0x9C, 0], "reserved sample rate"),
        ] {
            assert_eq!(parse(&header), None, "{what}");
        }
        assert_eq!(parse(&[0xFF, 0xFB, 0x90]), None, "cut short");
    }

    /// The CRC bit, the bitrate, the padding and the channel mode may change from
    /// one frame to the next; the version, layer and sample rate may not.
    #[test]
    fn frames_of_one_stream_share_what_they_must() {
        let stream = |b1, b2, b3| parse(&[0xFF, b1, b2, b3]).unwrap().stream;
        let first = stream(0xFB, 0x90, 0x00);
        assert_eq!(first, stream(0xFA, 0xA2, 0xC4));
        for other in [
            stream(0xF3, 0x90, 0),
            stream(0xFD, 0x90, 0),
            stream(0xFB, 0x94, 0),
        ] {
            assert_ne!(first, other);
        }
    }

    /// #817, #826: every value the standard reserves or forbids, and no other.
    #[test]
    fn a_header_opens_with_no_reserved_value() {
        for b1 in 0..=0xFFu8 {
            for b2 in 0..=0xFFu8 {
                let (version, layer) = (b1 >> 3 & 3, b1 >> 1 & 3);
                let want = b1 >= 0xE0 && version != 1 && layer != 0;
                assert_eq!(may_open(&[0xFF, b1]), want);
                let want = want && b2 >> 4 != 15 && b2 >> 2 & 3 != 3;
                assert_eq!(may_open(&[0xFF, b1, b2, 0]), want, "{b1:02x} {b2:02x}");
                // Whatever states a frame's length opens one.
                if parse(&[0xFF, b1, b2, 0]).is_some() {
                    assert!(want);
                }
            }
            assert!(!may_open(&[b1.min(0xFE), 0xFB, 0x90]));
        }
        assert!(!may_open(&[0xFF]) && !may_open(&[]));
        // Free format, which states no length.
        assert!(may_open(&[0xFF, 0xFB, 0x00]) && parse(&[0xFF, 0xFB, 0, 0]).is_none());
    }

    #[test]
    fn adts_is_told_from_mpeg_audio() {
        for b1 in 0..=0xFFu8 {
            // Twelve bits of sync, either MPEG version, layer 0, either protection.
            let want = matches!(b1, 0xF0 | 0xF1 | 0xF8 | 0xF9);
            assert_eq!(is_adts(&[0xFF, b1, 0x50]), want, "{b1:02x}");
            assert!(!(want && may_open(&[0xFF, b1])));
        }
        assert!(!is_adts(&[0xFE, 0xF1]) && !is_adts(&[0xFF]));
    }
}
