//! Whose each file is, once files have been renamed: the decision alone.
//!
//! [`decide`] is given all that is known of the tracks and files of a whole command, and
//! reads and writes nothing. So it cannot turn on which target comes first, and a dry run
//! prints the very plan that a prune carries out.
//!
//! What may be deleted is not for it to conclude from what it matched: [`may_be_its_file`]
//! asks that of the facts again, before each deletion.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::{Index as At, IndexMut};
use std::path::PathBuf;

use crate::freshness::BackingStamp;

/// A list with a kind of number of its own, so that the number of a track is never taken for that
/// of a file.
#[derive(Debug, Clone)]
pub(super) struct Numbered<N, T>(Vec<T>, std::marker::PhantomData<N>);

pub(super) trait Number: Copy {
    fn of(n: usize) -> Self;
    fn get(self) -> usize;
}

macro_rules! number {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub(super) struct $name(usize);

        impl Number for $name {
            fn of(n: usize) -> Self {
                Self(n)
            }
            fn get(self) -> usize {
                self.0
            }
        }
    };
}
number!(TrackNo);
number!(FileNo);

impl<N: Number, T> Default for Numbered<N, T> {
    fn default() -> Self {
        Numbered(Vec::new(), std::marker::PhantomData)
    }
}

impl<N: Number, T> FromIterator<T> for Numbered<N, T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        Numbered(items.into_iter().collect(), std::marker::PhantomData)
    }
}

impl<N: Number, T> Numbered<N, T> {
    pub(super) fn push(&mut self, item: T) -> N {
        self.0.push(item);
        N::of(self.0.len() - 1)
    }

    pub(super) fn numbers(&self) -> impl DoubleEndedIterator<Item = N> + use<N, T> {
        (0..self.0.len()).map(N::of)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (N, &T)> {
        self.0.iter().enumerate().map(|(n, item)| (N::of(n), item))
    }

    /// One of another kind for each.
    pub(super) fn each<U: Clone>(&self, item: U) -> Numbered<N, U> {
        self.0.iter().map(|_| item.clone()).collect()
    }
}

impl<N: Number, T> At<N> for Numbered<N, T> {
    type Output = T;
    fn index(&self, n: N) -> &T {
        &self.0[n.get()]
    }
}

impl<N: Number, T> IndexMut<N> for Numbered<N, T> {
    fn index_mut(&mut self, n: N) -> &mut T {
        &mut self.0[n.get()]
    }
}

/// What a rename leaves as it is, where the filesystem keeps inode numbers.
type Identity = (u64, u64);

/// What is in a file that musefs serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Song {
    pub(super) fingerprint: String,
    pub(super) content_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Bytes {
    Known(Song),
    /// Not read: no track that is without its file had one as large, and the one at its path, if any,
    /// had other bytes.
    NotAsked,
    /// Read, and nothing that a track can have had.
    NoSong,
    Unread,
}

#[derive(Debug, Clone)]
pub(super) struct FileFact {
    pub(super) path: PathBuf,
    /// As it was read, or looked at if it was not.
    pub(super) stamp: BackingStamp,
    pub(super) bytes: Bytes,
}

/// What keeps a track with an unknown file from being settled, by a prune as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutOfReach {
    Excluded,
    /// It is a link by now, or behind one.
    Link,
    Unreadable,
    /// It could not be looked at, and by the next look was gone.
    Gone,
}

/// How a file looks beside the one that a track had, by all that is known without reading it. This is
/// the one place that says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Looks {
    /// Nothing has changed.
    Untouched,
    /// It is that file, with the size and time it had, and something about it was set since.
    Touched,
    /// It is that file, and was changed where it is.
    Edited,
    /// It has the size and time, and the inode number of the other is not known.
    Same,
    Other,
}

