//! Whose each file is, once files have been renamed: the decision alone.
//!
//! [`decide`] is given all that is known of the tracks and files of a whole command, and
//! reads and writes nothing. So it cannot turn on which target comes first, and a dry run
//! prints the very plan that a prune carries out.
//!
//! What may be deleted is not for it to conclude from what it matched: [`may_be_its_file`]
//! asks that of the facts again, before each deletion.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

/// What a rename leaves as it is, where the filesystem keeps inode numbers.
type Identity = (u64, u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Bytes {
    Known(String),
    /// Not read: no track that is without its file had one as large.
    NotAsked,
    /// Read, and nothing that a track can have had.
    NoSong,
    Unread,
}

#[derive(Debug, Clone)]
pub(super) struct FileFact {
    pub(super) path: PathBuf,
    pub(super) ino: Option<u64>,
    pub(super) size: u64,
    pub(super) bytes: Bytes,
}

/// What is at the path of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum There {
    Nothing,
    /// Out of reach, excluded or behind a link.
    Unsure,
    /// A link, or behind one, that leads to the file with this index, which has its bytes.
    LeadsTo(usize),
    /// The file with this index.
    File(usize),
}

#[derive(Debug, Clone)]
pub(super) struct TrackFact {
    pub(super) path: PathBuf,
    pub(super) ino: Option<u64>,
    pub(super) size: u64,
    pub(super) fingerprint: Option<String>,
    pub(super) there: There,
    /// The file there has the size and time that this one had.
    pub(super) looks_same: bool,
    /// And all else that a look at it tells.
    pub(super) untouched: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Rules {
    pub(super) prune: bool,
    pub(super) confirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fate {
    /// Its file is where it was, or a copy that is as good.
    Stays,
    /// To the file with this index.
    Moves(usize),
    /// What is at its path is a new version of its file.
    Adopts,
    /// Its file is gone, and the one of another takes its path.
    Displaced,
    /// Its file is not found. What a prune makes of it is for the prune, unless `perhaps`.
    Missing,
    /// It is not known which file it has: that with this index can be it.
    Perhaps(usize),
    /// Its file is known to be this one, but it cannot go there. Nothing deletes it.
    Held(usize),
}

/// The fate of each track, by its index.
pub(super) type Plan = Vec<Fate>;

fn identity(ino: Option<u64>, size: u64) -> Option<Identity> {
    Some((ino?, size))
}

fn is_the_file(track: &TrackFact, file: &FileFact) -> bool {
    let had = identity(track.ino, track.size);
    had.is_some() && had == identity(file.ino, file.size)
}

fn has_its_bytes(track: &TrackFact, file: &FileFact) -> bool {
    matches!((&track.fingerprint, &file.bytes), (Some(had), Bytes::Known(has)) if had == has)
}

/// A file that can be the one of `track`, by anything that is known of them, and has not been
/// given to another. `owner` is the track that each file goes to.
pub(super) fn may_be_its_file(
    n: usize,
    track: &TrackFact,
    files: &[FileFact],
    by: &Index<'_>,
    owner: &[Option<usize>],
) -> Option<usize> {
    // Without an inode number, what is at its own path can be its file whoever claims it.
    if let There::File(at) = track.there
        && track.ino.is_none()
        && owner[at] != Some(n)
        && (track.looks_same || has_its_bytes(track, &files[at]))
    {
        return Some(at);
    }
    let can_be = |&&f: &&usize| {
        let file = &files[f];
        let unknown = file.bytes == Bytes::Unread
            || track.fingerprint.is_none() && file.bytes != Bytes::NoSong;
        owner[f].is_none()
            && (is_the_file(track, file)
                || has_its_bytes(track, file)
                || unknown && file.size == track.size)
            // What is at its path is judged by itself.
            && (track.there != There::File(f) || is_the_file(track, file))
    };
    let same = track
        .fingerprint
        .as_deref()
        .and_then(|had| by.bytes.get(had));
    let as_large = if track.fingerprint.is_some() {
        by.unread.get(&track.size)
    } else {
        by.size.get(&track.size)
    };
    let its_own = identity(track.ino, track.size).and_then(|had| by.inode.get(&had));
    let places = [its_own, same, as_large].into_iter().flatten();
    places.flatten().find(can_be).copied()
}

/// The files by what is known of them.
#[derive(Default)]
pub(super) struct Index<'a> {
    inode: HashMap<Identity, Vec<usize>>,
    bytes: HashMap<&'a str, Vec<usize>>,
    size: HashMap<u64, Vec<usize>>,
    unread: HashMap<u64, Vec<usize>>,
}

impl<'a> Index<'a> {
    /// In this order, so that nothing turns on that of the files.
    fn of(files: &'a [FileFact], order: &[usize]) -> Index<'a> {
        let mut by = Index::default();
        for &f in order {
            let file = &files[f];
            if let Some(identity) = identity(file.ino, file.size) {
                by.inode.entry(identity).or_default().push(f);
            }
            if let Bytes::Known(bytes) = &file.bytes {
                by.bytes.entry(bytes).or_default().push(f);
            }
            if file.bytes == Bytes::Unread {
                by.unread.entry(file.size).or_default().push(f);
            }
            by.size.entry(file.size).or_default().push(f);
        }
        by
    }
}

/// Say what becomes of each track. `confirm` compares the full hash of a file with that of a
/// track. `may_go` says whether a prune could delete a track for all that is not known here.
pub(super) fn decide(
    tracks: &[TrackFact],
    files: &[FileFact],
    rules: Rules,
    confirm: &mut dyn FnMut(usize, usize) -> bool,
    may_go: &mut dyn FnMut(usize) -> bool,
) -> Plan {
    let mut fate: Vec<Option<Fate>> = vec![None; tracks.len()];
    let mut owner: Vec<Option<usize>> = vec![None; files.len()];
    let mut in_doubt: Vec<bool> = vec![false; files.len()];
    let mut certain = vec![false; tracks.len()];
    let mut own: Vec<Option<usize>> = vec![None; files.len()];
    let mut by_path: Vec<usize> = (0..tracks.len()).collect();
    by_path.sort_by_key(|&n| &tracks[n].path);

    // The files that are where they were.
    for &n in &by_path {
        let track = &tracks[n];
        let There::File(f) = track.there else {
            continue;
        };
        own[f] = Some(n);
        // Whatever its size: it was changed where it is.
        let is_its_own = track.ino.is_some() && track.ino == files[f].ino;
        if track.untouched || is_its_own {
            fate[n] = Some(Fate::Stays);
            owner[f] = Some(n);
        }
    }
    // A name that no track has comes first: there none is in the way.
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by_key(|&f| (own[f].is_some(), &files[f].path));
    let index = Index::of(files, &order);

    // Those that have the inode number of a track. Hard links share one, so which of them goes
    // to which track is no matter, but there have to be enough.
    let mut had: BTreeMap<Identity, Vec<usize>> = BTreeMap::new();
    for &n in by_path.iter().filter(|&&n| fate[n].is_none()) {
        if let Some(identity) = identity(tracks[n].ino, tracks[n].size) {
            had.entry(identity).or_default().push(n);
        }
    }
    let mut links: HashMap<Identity, Vec<usize>> = HashMap::new();
    for &f in order.iter().filter(|&&f| owner[f].is_none()) {
        if let Some(identity) = identity(files[f].ino, files[f].size) {
            links.entry(identity).or_default().push(f);
        }
    }
    had.retain(|identity, _| links.contains_key(identity));
    // One that has a copy at its path can do with that, if there are too few links. Not if the
    // copy can itself be the file of another.
    let known: BTreeSet<Identity> = had.keys().copied().collect();
    let has_copy = |n: usize| match tracks[n].there {
        There::File(f) => {
            has_its_bytes(&tracks[n], &files[f])
                && identity(files[f].ino, files[f].size).is_some_and(|its| !known.contains(&its))
        }
        _ => false,
    };
    for (identity, mut had) in had {
        let links = &links[&identity];
        if had.len() > links.len() {
            had.retain(|&n| !has_copy(n));
        }
        let is_clear = had.len() <= links.len()
            && had.iter().all(|&n| tracks[n].there != There::Unsure)
            && had
                .iter()
                .zip(links)
                .all(|(&n, &f)| has_its_bytes(&tracks[n], &files[f]) && confirm(n, f));
        if is_clear {
            for (&n, &f) in had.iter().zip(links) {
                fate[n] = Some(Fate::Moves(f));
                owner[f] = Some(n);
                certain[n] = true;
            }
        } else {
            for &n in &had {
                fate[n] = Some(Fate::Perhaps(links[0]));
            }
            for &f in links {
                in_doubt[f] = true;
            }
        }
    }

    // A copy in the place of a file is as good.
    for &n in &by_path {
        if fate[n].is_some() {
            continue;
        }
        let track = &tracks[n];
        if let There::File(f) = track.there
            && owner[f].is_none()
            && !in_doubt[f]
            && (has_its_bytes(track, &files[f])
                || track.fingerprint.is_none() && track.ino.is_none() && track.looks_same)
        {
            fate[n] = Some(Fate::Stays);
            owner[f] = Some(n);
        }
    }

    // Of the rest there are only the bytes to go by. That will do for one track, if no other
    // can have had them.
    let mut same: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for &n in &by_path {
        if let Some(fingerprint) = &tracks[n].fingerprint
            && !matches!(fate[n], Some(Fate::Stays | Fate::Moves(_)))
        {
            same.entry(fingerprint).or_default().push(n);
        }
    }
    let mut copies: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut unread: HashMap<u64, usize> = HashMap::new();
    for &f in order.iter().filter(|&&f| owner[f].is_none()) {
        match &files[f].bytes {
            Bytes::Known(bytes) => copies.entry(bytes).or_default().push(f),
            Bytes::Unread => {
                unread.entry(files[f].size).or_insert(f);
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
                if fate[n].is_none()
                    && tracks[n].there != There::Unsure
                    && !unread.contains_key(&tracks[n].size)
                    && confirm(n, f) =>
            {
                Some((n, f))
            }
            _ => None,
        };
        if let Some((n, f)) = one {
            fate[n] = Some(Fate::Moves(f));
            owner[f] = Some(n);
        } else {
            for n in tracks_with {
                fate[n].get_or_insert(Fate::Perhaps(copies[0]));
            }
            for &f in copies {
                in_doubt[f] = true;
            }
        }
    }

    // Moves to the path of a track that has nowhere to go. If that stays, so does what was to
    // go to the path of the one that is held up.
    let goer_to = |owner: &[Option<usize>], n: usize| match tracks[n].there {
        There::File(f) => owner[f].filter(|&by| by != n),
        _ => None,
    };
    let mut open: Vec<usize> = by_path.iter().rev().copied().collect();
    while let Some(n) = open.pop() {
        if matches!(
            fate[n],
            Some(Fate::Moves(_) | Fate::Stays | Fate::Displaced)
        ) {
            continue;
        }
        let Some(by) = goer_to(&owner, n) else {
            continue;
        };
        let Some(Fate::Moves(f)) = fate[by] else {
            continue;
        };
        let is_held = matches!(fate[n], Some(Fate::Held(_)));
        let is_clear = rules.confirmed
            || certain[by]
                && fate[n].is_none()
                && may_be_its_file(n, &tracks[n], files, &index, &owner).is_none();
        if rules.prune && !is_held && is_clear && may_go(n) {
            fate[n] = Some(Fate::Displaced);
        } else {
            // It is still the owner. No other track can have a file whose own is known.
            fate[by] = Some(Fate::Held(f));
            open.push(by);
        }
    }

    // What has the path of a track by now, and is no other's.
    let held: BTreeSet<usize> = (fate.iter())
        .filter_map(|fate| match fate {
            Some(Fate::Held(f)) => Some(*f),
            _ => None,
        })
        .collect();
    for &n in &by_path {
        if fate[n].is_some() {
            continue;
        }
        let track = &tracks[n];
        let perhaps = may_be_its_file(n, track, files, &index, &owner);
        fate[n] = Some(match (track.there, perhaps) {
            (There::File(f), _) if held.contains(&f) => Fate::Missing,
            (_, Some(f)) if !rules.confirmed => Fate::Perhaps(f),
            (There::File(f), _)
                if !in_doubt[f] && matches!(files[f].bytes, Bytes::Known(_) | Bytes::NotAsked) =>
            {
                Fate::Adopts
            }
            (_, Some(f)) => Fate::Perhaps(f),
            _ => Fate::Missing,
        });
    }
    fate.into_iter()
        .map(|fate| fate.unwrap_or(Fate::Missing))
        .collect()
}
