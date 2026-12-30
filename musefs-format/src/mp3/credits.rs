//! The credits of an ID3 tag, as text tags and as frames.
//!
//! `TIPL` and `TMCL` (`ID3v2.4.0-frames` §4.2.2) are lists of a role and a name in turn. The
//! store has them as text, so that an edit replaces one (#937): five roles of `TIPL` under
//! the keys that Picard has for them, and every other credit as a `performer`, `Name (Role)`.
//! Credits that would not come back from that are kept as the frames they are.

use std::borrow::Cow;

use crate::input::{BinaryTagInput, EmbeddedBinaryTag, TagInput};

/// The roles in `TIPL` with a key of their own: key, and role as Picard writes it.
const ROLES: [(&str, &str); 5] = [
    ("arranger", "arranger"),
    ("producer", "producer"),
    ("engineer", "engineer"),
    ("mixer", "mix"),
    ("djmixer", "DJ-mix"),
];
const PERFORMER: &str = "performer";

/// Is `key` that of a frame of credits, as the store has it? `IPLS` is from older stores.
pub fn is_credits_frame(key: &str) -> bool {
    matches!(key, "TIPL" | "IPLS" | "TMCL")
}

/// Is `key` one whose values are credits? Another spelling is a custom tag of its own.
fn is_credit(key: &str) -> bool {
    key == PERFORMER || role_of(key).is_some()
}

fn role_of(key: &str) -> Option<&'static str> {
    ROLES.iter().find(|(k, _)| *k == key).map(|(_, role)| *role)
}

/// The frames of credits among `binary_tags` as text tags. `None` if there are none, or if
/// the frames are to stay whole: they would not come back with the same roles and names, or
/// one of the `keys` of the text tags is that of a credit, which could not be told from these, or
/// that of a frame, or there are more than `room`.
///
/// For the tags of a whole file, when all of them are merged. A tag that a later one replaces
/// has no say, and `TIPL` and `TMCL` can come from two.
pub fn credits_as_text(
    keys: &[Cow<str>],
    binary_tags: &[EmbeddedBinaryTag],
    room: usize,
) -> Option<Vec<(String, String)>> {
    let mut frames = binary_tags
        .iter()
        .filter(|b| is_credits_frame(&b.key))
        .peekable();
    frames.peek()?;
    if keys
        .iter()
        .any(|key| is_credit(key) || is_credits_frame(key))
    {
        return None;
    }
    let mut credits = Vec::new();
    for frame in frames {
        let people = strings(&frame.payload, 2 * (room - credits.len()))?;
        let (pairs, rest) = people.as_chunks::<2>();
        if !rest.is_empty() {
            return None;
        }
        for [role, name] in pairs {
            credits.push(as_text(frame.key == "TMCL", role, name)?);
        }
    }
    Some(credits)
}

/// One credit as a text tag, if it would come back from that.
fn as_text(musician: bool, role: &str, name: &str) -> Option<(String, String)> {
    if name.is_empty() {
        return None;
    }
    let known = ROLES.iter().find(|(_, r)| r.eq_ignore_ascii_case(role));
    if let Some((key, _)) = known.filter(|_| !musician) {
        return Some(((*key).to_string(), name.to_string()));
    }
    // Picard writes a performer without a role so.
    let role = if role == PERFORMER { "" } else { role };
    let value = match role {
        "" => name.to_string(),
        _ => format!("{name} ({role})"),
    };
    (name_and_role(&value) == (name, role)).then(|| (PERFORMER.to_string(), value))
}

/// `Name (Role)` taken apart. The role is what the last brackets hold, and can have some
/// itself. It is empty if there is none.
fn name_and_role(value: &str) -> (&str, &str) {
    let mut depth = 0;
    for (at, c) in value.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' => depth -= 1,
            _ => {}
        }
        // Not closed at the very end.
        if depth == 0 && !value.ends_with(')') {
            break;
        }
        if depth == 0 {
            let role = &value[at + 1..value.len() - 1];
            return match value[..at].strip_suffix(' ') {
                Some(name) if !name.is_empty() && !role.is_empty() => (name, role),
                _ => (value, ""),
            };
        }
    }
    (value, "")
}