impl Looks {
    pub(super) fn of(had: &BackingStamp, has: &BackingStamp) -> Looks {
        let same_time = (had.size, had.mtime_ns) == (has.size, has.mtime_ns);
        if had.matches_live(has) {
            Looks::Untouched
        } else if had.ino.is_some() && had.ino == has.ino {
            if same_time {
                Looks::Touched
            } else {
                Looks::Edited
            }
        } else if had.ino.is_none() && same_time {
            Looks::Same
        } else {
            Looks::Other
        }
    }

    /// Whether it is the same file, whatever is in it now.
    pub(super) fn is_the_file(self) -> bool {
        matches!(self, Looks::Untouched | Looks::Touched | Looks::Edited)
    }

    /// Whether nothing says that anything else is in it now. A prune asks this, and not just whether
    /// it is the file: one that was written over may have been copied elsewhere first.
    pub(super) fn has_what_it_had(self) -> bool {
        matches!(self, Looks::Untouched | Looks::Touched | Looks::Same)
    }
}

/// What is at the path of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum There {
    Nothing,
    OutOfReach(OutOfReach),
    /// A link, or behind one, that leads to this file, which has its bytes.
    LeadsTo(FileNo),
    File(FileNo),
}

#[derive(Debug, Clone)]
pub(super) struct TrackFact {
    pub(super) path: PathBuf,
    pub(super) stamp: BackingStamp,
    pub(super) fingerprint: Option<String>,
    pub(super) there: There,
}

/// Which tracks a command deletes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Prunes {
    None,
    /// Those whose files are known to be gone.
    Certain,
    /// Also those whose files can be somewhere: `--confirm`.
    Confirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fate {
    /// Its file is where it was, or a copy that is as good.
    Stays,
    Moves(FileNo),
    /// What is at its path is a new version of its file.
    Adopts,
    /// Its file is gone, and the one of another takes its path.
    Displaced,
    /// Its file is not found. What a prune makes of it is for the prune, unless `perhaps`.
    Missing,
    /// It is without its file, and by what is known of both that can be this one.
    Perhaps(FileNo),
    /// Nothing is known of what was in its file, so it can be this one, which is as large. That
    /// says nothing against what is at its path, which is no other track's.
    Guess(FileNo),
    /// Its file is known to be this one, but it cannot go there. Nothing deletes it.
    Held(FileNo),
}

pub(super) type Tracks = Numbered<TrackNo, TrackFact>;
pub(super) type Files = Numbered<FileNo, FileFact>;
pub(super) type Plan = Numbered<TrackNo, Fate>;

/// Which file goes to which track, so far. A file is given with the fate that says so, in one
/// step, and only if no track has it.
struct Deal {
    fate: Numbered<TrackNo, Option<Fate>>,
    owner: Numbered<FileNo, Option<TrackNo>>,
}

impl Deal {
    fn give(&mut self, n: TrackNo, f: FileNo, fate: Fate) {
        assert!(
            self.owner[f].is_none() && self.fate[n].is_none(),
            "a file goes to one track, and a track to one file"
        );
        self.owner[f] = Some(n);
        self.fate[n] = Some(fate);
    }

    fn stays(&mut self, n: TrackNo, f: FileNo) {
        self.give(n, f, Fate::Stays);
    }

    fn moves(&mut self, n: TrackNo, f: FileNo) {
        self.give(n, f, Fate::Moves(f));
    }

    fn is_free(&self, f: FileNo) -> bool {
        self.owner[f].is_none()
    }

    /// It cannot go there after all. It is still the owner: no other track can have a file whose
    /// own is known.
    fn hold(&mut self, n: TrackNo) {
        if let Some(Fate::Moves(f)) = self.fate[n] {
            self.fate[n] = Some(Fate::Held(f));
        }
    }
}

fn identity(stamp: &BackingStamp) -> Option<Identity> {
    Some((stamp.ino?, stamp.size))
}

fn is_the_file(track: &TrackFact, file: &FileFact) -> bool {
    let had = identity(&track.stamp);
    had.is_some() && had == identity(&file.stamp)
}

fn has_its_bytes(track: &TrackFact, file: &FileFact) -> bool {
    matches!((&track.fingerprint, &file.bytes), (Some(had), Bytes::Known(has)) if *had == has.fingerprint)
}

