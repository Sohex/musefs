//! Just enough of a FLAC audio frame to show that one ends at a given byte.
//!
//! A frame is `[header][subframes][CRC-16]` (RFC 9639 §9). Its header closes with a
//! CRC-8 of itself, and the CRC-16 covers the whole frame.

use crate::convert::usize_from;

/// The table of a CRC whose polynomial fills the top of 16 bits. A CRC-8 is worked in
/// the high byte.
const fn table(poly: u16) -> [u16; 256] {
    let mut table = [0; 256];
    let mut byte = 0u16;
    while byte < 256 {
        let mut crc = byte << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc << 1) ^ (poly * (crc >> 15));
            bit += 1;
        }
        table[byte as usize] = crc;
        byte += 1;
    }
    table
}

const CRC8: [u16; 256] = table(0x0700);
const CRC16: [u16; 256] = table(0x8005);

/// Where in [`CRC16`] the entry with a given low byte is. No two share one, which is
/// what lets the CRC run backwards.
const CRC16_INDEX: [u8; 256] = {
    let mut index = [0; 256];
    let mut entry = 0u8;
    loop {
        let [_, low] = CRC16[entry as usize].to_be_bytes();
        index[low as usize] = entry;
        if entry == u8::MAX {
            break index;
        }
        entry += 1;
    }
};

/// Zero for anything that is followed by its own CRC.
fn crc(table: &[u16; 256], data: &[u8]) -> u16 {
    data.iter().fold(0, |crc, &byte| {
        (crc << 8) ^ table[usize::from((crc >> 8) ^ u16::from(byte))]
    })
}

/// `frame` from its sync code to the end of its audio, with its CRC-16 added.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn close(mut frame: Vec<u8>) -> Vec<u8> {
    let crc = crc(&CRC16, &frame);
    frame.extend(crc.to_be_bytes());
    frame
}

/// A frame header up to its last number, with its CRC-8 added.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn close_header(mut header: Vec<u8>) -> Vec<u8> {
    let crc = crc(&CRC8, &header);
    header.push(crc.to_be_bytes()[0]);
    header
}

/// How far back from its end a frame is searched for: 65,536 samples of 8 channels,
/// stored verbatim at 33 bits (the side channel of 32-bit stereo has one more), and room
/// for the headers.
///
/// The format sets no limit, since a badly chosen Rice parameter can make a frame of any
/// length, but an encoder stores verbatim what it cannot make smaller. A longer frame
/// is not found, however much of the file is at hand, so that every probe agrees.
pub const FRAME_SEARCH_LEN: u64 = 65_536 * 33 + 128;

/// Does a whole frame, of at most [`FRAME_SEARCH_LEN`] bytes, end at the last byte of
/// `audio`?
///
/// One pass, from the end, settles every place where one may start: it runs the CRC
/// backwards from the zero that a frame has to end in. `state` is the one that the bytes
/// from `start` on would take there, and a frame's CRC starts from zero too.
pub(super) fn ends_in_a_frame(audio: &[u8]) -> bool {
    let first = audio.len().saturating_sub(usize_from(FRAME_SEARCH_LEN));
    let mut state = 0u16;
    for start in (first..audio.len()).rev() {
        let [_, low] = state.to_be_bytes();
        let index = CRC16_INDEX[usize::from(low)];
        let [high, _] = (state ^ CRC16[usize::from(index)]).to_be_bytes();
        state = u16::from_be_bytes([index ^ audio[start], high]);
        if state == 0 && opens_with_a_header(&audio[start..]) {
            return true;
        }
    }
    false
}

