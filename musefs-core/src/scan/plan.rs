//! What one command does about the files that were renamed: the [`Survey`] and what [`decide`]
//! makes of it, as moves that can be carried out, and one outcome for each track and each file.
//! A dry run says it, and a prune carries it out.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use musefs_db::Track;

use super::library::Scope;
use super::moves::{self, Chain, LeftBehind, Move, Open, Refusal, SongFile};
use super::survey::Survey;
use super::whose::{
    Bytes, Clue, Fate, FileFact, FileNo, OutOfReach, Prunes, Song, There, TrackNo, Tracks, decide,
};
use super::{InodeKeeping, MatchStrictness, ScanOptions};
use crate::freshness::BackingStamp;

/// The full hash of a file, if that took reading, or `Err` if it is not that of the track.
type Confirm<'a> =
    dyn Fn(&Track, &Path, BackingStamp, &Song) -> Result<Option<String>, Refusal> + 'a;

/// Which moves a command makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Makes {
    /// Those of a revalidate.
    All,
    /// Those to a new name. Tracks that only change places are left to a revalidate.
    ToNew,
    /// And of these, only if no old path has a file: a forced scan gives a path that has another
    /// file by now the tags of that.
    ToNewFromNothing,
}

impl Makes {
    fn takes(self, chain: &Chain) -> bool {
        let is_to_new = !matches!(chain.end, super::moves::End::First);
        match self {
            Makes::All => true,
            Makes::ToNew => is_to_new,
            Makes::ToNewFromNothing => is_to_new && chain.leaves_nothing(),
        }
    }
}

/// What becomes of a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OfTrack {
    /// What is at its path is its file, a new version of that, or as good.
    Stays,
    /// It goes with its file, to there.
    Goes(PathBuf),
    /// Its file is there, which another command can take it to.
    Waits(PathBuf),
    /// It is deleted: its file is gone, and another takes its path.
    Displaced,
    /// Its file is not found.
    Missing,
    /// This can be its file. It is kept without `--confirm`.
    Perhaps(PathBuf),
    /// The same, but nothing is known of what was in its file, so what is at its path can be as
    /// well, and no other track has that.
    Guess(PathBuf),
    /// Its file is known to be there, but it cannot go there. No flag deletes it.
    Held(PathBuf),
}

impl OfTrack {
    /// Whether the file at its path is taken for its own.
    pub(super) fn has_its_path(&self) -> bool {
        matches!(self, OfTrack::Stays | OfTrack::Guess(_))
    }
}

/// What becomes of a file that was looked into, by one name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OfFile {
    /// It has the track of its path.
    Has,
    /// The track of the chain with this number goes to it.
    Gets(usize),
    /// Its path has a track, which is not known to be its own, and stays as it is. It is not
    /// served.
    Left(Left),
    /// It has none, and is none of those that are missing.
    New,
    /// The same, at a path whose track goes elsewhere.
    Freed,
    /// It has none, and can be of one that is not certain.
    Undecided {
        /// What to do about it.
        why: String,
        /// `--match` says that it is none of the tracks that it can be of.
        is_refused: bool,
    },
    /// It is in a form that musefs does not serve.
    Unserved,
}

/// Why a file is left with a track that is not known to be its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Left {
    pub(super) why: String,
    /// Whether there is a new file with the bytes that the file of that track had.
    pub(super) is_near_new: bool,
    /// The file that can be that of the track, if that is all.
    pub(super) perhaps: Option<PathBuf>,
}

/// The plan for a command. What it says nothing of was not looked into, since by a look at it the
/// tracks and files belong together as they are.
#[derive(Debug, Default)]
pub(super) struct Plan {
    pub(super) chains: Vec<Chain>,
    tracks: HashMap<i64, OfTrack>,
    pub(super) files: BTreeMap<PathBuf, OfFile>,
    /// Each of these files as it was then.
    pub(super) seen: HashMap<PathBuf, BackingStamp>,
    /// The files that could not be read.
    pub(super) unreadable: Vec<(PathBuf, u64)>,
}

