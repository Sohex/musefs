//! The extent of an `APEv1` or `APEv2` tag, for the callers that step over one.
//! Its items are not read, wherever it is found.
//!
//! A tag is `[header][items][footer]`. Header and footer share a 32-byte layout,
//! all little-endian: the magic, a version, a size that counts the items and the
//! footer but not the header, an item count, flags and eight reserved zeros
//! (<https://wiki.hydrogenaud.io/index.php?title=APE_Tags_Header>). The footer is
//! required; the header is not, and `APEv1` has none.

/// The magic both ends of a tag open with.
pub(crate) const MAGIC: &[u8; 8] = b"APETAGEX";

/// Bytes in a tag's header, and in its footer.
pub(crate) const BLOCK_LEN: usize = 32;

/// Flag bit 31: the tag has a header.
const HAS_HEADER: u32 = 1 << 31;
/// Flag bit 29: this block is the header, not the footer.
const IS_HEADER: u32 = 1 << 29;

/// A header's or footer's size and flags, or `None` where `block` is neither.
fn parse(block: &[u8]) -> Option<(u64, u32)> {
    let block: &[u8; BLOCK_LEN] = block.first_chunk()?;
    let field =
        |at: usize| u32::from_le_bytes([block[at], block[at + 1], block[at + 2], block[at + 3]]);
    let size = field(12);
    let well_formed = block.starts_with(MAGIC)
        && matches!(field(8), 1000 | 2000)
        && size as usize >= BLOCK_LEN
        && block[24..] == [0; 8];
    well_formed.then_some((u64::from(size), field(20)))
}

/// The length of the tag whose header `block` opens with, footer included.
pub(crate) fn len_from_header(block: &[u8]) -> Option<u64> {
    let (size, flags) = parse(block)?;
    (flags & IS_HEADER != 0).then_some(BLOCK_LEN as u64 + size)
}

/// The length of the tag whose footer `block` opens with, any header included.
pub(crate) fn len_from_footer(block: &[u8]) -> Option<u64> {
    let (size, flags) = parse(block)?;
    let header = if flags & HAS_HEADER == 0 {
        0
    } else {
        BLOCK_LEN as u64
    };
    (flags & IS_HEADER == 0).then_some(header + size)
}

/// Are these the two ends of one tag? They must agree in version, size and item count,
/// and the footer must say that there is a header.
pub(crate) fn are_a_pair(header: &[u8], footer: &[u8]) -> bool {
    len_from_header(header).is_some()
        && len_from_footer(footer).is_some()
        && footer_has_header(footer)
        && header[8..20] == footer[8..20]
}

/// Does the footer `block` opens with say that its tag has a header?
pub(crate) fn footer_has_header(block: &[u8]) -> bool {
    parse(block).is_some_and(|(_, flags)| flags & HAS_HEADER != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz_check::fixtures::{ape_tag, ape_tag_without_header};

    #[test]
    fn both_ends_of_a_tag_give_its_length() {
        let tag = ape_tag("Title", "Stale");
        let len = tag.len() as u64;
        assert_eq!(len_from_header(&tag), Some(len));
        assert_eq!(len_from_footer(&tag[tag.len() - BLOCK_LEN..]), Some(len));
        assert!(footer_has_header(&tag[tag.len() - BLOCK_LEN..]));
        assert!(!footer_has_header(b"APETAGEX"));
        let (head, foot) = (&tag[..BLOCK_LEN], &tag[tag.len() - BLOCK_LEN..]);
        assert!(are_a_pair(head, foot));
        for (a, b) in [(head, head), (foot, foot), (foot, head)] {
            assert!(!are_a_pair(a, b));
        }
        // The version, the size, the count, and the flag for a header.
        let with = |at: usize, bytes: &[u8]| {
            let mut other = foot.to_vec();
            other[at..at + bytes.len()].copy_from_slice(bytes);
            other
        };
        for other in [
            with(8, &1000u32.to_le_bytes()),
            with(12, &[foot[12] + 1]),
            with(16, &[2]),
            with(20, &[0; 4]),
        ] {
            assert!(len_from_footer(&other).is_some());
            assert!(!are_a_pair(head, &other));
        }
        // Neither end passes for the other.
        assert_eq!(len_from_footer(&tag), None);
        assert_eq!(len_from_header(&tag[tag.len() - BLOCK_LEN..]), None);

        let bare = ape_tag_without_header("Title", "Stale");
        assert_eq!(bare[..19], *b"\x05\0\0\0\0\0\0\0Title\0Stale");
        assert_eq!(bare.len(), 19 + BLOCK_LEN);
        let footer = &bare[bare.len() - BLOCK_LEN..];
        assert_eq!(len_from_footer(footer), Some(bare.len() as u64));
        assert!(!footer_has_header(footer));
    }

    #[test]
    fn a_block_that_breaks_the_layout_is_no_tag() {
        let tag = ape_tag("Title", "Stale");
        assert_eq!(len_from_header(&tag[..BLOCK_LEN - 1]), None, "cut short");
        // Magic, version, a size short of the footer, reserved bytes.
        for (at, bytes) in [
            (0, &b"X"[..]),
            (8, &3000u32.to_le_bytes()),
            (12, &31u32.to_le_bytes()),
            (24, &[1]),
            (31, &[1]),
        ] {
            let mut bad = tag.clone();
            bad[at..at + bytes.len()].copy_from_slice(bytes);
            assert_eq!(len_from_header(&bad), None, "at {at}");
        }
        let mut smallest = tag;
        smallest[12..16].copy_from_slice(&32u32.to_le_bytes());
        assert_eq!(len_from_header(&smallest), Some(64));
    }
}
