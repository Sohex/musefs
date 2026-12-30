use musefs_core::{Template, TemplateError};
use proptest::prelude::*;
use std::collections::BTreeMap;

fn fields<'a>(pairs: &[(&str, &'a str)]) -> BTreeMap<String, &'a str> {
    pairs.iter().map(|&(k, v)| (k.to_string(), v)).collect()
}

fn owned(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn parse(t: &str) -> Template {
    Template::parse(t).expect("valid template")
}

#[test]
fn substitutes_dollar_and_braced_fields_and_appends_ext() {
    let f = fields(&[
        ("albumartist", "Pink Floyd"),
        ("album", "Animals"),
        ("title", "Pigs"),
    ]);
    let path =
        parse("$albumartist/${album}/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Pink Floyd/Animals/Pigs.flac");
}

#[test]
fn missing_field_uses_per_field_fallback_then_default() {
    let f = fields(&[("title", "Untitled Track")]);
    let fallbacks = owned(&[("albumartist", "Unknown Artist")]);
    let path = parse("$albumartist/$album/$title").render(&f, &fallbacks, "Unknown", "flac");
    assert_eq!(path, "Unknown Artist/Unknown/Untitled Track.flac");
}

#[test]
fn sanitizes_path_illegal_characters_in_values() {
    let f = fields(&[("artist", "AC/DC"), ("title", "Back\u{0000}In")]);
    let path = parse("$artist/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "AC_DC/Back_In.flac");
}

#[test]
fn lone_dollar_stays_literal() {
    let f = fields(&[("title", "Song")]);
    // '$' before a non-field char, and a trailing '$', both stay literal;
    // the non-field char after the lone '$' is kept.
    let path = parse("100$ bill/$title$").render(&f, &BTreeMap::new(), "Unknown", "mp3");
    assert_eq!(path, "100$ bill/Song$.mp3");
}

#[test]
fn unterminated_brace_is_rejected() {
    assert!(matches!(
        Template::parse("${album"),
        Err(TemplateError::UnterminatedField)
    ));
    // A `$!{` path field is equally strict.
    assert!(matches!(
        Template::parse("$!{beets_path"),
        Err(TemplateError::UnterminatedField)
    ));
}

#[test]
fn fallback_chain_uses_first_present_candidate() {
    let f = fields(&[("artist", "Beck"), ("title", "Loser")]);
    let path =
        parse("${albumartist|artist}/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Beck/Loser.flac");
}

#[test]
fn fallback_chain_skips_empty_value() {
    let f = fields(&[("albumartist", ""), ("artist", "Beck"), ("title", "Loser")]);
    let path =
        parse("${albumartist|artist}/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Beck/Loser.flac");
}

#[test]
fn fallback_chain_all_empty_falls_to_default_at_top_level() {
    let f = fields(&[("title", "Loser")]);
    let path =
        parse("${albumartist|artist}/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Unknown/Loser.flac");
}

#[test]
fn field_names_are_case_insensitive() {
    let f = fields(&[("albumartist", "VA")]);
    let path = parse("$AlbumArtist").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "VA.flac");
}

#[test]
fn section_suppressed_when_field_absent() {
    let f = fields(&[("album", "LP")]);
    let path = parse("$album[ - CD $disc]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "LP.flac");
}

#[test]
fn section_emitted_when_field_present() {
    let f = fields(&[("album", "LP"), ("disc", "2")]);
    let path = parse("$album[ - CD $disc]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "LP - CD 2.flac");
}

#[test]
fn nested_section_outer_kept_inner_dropped() {
    let f = fields(&[("artist", "AC"), ("album", "LP"), ("title", "Song")]);
    let path =
        parse("$artist[/[$date - ]$album]/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "AC/LP/Song.flac");
}

#[test]
fn nested_section_inner_present_renders_prefix() {
    let f = fields(&[
        ("artist", "AC"),
        ("date", "1999"),
        ("album", "LP"),
        ("title", "Song"),
    ]);
    let path =
        parse("$artist[/[$date - ]$album]/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "AC/1999 - LP/Song.flac");
}

#[test]
fn section_all_referenced_fields_empty_is_suppressed() {
    let f = fields(&[("album", "LP")]);
    let path = parse("$album[ $[$date$]]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "LP.flac");
}

#[test]
fn escaped_brackets_render_literally_inside_kept_section() {
    let f = fields(&[("album", "LP"), ("date", "1999")]);
    let path = parse("$album[ $[$date$]]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "LP [1999].flac");
}

#[test]
fn empty_field_inside_kept_section_renders_blank_not_default() {
    let f = fields(&[("album", "LP")]);
    let path = parse("[$album$disc]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "LP.flac");
}

#[test]
fn empty_section_emits_nothing() {
    let f = fields(&[("title", "Song")]);
    let path = parse("$title[]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Song.flac");
}

#[test]
fn path_field_keeps_slashes_as_separators() {
    let f = fields(&[("p", "Pink Floyd/Animals/01 Pigs")]);
    let path = parse("$!{p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Pink Floyd/Animals/01 Pigs.flac");
}

#[test]
fn path_field_drops_empty_and_dot_segments() {
    let f = fields(&[("p", "a//../b/./c")]);
    let path = parse("$!{p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "a/b/c.flac");
}

#[test]
fn path_field_all_segments_dropped_falls_to_default() {
    let f = fields(&[("p", "..")]);
    let path = parse("$!{p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Unknown.flac");
}

#[test]
fn path_field_fallback_chain() {
    let f = fields(&[("lidarr_path", "Artist/Album/Song")]);
    let path = parse("$!{beets_path|lidarr_path}").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Artist/Album/Song.flac");
}

#[test]
fn path_field_sanitizes_control_chars_within_segments() {
    let f = fields(&[("p", "a\u{0001}b/c")]);
    let path = parse("$!{p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "a_b/c.flac");
}

#[test]
fn escaped_brackets_at_top_level_render_literally() {
    let f = fields(&[("title", "Song")]);
    let path = parse("$[$title$]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "[Song].flac");
}

#[test]
fn stray_closing_bracket_is_literal() {
    let f = fields(&[("title", "Song")]);
    let path = parse("$title]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Song].flac");
}

#[test]
fn unclosed_section_is_rejected() {
    assert!(matches!(
        Template::parse("$album[ CD $disc"),
        Err(TemplateError::UnclosedSection)
    ));
    // A balanced section still parses and renders.
    let f = fields(&[("album", "LP"), ("disc", "2")]);
    let path = parse("$album[ CD $disc]").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "LP CD 2.flac");
}

#[test]
fn dollar_bang_without_brace_stays_literal() {
    let f = fields(&[("title", "Song")]);
    let path = parse("$!x/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "$!x/Song.flac");
}

#[test]
fn empty_braced_field_is_absent() {
    let f = fields(&[("title", "Song")]);
    let path = parse("${}/$title").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "Unknown/Song.flac");
}

proptest! {
    // An arbitrary template either fails to parse or renders without panicking;
    // a path field over an adversarial value yields only safe components.
    #[test]
    fn render_never_panics_and_path_fields_stay_safe(tmpl in ".{0,64}", value in ".{0,64}") {
        let f = fields(&[("p", value.as_str())]);

        // arbitrary templates must parse-or-reject, never panic on render
        if let Ok(t) = Template::parse(&tmpl) {
            let _ = t.render(&f, &BTreeMap::new(), "Unknown", "flac");
        }

        // a path field over an adversarial value yields only safe components
        let rendered = parse("$!{p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
        let body = rendered.strip_suffix(".flac").expect("ext appended");
        for component in body.split('/') {
            prop_assert!(!component.is_empty());
            prop_assert_ne!(component, ".");
            prop_assert_ne!(component, "..");
        }
    }
}

#[test]
fn path_field_neutralizes_traversal_values() {
    for value in [
        "../../etc/passwd",
        "/abs/path",
        "a/../../b",
        "....//",
        "/",
        "..",
        ".",
    ] {
        let f = fields(&[("p", value)]);
        let rendered = parse("$!{p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
        let body = rendered.strip_suffix(".flac").unwrap();
        for component in body.split('/') {
            assert!(!component.is_empty(), "empty component from {value:?}");
            assert_ne!(component, ".", "'.' component from {value:?}");
            assert_ne!(component, "..", "'..' component from {value:?}");
        }
    }
}

#[test]
fn path_field_segment_count_is_capped() {
    // MAX_PATH_FIELD_SEGMENTS is a private const = 64 in template.rs. A hostile
    // 256 KiB `a/a/a/...` tag would expand to tens of thousands of segments; the
    // cap clamps the rendered path to at most 64 directory components.
    let value = vec!["a"; 200].join("/");
    let f = fields(&[("p", value.as_str())]);
    let rendered = parse("$!{p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
    let body = rendered.strip_suffix(".flac").expect("ext appended");
    assert_eq!(
        body.split('/').count(),
        64,
        "clamped to MAX_PATH_FIELD_SEGMENTS"
    );
}

#[test]
fn path_field_under_cap_is_unchanged() {
    let f = fields(&[("p", "a/b/c")]);
    let rendered = parse("$!{p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(rendered, "a/b/c.flac");
}

#[test]
fn template_literal_nul_is_rejected() {
    assert!(matches!(
        Template::parse("a\0b/$title"),
        Err(TemplateError::ControlByte { byte: 0 })
    ));
}

#[test]
fn template_literal_control_byte_is_rejected() {
    assert!(matches!(
        Template::parse("a\u{01}b"),
        Err(TemplateError::ControlByte { byte: 1 })
    ));
}

#[test]
fn bracket_escapes_and_slashes_still_parse() {
    let path = parse("$[$title$]/a/b").render(
        &fields(&[("title", "X")]),
        &BTreeMap::new(),
        "Unknown",
        "flac",
    );
    assert_eq!(path, "[X]/a/b.flac");
}

#[test]
fn checked_render_returns_path_when_all_top_level_fields_present() {
    let f = fields(&[("albumartist", "AC"), ("album", "LP"), ("title", "Song")]);
    assert_eq!(
        parse("$albumartist/$album/$title").render_checked(&f, &BTreeMap::new(), "flac"),
        Some("AC/LP/Song.flac".to_string())
    );
}

#[test]
fn checked_render_returns_none_when_top_level_field_missing() {
    let f = fields(&[("album", "LP"), ("title", "Song")]);
    assert_eq!(
        parse("$albumartist/$album/$title").render_checked(&f, &BTreeMap::new(), "flac"),
        None
    );
}

#[test]
fn checked_render_ignores_missing_fields_inside_sections() {
    let f = fields(&[("album", "LP")]);
    assert_eq!(
        parse("$album[ - CD $disc]").render_checked(&f, &BTreeMap::new(), "flac"),
        Some("LP.flac".to_string())
    );
}

#[test]
fn checked_render_counts_fallback_chain_as_present() {
    let f = fields(&[("artist", "Beck"), ("title", "Loser")]);
    assert_eq!(
        parse("${albumartist|artist}/$title").render_checked(&f, &BTreeMap::new(), "flac"),
        Some("Beck/Loser.flac".to_string())
    );
}

#[test]
fn checked_render_counts_per_field_fallback_as_present() {
    let f = fields(&[("title", "Loser")]);
    let fb = owned(&[("albumartist", "VA")]);
    assert_eq!(
        parse("$albumartist/$title").render_checked(&f, &fb, "flac"),
        Some("VA/Loser.flac".to_string())
    );
}

#[test]
fn checked_render_path_field_all_segments_dropped_is_none() {
    let f = fields(&[("p", "..")]);
    assert_eq!(
        parse("$!{p}").render_checked(&f, &BTreeMap::new(), "flac"),
        None
    );
}

// ---- `${field:0<width>}` format specs ----

/// Render `tmpl` over a single `tracknumber`-style field `n`.
fn render_n(tmpl: &str, n: &str) -> String {
    parse(tmpl).render(&fields(&[("n", n)]), &BTreeMap::new(), "Unknown", "flac")
}

#[test]
fn zero_pad_pads_to_width() {
    assert_eq!(render_n("${n:02}", "3"), "03.flac");
    assert_eq!(render_n("${n:03}", "3"), "003.flac");
    assert_eq!(render_n("${n:02}", "12"), "12.flac");
}

#[test]
fn zero_pad_never_truncates() {
    assert_eq!(render_n("${n:02}", "123"), "123.flac");
    // Existing zeros count toward the width.
    assert_eq!(render_n("${n:02}", "007"), "007.flac");
    assert_eq!(render_n("${n:04}", "07"), "0007.flac");
}

#[test]
fn zero_pad_pads_leading_integer_of_n_of_m_values() {
    // The total is left alone; '/' is sanitized to '_' after formatting, as it
    // is for an unformatted field.
    assert_eq!(render_n("${n:02}", "3/12"), "03_12.flac");
    assert_eq!(render_n("${n:02}", "10/12"), "10_12.flac");
}

#[test]
fn zero_pad_leaves_values_without_a_leading_digit_alone() {
    assert_eq!(render_n("${n:02}", "A1"), "A1.flac");
    assert_eq!(render_n("${n:02}", " 3"), " 3.flac");
    assert_eq!(render_n("${n:02}", "\u{663}"), "\u{663}.flac"); // non-ASCII digit
}

#[test]
fn zero_pad_zero_width_is_a_no_op() {
    assert_eq!(render_n("${n:00}", "3"), "3.flac");
}

#[test]
fn zero_pad_spec_is_case_insensitive_on_the_field_name() {
    assert_eq!(render_n("${N:02}", "3"), "03.flac");
}

#[test]
fn zero_pad_applies_to_whichever_fallback_wins() {
    let f = fields(&[("trackno", "4")]);
    let t = parse("${n|trackno:02}");
    assert_eq!(t.render(&f, &BTreeMap::new(), "Unknown", "flac"), "04.flac");
    let f = fields(&[("n", "5"), ("trackno", "4")]);
    assert_eq!(t.render(&f, &BTreeMap::new(), "Unknown", "flac"), "05.flac");
}

#[test]
fn zero_pad_applies_to_per_field_fallback_but_not_default_fallback() {
    let t = parse("${n:02}");
    // A per-field --fallback is a real value for that field: formatted.
    let fb = owned(&[("n", "7")]);
    assert_eq!(
        t.render(&BTreeMap::new(), &fb, "Unknown", "flac"),
        "07.flac"
    );
    // The global default stands in for "no value" and is emitted verbatim.
    assert_eq!(
        t.render(&BTreeMap::new(), &BTreeMap::new(), "5", "flac"),
        "5.flac"
    );
}

#[test]
fn zero_pad_works_inside_sections_and_drives_suppression_by_presence() {
    let t = parse("[${n:02} - ]$title");
    let present = fields(&[("n", "3"), ("title", "Song")]);
    assert_eq!(
        t.render(&present, &BTreeMap::new(), "Unknown", "flac"),
        "03 - Song.flac"
    );
    let absent = fields(&[("title", "Song")]);
    assert_eq!(
        t.render(&absent, &BTreeMap::new(), "Unknown", "flac"),
        "Song.flac"
    );
}

#[test]
fn zero_pad_output_is_still_sanitized() {
    // A value carrying a separator or control byte after its digits stays one
    // safe component.
    assert_eq!(render_n("${n:03}", "1/2\u{01}3"), "001_2_3.flac");
}

#[test]
fn checked_render_formats_resolved_fields() {
    let f = fields(&[("n", "3"), ("title", "Song")]);
    assert_eq!(
        parse("${n:02} - $title").render_checked(&f, &BTreeMap::new(), "flac"),
        Some("03 - Song.flac".to_string())
    );
    assert_eq!(
        parse("${n:02} - $title").render_checked(
            &fields(&[("title", "Song")]),
            &BTreeMap::new(),
            "flac"
        ),
        None
    );
}

#[test]
fn unbraced_field_followed_by_colon_stays_literal() {
    // Only the braced form takes a spec; `$n:02` is `$n` then the text ":02".
    assert_eq!(render_n("$n:02", "3"), "3:02.flac");
}

#[test]
fn empty_spec_means_no_formatting() {
    assert_eq!(render_n("${n:}", "3"), "3.flac");
}

#[test]
fn trailing_colon_escapes_a_tag_key_containing_a_colon() {
    let f = fields(&[("a:b", "val")]);
    let path = parse("${a:b:}").render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(path, "val.flac");
    // Without the trailing colon, `b` is read as a (malformed) spec.
    assert!(matches!(
        Template::parse("${a:b}"),
        Err(TemplateError::InvalidFormatSpec { spec }) if spec == "b"
    ));
}

/// One spec covers a whole chain, so one on an earlier candidate is refused.
#[test]
fn a_spec_on_an_earlier_candidate_is_refused() {
    for (t, bad) in [
        ("${track:02|trackno:02}", "track:02"),
        ("${track:02|trackno}", "track:02"),
        ("${a|track:03|trackno:02}", "track:03"),
        ("$!{a:02|b}", "a:02"),
    ] {
        assert!(
            matches!(
                Template::parse(t),
                Err(TemplateError::FormatSpecInsideChain { candidate }) if candidate == bad
            ),
            "{t}"
        );
    }
}

/// A key with a colon in it takes one more, wherever it stands in a chain and
/// whatever follows its last colon: nothing, plain text, or what looks like a spec
/// (an MP3 comment described as "02").
#[test]
fn a_key_with_a_colon_is_escaped_the_same_way_anywhere_in_a_chain() {
    for key in ["a:b", "id3:comm:eng:", "id3:comm:eng:02"] {
        let f = fields(&[(key, "4")]);
        for (t, want) in [
            (format!("${{{key}:}}"), "4.flac"),
            (format!("${{{key}:|other}}"), "4.flac"),
            (format!("${{other|{key}:}}"), "4.flac"),
            (format!("${{{key}:|other:02}}"), "04.flac"),
            (format!("$!{{{key}:|other}}"), "4.flac"),
            (format!("$!{{other|{key}:}}"), "4.flac"),
        ] {
            let path = parse(&t).render(&f, &BTreeMap::new(), "Unknown", "flac");
            assert_eq!(path, want, "{t}");
        }
    }
    // Unescaped, an earlier candidate is refused like the last one is.
    assert!(matches!(
        Template::parse("${a:b|trackno:02}"),
        Err(TemplateError::InvalidFormatSpec { spec }) if spec == "b"
    ));
}

/// An MP3 comment with a language and no description is stored under a key that
/// itself ends in a colon, so it takes a second one. With only its own, the key
/// loses it to the empty spec and the lookup misses, which the 2.0.0 upgrade
/// steps warn about.
#[test]
fn a_key_ending_in_a_colon_takes_a_second_one() {
    let f = fields(&[("id3:comm:eng:", "val")]);
    let render = |t: &str| parse(t).render(&f, &BTreeMap::new(), "Unknown", "flac");
    assert_eq!(render("${id3:COMM:eng::}"), "val.flac");
    assert_eq!(render("${id3:COMM:eng:}"), "Unknown.flac");
}

#[test]
fn malformed_specs_are_rejected() {
    for bad in [
        "2", "0", "0N", "02x", "-2", "+2", " 2", "02 ", ">02", "x", "2.0", "0.2",
    ] {
        let t = format!("${{n:{bad}}}");
        assert!(
            matches!(
                Template::parse(&t),
                Err(TemplateError::InvalidFormatSpec { .. })
            ),
            "{t} should be an invalid format spec"
        );
    }
}

#[test]
fn format_width_is_capped() {
    assert!(Template::parse("${n:0255}").is_ok());
    assert!(matches!(
        Template::parse("${n:0256}"),
        Err(TemplateError::FormatWidthTooLarge { limit: 255, .. })
    ));
    // Overflowing usize must be a clean error, not a panic or huge allocation.
    assert!(matches!(
        Template::parse("${n:099999999999999999999999999999}"),
        Err(TemplateError::FormatWidthTooLarge { .. })
    ));
}

#[test]
fn path_fields_reject_a_format_spec_but_accept_the_empty_one() {
    assert!(matches!(
        Template::parse("$!{p:02}"),
        Err(TemplateError::FormatSpecOnPathField)
    ));
    let f = fields(&[("p", "a/b")]);
    assert_eq!(
        parse("$!{p:}").render(&f, &BTreeMap::new(), "Unknown", "flac"),
        "a/b.flac"
    );
}

#[test]
fn referenced_fields_are_the_bare_names_without_the_spec() {
    // The key-filtered tag load fetches exactly these; a leaked ":02" would
    // make it miss the field entirely.
    let t = parse("${tracknumber:02} - ${title|name:03}/$!{beets_path:}");
    let got: Vec<String> = t.referenced_fields().into_iter().collect();
    assert_eq!(got, ["beets_path", "name", "title", "tracknumber"]);
}

// ---- `${field:year}`, `${field:.<n>}` and `${field:-.<n>}` ----

#[test]
fn year_is_taken_from_either_end_of_a_value() {
    for (value, want) in [
        ("1999", "1999"),
        ("1999-04-05", "1999"),
        ("1999-12-25T15:30", "1999"),
        ("2001/04/05", "2001"),
        ("05.04.1999", "1999"),
        ("04/05/1999", "1999"),
        ("0999", "0999"),
        // The start goes first, and `0000` there is no year.
        ("1999-2001", "1999"),
        ("0000-1999", "1999"),
        // What is beside it is not checked.
        ("1999foo", "1999"),
        ("Live at 1200", "1200"),
        ("\u{e9}1999", "1999"),
        ("1999\u{e9}", "1999"),
    ] {
        assert_eq!(
            render_n("${n:year}", value),
            format!("{want}.flac"),
            "{value}"
        );
    }
}

#[test]
fn a_value_without_a_year_counts_as_missing() {
    for value in [
        "19990405",
        "05.04.99",
        "0000",
        "0000-00-00",
        "00.00.0000",
        "999",
        "19999",
        "05.04.19990",
        "Apr 1999 (UK)",
        "unknown",
        "\u{661}\u{669}\u{669}\u{669}", // digits, but not ASCII
        " ",
    ] {
        assert_eq!(render_n("${n:year}", value), "Unknown.flac", "{value}");
        assert_eq!(render_n("a[ (${n:year})]", value), "a.flac", "{value}");
        assert_eq!(
            parse("${n:year}").render_checked(&fields(&[("n", value)]), &BTreeMap::new(), "flac"),
            None,
            "{value}"
        );
    }
    // Inside a section it does not hide the track.
    assert_eq!(
        parse("a[ (${n:year})]").render_checked(
            &fields(&[("n", "19990405")]),
            &BTreeMap::new(),
            "flac"
        ),
        Some("a.flac".to_string())
    );
}

/// Each field's value and then its own `--fallback`, before the next field, as
/// without a spec. One without a year is passed over.
#[test]
fn year_goes_through_a_chain_in_the_order_of_any_other() {
    let t = parse("${originaldate|date:year}");
    let bad = fields(&[("originaldate", "05.04.99"), ("date", "2001-02-03")]);
    let year = |f: &BTreeMap<String, &str>, fb: &[(&str, &str)]| {
        t.render(f, &owned(fb), "Unknown", "flac")
    };
    assert_eq!(year(&bad, &[]), "2001.flac");
    assert_eq!(year(&bad, &[("originaldate", "1990-01-01")]), "1990.flac");
    assert_eq!(year(&bad, &[("originaldate", "none")]), "2001.flac");
    let good = fields(&[("originaldate", "1985-06"), ("date", "2001")]);
    assert_eq!(year(&good, &[("originaldate", "1990")]), "1985.flac");
    let neither = fields(&[("originaldate", "?"), ("date", "?")]);
    assert_eq!(year(&neither, &[("date", "1970")]), "1970.flac");
    // The global default is emitted as it is.
    assert_eq!(
        t.render(&neither, &BTreeMap::new(), "1999-04-05", "flac"),
        "1999-04-05.flac"
    );
}

#[test]
fn a_cut_keeps_the_first_or_last_characters() {
    for (tmpl, value, want) in [
        ("${n:.1}/$n", "ABBA", "A/ABBA"),
        ("${n:.3}", "CAD 3420", "CAD"),
        ("${n:-.4}", "CAD 3420", "3420"),
        ("${n:-.1}", "ABBA", "A"),
        // All of a value that is as long, or shorter.
        ("${n:.4}", "ABBA", "ABBA"),
        ("${n:-.4}", "ABBA", "ABBA"),
        ("${n:.255}", "ABBA", "ABBA"),
        ("${n:-.255}", "ABBA", "ABBA"),
        // Characters, not bytes, and nothing is trimmed.
        ("${n:.2}", "\u{c9}\u{e9}a", "\u{c9}\u{e9}"),
        ("${n:-.2}", "a\u{c9}\u{e9}", "\u{c9}\u{e9}"),
        ("${n:.4}", "The Band", "The "),
        // Still one component.
        ("${n:.3}", "AC/DC", "AC_"),
        // The tree drops such a folder; see the guide.
        ("${n:.1}/a", ".38 Special", "./a"),
    ] {
        assert_eq!(
            render_n(tmpl, value),
            format!("{want}.flac"),
            "{tmpl} {value}"
        );
    }
}

#[test]
fn a_cut_takes_the_first_field_that_is_there() {
    let t = parse("${a|b:.2}");
    let render = |f: &BTreeMap<String, &str>, fb: &[(&str, &str)]| {
        t.render(f, &owned(fb), "Unknown", "flac")
    };
    assert_eq!(render(&fields(&[("a", "x"), ("b", "long")]), &[]), "x.flac");
    assert_eq!(render(&fields(&[("b", "long")]), &[]), "lo.flac");
    assert_eq!(
        render(&fields(&[("b", "long")]), &[("a", "other")]),
        "ot.flac"
    );
    assert_eq!(render(&fields(&[]), &[]), "Unknown.flac");
}

#[test]
fn malformed_cuts_and_years_are_rejected() {
    for bad in [
        ".", "-.", ".0", "-.0", ".000", ".x", ".4x", ".-4", "--.4", "-04", "-", ". 4", "..4",
        ".4.", "Year", "YEAR", "years", "-year", ".year", "year ", "month",
    ] {
        assert!(
            matches!(
                Template::parse(&format!("${{n:{bad}}}")),
                Err(TemplateError::InvalidFormatSpec { spec }) if spec == bad
            ),
            "{bad} should be an invalid format spec"
        );
    }
    for big in [".256", "-.256", ".99999999999999999999999999"] {
        assert!(
            matches!(
                Template::parse(&format!("${{n:{big}}}")),
                Err(TemplateError::FormatWidthTooLarge { limit: 255, .. })
            ),
            "{big}"
        );
    }
}

#[test]
fn cuts_and_years_stand_only_where_a_width_may() {
    for spec in ["year", ".4", "-.4"] {
        assert!(matches!(
            Template::parse(&format!("$!{{p:{spec}}}")),
            Err(TemplateError::FormatSpecOnPathField)
        ));
        assert!(matches!(
            Template::parse(&format!("${{p:{spec}|q}}")),
            Err(TemplateError::FormatSpecInsideChain { .. })
        ));
        // A key that ends that way takes a `:` more.
        let key = format!("my:{spec}");
        let f = fields(&[(key.as_str(), "value"), ("my", "2001")]);
        let render = |t: String| parse(&t).render(&f, &BTreeMap::new(), "Unknown", "flac");
        assert_eq!(render(format!("${{{key}:}}")), "value.flac");
        assert_eq!(render(format!("${{{key}}}")), "2001.flac");
        assert!(
            parse(&format!("${{my:{spec}}}"))
                .referenced_fields()
                .contains("my")
        );
    }
}

proptest! {
    // The two cuts of a value at one place are the whole of it.
    #[test]
    fn cuts_are_the_two_ends_of_a_value(value in "[^/\\x00-\\x1f]{2,64}", at in 1usize..64) {
        let chars: Vec<char> = value.chars().collect();
        let at = at.min(chars.len() - 1);
        let (first, last) = chars.split_at(at);
        let want: String = first.iter().chain(&['/']).chain(last).collect();
        let tmpl = format!("${{n:.{at}}}/${{n:-.{}}}", last.len());
        prop_assert_eq!(render_n(&tmpl, &value), want + ".flac");
    }

    #[test]
    fn year_is_found_in_a_date_of_either_order(y in 1u32..=9999, m in 1u32..=12, d in 1u32..=31) {
        for date in [format!("{y:04}-{m:02}-{d:02}"), format!("{d:02}.{m:02}.{y:04}")] {
            prop_assert_eq!(render_n("${n:year}", &date), format!("{y:04}.flac"));
        }
    }

    // The spec is the only thing that changes a braced field's output, and an
    // empty spec changes nothing: `${p:}` always renders as `${p}`.
    #[test]
    fn empty_spec_is_identical_to_no_spec(value in ".{0,64}") {
        let f = fields(&[("p", value.as_str())]);
        let plain = parse("a/${p}/b").render(&f, &BTreeMap::new(), "Unknown", "flac");
        let empty = parse("a/${p:}/b").render(&f, &BTreeMap::new(), "Unknown", "flac");
        prop_assert_eq!(plain, empty);
    }

    // Zero-padding only ever prepends '0's to the unformatted rendering, never
    // alters or drops anything else, and only when the value starts with a digit.
    #[test]
    fn zero_pad_only_prepends_zeros(value in ".{0,64}", width in 0usize..=255) {
        let f = fields(&[("p", value.as_str())]);
        let plain = parse("${p}").render(&f, &BTreeMap::new(), "Unknown", "flac");
        let padded = parse(&format!("${{p:0{width}}}"))
            .render(&f, &BTreeMap::new(), "Unknown", "flac");
        let prefix_len = padded.len().checked_sub(plain.len());
        prop_assert!(prefix_len.is_some(), "padding must not shorten the output");
        let prefix_len = prefix_len.unwrap();
        prop_assert!(padded.as_bytes()[..prefix_len].iter().all(|&b| b == b'0'));
        prop_assert_eq!(&padded.as_bytes()[prefix_len..], plain.as_bytes());
        if !value.starts_with(|c: char| c.is_ascii_digit()) {
            prop_assert_eq!(padded, plain);
        }
    }

    // A value that does start with digits ends up with a leading digit run of
    // at least `width`.
    #[test]
    fn zero_pad_reaches_the_requested_width(n in 0u32..100_000, width in 0usize..=20) {
        let digits = n.to_string();
        let f = fields(&[("p", digits.as_str())]);
        let padded = parse(&format!("${{p:0{width}}}"))
            .render(&f, &BTreeMap::new(), "Unknown", "flac");
        let body = padded.strip_suffix(".flac").expect("ext appended");
        prop_assert_eq!(body.len(), n.to_string().len().max(width));
    }

    // Any spec text parses-or-rejects and never panics at render time.
    #[test]
    fn arbitrary_specs_parse_or_reject_without_panicking(spec in ".{0,16}", value in ".{0,32}") {
        let f = fields(&[("p", value.as_str())]);
        if let Ok(t) = Template::parse(&format!("${{p:{spec}}}")) {
            let _ = t.render(&f, &BTreeMap::new(), "Unknown", "flac");
        }
    }
}