/// What [`decide`] made of the survey, by the files.
struct Around<'a> {
    survey: &'a Survey,
    fates: &'a super::whose::Plan,
    is_strict: bool,
    is_prune: bool,
    /// The track that has the path of each file.
    own: HashMap<FileNo, TrackNo>,
    /// The track that goes there, or would.
    comes: HashMap<FileNo, TrackNo>,
    held_at: HashMap<FileNo, TrackNo>,
    /// The tracks that are without their file, by what there is to know that by. Of each clue those
    /// first that something keeps from being settled.
    suspects: HashMap<Clue<'a>, Vec<TrackNo>>,
    /// What is in the files that have no track at their path.
    new: HashSet<&'a str>,
    /// The tracks for which a file was refused by `--match`.
    refused_to: HashSet<TrackNo>,
}

impl Plan {
    /// Make the plan of a command. `rows` are all tracks of the store, `open` as for
    /// [`Survey::take`], and `may_go` as for [`decide`].
    pub(super) fn make(
        rows: Vec<Track>,
        open: Open,
        scope: &Scope<'_>,
        makes: Makes,
        opts: &ScanOptions,
        inodes: &InodeKeeping,
        may_go: &mut dyn FnMut(&Track) -> bool,
    ) -> Plan {
        let prunes = match makes {
            // A scan deletes none, whatever its options are for besides.
            Makes::ToNew | Makes::ToNewFromNothing => Prunes::None,
            Makes::All if !opts.prune => Prunes::None,
            Makes::All if opts.prune_confirmed => Prunes::Confirmed,
            Makes::All => Prunes::Certain,
        };
        let survey = Survey::take(rows, open, scope, prunes, opts, inodes);
        let confirm = |track: &Track, path: &Path, stamp, song: &Song| {
            // One outside the targets is not for this command to write to.
            if scope.of_file(path).is_some() {
                moves::confirm(track, path, stamp, song, opts)
            } else {
                Err(Refusal::Unknown)
            }
        };
        let is_strict = opts.strictness == MatchStrictness::Strict;
        Plan::of(&survey, prunes, makes, is_strict, &confirm, may_go)
    }

