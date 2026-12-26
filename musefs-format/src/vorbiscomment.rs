//! VorbisComment body build/parse, shared by FLAC's VORBIS_COMMENT block and the
//! Ogg codecs' comment packets. This is the body only: it never includes the
//! Vorbis framing bit or any codec-specific magic.

use crate::bytes::read_u32_le;
use crate::error::{FormatError, Result};
use crate::input::TagInput;
use crate::skipped::{Skipped, shown};

pub(crate) const VENDOR: &str = "musefs";

/// True if `key` is a legal VorbisComment field name: one or more characters in
/// ASCII 0x20..=0x7D, excluding 0x3D (`=`). This is the Vorbis spec grammar and
/// matches what mutagen/TagLib enforce when writing. Non-ASCII, control chars,
/// `=`, and the empty string are all rejected.
pub fn is_valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| (0x20..=0x7D).contains(&b) && b != b'=')
}

/// [`is_valid_key`] for FLAC, native or in Ogg, whose own specification allows `~`
/// too (RFC 9639 §8.6).
pub fn is_valid_flac_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| (0x20..=0x7E).contains(&b) && b != b'=')
}

/// The comments for `tags`, less those whose key `is_valid` refuses.
pub(crate) fn build(tags: &[TagInput], is_valid: fn(&str) -> bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(
        &u32::try_from(VENDOR.len())
            .map_err(|_| FormatError::TooLarge)?
            .to_le_bytes(),
    );
    out.extend_from_slice(VENDOR.as_bytes());
    // Skip keys outside the Vorbis field-name grammar (e.g. an `=` key would shift
    // the key/value boundary on re-parse). build() is the single enforcement point,
    // so it stays total for any caller — including the fuzz harness.
    let valid: Vec<&TagInput> = tags.iter().filter(|t| is_valid(&t.key)).collect();
    out.extend_from_slice(
        &u32::try_from(valid.len())
            .map_err(|_| FormatError::TooLarge)?
            .to_le_bytes(),
    );
    for t in valid {
        let field = crate::tagmap::key_to_vorbis(&t.key)
            .map_or_else(|| t.key.to_ascii_uppercase(), str::to_string);
        let comment = format!("{field}={}", t.value);
        out.extend_from_slice(
            &u32::try_from(comment.len())
                .map_err(|_| FormatError::TooLarge)?
                .to_le_bytes(),
        );
        out.extend_from_slice(comment.as_bytes());
    }
    Ok(out)
}

/// What a comment list holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Comments {
    pub tags: Vec<(String, String)>,
    /// Why each comment that could not be read was passed over.
    pub skipped: Skipped,
    /// Where the list ends, when all of it is there.
    pub end: Option<usize>,
}

/// Parse a comment list into `(key, value)` pairs. A comment that cannot be read is
/// passed over by itself (#816), and one without a `=` or a field name is no tag.
pub fn parse(body: &[u8]) -> Comments {
    let mut comments = Comments::default();
    match parse_into(body, &mut comments) {
        Ok(end) => comments.end = Some(end),
        Err(_) => comments
            .skipped
            .add(|| "the comment list is cut short".to_string()),
    }
    comments
}

fn nameless(comment: &[u8], skipped: &mut Skipped) {
    skipped.add(|| format!("the comment {}: it has no field name", shown(comment)));
}