/// The strings in a frame's body, an encoding and a list that NULs separate. `None` if it does
/// not decode, or if there are more than `most`. They are counted first: a frame can be 16 MiB of
/// NULs, and an empty `String` is 24 bytes.
fn strings(body: &[u8], most: usize) -> Option<Vec<String>> {
    let (&encoding, text) = body.split_first()?;
    let count = match encoding {
        1 | 2 => text
            .as_chunks::<2>()
            .0
            .split(|unit| *unit == [0, 0])
            .count(),
        _ => text.split(|&b| b == 0).count(),
    };
    // One more is what follows the NUL that ends the last one.
    if count > most.saturating_add(1) {
        return None;
    }
    let mut strings: Vec<String> = match encoding {
        0 => text
            .split(|&b| b == 0)
            .map(|s| s.iter().copied().map(char::from).collect())
            .collect(),
        3 => text
            .split(|&b| b == 0)
            .map(|s| String::from_utf8(s.to_vec()).ok())
            .collect::<Option<_>>()?,
        1 | 2 => {
            let (units, rest) = text.as_chunks::<2>();
            if !rest.is_empty() {
                return None;
            }
            // Each string may name its byte order. One that does not has that of the last.
            let mut decode: Option<fn([u8; 2]) -> u16> =
                (encoding == 2).then_some(u16::from_be_bytes);
            units
                .split(|unit| *unit == [0, 0])
                .map(|s| {
                    let s = match s {
                        [[0xFE, 0xFF], s @ ..] => {
                            decode = Some(u16::from_be_bytes);
                            s
                        }
                        [[0xFF, 0xFE], s @ ..] => {
                            decode = Some(u16::from_le_bytes);
                            s
                        }
                        _ => s,
                    };
                    if s.is_empty() {
                        return Some(String::new());
                    }
                    let units: Vec<u16> = s.iter().copied().map(decode?).collect();
                    String::from_utf16(&units).ok()
                })
                .collect::<Option<_>>()?
        }
        _ => return None,
    };
    // What follows the NUL that ends the last one.
    if strings.last().is_some_and(String::is_empty) {
        strings.pop();
    }
    (strings.len() <= most).then_some(strings)
}

