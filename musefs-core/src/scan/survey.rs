//! One look at the store and at all targets of a command, before anything is written.
//!
//! What it finds is what [`super::whose::decide`] goes by. A file is settled by a look at it
//! where that will do, and is read only if a track that is without its file had one as large.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use musefs_db::Track;

use super::moves::{Found, ask_all, look_at_all};
use super::whose::{Bytes, FileFact, There, TrackFact};
use super::{InodeKeeping, ScanOptions, is_gone, linked_folder};
use crate::freshness::BackingStamp;

/// The tracks and files that are not known to belong together by a look at them.
#[derive(Debug, Default)]
pub(super) struct Survey {
    pub(super) tracks: Vec<Track>,
    pub(super) track_facts: Vec<TrackFact>,
    /// Why a track cannot be looked at, by its index.
    pub(super) out_of_reach: HashMap<usize, OutOfReach>,
    /// Each with its stamp and, if it was read, what is in it.
    pub(super) files: Vec<(BackingStamp, Option<Found>)>,
    pub(super) file_facts: Vec<FileFact>,
}

/// What keeps a track with an unknown file from being settled, by a prune as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutOfReach {
    Excluded,
    /// It is a link by now, or behind one.
    Link,
    Unreadable,
}

/// Whether nothing that a look tells has changed.
fn is_untouched(track: &Track, has: &BackingStamp) -> bool {
    BackingStamp::from_track(track).matches_live(has)
}

/// What is at the path of a track, so far as a look tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Look {
    /// The file that it had.
    Its,
    Other(BackingStamp),
    Nothing,
    /// Out of reach, or a link, which leads to somewhere else. That says nothing of its file.
    Unsure,
}

/// `links` remembers which folders are links.
pub(super) fn look_for(track: &Track, links: &mut HashMap<PathBuf, bool>) -> Look {
    if linked_folder(&track.backing_path, links).is_some() {
        return Look::Unsure;
    }
    look_at_path(track)
}

/// The same for one that is not behind a link.
fn look_at_path(track: &Track) -> Look {
    let path = &track.backing_path;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {
            let stamp = BackingStamp::from_metadata(&meta);
            if is_untouched(track, &stamp) {
                Look::Its
            } else {
                Look::Other(stamp)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Look::Nothing,
        _ => Look::Unsure,
    }
}

impl Survey {
    /// `tracks` are those of the store, and `files` those in all targets, by canonical path.
    /// `is_excluded` and `is_in_targets` are for the path of a track.
    pub(super) fn take(
        tracks: Vec<Track>,
        files: Vec<(PathBuf, BackingStamp)>,
        is_excluded: &dyn Fn(&Path) -> bool,
        is_in_targets: &dyn Fn(&Path) -> bool,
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
                // A forced scan gives the track the tags of the file that is there, whosever it was.
                Some(&n) if opts.force || is_untouched(&tracks[n], &stamp) => {
                    in_place.insert(n);
                }
                _ => {
                    stamps.insert(path, stamp);
                }
            }
        }
        let open_sizes: HashSet<u64> = stamps.values().map(|stamp| stamp.size).collect();
        let is_its_own = |path: &Path, stamp: &BackingStamp| {
            at.get(path).is_some_and(|&n| {
                let had = BackingStamp::from_track(&tracks[n]);
                had.ino.is_some() && had.ino == stamp.ino
            })
        };
        // Another path of the store is first only asked for a track that one of these can be of.
        let mut without: HashMap<usize, There> = HashMap::new();
        let (mut first, mut rest) = (Vec::new(), Vec::new());
        let mut is_one_lost = false;
        for (n, track) in tracks.iter().enumerate() {
            let path = &track.backing_path;
            if in_place.contains(&n) || stamps.contains_key(path) {
                continue;
            }
            is_one_lost |= opts.prune && is_in_targets(path) && !is_excluded(path);
            if open_sizes.contains(&track.backing_size) {
                first.push(n);
            } else {
                rest.push(n);
            }
        }
        for part in [first, rest] {
            // This can be the whole store, so several at a time. The folders above are few.
            let part: Vec<(usize, bool)> = (part.into_iter())
                .map(|n| {
                    (
                        n,
                        linked_folder(&tracks[n].backing_path, &mut links).is_some(),
                    )
                })
                .collect();
            let looks = ask_all(&part, opts, |&(n, is_behind_link)| {
                if is_behind_link {
                    Look::Unsure
                } else {
                    look_at_path(&tracks[n])
                }
            });
            for ((n, _), look) in part.into_iter().zip(looks) {
                let path = &tracks[n].backing_path;
                let there = match look {
                    Look::Its => continue,
                    _ if is_excluded(path) => There::Unsure,
                    Look::Other(stamp) => {
                        stamps.insert(path.clone(), stamp);
                        continue;
                    }
                    Look::Nothing => There::Nothing,
                    Look::Unsure => There::Unsure,
                };
                without.insert(n, there);
            }
            // Once a track is without its file, all the others count: that file can be at the path
            // of any, and the name that it leaves can have that of any.
            let mut replaced = (stamps.iter()).filter(|(path, stamp)| {
                at.contains_key(path.as_path()) && !is_its_own(path, stamp)
            });
            if !is_one_lost && without.is_empty() && replaced.next().is_none() {
                break;
            }
        }

        // The sizes that the file of a track can have which is not where it was.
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
        for (n, track) in tracks.into_iter().enumerate() {
            let there = match (file_at.get(&track.backing_path), without.get(&n)) {
                (Some(&f), _) => There::File(f),
                (None, Some(there)) => *there,
                (None, None) => continue,
            };
            let there = if is_excluded(&track.backing_path) {
                let n = survey.tracks.len();
                survey.out_of_reach.insert(n, OutOfReach::Excluded);
                There::Unsure
            } else if there == There::Unsure
                && let Ok(real) = std::fs::canonicalize(&track.backing_path)
                && let Some(&f) = file_at.get(&real)
                && let Bytes::Known(bytes) = &survey.file_facts[f].bytes
                && Some(bytes) == track.fingerprint.as_ref()
            {
                There::LeadsTo(f)
            } else if there == There::Unsure && !is_gone(&track.backing_path) {
                // A prune deletes no track whose path has something, whatever flag it is given.
                let is_link = track.backing_path.is_symlink()
                    || linked_folder(&track.backing_path, &mut links).is_some();
                let why = [OutOfReach::Unreadable, OutOfReach::Link][usize::from(is_link)];
                survey.out_of_reach.insert(survey.tracks.len(), why);
                there
            } else {
                there
            };
            let had = BackingStamp::from_track(&track);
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
                untouched: has.is_some_and(|has| is_untouched(&track, &has)),
            });
            survey.tracks.push(track);
        }
        survey
    }
}