fn parse_into(body: &[u8], out: &mut Comments) -> Result<usize> {
    let vendor_len = read_u32_le(body, 0)? as usize;
    let mut pos = 4 + vendor_len;
    let count = read_u32_le(body, pos)? as usize;
    pos += 4;
    for _ in 0..count {
        let clen = read_u32_le(body, pos)? as usize;
        pos += 4;
        let comment = body.get(pos..pos + clen).ok_or(FormatError::Malformed)?;
        pos += clen;
        let Some(eq) = comment.iter().position(|&b| b == b'=') else {
            if !comment.is_empty() {
                nameless(comment, &mut out.skipped);
            }
            continue;
        };
        let (field, value) = (&comment[..eq], &comment[eq + 1..]);
        // A comment whose field name is empty (e.g. "=value") is malformed and
        // must not become an empty-key tag. The first-`=` split is preserved.
        if field.is_empty() {
            nameless(comment, &mut out.skipped);
            continue;
        }
        if let (Ok(field), Ok(value)) = (std::str::from_utf8(field), std::str::from_utf8(value)) {
            let key = crate::tagmap::vorbis_to_key(field)
                .map_or_else(|| field.to_string(), str::to_string);
            out.tags.push((key, value.to_string()));
        } else {
            out.skipped
                .add(|| format!("{}: it is not UTF-8", shown(field)));
        }
    }
    Ok(pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::TagInput;

    #[test]
    fn the_length_is_told_without_building_the_block() {
        let pairs = [
            ("title", "Song"),
            ("tracknumber", "1"),
            ("My Key", "vål"),
            ("no=key", "x"),
            ("nø", "x"),
            ("", "x"),
            ("tilde~", ""),
        ];
        for count in 0..=pairs.len() {
            let tags: Vec<TagInput> = (pairs[..count].iter())
                .map(|(k, v)| TagInput::new(k, v))
                .collect();
            let built = build(&tags, is_valid_flac_key).unwrap().len() as u64;
            let told = crate::flac::comment_block_len(pairs[..count].iter().copied());
            assert_eq!(told, built, "{:?}", &pairs[..count]);
        }
    }

    #[test]
    fn build_skips_keys_outside_vorbis_grammar() {
        // The issue's case: an `a=b` key would otherwise synthesize `A=B=c` and
        // shift the boundary on re-parse. Empty keys are also dropped. Valid keys
        // keep their order, and the comment count reflects only survivors.
        let tags = vec![
            TagInput::new("artist", "Alice"),
            TagInput::new("a=b", "c"),
            TagInput::new("", "x"),
            TagInput::new("title", "Song"),
        ];
        let body = build(&tags, is_valid_key).unwrap();
        let parsed = parse(&body).tags;
        assert_eq!(
            parsed,
            vec![
                ("artist".to_string(), "Alice".to_string()),
                ("title".to_string(), "Song".to_string()),
            ]
        );
    }

    #[test]
    fn build_is_total_over_arbitrary_keys() {
        // build() must remain total: it has no assert guarding key validity, so the
        // fuzz harness can feed it arbitrary keys. It must never panic and must emit
        // only valid comments.
        let tags = vec![
            TagInput::new("a=b=c", "v"),
            TagInput::new("\u{0}\u{1}", "v"),
            TagInput::new("ok", "v"),
        ];
        let body = build(&tags, is_valid_key).unwrap();
        let parsed = parse(&body).tags;
        assert_eq!(parsed, vec![("OK".to_string(), "v".to_string())]);
    }

    #[test]
    fn build_then_parse_round_trips() {
        let tags = vec![
            TagInput::new("artist", "Boards of Canada"),
            TagInput::new("title", "Roygbiv"),
        ];
        let body = build(&tags, is_valid_key).unwrap();
        let parsed = parse(&body).tags;
        assert_eq!(
            parsed,
            vec![
                ("artist".to_string(), "Boards of Canada".to_string()),
                ("title".to_string(), "Roygbiv".to_string()),
            ]
        );
    }

    #[test]
    fn parse_rejects_bogus_huge_count_without_oom() {
        // vendor_len = 0, then count = u32::MAX, then no comment data.
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes()); // vendor_len = 0
        body.extend_from_slice(&u32::MAX.to_le_bytes()); // count ~= 4 billion; cap prevents OOM
        let comments = parse(&body);
        assert!(comments.tags.is_empty() && comments.end.is_none());
        assert_eq!(comments.skipped, ["the comment list is cut short"]);
    }

    #[test]
    fn is_valid_key_enforces_vorbis_grammar() {
        // Legal: one-or-more ASCII 0x20..=0x7D, excluding '=' (0x3D).
        assert!(is_valid_key("title"));
        assert!(is_valid_key("CUSTOM_THING"));
        assert!(is_valid_key("}")); // 0x7D, upper bound
        assert!(is_valid_key(" ")); // 0x20, lower bound
        // Illegal.
        assert!(!is_valid_key("")); // empty
        assert!(!is_valid_key("a=b")); // contains '='
        assert!(!is_valid_key("a\u{1f}b")); // control char 0x1F
        assert!(!is_valid_key("a\u{7f}b")); // DEL 0x7F
        assert!(!is_valid_key("a~b")); // 0x7E, just past upper bound
        assert!(!is_valid_key("género")); // non-ASCII high bytes
    }

    /// FLAC's own grammar allows one character more (RFC 9639 §8.6, #825).
    #[test]
    fn a_flac_key_may_hold_a_tilde() {
        for key in ["title", " ", "}", "a~b"] {
            assert!(is_valid_flac_key(key), "{key:?}");
        }
        for key in ["", "a=b", "a\u{1f}b", "a\u{7f}b", "género"] {
            assert!(!is_valid_flac_key(key), "{key:?}");
        }
        let tags = [TagInput::new("my~key", "x")];
        let written = |valid| parse(&build(&tags, valid).unwrap()).tags;
        assert_eq!(written(is_valid_flac_key).len(), 1);
        assert!(written(is_valid_key).is_empty());
    }

    /// #816: a comment that is not UTF-8 costs no other, and the list still has an end.
    #[test]
    fn a_bad_comment_is_passed_over_by_itself() {
        let mut body = 0u32.to_le_bytes().to_vec();
        let comments: [&[u8]; 7] = [
            b"TITLE=x",
            b"COMMENT=\xE9",
            b"F\xFFO=y",
            b"none",
            b"=nameless",
            b"",
            b"ARTIST=y",
        ];
        body.extend_from_slice(&7u32.to_le_bytes());
        for c in comments {
            body.extend_from_slice(&u32::try_from(c.len()).unwrap().to_le_bytes());
            body.extend_from_slice(c);
        }
        let len = body.len();
        body.extend_from_slice(b"after");
        let got = parse(&body);
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(got.tags, [pair("title", "x"), pair("artist", "y")]);
        let why = [
            "COMMENT: it is not UTF-8",
            "F\\xffO: it is not UTF-8",
            "the comment none: it has no field name",
            "the comment =nameless: it has no field name",
        ];
        assert_eq!(got.skipped, why);
        assert_eq!(got.end, Some(len));

        // Cut inside the last comment: those before it are kept.
        let cut = parse(&body[..len - 1]);
        assert_eq!(cut.tags, [pair("title", "x")]);
        assert_eq!((cut.skipped.all().len(), cut.end), (5, None));
    }

    #[test]
    fn parse_canonicalizes_known_fields_and_preserves_unknown() {
        let tags = vec![
            TagInput::new("albumartist", "VA"),
            TagInput::new("custom_thing", "x"),
        ];
        let body = build(&tags, is_valid_key).unwrap();
        let parsed = parse(&body).tags;
        // build upper-cases unknown keys; parse folds known fields to canonical,
        // keeps unknown verbatim.
        assert_eq!(parsed[0], ("albumartist".to_string(), "VA".to_string()));
        assert_eq!(parsed[1], ("CUSTOM_THING".to_string(), "x".to_string()));
    }

    fn body_with_one_comment(comment: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&u32::try_from(VENDOR.len()).unwrap().to_le_bytes());
        body.extend_from_slice(VENDOR.as_bytes());
        body.extend_from_slice(&1u32.to_le_bytes()); // count = 1
        body.extend_from_slice(&u32::try_from(comment.len()).unwrap().to_le_bytes());
        body.extend_from_slice(comment.as_bytes());
        body
    }

    #[test]
    fn parse_skips_empty_field_name() {
        // A "=value" comment has no field name; it must not become an empty-key tag.
        assert!(parse(&body_with_one_comment("=value")).tags.is_empty());
    }

    #[test]
    fn parse_splits_on_first_equals() {
        // The exact boundary the issue is about: A=B=c -> key "A", value "B=c".
        let parsed = parse(&body_with_one_comment("A=B=c")).tags;
        assert_eq!(parsed, vec![("A".to_string(), "B=c".to_string())]);
    }
}