/// The id of a frame, and its body.
type Frame = (&'static [u8; 4], Vec<u8>);

/// The frames built from the credits in `tags`, id and body, and the tags that are left.
///
/// A file may have one of each frame. If the store has a whole one, that may hold credits that
/// are nowhere else, so none is built and `tags` stay as they are.
pub(super) fn frames<'a>(
    tags: &'a [TagInput],
    binary_tags: &[BinaryTagInput],
) -> (Vec<Frame>, Cow<'a, [TagInput]>) {
    // A tag without a value credits nobody.
    let is_one = |t: &TagInput| is_credit(&t.key) && !t.value.is_empty();
    let whole = tags.iter().any(|t| is_credits_frame(&t.key))
        || binary_tags.iter().any(|b| is_credits_frame(&b.key));
    if whole || !tags.iter().any(is_one) {
        return (Vec::new(), tags.into());
    }
    let (credits, rest): (Vec<TagInput>, Vec<_>) = tags.iter().cloned().partition(is_one);
    // In UTF-8.
    let (mut involved, mut musicians) = (vec![0x03], vec![0x03]);
    for credit in &credits {
        let (list, role, name) = if let Some(role) = role_of(&credit.key) {
            (&mut involved, role, credit.value.as_str())
        } else {
            let (name, role) = name_and_role(&credit.value);
            let role = if role.is_empty() { PERFORMER } else { role };
            (&mut musicians, role, name)
        };
        for text in [role, name] {
            list.extend_from_slice(text.as_bytes());
            list.push(0);
        }
    }
    let mut frames = vec![(b"TIPL", involved), (b"TMCL", musicians)];
    frames.retain(|(_, body)| body.len() > 1);
    (frames, rest.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::BlobLen;

    fn frame(key: &str, payload: &[u8]) -> EmbeddedBinaryTag {
        EmbeddedBinaryTag {
            key: key.to_string(),
            payload: payload.to_vec(),
        }
    }

    fn text_of(frames: &[(&str, &[u8])]) -> Option<Vec<(String, String)>> {
        let frames: Vec<_> = frames.iter().map(|(k, p)| frame(k, p)).collect();
        credits_as_text(&[], &frames, usize::MAX / 2)
    }

    fn owned(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let owned = |(k, v): &(&str, &str)| ((*k).to_string(), (*v).to_string());
        pairs.iter().map(owned).collect()
    }

    fn built(tags: &[(&str, &str)], whole: &[&str]) -> (Vec<(String, String)>, Vec<String>) {
        let tags: Vec<_> = tags.iter().map(|(k, v)| TagInput::new(k, v)).collect();
        let whole: Vec<_> = whole
            .iter()
            .map(|key| BinaryTagInput {
                key: (*key).to_string(),
                payload_id: 1,
                len: BlobLen::new(4).unwrap(),
            })
            .collect();
        let (frames, rest) = frames(&tags, &whole);
        let shown = |(id, body): (&[u8; 4], Vec<u8>)| {
            assert_eq!(body[0], 3, "UTF-8");
            let body = String::from_utf8(body[1..].to_vec()).unwrap();
            (String::from_utf8(id.to_vec()).unwrap(), body)
        };
        let rest = rest.iter().map(|t| t.key.clone()).collect();
        (frames.into_iter().map(shown).collect(), rest)
    }

    #[test]
    fn each_role_has_its_key_and_the_rest_are_performers() {
        let involved = b"\0Arranger\0A\0producer\0B\0engineer\0C\0mix\0D\0dj-MIX\0E\0mixer\0F\0";
        let musicians = b"\x03guitar\0G\0producer\0H\0performer\0I\0\0J\0drums (kit)\0K\0";
        assert_eq!(
            text_of(&[("TIPL", involved), ("TMCL", musicians)]).unwrap(),
            owned(&[
                ("arranger", "A"),
                ("producer", "B"),
                ("engineer", "C"),
                ("mixer", "D"),
                ("djmixer", "E"),
                ("performer", "F (mixer)"),
                ("performer", "G (guitar)"),
                ("performer", "H (producer)"),
                ("performer", "I"),
                ("performer", "J"),
                ("performer", "K (drums (kit))"),
            ])
        );
        assert_eq!(text_of(&[]), None);
        assert_eq!(text_of(&[("PRIV", b"\0a\0b\0")]), None);
        assert_eq!(
            text_of(&[("TIPL", b"\0")]),
            Some(vec![]),
            "a list of nobody"
        );
    }

    #[test]
    fn credits_that_would_not_come_back_stay_whole() {
        let good: (&str, &[u8]) = ("TIPL", b"\0producer\0Ann\0");
        assert!(text_of(&[good]).is_some());
        for bad in [
            &b"\0producer\0\0"[..],
            b"\0guitar\0\0",
            b"\0performer\0Foo (UK)\0",
            b"\0\0Foo (UK)\0",
            b"\0guitar)\0Ann\0",
            b"\0guitar(\0Ann\0",
            b"\0guitar\0Ann\0drums\0",
            b"\0old people",
            b"\x03producer\0\xFF\0",
            b"\x04producer\0Ann\0",
            b"\x01p\0",               // no byte order
            b"\x02\0p\0",             // half a character
            b"\x02\0p\0\0\xD8\0\0\0", // half a pair
            b"",
        ] {
            assert_eq!(text_of(&[("TMCL", bad)]), None, "{bad:?}");
            assert_eq!(
                text_of(&[good, ("TMCL", bad)]),
                None,
                "both frames, {bad:?}"
            );
            assert_eq!(
                text_of(&[("TMCL", bad), good]),
                None,
                "both frames, {bad:?}"
            );
        }
        // A role that brackets do not confuse, and such a name beside a role.
        assert_eq!(
            text_of(&[("TMCL", b"\0bass\0Foo (UK)\0")]).unwrap(),
            owned(&[("performer", "Foo (UK) (bass)")])
        );
    }

    #[test]
    fn a_custom_tag_named_as_a_credit_keeps_the_frames_whole() {
        let frames = [frame("TIPL", b"\0producer\0Ann\0")];
        // The last ones are of a `TXXX` too. A frame in the store is one that is whole.
        for key in ["producer", "performer", "djmixer", "TIPL", "IPLS", "TMCL"] {
            assert_eq!(credits_as_text(&[key.into()], &frames, 9), None);
        }
        for key in ["PRODUCER", "Performer", "title"] {
            assert!(credits_as_text(&[key.into()], &frames, 9).is_some());
        }
    }

    /// In all frames together, and before the strings are made.
    #[test]
    fn more_credits_than_there_is_room_for_stay_whole() {
        let list = |n: usize, end: &[u8]| {
            let pairs = [&b"guitar\0Ann"[..]].repeat(n).join(&0);
            [b"\0", &pairs[..], end].concat()
        };
        let wide = |n: usize| {
            let text = "\u{FEFF}guitar\0\u{FEFF}Ann\0".repeat(n);
            let units = text.encode_utf16().flat_map(u16::to_le_bytes);
            [1].into_iter().chain(units).collect::<Vec<u8>>()
        };
        let fits =
            |frames: &[EmbeddedBinaryTag], room| credits_as_text(&[], frames, room).is_some();
        for body in [list(3, b"\0"), list(3, b""), wide(3)] {
            let one = [frame("TMCL", &body)];
            assert!(
                fits(&one, 3) && !fits(&one, 2) && !fits(&one, 0),
                "{body:?}"
            );
            let two = [frame("TIPL", &list(2, b"\0")), frame("TMCL", &body)];
            assert!(fits(&two, 5) && !fits(&two, 4), "{body:?}");
        }
        assert_eq!(strings(&vec![0; 1 << 24], 8192), None);
        assert_eq!(strings(b"\0a\0b\0", 2).unwrap(), ["a", "b"]);
        assert_eq!(strings(b"\0a\0b\0c", 2), None);
    }

    #[test]
    fn every_encoding_is_read() {
        let utf16 = |s: &str, unit: fn(u16) -> [u8; 2]| -> Vec<u8> {
            s.encode_utf16().flat_map(unit).collect()
        };
        let (le, be) = (
            u16::to_le_bytes as fn(u16) -> _,
            u16::to_be_bytes as fn(u16) -> _,
        );
        let want = owned(&[("producer", "Zoë 😀")]);
        let bodies = [
            [&b"\x03"[..], "producer\0Zoë 😀\0".as_bytes()].concat(),
            // The last one need not be ended.
            [&b"\x03"[..], "producer\0Zoë 😀".as_bytes()].concat(),
            [&[1][..], &utf16("\u{FEFF}producer\0\u{FEFF}Zoë 😀\0", le)].concat(),
            [&[1][..], &utf16("\u{FEFF}producer\0\u{FEFF}Zoë 😀\0", be)].concat(),
            // A byte order given once, and one of each.
            [&[1][..], &utf16("\u{FEFF}producer\0Zoë 😀\0", le)].concat(),
            [
                &[1][..],
                &utf16("\u{FEFF}producer\0", le),
                &utf16("\u{FEFF}Zoë 😀", be),
            ]
            .concat(),
            [&[2][..], &utf16("producer\0Zoë 😀\0", be)].concat(),
        ];
        for body in &bodies {
            assert_eq!(text_of(&[("TIPL", body)]).as_ref(), Some(&want), "{body:?}");
        }
        assert_eq!(
            text_of(&[("TIPL", b"\0producer\0Zo\xEB\0")]).unwrap(),
            owned(&[("producer", "Zoë")])
        );
        // An empty name with a byte order is an empty name.
        let empty = [&[1][..], &utf16("\u{FEFF}producer\0\u{FEFF}\0", le)].concat();
        assert_eq!(text_of(&[("TIPL", &empty)]), None);
    }

    #[test]
    fn credits_are_served_in_the_frame_of_their_role() {
        let tags = [
            ("performer", "Ann (guitar)"),
            ("mixer", "Bo"),
            ("title", "t"),
            ("performer", "Cy"),
            ("producer", "Di"),
            ("PRODUCER", "custom"),
            ("engineer", ""),
            ("performer", "Ed (kit (left))"),
            ("performer", "(who)"),
            ("performer", "Fay ()"),
            ("performer", "G) (x"),
            ("performer", "Hal(bass)"),
        ];
        let (frames, rest) = built(&tags, &["PRIV"]);
        let musicians = "guitar\0Ann\0performer\0Cy\0kit (left)\0Ed\0performer\0(who)\0\
            performer\0Fay ()\0performer\0G) (x\0performer\0Hal(bass)\0";
        assert_eq!(
            frames,
            owned(&[("TIPL", "mix\0Bo\0producer\0Di\0"), ("TMCL", musicians)])
        );
        assert_eq!(rest, ["title", "PRODUCER", "engineer"]);
        // One frame alone.
        assert_eq!(
            built(&tags[..1], &[]).0,
            owned(&[("TMCL", "guitar\0Ann\0")])
        );
        assert_eq!(built(&tags[1..2], &[]).0, owned(&[("TIPL", "mix\0Bo\0")]));
    }

    #[test]
    fn a_whole_frame_in_the_store_keeps_credits_out_of_frames() {
        for whole in ["TIPL", "IPLS", "TMCL"] {
            assert_eq!(built(&[("producer", "x")], &[whole]).0, [], "{whole}");
            let as_text = [("producer", "x"), (whole, "y")];
            assert_eq!(
                built(&as_text, &[]),
                (vec![], vec!["producer".into(), whole.into()])
            );
        }
    }
}
