//! Text directly in a `udta`, outside iTunes' and `QuickTime`'s metadata boxes (#821):
//! the classic `QuickTime` text atoms (`©nam`, …), and the ISO `cprt` box.

use super::{child_boxes_lenient, child_payloads, find_box_lenient, utf16_be};

/// The upper half of Mac OS Roman, which `QuickTime` text in a Macintosh language is in.
const MAC_ROMAN: &str = "ÄÅÇÉÑÖÜáàâäãåçéèêëíìîïñóòôöõúùûü†°¢£§•¶ß®©™´¨≠ÆØ∞±≤≥¥µ∂∑∏π∫ªºΩæø\
¿¡¬√ƒ≈∆«»…\u{A0}ÀÃÕŒœ–—“”‘’÷◊ÿŸ⁄€‹›ﬁﬂ‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ\u{F8FF}ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ";

/// The canonical `(key, value)` pairs of every `udta` in the movie, in order.
pub(super) fn read_tags(buf: &[u8]) -> Vec<(&'static str, String)> {
    let Some(moov) = find_box_lenient(buf, b"moov") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for udta in child_payloads(moov.payload(buf), b"udta") {
        for b in child_boxes_lenient(udta) {
            let payload = b.payload(udta);
            let text = match &b.kind {
                b"cprt" => iso_copyright(payload).map(|text| ("copyright", text)),
                b"\xa9cpy" => classic_text(payload).map(|text| ("copyright", text)),
                [0xA9, ..] => crate::tagmap::mp4_atom_to_key(&b.kind)
                    .and_then(|key| Some((key, classic_text(payload)?))),
                _ => None,
            };
            out.extend(text.filter(|(_, text)| !text.is_empty()));
        }
    }
    out
}

/// A `cprt` box's notice (ISO/IEC 14496-12 §8.10.2): version and flags, a packed
/// language, and a NUL-terminated string, in UTF-16 when it opens with a byte-order
/// mark and UTF-8 otherwise.
fn iso_copyright(payload: &[u8]) -> Option<String> {
    let text = payload.get(6..)?;
    if text.starts_with(&[0xFE, 0xFF]) {
        let text = utf16_be(&text[..text.len() & !1])?;
        return text.split('\0').next().map(str::to_string);
    }
    utf8(text)
}

/// The first text of a classic `QuickTime` atom: a list of them, one per language, each
/// a 16-bit length and language code before the characters.
fn classic_text(payload: &[u8]) -> Option<String> {
    let &[l0, l1, c0, c1] = payload.first_chunk()?;
    let text = payload[4..].get(..usize::from(u16::from_be_bytes([l0, l1])))?;
    let text = text.split(|&b| b == 0).next()?;
    if let Ok(text) = std::str::from_utf8(text) {
        return Some(text.to_string());
    }
    // Codes below 0x400 are Macintosh languages, others packed ISO ones.
    (u16::from_be_bytes([c0, c1]) < 0x400).then(|| {
        let ascii = (0..0x80).map(char::from);
        let table: Vec<char> = ascii.chain(MAC_ROMAN.chars()).collect();
        text.iter().map(|&b| table[usize::from(b)]).collect()
    })
}

/// `text` up to its first NUL, if it is UTF-8.
fn utf8(text: &[u8]) -> Option<String> {
    let text = text.split(|&b| b == 0).next()?;
    std::str::from_utf8(text).ok().map(str::to_string)
}
