//! What one command does about the files that were renamed: the [`Survey`] and what [`decide`]
//! makes of it, as moves that can be carried out, and one outcome for each track and each file.
//! A dry run says it, and a prune carries it out.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use musefs_db::Track;

use super::library::{Reach, Scope};
use super::moves::{self, Chain, Hidden, LeftBehind, Move, Refusal, SongFile};
use super::survey::Survey;
use super::whose::{
    Bytes, Fate, FileFact, FileNo, OutOfReach, Prunes, Song, There, TrackNo, decide,
};
use super::{InodeKeeping, MatchStrictness, ScanOptions};
use crate::freshness::BackingStamp;

/// The full hash of a file, if that took reading, or `Err` if it is not that of the track.
type Confirm<'a> =
    dyn Fn(&Track, &Path, BackingStamp, &Song) -> Result<Option<String>, Refusal> + 'a;

/// Which moves a command makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Makes {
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
    /// well.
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
    /// What the tracks had whose file can be one of several.
    unclear: HashMap<&'a str, Vec<TrackNo>>,
    /// The tracks of which it is not known what they had, and that are without a file, by the size
    /// of that.
    unknown: HashMap<u64, TrackNo>,
    /// What is in the files that have no track at their path.
    new: HashSet<&'a str>,
    /// The tracks for which a file was refused by `--match`.
    refused_to: HashSet<TrackNo>,
}

impl Plan {
    /// Make the plan of a command. `rows` are all tracks of the store, and `files` as for
    /// [`Survey::take`].
    pub(super) fn make(
        rows: Vec<Track>,
        files: Vec<(PathBuf, BackingStamp)>,
        scope: &Scope<'_>,
        makes: Makes,
        hidden: &mut Hidden,
        opts: &ScanOptions,
        inodes: &InodeKeeping,
    ) -> Plan {
        let survey = Survey::take(rows, files, scope, opts, inodes);
        let prunes = match (opts.prune, opts.prune_confirmed) {
            (false, _) => Prunes::None,
            (true, false) => Prunes::Certain,
            (true, true) => Prunes::Confirmed,
        };
        let confirm = |track: &Track, path: &Path, stamp, song: &Song| {
            // One outside the targets is not for this command to write to.
            if scope.of_file(path).is_some() {
                moves::confirm(track, path, stamp, song, opts)
            } else {
                Err(Refusal::Unknown)
            }
        };
        let is_strict = opts.strictness == MatchStrictness::Strict;
        Plan::of(&survey, prunes, makes, is_strict, &confirm, &mut |track| {
            matches!(scope.of_track(&track.backing_path), Reach::Of(_))
                && hidden.doubt(track, None, opts).is_none()
        })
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
        let mut hashes: HashMap<FileNo, Option<String>> = HashMap::new();
        let mut refused_to: HashSet<TrackNo> = HashSet::new();
        let fates = decide(
            &survey.facts(),
            files,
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
            unclear: HashMap::new(),
            unknown: HashMap::new(),
            new: HashSet::new(),
            refused_to,
        };
        for (n, (track, there)) in tracks.iter() {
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
                Fate::Perhaps(_) => {
                    if let Some(had) = &track.fingerprint {
                        around.unclear.entry(had).or_default().push(n);
                    }
                }
                Fate::Guess(_) => {
                    let has_one = |f: FileNo| files[f].bytes != Bytes::NoSong;
                    if !matches!(there, There::File(f) if has_one(*f)) {
                        around.unknown.entry(track.backing_size).or_insert(n);
                    }
                }
                Fate::Stays | Fate::Adopts | Fate::Displaced | Fate::Missing => {}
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
        let same = match &file.bytes {
            Bytes::Known(song) => self.unclear.get(song.fingerprint.as_str()),
            _ => None,
        };
        let same = same.map_or(&[][..], Vec::as_slice);
        // A prune keeps a track of which nothing is known for as long as a file of its size has
        // none. So a scan must not give it one.
        let unknown = self.unknown.get(&file.stamp.size).copied();
        let can_be_of = self.held_at.contains_key(&f) || !same.is_empty() || unknown.is_some();
        match own {
            Some((_, Fate::Stays | Fate::Adopts)) => OfFile::Has,
            Some((_, Fate::Moves(_) | Fate::Displaced)) if !can_be_of => OfFile::Freed,
            None if !can_be_of => OfFile::New,
            None | Some((_, Fate::Moves(_) | Fate::Displaced)) => OfFile::Undecided {
                why: self.why_undecided(same, unknown),
                is_refused: self.is_refused(f, file, same, confirm),
            },
            Some((n, _)) => OfFile::Left(self.why_left(f, file, n)),
        }
    }

    fn why_undecided(&self, same: &[TrackNo], unknown: Option<TrackNo>) -> String {
        let mut blocked = same.iter().filter_map(|&n| match &self.survey.tracks[n] {
            (_, There::OutOfReach(OutOfReach::Gone)) => None,
            (track, There::OutOfReach(why)) => Some((track, *why)),
            _ => None,
        });
        // The others only count once that is seen to.
        let first = blocked
            .clone()
            .find(|(_, why)| *why == OutOfReach::Excluded)
            .or_else(|| blocked.next());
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
            None if same.is_empty() && unknown.is_some() => {
                let had = unknown.map(|n| self.survey.tracks[n].0.backing_path.display());
                format!(
                    "it is as large as {}, and the store has no checksum of that to tell. `musefs \
                     revalidate --prune --confirm` deletes that track, and the next scan adds this file",
                    had.map_or_else(String::new, |path| path.to_string())
                )
            }
            None => "it can be that of more than one track, or of one that cannot be looked at. \
                     `musefs revalidate --prune --confirm` deletes those tracks, and the next scan \
                     adds this file"
                .to_owned(),
        }
    }

    fn is_refused(
        &self,
        f: FileNo,
        file: &FileFact,
        same: &[TrackNo],
        confirm: &Confirm<'_>,
    ) -> bool {
        let (&[n], Bytes::Known(song)) = (same, &file.bytes) else {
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