/// Whether a file that something points to as that of `track`, its inode number or a link in its
/// place, is sure to be its own. If nothing is known of what was in it, the inode number with the size
/// and time will do, as for one that is where it was.
pub(super) fn is_proven(track: &TrackFact, file: &FileFact) -> bool {
    let looks = Looks::of(&track.stamp, &file.stamp);
    has_its_bytes(track, file)
        || track.fingerprint.is_none()
            && matches!(file.bytes, Bytes::Known(_))
            && matches!(looks, Looks::Untouched | Looks::Touched)
}

/// A file that can be the one of `track`, by anything that is known of them, and has not been
/// given to another. `owner` is the track that each file goes to.
pub(super) fn may_be_its_file(
    n: TrackNo,
    track: &TrackFact,
    files: &Files,
    by: &Index<'_>,
    owner: &Numbered<FileNo, Option<TrackNo>>,
) -> Option<FileNo> {
    // Without an inode number, what is at its own path can be its file whoever claims it.
    if let There::File(at) = track.there
        && track.stamp.ino.is_none()
        && owner[at] != Some(n)
        && (Looks::of(&track.stamp, &files[at].stamp) != Looks::Other
            || has_its_bytes(track, &files[at]))
    {
        return Some(at);
    }
    // What is at its path is judged by itself.
    let can_be = |&&f: &&FileNo| {
        owner[f].is_none() && (track.there != There::File(f) || is_the_file(track, &files[f]))
    };
    let places = Clue::of_track(track).filter_map(|clue| by.0.get(&clue));
    places.flatten().find(can_be).copied()
}

/// What a track and a file have in common if the file can be that of the track. This is the one place
/// that says so: for a prune, which has a track and looks for a file, and for a scan, which has a file
/// and looks for a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Clue<'a> {
    Inode(Identity),
    Bytes(&'a str),
    /// The store has nothing of the bytes that the track had, so any file as large will do.
    AsLarge(u64),
    /// The file was not read, so any track that had one as large will do.
    Unread(u64),
}