/// Does `frame` open with a frame header that has no reserved value, and whose CRC-8
/// holds?
fn opens_with_a_header(frame: &[u8]) -> bool {
    let Some(&[0xFF, 0xF8 | 0xF9, sizes, format, number]) = frame.first_chunk() else {
        return false;
    };
    let (block_size, sample_rate) = (sizes >> 4, sizes & 0x0F);
    let (channels, bit_depth, reserved) = (format >> 4, (format >> 1) & 7, format & 1);
    if block_size == 0 || sample_rate == 15 || channels > 10 || bit_depth == 3 || reserved != 0 {
        return false;
    }
    // The frame or sample number, coded as UTF-8 is, in up to seven bytes.
    let number_len = match number.leading_ones() {
        0 => 1,
        n @ 2..=7 => n as usize,
        _ => return false,
    };
    // Sizes and rates outside the tables follow the number.
    let block_size_len = match block_size {
        6 => 1,
        7 => 2,
        _ => 0,
    };
    let sample_rate_len = match sample_rate {
        12 => 1,
        13 | 14 => 2,
        _ => 0,
    };
    let len = 4 + number_len + block_size_len + sample_rate_len + 1;
    frame
        .get(..len)
        .is_some_and(|header| crc(&CRC8, header) == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz_check::fixtures::flac_frame;

    /// A frame with the header `head`, CRCs added.
    fn frame(head: &[u8]) -> Vec<u8> {
        let mut out = close_header(head.to_vec());
        out.extend([0x55; 40]);
        close(out)
    }

    /// The CRCs' published check values, over `123456789`.
    #[test]
    fn the_crcs_are_the_ones_flac_uses() {
        assert_eq!(crc(&CRC8, b"123456789"), 0xF400);
        assert_eq!(crc(&CRC16, b"123456789"), 0xFEE8);
    }

    /// 65,536 samples of 8 channels at 33 bits are 2,162,688 bytes. More of the file
    /// than that finds no more.
    #[test]
    fn the_search_goes_as_far_back_as_a_verbatim_frame() {
        assert_eq!(FRAME_SEARCH_LEN - 2_162_688, 128);
        let longest = usize_from(FRAME_SEARCH_LEN);
        let framing = flac_frame(0).len();
        assert!(ends_in_a_frame(&flac_frame(longest - framing)));
        assert!(!ends_in_a_frame(&flac_frame(longest - framing + 1)));
    }

    /// A frame ffmpeg wrote for silence, 44.1 kHz 16-bit stereo.
    #[test]
    fn a_frame_from_an_encoder_is_one() {
        let real = b"\xFF\xF8\xA9\x18\x02\x09\0\0\0\0\0\0\xD8\xA9".as_slice();
        assert!(ends_in_a_frame(real));
        assert!(ends_in_a_frame(&[&[0xAA; 500], real].concat()));
        assert!(!ends_in_a_frame(&real[..real.len() - 1]));
        assert!(!ends_in_a_frame(&[real, &[1]].concat()));
        assert!(!ends_in_a_frame(&real[1..]));
        assert!(!ends_in_a_frame(&[]));
    }

    #[test]
    fn every_length_of_header_is_read() {
        for head in [
            &[0xFF, 0xF8, 0xC9, 0x18, 0x00][..],
            &[0xFF, 0xF9, 0x19, 0xA8, 0x7F],
            &[0xFF, 0xF8, 0xC9, 0x0E, 0xC2, 0x80],
            &[0xFF, 0xF8, 0xC9, 0x18, 0xE1, 0x80, 0x80],
            &[
                0xFF, 0xF9, 0xC9, 0x18, 0xFE, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80,
            ],
            &[0xFF, 0xF8, 0x69, 0x18, 0x00, 0x0F],
            &[0xFF, 0xF8, 0x79, 0x18, 0x00, 0x0F, 0x0F],
            &[0xFF, 0xF8, 0xCC, 0x18, 0x00, 0x0F],
            &[0xFF, 0xF8, 0xCD, 0x18, 0x00, 0x0F, 0x0F],
            &[0xFF, 0xF8, 0xCE, 0x18, 0x00, 0x0F, 0x0F],
            &[0xFF, 0xF8, 0x7E, 0x18, 0x00, 0x0F, 0x0F, 0x0F, 0x0F],
        ] {
            assert!(ends_in_a_frame(&frame(head)), "{head:02x?}");
        }
    }

    #[test]
    fn a_reserved_value_or_a_bad_checksum_is_no_frame() {
        for head in [
            [0xFF, 0xFA, 0xC9, 0x18, 0x00],
            [0xFE, 0xF8, 0xC9, 0x18, 0x00],
            [0xFF, 0xF8, 0x09, 0x18, 0x00],
            [0xFF, 0xF8, 0xCF, 0x18, 0x00],
            [0xFF, 0xF8, 0xC9, 0xB8, 0x00],
            [0xFF, 0xF8, 0xC9, 0x16, 0x00],
            [0xFF, 0xF8, 0xC9, 0x19, 0x00],
            [0xFF, 0xF8, 0xC9, 0x18, 0x80],
            [0xFF, 0xF8, 0xC9, 0x18, 0xFF],
        ] {
            assert!(!ends_in_a_frame(&frame(&head)), "{head:02x?}");
        }
        // The header's CRC alone, with the frame's made to match.
        let mut bad = frame(&[0xFF, 0xF8, 0xC9, 0x18, 0x00]);
        bad[5] ^= 1;
        bad.truncate(bad.len() - 2);
        assert!(!ends_in_a_frame(&close(bad)));
        // A header with nothing behind it to be cut from.
        assert!(!ends_in_a_frame(&[0xFF, 0xF8, 0xC9, 0x18, 0x00]));
    }

    /// A frame may hold any number of headers, and of whole frames.
    #[test]
    fn what_a_frame_holds_does_not_hide_it() {
        for held in [&flac_frame(10)[..6], &flac_frame(0), &flac_frame(3)] {
            for times in [1, 64, 5_000] {
                let mut outer = flac_frame(0);
                outer.truncate(6);
                outer.extend(held.repeat(times));
                // So that no frame it holds ends where it does.
                outer.push(1);
                let outer = close(outer);
                assert!(ends_in_a_frame(&outer));
                assert!(!ends_in_a_frame(&outer[1..]));
            }
        }
    }
}
