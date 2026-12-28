//! What one command does about the files that were renamed: the [`Survey`] and what
//! [`decide`] makes of it, as moves that can be carried out. Each pass takes its part of it,
//! and a dry run says it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use musefs_db::Track;

use super::ScanOptions;
use super::moves::{Chain, Found, LeftBehind, Move, Refusal};
use super::survey::{OutOfReach, Survey};
use super::whose::{Bytes, Fate, Rules, There, decide};
use crate::freshness::BackingStamp;

/// The full hash of a file, if that took reading, or `Err` if it is not that of the track.
type Confirm<'a> = dyn Fn(&Track, &Found) -> Result<Option<String>, Refusal> + 'a;

/// Why a file is left with a track that is not known to be its own.
#[derive(Debug)]
pub(super) struct Left {
    pub(super) why: String,
    /// Whether there is a new file with the bytes that the file of that track had.
    pub(super) is_near_new: bool,
    /// The file that can be that of the track, if that is all.
    pub(super) perhaps: Option<PathBuf>,
}

/// The plan for all targets of a command.
#[derive(Debug, Default)]
pub(super) struct Whole {
    pub(super) chains: Vec<Chain>,
    /// Where each track of these is, or will be once the pass over its target has moved it.
    pub(super) goes: HashMap<i64, PathBuf>,
    /// The tracks that are known not to have the file at their path.
    pub(super) astray: HashSet<i64>,
    /// The chain that each of their new paths is in.
    pub(super) goes_to: HashMap<PathBuf, usize>,
    /// The tracks that are deleted along with these.
    pub(super) displaced: HashSet<i64>,
    /// The tracks that a file somewhere can be of, and where. They are kept without
    /// `--confirm`.
    pub(super) perhaps: HashMap<i64, PathBuf>,
    /// The tracks whose file is known to be there, but that cannot go there. No flag deletes
    /// them.
    pub(super) held: HashMap<i64, PathBuf>,
    /// The files with a track that stays as it is, and why. They are not served.
    pub(super) left: BTreeMap<PathBuf, Left>,
    /// The files at the path of a track that goes elsewhere, that no track goes to.
    pub(super) freed: HashSet<PathBuf>,
    /// The files without a track that can be of one that is not certain, and what to do about it.
    pub(super) undecided: BTreeMap<PathBuf, String>,
    /// Those of them that `--match` says are none of the tracks that they can be of.
    pub(super) refused: HashSet<PathBuf>,
    /// The files that could not be read.
    pub(super) unreadable: Vec<(PathBuf, BackingStamp)>,
}

impl Whole {
    /// Whether a scan makes the move to `path`. One that only changes places is for a revalidate, and
    /// a forced scan gives a path that has another file by now the tags of that.
    pub(super) fn is_for_a_scan(&self, path: &Path, opts: &ScanOptions) -> bool {
        let chain = self.goes_to.get(path).map(|n| &self.chains[*n]);
        chain.is_some_and(|chain| !chain.is_ring() && (!opts.force || chain.leaves_nothing()))
    }