impl<'a> Clue<'a> {
    /// The best first.
    pub(super) fn of_track(track: &'a TrackFact) -> impl Iterator<Item = Clue<'a>> {
        let size = track.stamp.size;
        let of_bytes = match &track.fingerprint {
            Some(had) => [Some(Clue::Bytes(had)), Some(Clue::Unread(size))],
            None => [Some(Clue::AsLarge(size)), None],
        };
        let inode = identity(&track.stamp).map(Clue::Inode);
        std::iter::once(inode).chain(of_bytes).flatten()
    }

    pub(super) fn of_file(file: &'a FileFact) -> impl Iterator<Item = Clue<'a>> {
        let as_large = Some(Clue::AsLarge(file.stamp.size));
        let of_bytes = match &file.bytes {
            Bytes::Known(song) => [Some(Clue::Bytes(&song.fingerprint)), as_large],
            Bytes::Unread => [Some(Clue::Unread(file.stamp.size)), as_large],
            Bytes::NotAsked => [as_large, None],
            Bytes::NoSong => [None, None],
        };
        let inode = identity(&file.stamp).map(Clue::Inode);
        std::iter::once(inode).chain(of_bytes).flatten()
    }
}

/// The files by what is known of them.
pub(super) struct Index<'a>(HashMap<Clue<'a>, Vec<FileNo>>);

impl<'a> Index<'a> {
    /// In this order, so that nothing turns on that of the files.
    fn of(files: &'a Files, order: &[FileNo]) -> Index<'a> {
        let mut by: HashMap<_, Vec<FileNo>> = HashMap::new();
        for &f in order {
            for clue in Clue::of_file(&files[f]) {
                by.entry(clue).or_default().push(f);
            }
        }
        Index(by)
    }
}

/// Say what becomes of each track. `confirm` compares the full hash of a file with that of a
/// track. `is_one_unseen` is that of the survey. `may_go` says whether a prune could delete a track for all that is not known here.
pub(super) fn decide(
    tracks: &Tracks,
    files: &Files,
    is_one_unseen: bool,
    prunes: Prunes,
    confirm: &mut dyn FnMut(TrackNo, FileNo) -> bool,
    may_go: &mut dyn FnMut(TrackNo) -> bool,
) -> Plan {
    let mut deal = Deal {
        fate: tracks.each(None),
        owner: files.each(None),
    };
    let mut in_doubt = files.each(false);
    let mut certain = tracks.each(false);
    let mut own: Numbered<FileNo, Option<TrackNo>> = files.each(None);
    let mut by_path: Vec<TrackNo> = tracks.numbers().collect();
    by_path.sort_by_key(|&n| &tracks[n].path);

    // The files that are where they were.
    for &n in &by_path {
        let track = &tracks[n];
        let There::File(f) = track.there else {
            continue;
        };
        own[f] = Some(n);
        // Whatever its size: it was changed where it is.
        if Looks::of(&track.stamp, &files[f].stamp).is_the_file() {
            deal.stays(n, f);
        }
    }
    // A name that no track has comes first: there none is in the way.
    let mut order: Vec<FileNo> = files.numbers().collect();
    order.sort_by_key(|&f| (own[f].is_some(), &files[f].path));
    let index = Index::of(files, &order);

    // Those that have the inode number of a track. Hard links share one, so which of them goes
    // to which track is no matter, but there have to be enough.
    let mut had: BTreeMap<Identity, Vec<TrackNo>> = BTreeMap::new();
    for &n in by_path.iter().filter(|&&n| deal.fate[n].is_none()) {
        if let Some(identity) = identity(&tracks[n].stamp) {
            had.entry(identity).or_default().push(n);
        }
    }
    let mut links: HashMap<Identity, Vec<FileNo>> = HashMap::new();
    for &f in order.iter().filter(|&&f| deal.is_free(f)) {
        if let Some(identity) = identity(&files[f].stamp) {
            links.entry(identity).or_default().push(f);
        }
    }
    had.retain(|identity, _| links.contains_key(identity));
    // One that has a copy at its path can do with that, if there are too few links. Not if the
    // copy can itself be the file of another.
    let known: BTreeSet<Identity> = had.keys().copied().collect();
    let has_copy = |n: TrackNo| match tracks[n].there {
        There::File(f) => {
            has_its_bytes(&tracks[n], &files[f])
                && identity(&files[f].stamp).is_some_and(|its| !known.contains(&its))
        }
        _ => false,
    };
    for (identity, mut had) in had {
        let links = &links[&identity];
        if had.len() > links.len() {
            had.retain(|&n| !has_copy(n));
        }
        let is_clear = had.len() <= links.len()
            && had
                .iter()
                .all(|&n| !matches!(tracks[n].there, There::OutOfReach(_)))
            && had
                .iter()
                .zip(links)
                .all(|(&n, &f)| is_proven(&tracks[n], &files[f]) && confirm(n, f));
        if is_clear {
            for (&n, &f) in had.iter().zip(links) {
                deal.moves(n, f);
                certain[n] = true;
            }
        } else {
            for &n in &had {
                deal.fate[n] = Some(Fate::Perhaps(links[0]));
            }
            for &f in links {
                in_doubt[f] = true;
            }
        }
    }

    // A copy in the place of a file is as good.
    for &n in &by_path {
        if deal.fate[n].is_some() {
            continue;
        }
        let track = &tracks[n];
        if let There::File(f) = track.there
            && deal.is_free(f)
            && !in_doubt[f]
            && (has_its_bytes(track, &files[f])
                || track.fingerprint.is_none()
                    && Looks::of(&track.stamp, &files[f].stamp) == Looks::Same)
        {
            deal.stays(n, f);
        }
    }

    // Of the rest there are only the bytes to go by. That will do for one track, if no other
    // can have had them.
    let mut same: BTreeMap<&str, Vec<TrackNo>> = BTreeMap::new();
    for &n in &by_path {
        if let Some(fingerprint) = &tracks[n].fingerprint
            && !matches!(deal.fate[n], Some(Fate::Stays | Fate::Moves(_)))
        {
            same.entry(fingerprint).or_default().push(n);
        }
    }
    let mut copies: HashMap<&str, Vec<FileNo>> = HashMap::new();
    let mut unread: BTreeSet<u64> = BTreeSet::new();
    for &f in order.iter().filter(|&&f| deal.is_free(f)) {
        match &files[f].bytes {
            Bytes::Known(song) => copies.entry(&song.fingerprint).or_default().push(f),
            Bytes::Unread => {
                unread.insert(files[f].stamp.size);
            }
            Bytes::NoSong | Bytes::NotAsked => {}
        }
    }
    for (bytes, tracks_with) in same {
        let Some(copies) = copies.get(bytes) else {
            continue;
        };
        // The file that a link in its place leads to goes before any other copy.
        let free = match tracks[tracks_with[0]].there {
            There::LeadsTo(f) => Some(f).filter(|f| copies.contains(f) && !in_doubt[*f]),
            _ => copies.iter().copied().find(|&f| !in_doubt[f]),
        };
        let one = match (&tracks_with[..], free) {
            (&[n], Some(f))
                if deal.fate[n].is_none()
                    && !matches!(tracks[n].there, There::OutOfReach(_))
                    && !is_one_unseen
                    && !unread.contains(&tracks[n].stamp.size)
                    && confirm(n, f) =>
            {
                Some((n, f))
            }
            _ => None,
        };
        if let Some((n, f)) = one {
            deal.moves(n, f);
        } else {
            for n in tracks_with {
                deal.fate[n].get_or_insert(Fate::Perhaps(copies[0]));
            }
            for &f in copies {
                in_doubt[f] = true;
            }
        }
    }

    // Moves to the path of a track that has nowhere to go. If that stays, so does what was to
    // go to the path of the one that is held up.
    let goer_to = |deal: &Deal, n: TrackNo| match tracks[n].there {
        There::File(f) => deal.owner[f].filter(|&by| by != n),
        _ => None,
    };
    let mut open: Vec<TrackNo> = by_path.iter().rev().copied().collect();
    while let Some(n) = open.pop() {
        if matches!(
            deal.fate[n],
            Some(Fate::Moves(_) | Fate::Stays | Fate::Displaced)
        ) {
            continue;
        }
        let Some(by) = goer_to(&deal, n) else {
            continue;
        };
        if !matches!(deal.fate[by], Some(Fate::Moves(_))) {
            continue;
        }
        let is_held = matches!(deal.fate[n], Some(Fate::Held(_)));
        let is_clear = prunes == Prunes::Confirmed
            || certain[by]
                && deal.fate[n].is_none()
                && may_be_its_file(n, &tracks[n], files, &index, &deal.owner).is_none();
        if prunes != Prunes::None && !is_held && is_clear && may_go(n) {
            deal.fate[n] = Some(Fate::Displaced);
        } else {
            deal.hold(by);
            open.push(by);
        }
    }

    // What has the path of a track by now, and is no other's.
    for &n in &by_path {
        if deal.fate[n].is_some() {
            continue;
        }
        let track = &tracks[n];
        let perhaps = may_be_its_file(n, track, files, &index, &deal.owner);
        let has_one = matches!(track.there, There::File(f) if deal.is_free(f)
            && !in_doubt[f]
            && matches!(files[f].bytes, Bytes::Known(_) | Bytes::NotAsked));
        deal.fate[n] = Some(match perhaps {
            Some(_) if has_one && prunes == Prunes::Confirmed => Fate::Adopts,
            Some(f) if has_one && track.fingerprint.is_none() && !is_the_file(track, &files[f]) => {
                Fate::Guess(f)
            }
            Some(f) => Fate::Perhaps(f),
            None if has_one => Fate::Adopts,
            None => Fate::Missing,
        });
    }
    (deal.fate.iter())
        .map(|(_, fate)| fate.unwrap_or(Fate::Missing))
        .collect()
}
