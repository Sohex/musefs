//! One look at the store and at all targets of a command, before anything is written.
//!
//! What it finds is what [`super::whose::decide`] goes by. A file is settled by a look at it
//! where that will do, and is read only if a track that is without its file had one as large.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use musefs_db::Track;

use super::moves::{Found, look_at_all};
use super::whose::{Bytes, FileFact, There, TrackFact};
use super::{InodeKeeping, ScanOptions, is_gone, linked_folder};
use crate::freshness::BackingStamp;

/// The tracks and files that are not known to belong together by a look at them.
#[derive(Debug, Default)]
pub(super) struct Survey {
    pub(super) tracks: Vec<Track>,
    pub(super) track_facts: Vec<TrackFact>,
    /// Each with its stamp and, if it was read, what is in it.
    pub(super) files: Vec<(BackingStamp, Option<Found>)>,
    pub(super) file_facts: Vec<FileFact>,
}

/// Whether nothing that a look tells has changed.
fn is_untouched(track: &Track, has: &BackingStamp) -> bool {
    BackingStamp::from_track(track).matches_live(has)
}

impl Survey {
    /// `tracks` are those of the store, and `files` those in all targets, by canonical path.
    /// `is_excluded` is for the path of a track.
    pub(super) fn take(
        tracks: &[Track],
        files: Vec<(PathBuf, BackingStamp)>,
        is_excluded: &dyn Fn(&Path) -> bool,
        opts: &ScanOptions,
        inodes: &InodeKeeping,
    ) -> Survey {
        let mut links = HashMap::new();
        let at: HashMap<&Path, usize> = (tracks.iter().enumerate())
            .map(|(n, track)| (track.backing_path.as_path(), n))
            .collect();
        // The files that are not those of the track at their path, so far as a look tells.
        let mut stamps: HashMap<PathBuf, BackingStamp> = HashMap::new();
        let mut in_place: HashSet<usize> = HashSet::new();
        for (path, stamp) in files {
            match at.get(path.as_path()) {
                Some(&n) if is_untouched(&tracks[n], &stamp) => {
                    in_place.insert(n);
                }
                _ => {
                    stamps.insert(path, stamp);
                }
            }
        }
        let open_sizes: HashSet<u64> = stamps.values().map(|stamp| stamp.size).collect();
        // Another path of the store is only asked for a track that one of these can be of.
        let mut without: HashMap<usize, There> = HashMap::new();
        for (n, track) in tracks.iter().enumerate() {
            let path = &track.backing_path;
            if in_place.contains(&n) || stamps.contains_key(path) {
                continue;
            }
            if !open_sizes.contains(&track.backing_size) {
                continue;
            }
            opts.looked();
            let excluded = is_excluded(path) || linked_folder(path, &mut links).is_some();
            let there = match std::fs::symlink_metadata(path) {
                _ if excluded => There::Unsure,
                Ok(meta) if meta.is_file() => {
                    let stamp = BackingStamp::from_metadata(&meta);
                    if is_untouched(track, &stamp) {
                        continue;
                    }
                    stamps.insert(path.clone(), stamp);
                    continue;
                }
                Err(_) if is_gone(path) => There::Nothing,
                _ => There::Unsure,
            };
            without.insert(n, there);
        }

        // The sizes that the file of a track can have which is not where it was.
        let is_its_own = |path: &Path, stamp: &BackingStamp| {
            at.get(path).is_some_and(|&n| {
                let had = BackingStamp::from_track(&tracks[n]);
                had.ino.is_some() && (had.ino, had.size) == (stamp.ino, stamp.size)
            })
        };
        let mut sought: HashSet<u64> = without.keys().map(|&n| tracks[n].backing_size).collect();
        for (path, stamp) in &stamps {
            if let Some(&n) = at.get(path.as_path())
                && !is_its_own(path, stamp)
            {
                sought.insert(tracks[n].backing_size);
            }
        }
        let mut paths: Vec<(PathBuf, BackingStamp)> = stamps.into_iter().collect();
        paths.sort_by(|a, b| a.0.cmp(&b.0));
        let to_read: Vec<PathBuf> = (paths.iter())
            .filter(|(path, stamp)| sought.contains(&stamp.size) && !is_its_own(path, stamp))
            .map(|(path, _)| path.clone())
            .collect();
        let asked: HashSet<&PathBuf> = to_read.iter().collect();
        let mut read = look_at_all(&to_read, opts, inodes);

        let mut survey = Survey::default();
        let mut file_at: HashMap<PathBuf, usize> = HashMap::new();
        for (path, stamp) in paths {
            let found = read.remove(&path).flatten();
            let bytes = match &found {
                Some(found) => (found.fingerprint.clone()).map_or(Bytes::NoSong, Bytes::Known),
                None if asked.contains(&path) => Bytes::Unread,
                None => Bytes::NotAsked,
            };
            // What was read is newer than the look at it.
            let stamp = found.as_ref().map_or(stamp, |found| found.stamp);
            file_at.insert(path.clone(), survey.files.len());
            survey.file_facts.push(FileFact {
                path,
                ino: stamp.ino,
                size: stamp.size,
                bytes,
            });
            survey.files.push((stamp, found));
        }
        for (n, track) in tracks.iter().enumerate() {
            let there = match (file_at.get(&track.backing_path), without.get(&n)) {
                (Some(&f), _) => There::File(f),
                (None, Some(there)) => *there,
                (None, None) => continue,
            };
            let there = if is_excluded(&track.backing_path) {
                There::Unsure
            } else {
                there
            };
            let had = BackingStamp::from_track(track);
            let has = match there {
                There::File(f) => Some(survey.files[f].0),
                _ => None,
            };
            survey.track_facts.push(TrackFact {
                path: track.backing_path.clone(),
                ino: had.ino,
                size: had.size,
                fingerprint: track.fingerprint.clone(),
                there,
                looks_same: has
                    .is_some_and(|has| (has.size, has.mtime_ns) == (had.size, had.mtime_ns)),
                untouched: has.is_some_and(|has| is_untouched(track, &has)),
            });
            survey.tracks.push(track.clone());
        }
        survey
    }
}
