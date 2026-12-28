//! One look at the store and at all targets of a command, before anything is written.
//!
//! What it finds is what [`super::whose::decide`] goes by. A file is settled by a look at it
//! where that will do, and is read only if a track that is without its file had one as large, or
//! if it is at the path of a track of which nothing else is known.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use musefs_db::{Db, Track};

use super::library::{Reach, Scope};
use super::moves::{Open, ask_all, look_at};
use super::whose::{
    Bytes, FileFact, FileNo, Files, Looks, Numbered, OutOfReach, Prunes, There, TrackFact, TrackNo,
    Tracks, is_proven,
};
use super::{Here, InodeKeeping, ScanOptions, is_gone, linked_folder};
use crate::error::Result;
use crate::freshness::BackingStamp;

/// The tracks and files that are not known to belong together by a look at them.
#[derive(Debug, Default)]
pub(super) struct Survey {
    /// Each with what is at its path.
    pub(super) tracks: Numbered<TrackNo, (Track, There)>,
    pub(super) files: Files,
    /// See [`Open::is_one_unseen`].
    pub(super) is_one_unseen: bool,
}

impl Survey {
    /// Whether each track that one of `files` can be of has its file, by a look at those alone:
    /// they are the ones at these paths, and any that had a file as large.
    pub(super) fn is_settled<M>(
        db: &Db<M>,
        files: &[(PathBuf, BackingStamp)],
        scope: &Scope<'_>,
        opts: &ScanOptions,
    ) -> Result<bool> {
        let sizes: HashSet<u64> = files.iter().map(|(_, stamp)| stamp.size).collect();
        let mut tracks = db.tracks_of_sizes(&sizes)?;
        for (path, _) in files {
            tracks.extend(db.get_track_by_path(path)?);
        }
        tracks.retain(|track| !scope.is_forced(&track.backing_path));
        let tracks: Vec<&Track> = tracks.iter().collect();
        let there = look_at_paths(&tracks, &mut HashMap::new(), opts);
        Ok(tracks.iter().zip(there).all(|(track, there)| match there {
            Here::File(has) => Looks::of(&BackingStamp::from_track(track), &has).is_the_file(),
            Here::Nothing | Here::Unsure => false,
        }))
    }

    /// The tracks, for [`super::whose::decide`].
    pub(super) fn facts(&self) -> Tracks {
        let facts = self.tracks.iter();
        facts
            .map(|(_, (track, there))| fact_of(track, *there))
            .collect()
    }