    /// `may_go` is as for [`decide`], and `is_strict` whether `--match` takes nothing but a full
    /// hash.
    pub(super) fn plan(
        survey: Survey,
        rules: Rules,
        is_strict: bool,
        confirm: &Confirm<'_>,
        may_go: &mut dyn FnMut(&Track) -> bool,
    ) -> Whole {
        let Survey {
            tracks,
            track_facts,
            out_of_reach,
            files,
            file_facts,
        } = survey;
        let mut hashes: HashMap<usize, Option<String>> = HashMap::new();
        // The tracks for which a file was refused.
        let mut refused_to: HashSet<usize> = HashSet::new();
        let fates = decide(
            &track_facts,
            &file_facts,
            rules,
            &mut |n, f| {
                let Some(found) = &files[f].1 else {
                    return false;
                };
                match confirm(&tracks[n], found) {
                    Ok(hash) => {
                        hashes.insert(f, hash);
                        true
                    }
                    Err(why) => {
                        if why == Refusal::Another {
                            refused_to.insert(n);
                        }
                        false
                    }
                }
            },
            &mut |n| may_go(&tracks[n]),
        );

        let mut whole = Whole::default();
        let path_of = |f: usize| file_facts[f].path.clone();
        // The track that has the path of each file, and the one that goes there.
        let mut own: HashMap<usize, usize> = HashMap::new();
        let mut comes: HashMap<usize, usize> = HashMap::new();
        for (n, fate) in fates.iter().enumerate() {
            if let There::File(f) = track_facts[n].there {
                own.insert(f, n);
            }
            // Of a track without a fingerprint, any file as large can be the one. That says nothing
            // against what is at its path.
            let is_a_guess =
                matches!(fate, Fate::Perhaps(_)) && track_facts[n].fingerprint.is_none();
            if !matches!(fate, Fate::Stays | Fate::Adopts) && !is_a_guess {
                whole.astray.insert(tracks[n].id);
            }
            match fate {
                Fate::Moves(f) => {
                    comes.insert(*f, n);
                }
                Fate::Perhaps(f) => {
                    whole.perhaps.insert(tracks[n].id, path_of(*f));
                }
                Fate::Held(f) => {
                    whole.held.insert(tracks[n].id, path_of(*f));
                }
                Fate::Stays | Fate::Adopts | Fate::Displaced | Fate::Missing => {}
            }
        }
        let held_at: HashMap<usize, usize> = (fates.iter().enumerate())
            .filter_map(|(n, fate)| match fate {
                Fate::Held(f) => Some((*f, n)),
                _ => None,
            })
            .collect();
        // What the tracks had whose file can be one of several.
        let mut unclear: HashMap<&str, Vec<usize>> = HashMap::new();
        for (n, fate) in fates.iter().enumerate() {
            if let (Fate::Perhaps(_), Some(had)) = (fate, &track_facts[n].fingerprint) {
                unclear.entry(had).or_default().push(n);
            }
        }
        let new: HashSet<&str> = (file_facts.iter().enumerate())
            .filter(|(f, _)| !own.contains_key(f))
            .filter_map(|(_, fact)| match &fact.bytes {
                Bytes::Known(bytes) => Some(bytes.as_str()),
                _ => None,
            })
            .collect();
        for (f, fact) in file_facts.iter().enumerate() {
            if fact.bytes == Bytes::Unread {
                whole.unreadable.push((fact.path.clone(), files[f].0));
            }
            // What musefs does not serve is for the prune to see to.
            if comes.contains_key(&f) || fact.bytes == Bytes::NoSong {
                continue;
            }
            // Of one that is held up it is known which file it has.
            let same = match &fact.bytes {
                Bytes::Known(bytes) => unclear.get(bytes.as_str()),
                _ => None,
            };
            let can_be_of = held_at.contains_key(&f) || same.is_some();
            match own.get(&f).map(|&n| (n, fates[n])) {
                Some((_, Fate::Stays | Fate::Adopts)) => {}
                Some((_, Fate::Moves(_) | Fate::Displaced)) if !can_be_of => {
                    whole.freed.insert(fact.path.clone());
                }
                None if !can_be_of => {}
                None | Some((_, Fate::Moves(_) | Fate::Displaced)) => {
                    let mut blocked = (same.into_iter().flatten())
                        .filter_map(|n| Some((&tracks[*n], *out_of_reach.get(n)?)));
                    // The others only count once that is seen to.
                    let first = blocked
                        .clone()
                        .find(|(_, why)| *why == OutOfReach::Excluded)
                        .or_else(|| blocked.next());
                    let why = match first {
                        Some((track, why)) => format!(
                            "it can be that of {}, which {}",
                            track.backing_path.display(),
                            match why {
                                OutOfReach::Excluded
                                    if is_strict && track.content_hash.is_none() =>
                                    "`--exclude` leaves out. A scan without that and without \
                                     `--match strict` can tell",
                                OutOfReach::Excluded =>
                                    "`--exclude` leaves out. A scan without that can tell",
                                OutOfReach::Link =>
                                    "is a link by now, or behind one. If its file is not where \
                                     that leads, remove the link and scan again",
                                OutOfReach::Unreadable =>
                                    "cannot be looked at. A scan can tell once that is readable",
                            }
                        ),
                        None => "it can be that of more than one track, or of one that cannot be \
                                 looked at. `musefs revalidate --prune --confirm` deletes those \
                                 tracks, and the next scan adds this file"
                            .to_owned(),
                    };
                    whole.undecided.insert(fact.path.clone(), why);
                    if let (Some(&[n]), Some(found)) = (same.map(Vec::as_slice), &files[f].1)
                        && !held_at.contains_key(&f)
                        // Without a full hash of it, nobody has said that it is another.
                        && (refused_to.contains(&n)
                            || out_of_reach.get(&n) == Some(&OutOfReach::Excluded)
                                && tracks[n].content_hash.is_some())
                        && confirm(&tracks[n], found).is_err_and(|why| why == Refusal::Another)
                    {
                        whole.refused.insert(fact.path.clone());
                    }
                }
                Some((n, _)) => {
                    let mut can_be_at = None;
                    let why = if let Some(&by) = held_at.get(&f) {
                        let own = if matches!(fates[n], Fate::Held(_)) {
                            "that of its own track is held up too"
                        } else {
                            "its own is not to be found"
                        };
                        format!(
                            "its file is the one that was {}, and {own}; \
                             `musefs revalidate --prune{}` deletes its track, for the other to \
                             take its place",
                            tracks[by].backing_path.display(),
                            if rules.prune { " --confirm" } else { "" }
                        )
                    } else {
                        let perhaps = whole.perhaps.get(&tracks[n].id);
                        match perhaps.filter(|path| **path != fact.path) {
                            Some(path) => {
                                can_be_at = Some(path.clone());
                                format!("its track may be of {}, renamed", path.display())
                            }
                            None => "it may be the file of another track".to_owned(),
                        }
                    };
                    let left = Left {
                        why,
                        is_near_new: (track_facts[n].fingerprint.as_deref())
                            .is_some_and(|had| new.contains(had)),
                        perhaps: can_be_at,
                    };
                    whole.left.insert(fact.path.clone(), left);
                }
            }
        }

        // From each move to the one that is in its way. A chain has a first, that none is
        // waiting for, but in a ring any will do.
        let goes = |n: usize| match fates[n] {
            Fate::Moves(f) => Some(f),
            _ => None,
        };
        let next = |n: usize| own.get(&goes(n)?).copied().filter(|&n| goes(n).is_some());
        let mut movers: Vec<usize> = comes.values().copied().collect();
        movers.sort_by_key(|&n| &tracks[n].backing_path);
        let waited_for: HashSet<usize> = movers.iter().filter_map(|&n| next(n)).collect();
        let (rings, firsts): (Vec<usize>, Vec<usize>) =
            movers.iter().partition(|n| waited_for.contains(n));
        let mut done = vec![false; tracks.len()];
        for first in firsts.into_iter().chain(rings) {
            let mut moves = Vec::new();
            let mut last = None;
            let mut at = Some(first);
            while let Some(n) = at.filter(|&n| !done[n]) {
                done[n] = true;
                let Some(f) = goes(n) else { break };
                let Some(found) = files[f].1.clone() else {
                    break;
                };
                let left_behind = match track_facts[n].there {
                    There::File(there) => LeftBehind::File(files[there].0),
                    There::LeadsTo(there) => LeftBehind::LinkTo(files[there].0),
                    There::Nothing | There::Unsure => LeftBehind::Nothing,
                };
                let hash = hashes.remove(&f).flatten();
                moves.push(Move::new(tracks[n].clone(), left_behind, found, hash));
                last = Some(f);
                at = next(n);
            }
            let displaced = last
                .and_then(|f| own.get(&f))
                .filter(|&&n| fates[n] == Fate::Displaced)
                .map(|&n| tracks[n].clone());
            for m in &moves {
                whole.goes.insert(m.track.id, m.to.path.clone());
                whole.goes_to.insert(m.to.path.clone(), whole.chains.len());
            }
            whole
                .displaced
                .extend(displaced.iter().map(|track| track.id));
            if !moves.is_empty() {
                whole.chains.push(Chain { moves, displaced });
            }
        }
        whole
    }
}
