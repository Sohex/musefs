//! The fingerprints of a few files, written down (#949).

use std::collections::BTreeMap;
use std::path::Path;

use musefs_core::{ScanOptions, scan_directory_with};
use musefs_db::{Db, Format};
use strum::IntoEnumIterator;

/// The expected values are from `make.py`, beside the files, which shares no code with musefs.
///
/// A store keeps the fingerprint of a file that does not change, whatever version of musefs
/// opens it. If a new version computes another one, a file that was moved loses the tags that
/// were edited, and one whose ctime changed is refused.
#[test]
fn a_file_has_the_fingerprint_that_is_written_down() {
    let files = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/fingerprints");
    let expected = std::fs::read(files.join("expected.json")).unwrap();
    let expected: BTreeMap<String, String> = serde_json::from_slice(&expected).unwrap();

    let default = ScanOptions::default().window;
    for window in [1, default, 1 << 20] {
        let db = Db::open_in_memory().unwrap();
        let mut options = ScanOptions::default();
        options.window = window;
        let stats = scan_directory_with(&db, &files, &options).unwrap();
        assert_eq!(stats.failed, 0);

        let tracks = db.list_tracks().unwrap();
        for format in Format::iter() {
            let of_it = tracks.iter().filter(|track| track.format == format);
            let lengths: Vec<_> = of_it.map(|track| track.bounds.audio_length()).collect();
            assert!(
                lengths.iter().any(|&n| n > 24 << 10) && lengths.iter().any(|&n| n <= 24 << 10),
                "{format:?} has a file whose audio is sampled, and one whose audio is hashed whole"
            );
        }
        for track in &tracks {
            let tags = db.get_tags(track.id).unwrap();
            let path = track.backing_path.display();
            assert!(tags.iter().any(|tag| tag.key == "title"), "{path}");
            assert_eq!(db.get_track_art(track.id).unwrap().len(), 1, "{path}");
            if matches!(track.format, Format::Mp3 | Format::Wav) {
                assert!(tags.iter().any(|tag| tag.key == "producer"), "{path}");
            }
        }
        let found: BTreeMap<_, _> = tracks
            .into_iter()
            .map(|track| {
                let name = track.backing_path.file_name().unwrap().to_str().unwrap();
                (name.to_string(), track.fingerprint.unwrap())
            })
            .collect();
        assert_eq!(
            found, expected,
            "with a window of {window}. If a file has another fingerprint than before, this needs \
             a sign-off, and once 2.0.0 is out a migration that clears those in the store: see \
             CLAUDE.md, Material Changes"
        );
    }
}