    /// `tracks` are those of the store, and `open` has the files of the targets that can be of another
    /// track than the one at their path, or of one if they have none, by canonical path.
    pub(super) fn take(
        tracks: Vec<Track>,
        open: Open,
        scope: &Scope<'_>,
        prunes: Prunes,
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
        for (path, stamp) in open.files {
            match at.get(path.as_path()) {
                Some(&n) if looks(&tracks[n], &stamp) == Looks::Untouched => {
                    in_place.insert(n);
                }
                _ => {
                    stamps.insert(path, stamp);
                }
            }
        }
        let open_sizes: HashSet<u64> = stamps.values().map(|stamp| stamp.size).collect();
        let is_its_own = |path: &Path, stamp: &BackingStamp| {
            at.get(path)
                .is_some_and(|&n| looks(&tracks[n], stamp).is_the_file())
        };
        // Another path of the store is first only asked for a track that one of these can be of.
        // Whether there is nothing at the path, or that cannot be told.
        let mut without: HashMap<usize, bool> = HashMap::new();
        let (mut first, mut rest) = (Vec::new(), Vec::new());
        let mut is_one_lost = false;
        for (n, track) in tracks.iter().enumerate() {
            let path = &track.backing_path;
            if in_place.contains(&n) || scope.is_forced(path) || stamps.contains_key(path) {
                continue;
            }
            is_one_lost |= prunes != Prunes::None && matches!(scope.of_track(path), Reach::Of(_));
            if open_sizes.contains(&track.backing_size) {
                first.push(n);
            } else {
                rest.push(n);
            }
        }
        for part in [first, rest] {
            // This can be the whole store.
            let these: Vec<&Track> = part.iter().map(|&n| &tracks[n]).collect();
            for (n, here) in part
                .into_iter()
                .zip(look_at_paths(&these, &mut links, opts))
            {
                let track = &tracks[n];
                let is_excluded = scope.of_track(&track.backing_path) == Reach::Excluded;
                match here {
                    Here::File(stamp) if looks(track, &stamp) == Looks::Untouched => {}
                    Here::File(stamp) if !is_excluded => {
                        stamps.insert(track.backing_path.clone(), stamp);
                    }
                    here => {
                        without.insert(n, here == Here::Nothing);
                    }
                }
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
        // If nothing is known of what the file of a track was, one at its path will do as well as any
        // other, whatever its size. But only if there is a song in it.
        let is_all_there_is =
            |path: &Path| (at.get(path)).is_some_and(|&n| tracks[n].fingerprint.is_none());
        let mut paths: Vec<(PathBuf, BackingStamp)> = stamps.into_iter().collect();
        paths.sort_by(|a, b| a.0.cmp(&b.0));
        let to_read: Vec<PathBuf> = (paths.iter())
            .filter(|(path, stamp)| {
                (sought.contains(&stamp.size) || is_all_there_is(path)) && !is_its_own(path, stamp)
            })
            .map(|(path, _)| path.clone())
            .collect();
        let read = ask_all(&to_read, opts, |path| look_at(path, opts, inodes));
        let mut read: HashMap<PathBuf, _> = to_read.into_iter().zip(read).collect();

        let mut survey = Survey {
            is_one_unseen: open.is_one_unseen,
            ..Survey::default()
        };
        let mut file_at: HashMap<PathBuf, FileNo> = HashMap::new();
        for (path, stamp) in paths {
            // What was read is newer than the look at it.
            let (stamp, bytes) = match read.remove(&path) {
                Some(Some(read)) => read,
                Some(None) => (stamp, Bytes::Unread),
                None => (stamp, Bytes::NotAsked),
            };
            let file = FileFact {
                path: path.clone(),
                stamp,
                bytes,
            };
            file_at.insert(path, survey.files.push(file));
        }
        for (n, track) in tracks.into_iter().enumerate() {
            let path = &track.backing_path;
            let there = match (file_at.get(path), without.get(&n)) {
                (None, None) => continue,
                _ if scope.of_track(path) == Reach::Excluded => {
                    There::OutOfReach(OutOfReach::Excluded)
                }
                (Some(&f), _) => There::File(f),
                (None, Some(true)) => There::Nothing,
                (None, Some(false)) => {
                    let leads_to = std::fs::canonicalize(path).ok();
                    let leads_to = leads_to.and_then(|real| file_at.get(&real).copied());
                    let fact = fact_of(&track, There::Nothing);
                    if let Some(f) = leads_to.filter(|f| is_proven(&fact, &survey.files[*f])) {
                        There::LeadsTo(f)
                    } else if is_gone(path) {
                        There::OutOfReach(OutOfReach::Gone)
                    } else if path.is_symlink() || linked_folder(path, &mut links).is_some() {
                        // A prune deletes no track whose path has something, whatever flag it is
                        // given.
                        There::OutOfReach(OutOfReach::Link)
                    } else {
                        There::OutOfReach(OutOfReach::Unreadable)
                    }
                }
            };
            survey.tracks.push((track, there));
        }
        survey
    }
}

fn fact_of(track: &Track, there: There) -> TrackFact {
    TrackFact {
        path: track.backing_path.clone(),
        stamp: BackingStamp::from_track(track),
        fingerprint: track.fingerprint.clone(),
        there,
    }
}

fn looks(track: &Track, has: &BackingStamp) -> Looks {
    Looks::of(&BackingStamp::from_track(track), has)
}

/// What is at the path of each of these, in their order. `links` remembers which folders are links:
/// what is behind one says nothing of the file of a track.
fn look_at_paths(
    tracks: &[&Track],
    links: &mut HashMap<PathBuf, bool>,
    opts: &ScanOptions,
) -> Vec<Here> {
    // The folders above are few, and the files many, so those are asked for several at a time.
    let paths: Vec<(&Path, bool)> = (tracks.iter())
        .map(|track| &track.backing_path)
        .map(|path| (path.as_path(), linked_folder(path, links).is_some()))
        .collect();
    ask_all(&paths, opts, |&(path, is_behind_link)| {
        if is_behind_link {
            Here::Unsure
        } else {
            Here::at(path)
        }
    })
}
