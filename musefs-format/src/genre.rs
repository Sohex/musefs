//! ID3v1 genre numbers, which `ID3v2`'s `TCON` and iTunes' `gnre` refer to.

/// ID3v1's 80 genres, then Winamp's additions to them, by number. Spelled as taggers
/// show them now, not with the errors of the first lists.
#[rustfmt::skip]
const GENRES: [&str; 192] = [
    "Blues", "Classic Rock", "Country", "Dance",
    "Disco", "Funk", "Grunge", "Hip-Hop",
    "Jazz", "Metal", "New Age", "Oldies",
    "Other", "Pop", "R&B", "Rap",
    "Reggae", "Rock", "Techno", "Industrial",
    "Alternative", "Ska", "Death Metal", "Pranks",
    "Soundtrack", "Euro-Techno", "Ambient", "Trip-Hop",
    "Vocal", "Jazz+Funk", "Fusion", "Trance",
    "Classical", "Instrumental", "Acid", "House",
    "Game", "Sound Clip", "Gospel", "Noise",
    "Alternative Rock", "Bass", "Soul", "Punk",
    "Space", "Meditative", "Instrumental Pop", "Instrumental Rock",
    "Ethnic", "Gothic", "Darkwave", "Techno-Industrial",
    "Electronic", "Pop-Folk", "Eurodance", "Dream",
    "Southern Rock", "Comedy", "Cult", "Gangsta Rap",
    "Top 40", "Christian Rap", "Pop/Funk", "Jungle",
    "Native American", "Cabaret", "New Wave", "Psychedelic",
    "Rave", "Showtunes", "Trailer", "Lo-Fi",
    "Tribal", "Acid Punk", "Acid Jazz", "Polka",
    "Retro", "Musical", "Rock & Roll", "Hard Rock",
    "Folk", "Folk-Rock", "National Folk", "Swing",
    "Fast-Fusion", "Bebop", "Latin", "Revival",
    "Celtic", "Bluegrass", "Avantgarde", "Gothic Rock",
    "Progressive Rock", "Psychedelic Rock", "Symphonic Rock", "Slow Rock",
    "Big Band", "Chorus", "Easy Listening", "Acoustic",
    "Humour", "Speech", "Chanson", "Opera",
    "Chamber Music", "Sonata", "Symphony", "Booty Bass",
    "Primus", "Porn Groove", "Satire", "Slow Jam",
    "Club", "Tango", "Samba", "Folklore",
    "Ballad", "Power Ballad", "Rhythmic Soul", "Freestyle",
    "Duet", "Punk Rock", "Drum Solo", "A Cappella",
    "Euro-House", "Dance Hall", "Goa", "Drum & Bass",
    "Club-House", "Hardcore", "Terror", "Indie",
    "BritPop", "Afro-Punk", "Polsk Punk", "Beat",
    "Christian Gangsta Rap", "Heavy Metal", "Black Metal", "Crossover",
    "Contemporary Christian", "Christian Rock", "Merengue", "Salsa",
    "Thrash Metal", "Anime", "JPop", "Synthpop",
    "Abstract", "Art Rock", "Baroque", "Bhangra",
    "Big Beat", "Breakbeat", "Chillout", "Downtempo",
    "Dub", "EBM", "Eclectic", "Electro",
    "Electroclash", "Emo", "Experimental", "Garage",
    "Global", "IDM", "Illbient", "Industro-Goth",
    "Jam Band", "Krautrock", "Leftfield", "Lounge",
    "Math Rock", "New Romantic", "Nu-Breakz", "Post-Punk",
    "Post-Rock", "Psytrance", "Shoegaze", "Space Rock",
    "Trop Rock", "World Music", "Neoclassical", "Audiobook",
    "Audio Theatre", "Neue Deutsche Welle", "Podcast", "Indie Rock",
    "G-Funk", "Dubstep", "Garage Rock", "Psybient",
];

/// The name of ID3v1 genre `number`, Winamp's extensions included.
pub(crate) fn id3v1_name(number: u8) -> Option<String> {
    GENRES.get(usize::from(number)).map(ToString::to_string)
}

/// The genres one value of a `TCON` frame names. A reference to an `ID3v1` genre
/// becomes its name: `(17)` or `(51)(39)` in v2.3 (§4.2.1), where text after the
/// references refines them, and a bare `17` in v2.4 (§4.2.3), with `RX` and `CR`
/// for Remix and Cover. `((` is v2.3's escape for a bracket that opens text.
///
/// Every form is read in every version, since taggers mix them. A number no genre
/// has stays as it is written.
pub(crate) fn from_tcon(value: &str) -> Vec<String> {
    if let Some(name) = referred(value) {
        return vec![name];
    }
    let mut genres: Vec<String> = Vec::new();
    let mut rest = value;
    while let Some((name, after)) = rest
        .strip_prefix('(')
        .and_then(|r| r.split_once(')'))
        .and_then(|(reference, after)| Some((referred(reference)?, after)))
    {
        genres.push(name);
        rest = after;
    }
    if rest.starts_with("((") {
        rest = &rest[1..];
    }
    genres.push(rest.to_string());
    let mut seen = std::collections::HashSet::new();
    genres.retain(|g| !g.is_empty() && seen.insert(g.to_lowercase()));
    genres
}

fn referred(reference: &str) -> Option<String> {
    match reference {
        "RX" => Some("Remix".to_string()),
        "CR" => Some("Cover".to_string()),
        // `parse` would take a sign.
        _ if reference.bytes().all(|b| b.is_ascii_digit()) => id3v1_name(reference.parse().ok()?),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_name_the_id3v1_genres() {
        assert_eq!(id3v1_name(0).as_deref(), Some("Blues"));
        assert_eq!(id3v1_name(17).as_deref(), Some("Rock"));
        assert_eq!(id3v1_name(79).as_deref(), Some("Hard Rock"));
        assert_eq!(id3v1_name(147).as_deref(), Some("Synthpop"));
        assert_eq!(id3v1_name(148).as_deref(), Some("Abstract"));
        assert_eq!(id3v1_name(189).as_deref(), Some("Dubstep"));
        assert_eq!(id3v1_name(191).as_deref(), Some("Psybient"));
        assert_eq!(id3v1_name(192), None);
        assert_eq!(id3v1_name(255), None);
    }

    #[test]
    fn tcon_references_become_names() {
        for (value, genres) in [
            ("Rock", &["Rock"][..]),
            ("17", &["Rock"]),
            ("(17)", &["Rock"]),
            ("(4)Eurodisco", &["Disco", "Eurodisco"]),
            ("(31)(39)", &["Trance", "Noise"]),
            ("(17)rock", &["Rock"]),
            ("RX", &["Remix"]),
            ("(RX)(CR)", &["Remix", "Cover"]),
            ("((Live)", &["(Live)"]),
            ("(17)((Live)", &["Rock", "(Live)"]),
            // Not references.
            ("(250)", &["(250)"]),
            ("(17)(250)x", &["Rock", "(250)x"]),
            ("1980", &["1980"]),
            ("+17", &["+17"]),
            ("()", &["()"]),
            ("(17", &["(17"]),
            ("(Live) Rock", &["(Live) Rock"]),
            ("", &[]),
        ] {
            assert_eq!(from_tcon(value), genres, "{value:?}");
        }
    }
}