    /// `may_go` is as for [`decide`], and `is_strict` whether `--match` takes nothing but a full
    /// hash.
    fn of(
        survey: &Survey,
        prunes: Prunes,
        makes: Makes,
        is_strict: bool,
        confirm: &Confirm<'_>,
        may_go: &mut dyn FnMut(&Track) -> bool,
    ) -> Plan {
        let (tracks, files) = (&survey.tracks, &survey.files);
        let facts = survey.facts();
        let mut hashes: HashMap<FileNo, Option<String>> = HashMap::new();
        let mut refused_to: HashSet<TrackNo> = HashSet::new();
        let fates = decide(
            &facts,
            files,
            survey.is_one_unseen,
            prunes,
            &mut |n, f| {
                let FileFact { path, stamp, bytes } = &files[f];
                let Bytes::Known(song) = bytes else {
                    return false;
                };
                match confirm(&tracks[n].0, path, *stamp, song) {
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
            &mut |n| may_go(&tracks[n].0),
        );
        let mut around = Around {
            survey,
            fates: &fates,
            is_strict,
            is_prune: prunes != Prunes::None,
            own: HashMap::new(),
            comes: HashMap::new(),
            held_at: HashMap::new(),
            suspects: suspects(&facts, &fates),
            new: HashSet::new(),
            refused_to,
        };
        for (n, (_, there)) in tracks.iter() {
            if let There::File(f) = there {
                around.own.insert(*f, n);
            }
            match fates[n] {
                Fate::Moves(f) => {
                    around.comes.insert(f, n);
                }
                Fate::Held(f) => {
                    around.held_at.insert(f, n);
                }
                Fate::Stays
                | Fate::Adopts
                | Fate::Displaced
                | Fate::Missing
                | Fate::Perhaps(_)
                | Fate::Guess(_) => {}
            }
        }
        for (f, file) in files.iter() {
            if let Bytes::Known(song) = &file.bytes
                && !around.own.contains_key(&f)
            {
                around.new.insert(&song.fingerprint);
            }
        }

        let path_of = |f: FileNo| files[f].path.clone();
        let mut plan = Plan::default();
        for (n, (track, _)) in tracks.iter() {
            let of_track = match fates[n] {
                Fate::Stays | Fate::Adopts => OfTrack::Stays,
                Fate::Moves(f) => OfTrack::Waits(path_of(f)),
                Fate::Displaced => OfTrack::Displaced,
                Fate::Missing => OfTrack::Missing,
                Fate::Perhaps(f) => OfTrack::Perhaps(path_of(f)),
                Fate::Guess(f) => OfTrack::Guess(path_of(f)),
                Fate::Held(f) => OfTrack::Held(path_of(f)),
            };
            plan.tracks.insert(track.id, of_track);
        }
        for (f, file) in files.iter() {
            if file.bytes == Bytes::Unread {
                plan.unreadable.push((file.path.clone(), file.stamp.size));
            }
            plan.seen.insert(file.path.clone(), file.stamp);
            plan.files
                .insert(file.path.clone(), around.outcome(f, file, confirm));
        }
        for chain in around.chains(hashes) {
            if !makes.takes(&chain) {
                continue;
            }
            for m in chain.moves() {
                plan.tracks
                    .insert(m.track.id, OfTrack::Goes(m.to.path.clone()));
                plan.files
                    .insert(m.to.path.clone(), OfFile::Gets(plan.chains.len()));
            }
            plan.chains.push(chain);
        }
        plan
    }

    pub(super) fn track(&self, id: i64) -> &OfTrack {
        self.tracks.get(&id).unwrap_or(&OfTrack::Stays)
    }
}

/// What there is to see to first, if a track is without its file.
fn hindrance(there: There) -> u8 {
    match there {
        There::OutOfReach(OutOfReach::Excluded) => 0,
        There::OutOfReach(OutOfReach::Link | OutOfReach::Unreadable) => 1,
        _ => 2,
    }
}

fn suspects<'a>(facts: &'a Tracks, fates: &super::whose::Plan) -> HashMap<Clue<'a>, Vec<TrackNo>> {
    let mut suspects: HashMap<_, Vec<TrackNo>> = HashMap::new();
    for (n, track) in facts.iter() {
        if matches!(fates[n], Fate::Perhaps(_)) {
            for clue in Clue::of_track(track) {
                suspects.entry(clue).or_default().push(n);
            }
        }
    }
    for tracks in suspects.values_mut() {
        tracks.sort_by_key(|&n| (hindrance(facts[n].there), &facts[n].path));
    }
    suspects
}

