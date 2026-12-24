//! Text directly in a `udta`, outside iTunes' and `QuickTime`'s metadata boxes (#821):
//! the classic `QuickTime` text atoms (`©nam`, …), and the ISO `cprt` box.

use super::{child_boxes_lenient, child_payloads, find_box_lenient, utf16_be};

/// The upper half of Mac OS Roman, which `QuickTime` text in a Macintosh language is in.
const MAC_ROMAN: &str = "ÄÅÇÉÑÖÜáàâäãåçéèêëíìîïñóòôöõúùûü†°¢£§•¶ß®©™´¨≠ÆØ∞±≤≥¥µ∂∑∏π∫ªºΩæø\
¿¡¬√ƒ≈∆«»…\u{A0}ÀÃÕŒœ–—“”‘’÷◊ÿŸ⁄€‹›ﬁﬂ‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ\u{F8FF}ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ";

/// The canonical `(key, value)` pairs of every `udta` in the movie, in order. A value
/// that cannot be read is `None`, and a blank one is left out.
pub(super) fn read_tags(buf: &[u8]) -> Vec<(&'static str, Option<String>)> {
    let Some(moov) = find_box_lenient(buf, b"moov") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for udta in child_payloads(moov.payload(buf), b"udta") {
        for b in child_boxes_lenient(udta) {
            let payload = b.payload(udta);
            let text = match &b.kind {
                b"cprt" => Some(("copyright", iso_copyright(payload))),
                b"\xa9cpy" => Some(("copyright", classic_text(payload))),
                [0xA9, ..] => {
                    crate::tagmap::mp4_atom_to_key(&b.kind).map(|key| (key, classic_text(payload)))
                }
                _ => None,
            };
            out.extend(text.filter(|(_, text)| text.as_deref() != Some("")));
        }
    }
    out
}

/// A `cprt` box's notice (ISO/IEC 14496-12 §8.10.2): version and flags, a packed
/// language, and a NUL-terminated string, in UTF-16 when it opens with a byte-order
/// mark and UTF-8 otherwise.
fn iso_copyright(payload: &[u8]) -> Option<String> {
    unicode(payload.get(6..)?)
}

/// The first text of a classic `QuickTime` atom: a list of them, one per language, each
/// a 16-bit length and language code before the characters.
fn classic_text(payload: &[u8]) -> Option<String> {
    let &[l0, l1, c0, c1] = payload.first_chunk()?;
    // The length is of the text, though Apple's document counts these four bytes too,
    // and some writers go by it: then only so do the entries fill the atom.
    let len = usize::from(u16::from_be_bytes([l0, l1]));
    let (text_only, with_header) = (payload[4..].get(..len), payload.get(4..len));
    let text = if !entries_fill(payload, 4) && entries_fill(payload, 0) {
        with_header
    } else {
        text_only.or(with_header)
    }?;
    if let Some(text) = unicode(text) {
        return Some(text);
    }
    let text = text.split(|&b| b == 0).next()?;
    // Codes below 0x400 are Macintosh languages, 0x7FFF is one not given, and others
    // are packed ISO ones.
    matches!(u16::from_be_bytes([c0, c1]), 0..0x400 | 0x7FFF).then(|| {
        let ascii = (0..0x80).map(char::from);
        let table: Vec<char> = ascii.chain(MAC_ROMAN.chars()).collect();
        text.iter().map(|&b| table[usize::from(b)]).collect()
    })
}

/// Do the entries of a classic atom end where it does, if each is `extra` bytes longer
/// than its length says?
fn entries_fill(mut payload: &[u8], extra: usize) -> bool {
    while let Some(&[l0, l1, _, _]) = payload.first_chunk() {
        let len = usize::from(u16::from_be_bytes([l0, l1])) + extra;
        match payload.get(len..) {
            Some(rest) if len >= 4 => payload = rest,
            _ => return false,
        }
    }
    payload.is_empty()
}

/// `text` up to its first NUL, if it is UTF-16 that opens with a byte-order mark, or
/// UTF-8.
fn unicode(text: &[u8]) -> Option<String> {
    if text.starts_with(&[0xFE, 0xFF]) {
        let text = utf16_be(&text[..text.len() & !1])?;
        return text.split('\0').next().map(str::to_string);
    }
    let text = text.split(|&b| b == 0).next()?;
    std::str::from_utf8(text).ok().map(str::to_string)
}