impl Around<'_> {
    /// Of the file by itself, whether or not a chain goes there.
    fn outcome(&self, f: FileNo, file: &FileFact, confirm: &Confirm<'_>) -> OfFile {
        if file.bytes == Bytes::NoSong {
            // For the prune to see to.
            return OfFile::Unserved;
        }
        let own = self.own.get(&f).map(|&n| (n, self.fates[n]));
        if self.comes.contains_key(&f) {
            // One that is not made leaves it as it is.
            return if own.is_some() {
                OfFile::Has
            } else {
                OfFile::New
            };
        }
        // Of one that is held up it is known which file it has.
        // A prune keeps a track for as long as a file that can be its own has none. So a scan must
        // not give it one.
        let can_be_of = self.held_at.contains_key(&f) || self.suspects_of(file).next().is_some();
        match own {
            Some((_, Fate::Stays | Fate::Adopts)) => OfFile::Has,
            Some((_, Fate::Moves(_) | Fate::Displaced)) if !can_be_of => OfFile::Freed,
            None if !can_be_of => OfFile::New,
            None | Some((_, Fate::Moves(_) | Fate::Displaced)) => OfFile::Undecided {
                why: self.why_undecided(file),
                is_refused: self.is_refused(f, file, confirm),
            },
            Some((n, _)) => OfFile::Left(self.why_left(f, file, n)),
        }
    }

    /// The tracks that this file can be of, by each clue there is.
    fn suspects_of<'f>(
        &'f self,
        file: &'f FileFact,
    ) -> impl Iterator<Item = (Clue<'f>, &'f [TrackNo])> {
        Clue::of_file(file).filter_map(|clue| {
            // One with other bytes was moved and retagged, which is a new file.
            let is_moot = matches!(clue, Clue::Inode(_));
            let tracks = self.suspects.get(&clue).filter(|_| !is_moot)?;
            Some((clue, tracks.as_slice()))
        })
    }

    fn why_undecided(&self, file: &FileFact) -> String {
        // The others only count once that is seen to.
        let first = (self.suspects_of(file))
            .map(|(_, tracks)| &self.survey.tracks[tracks[0]])
            .min_by_key(|(_, there)| hindrance(*there))
            .and_then(|(track, there)| match there {
                There::OutOfReach(OutOfReach::Gone) => None,
                There::OutOfReach(why) => Some((track, *why)),
                _ => None,
            });
        let because = |track: &Track, why: OutOfReach| match why {
            OutOfReach::Excluded if self.is_strict && track.content_hash.is_none() => {
                "`--exclude` leaves out. A scan without that and without `--match strict` can tell"
            }
            OutOfReach::Excluded => "`--exclude` leaves out. A scan without that can tell",
            OutOfReach::Link => {
                "is a link by now, or behind one. If its file is not where that leads, remove the \
                 link and scan again"
            }
            OutOfReach::Unreadable | OutOfReach::Gone => {
                "cannot be looked at. A scan can tell once that is readable"
            }
        };
        match first {
            Some((track, why)) => format!(
                "it can be that of {}, which {}",
                track.backing_path.display(),
                because(track, why)
            ),
            None if file.bytes == Bytes::Unread => "it cannot be read, and can be that of a track \
                     that is without its file. A scan can tell once it is readable"
                .to_owned(),
            None => match self.suspects_of(file).next() {
                Some((Clue::AsLarge(_), &[n, ..])) => format!(
                    "it is as large as {}, and the store has no checksum of that to tell. `musefs \
                     revalidate --prune --confirm` deletes that track, and the next scan adds this file",
                    self.survey.tracks[n].0.backing_path.display()
                ),
                _ => "it can be that of more than one track, or of one that cannot be looked at. \
                      `musefs revalidate --prune --confirm` deletes those tracks, and the next scan \
                      adds this file"
                    .to_owned(),
            },
        }
    }

    /// Whether `--match` rules out all that it can be of. That takes the full hash of each, so it is
    /// asked for one, and one of which nothing is known is never ruled out.
    fn is_refused(&self, f: FileNo, file: &FileFact, confirm: &Confirm<'_>) -> bool {
        let mut suspects = self.suspects_of(file);
        let (Some((Clue::Bytes(_), &[n])), None, Bytes::Known(song)) =
            (suspects.next(), suspects.next(), &file.bytes)
        else {
            return false;
        };
        let (track, there) = &self.survey.tracks[n];
        // Without a full hash of it, nobody has said that it is another.
        let is_asked = self.refused_to.contains(&n)
            || *there == There::OutOfReach(OutOfReach::Excluded) && track.content_hash.is_some();
        !self.held_at.contains_key(&f)
            && is_asked
            && confirm(track, &file.path, file.stamp, song)
                .is_err_and(|why| why == Refusal::Another)
    }

    /// `n` is the track that has its path.
    fn why_left(&self, f: FileNo, file: &FileFact, n: TrackNo) -> Left {
        let mut perhaps = None;
        let why = if let Some(&by) = self.held_at.get(&f) {
            let own = if matches!(self.fates[n], Fate::Held(_)) {
                "that of its own track is held up too"
            } else {
                "its own is not to be found"
            };
            format!(
                "its file is the one that was {}, and {own}; `musefs revalidate --prune{}` \
                 deletes its track, for the other to take its place",
                self.survey.tracks[by].0.backing_path.display(),
                if self.is_prune { " --confirm" } else { "" }
            )
        } else if let Fate::Perhaps(at) | Fate::Guess(at) = self.fates[n]
            && at != f
        {
            let at = self.survey.files[at].path.clone();
            let why = format!("its track may be of {}, renamed", at.display());
            perhaps = Some(at);
            why
        } else {
            "it may be the file of another track".to_owned()
        };
        let had = self.survey.tracks[n].0.fingerprint.as_deref();
        debug_assert_eq!(file.path, self.survey.files[f].path);
        Left {
            why,
            is_near_new: had.is_some_and(|had| self.new.contains(had)),
            perhaps,
        }
    }

    /// All moves, each with those that can only be made along with it.
    fn chains(&self, mut hashes: HashMap<FileNo, Option<String>>) -> Vec<Chain> {
        let (tracks, files) = (&self.survey.tracks, &self.survey.files);
        let goes = |n: TrackNo| match self.fates[n] {
            Fate::Moves(f) => Some(f),
            _ => None,
        };
        // From each move to the one that is in its way. A chain has a first, that none is waiting
        // for, but in a ring any will do.
        let next = |n: TrackNo| {
            let in_the_way = self.own.get(&goes(n)?).copied();
            in_the_way.filter(|&n| goes(n).is_some())
        };
        let mut movers: Vec<TrackNo> = self.comes.values().copied().collect();
        movers.sort_by_key(|&n| &tracks[n].0.backing_path);
        let waited_for: HashSet<TrackNo> = movers.iter().filter_map(|&n| next(n)).collect();
        let (rings, firsts): (Vec<TrackNo>, Vec<TrackNo>) =
            movers.iter().partition(|n| waited_for.contains(n));
        let mut done: HashSet<TrackNo> = HashSet::new();
        let mut chains = Vec::new();
        for first in firsts.into_iter().chain(rings) {
            let mut moves = Vec::new();
            let mut displaced = None;
            let mut at = Some(first);
            while let Some(n) = at.filter(|&n| done.insert(n)) {
                let Some(f) = goes(n) else { break };
                let Bytes::Known(song) = &files[f].bytes else {
                    unreachable!("a track only moves to a file with its bytes");
                };
                let (track, there) = &tracks[n];
                let mut song = song.clone();
                song.content_hash = hashes.remove(&f).flatten().or(song.content_hash);
                moves.push(Move {
                    track: track.clone(),
                    left_behind: match there {
                        There::File(there) => LeftBehind::File(files[*there].stamp),
                        There::LeadsTo(there) => LeftBehind::LinkTo(files[*there].stamp),
                        There::Nothing | There::OutOfReach(_) => LeftBehind::Nothing,
                    },
                    to: SongFile {
                        path: files[f].path.clone(),
                        stamp: files[f].stamp,
                        song,
                    },
                });
                let in_the_way = self.own.get(&f).copied();
                displaced = in_the_way.filter(|&n| self.fates[n] == Fate::Displaced);
                at = next(n);
            }
            let mut moves = moves.into_iter();
            if let Some(first) = moves.next() {
                let displaced = displaced.map(|n| tracks[n].0.clone());
                chains.push(Chain::new(first, moves.collect(), displaced));
            }
        }
        chains
    }
}
