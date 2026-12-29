//! Whose file is whose, once files have been renamed (#889, #890, #893).
//!
//! A track goes with what is in its file, not with the name. So a file with the fingerprint
//! of a track other than the one at its path is that track's, if its own path has another
//! file by now, or none. What is found is settled for all of them together, before any is
//! written: one that moves can need the name of another that moves too.
//!
//! Where that is not clear, the tracks stay as they are, and the mount goes on refusing the
//! files, since they are not the ones that it has the sizes and times of.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use musefs_db::{BulkWriter, ChecksumWrite, Db, Track};

use super::whose::{Bytes, Song};
use super::{
    BATCH_FILES, ChecksumTier, Failure, FolderState, InodeKeeping, MatchStrictness, ProbeOutcome,
    Probed, PruneNeeds, ScanOptions, effective_jobs, hash_confirm, is_gone, is_supported_audio,
    is_there, linked_folder, probe_file_caught, refresh_structural_into, still_as_probed,
};
use crate::error::Result;
use crate::freshness::BackingStamp;

/// A file that is known by what is in it.
#[derive(Debug, Clone)]
pub(super) struct SongFile {
    pub(super) path: PathBuf,
    pub(super) stamp: BackingStamp,
    pub(super) song: Song,
}

/// The files that are not known to be those of their tracks, by a look at each.
#[derive(Debug, Default)]
pub(super) struct Open {
    pub(super) files: Vec<(PathBuf, BackingStamp)>,
    /// There is one that could not be looked at. It can be the file of any track, so nothing is taken
    /// for that by its bytes alone.
    pub(super) is_one_unseen: bool,
}

pub(super) fn with_stamps(paths: Vec<PathBuf>, opts: &ScanOptions) -> Open {
    let stamps = ask_all(&paths, opts, |path| {
        let meta = std::fs::metadata(path).ok()?;
        Some(BackingStamp::from_metadata(&meta))
    });
    let is_one_unseen = stamps.contains(&None);
    let files = (paths.into_iter().zip(stamps)).filter_map(|(path, stamp)| Some((path, stamp?)));
    Open {
        files: files.collect(),
        is_one_unseen,
    }
}

/// What the plan found at the old path of a track that goes to another.
#[derive(Debug, Clone, Copy)]
pub(super) enum LeftBehind {
    Nothing,
    File(BackingStamp),
    /// A link that leads to this file.
    LinkTo(BackingStamp),
}

impl LeftBehind {
    pub(super) fn is_still_at(self, path: &Path, links: &mut HashMap<PathBuf, bool>) -> bool {
        match self {
            LeftBehind::Nothing => is_gone(path),
            LeftBehind::File(stamp) => still_as_probed(path, stamp),
            LeftBehind::LinkTo(stamp) => !is_there(path, links) && still_as_probed(path, stamp),
        }
    }
}

/// A track that goes to another path.
#[derive(Debug)]
pub(super) struct Move {
    pub(super) track: Track,
    pub(super) left_behind: LeftBehind,
    pub(super) to: SongFile,
}

/// Moves that can only be made together, since each but the last is to the path of the next. There
/// is one at least.
#[derive(Debug)]
pub(super) struct Chain {
    first: Move,
    rest: Vec<Move>,
    pub(super) end: End,
}

/// What the last move of a chain goes to.
#[derive(Debug)]
pub(super) enum End {
    /// A name that no track has.
    New,
    /// The path of the first: they only change places.
    First,
    /// The path of this track. Its file is gone, and a prune deletes it.
    Displaces(Box<Track>),
}

impl Chain {
    pub(super) fn new(first: Move, rest: Vec<Move>, displaced: Option<Track>) -> Chain {
        let last = rest.last().unwrap_or(&first);
        let end = match displaced {
            _ if last.to.path == first.track.backing_path => End::First,
            Some(track) => End::Displaces(Box::new(track)),
            None => End::New,
        };
        Chain { first, rest, end }
    }

    pub(super) fn moves(&self) -> impl Iterator<Item = &Move> {
        std::iter::once(&self.first).chain(&self.rest)
    }

    pub(super) fn len(&self) -> usize {
        1 + self.rest.len()
    }

    pub(super) fn last(&self) -> &Move {
        self.rest.last().unwrap_or(&self.first)
    }

    pub(super) fn displaced(&self) -> Option<&Track> {
        match &self.end {
            End::Displaces(track) => Some(track),
            End::New | End::First => None,
        }
    }

    /// Whether none of the old paths has a file.
    pub(super) fn leaves_nothing(&self) -> bool {
        !(self.moves()).any(|m| matches!(m.left_behind, LeftBehind::File(_)))
    }
}

/// What is in a file, with its stamp as it was read. `None` if that is not to be told.
pub(super) fn look_at(
    path: &Path,
    opts: &ScanOptions,
    inodes: &InodeKeeping,
) -> Option<(BackingStamp, Bytes)> {
    // The full hash is only read of one that it takes to tell.
    match probe_file_caught(path, opts.window, ChecksumTier::Fingerprint, inodes) {
        Ok(ProbeOutcome::Probed(_, stamp, checksums)) => {
            let content_hash = checksums.content_hash;
            let song = (checksums.fingerprint).map(|fingerprint| Song {
                fingerprint,
                content_hash,
            });
            Some((stamp, song.map_or(Bytes::NoSong, Bytes::Known)))
        }
        // That was read, and is no file that a track can have had.
        Ok(ProbeOutcome::Failed(Failure {
            refusal: Some(_),
            stamp: Some(stamp),
            ..
        })) => Some((stamp, Bytes::NoSong)),
        _ => None,
    }
}

/// What `ask` says of each of `items`, in their order, asked of several at a time: a disk at the
/// other end of a network takes as long for many as for one.
pub(super) fn ask_all<T: Sync, A: Send>(
    items: &[T],
    opts: &ScanOptions,
    ask: impl Fn(&T) -> A + Sync,
) -> Vec<A> {
    let jobs = effective_jobs(opts.jobs).min(items.len());
    if jobs <= 1 {
        let answers = items.iter().map(ask);
        return answers.inspect(|_| opts.looked()).collect();
    }
    let next = AtomicUsize::new(0);
    let (send, receive) = std::sync::mpsc::channel();
    let mut answers: Vec<(usize, A)> = std::thread::scope(|scope| {
        for _ in 0..jobs {
            let (send, next, ask) = (send.clone(), &next, &ask);
            scope.spawn(move || {
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(n) else { break };
                    let _ = send.send((n, ask(item)));
                }
            });
        }
        drop(send);
        receive.iter().inspect(|_| opts.looked()).collect()
    });
    answers.sort_by_key(|(n, _)| *n);
    answers.into_iter().map(|(_, answer)| answer).collect()
}

/// Why a file is not taken for the one of a track, whose fingerprint it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// By `--match`, it is another file.
    Another,
    /// It could not be read, or is not for this command to write to.
    Unknown,
}

/// The full hash of the file if that took reading, or why it is not known to be the
/// one of `track`.
pub(super) fn confirm(
    track: &Track,
    path: &Path,
    stamp: BackingStamp,
    song: &Song,
    opts: &ScanOptions,
) -> std::result::Result<Option<String>, Refusal> {
    let stored = match (opts.strictness, &track.content_hash) {
        (MatchStrictness::Fast, _) | (MatchStrictness::Auto, None) => {
            return Ok(song.content_hash.clone());
        }
        (MatchStrictness::Strict, None) => return Err(Refusal::Another),
        (_, Some(stored)) => stored,
    };
    opts.looked();
    let hash = match &song.content_hash {
        Some(hash) => Some(hash.clone()),
        None => hash_confirm(path, stamp).unwrap_or_else(|e| {
            log::warn!("cannot read {} to tell whose it is: {e}", path.display());
            None
        }),
    };
    match &hash {
        Some(has) if has == stored => Ok(hash),
        Some(_) => Err(Refusal::Another),
        None => Err(Refusal::Unknown),
    }
}

/// Make the moves of these chains, and delete the tracks in their way: of each chain all or none.
/// Returns which were made: not one of which a file or a track is another by now.
///
/// As with new files, many are written at a time, and are read before that, with the store free.
pub(super) fn make(
    db: &Db,
    chains: &[&Chain],
    opts: &ScanOptions,
    inodes: &InodeKeeping,
) -> Result<Vec<bool>> {
    let mut made = Vec::with_capacity(chains.len());
    let mut rest = chains;
    while !rest.is_empty() {
        let (batch, others) = rest.split_at(batch_of(rest, opts.batch_bytes).get());
        made.extend(make_batch(db, batch, opts, inodes)?);
        rest = others;
    }
    Ok(made)
}

/// How many of these chains to make at a time: as many as are within the limits, or one that is not
/// by itself.
pub(super) fn batch_of(chains: &[&Chain], max_bytes: u64) -> NonZeroUsize {
    let (mut files, mut bytes) = (0, 0u64);
    let fit = chains.iter().take_while(|chain| {
        files += chain.len();
        for Move { track, .. } in chain.moves() {
            // All but the audio, so no less than what is kept of it.
            let audio = track.bounds.audio_length();
            bytes = bytes.saturating_add(track.backing_size.saturating_sub(audio));
        }
        files <= BATCH_FILES && bytes <= max_bytes
    });
    NonZeroUsize::new(fit.count()).unwrap_or(NonZeroUsize::MIN)
}

/// What is to be stored of the file that a track goes to: its place in it, and the full hash.
pub(super) type Read = (Probed, Option<String>);

/// Read a file again, or `None` if it is another by now.
pub(super) fn read_again(m: &Move, opts: &ScanOptions, inodes: &InodeKeeping) -> Option<Read> {
    let tier = match opts.checksum {
        ChecksumTier::None => ChecksumTier::Fingerprint,
        tier => tier,
    };
    match probe_file_caught(&m.to.path, opts.window, tier, inodes) {
        Ok(ProbeOutcome::Probed(mut file, stamp, checksums))
            if stamp == m.to.stamp
                && checksums.fingerprint.as_ref() == Some(&m.to.song.fingerprint) =>
        {
            // Its pictures and tags are those that it had, by its fingerprint, and all of a long
            // chain would not fit in memory.
            file.pictures = Vec::new();
            file.binary_tags = Vec::new();
            file.tags = Vec::new();
            let hash = checksums
                .content_hash
                .or_else(|| m.to.song.content_hash.clone());
            Some((file, hash))
        }
        _ => None,
    }
}

fn make_batch(
    db: &Db,
    chains: &[&Chain],
    opts: &ScanOptions,
    inodes: &InodeKeeping,
) -> Result<Vec<bool>> {
    #[cfg(test)]
    super::fire_hook(&super::BEFORE_MOVE_HOOK);
    let moves: Vec<&Move> = chains.iter().flat_map(|chain| chain.moves()).collect();
    // Read before the store is locked.
    let read = ask_all(&moves, opts, |m| read_again(m, opts, inodes));
    let mut links = HashMap::new();
    // Nor is what is missing behind a link known to be gone.
    let mut is_reached = |m: &Move| {
        linked_folder(&m.to.path, &mut links).is_none()
            && (!matches!(m.left_behind, LeftBehind::Nothing)
                || linked_folder(&m.track.backing_path, &mut links).is_none())
    };
    let read: Vec<Option<Read>> = (moves.iter().zip(read))
        .map(|(m, read)| read.filter(|_| is_reached(m)))
        .collect();

    let mut store = db.bulk_writer()?;
    #[cfg(test)]
    super::fire_hook(&super::DURING_INGEST_HOOK);
    // Once more with the store locked. What can have changed since is only what does so while these
    // few are written.
    let as_found = ask_all(&moves, opts, |m| {
        let left = &m.track.backing_path;
        m.left_behind.is_still_at(left, &mut HashMap::new())
            && still_as_probed(&m.to.path, m.to.stamp)
    });
    let mut looked_at = read.into_iter().zip(as_found);
    let mut made = Vec::with_capacity(chains.len());
    for chain in chains {
        // All of them, for the next chain to begin with its own.
        let files: Vec<Option<Read>> = (looked_at.by_ref().take(chain.len()))
            .map(|(read, as_found)| read.filter(|_| as_found))
            .collect();
        made.push(match files.into_iter().collect::<Option<Vec<Read>>>() {
            Some(files) => write(&mut store, chain, files)?,
            None => false,
        });
    }
    store.commit()?;
    let done = chains.iter().zip(&made).filter(|(_, made)| **made);
    for m in done.flat_map(|(chain, _)| chain.moves()) {
        log::info!(
            "{} is {} now",
            m.track.backing_path.display(),
            m.to.path.display()
        );
    }
    Ok(made)
}

/// Returns whether that was done. If not, nothing was written: others are in the same transaction.
fn write(store: &mut BulkWriter<'_>, chain: &Chain, files: Vec<Read>) -> Result<bool> {
    let displaced = chain.displaced();
    let mut ids: HashSet<i64> = chain.moves().map(|m| m.track.id).collect();
    ids.extend(displaced.map(|track| track.id));
    for m in chain.moves() {
        // Its tags may be others by now, and go with it.
        let same = (store.get_track_by_path(&m.track.backing_path)?).is_some_and(|now| {
            now.id == m.track.id
                && BackingStamp::from_track(&now) == BackingStamp::from_track(&m.track)
        });
        let free = (store.get_track_by_path(&m.to.path)?).is_none_or(|t| ids.contains(&t.id));
        if !(same && free) {
            return Ok(false);
        }
    }
    // The first to write, so that all is as it was if this is not to be.
    if let Some(displaced) = displaced
        && !store.delete_track_as_read(displaced)?
    {
        return Ok(false);
    }
    let point = |store: &mut BulkWriter<'_>, m: &Move, to: &Path| {
        let (track, stamp) = (&m.track, BackingStamp::from_track(&m.track));
        store.retarget_track(
            track.id,
            to,
            stamp.size,
            stamp.mtime_ns,
            stamp.ctime_ns,
            stamp.ino,
            track.bounds.audio_offset(),
            track.bounds.audio_length(),
            ChecksumWrite::Keep,
            ChecksumWrite::Keep,
        )
    };
    // No two tracks can have one path, not even for a moment. So until the others are out of
    // its way, each has one that is not canonical, as that of a file always is.
    if !chain.rest.is_empty() {
        for m in chain.moves() {
            point(store, m, Path::new(&format!("//{}", m.track.id)))?;
        }
    }
    for (m, (file, hash)) in chain.moves().zip(files) {
        point(store, m, &m.to.path)?;
        refresh_structural_into(
            &mut *store,
            &m.to.path,
            m.to.stamp,
            file,
            ChecksumWrite::from_computed(Some(m.to.song.fingerprint.as_str()), false),
            ChecksumWrite::from_computed(hash.as_deref(), false),
        )?;
    }
    Ok(true)
}

/// Where a file can be that a prune does not find: what it was told to leave out, and what
/// it could not read.
#[derive(Default)]
pub(super) struct Hidden {
    pub(super) left_out: Vec<PathBuf>,
    /// Files that could not be read, with their sizes. One that could not even be looked at has
    /// none, and can be that of any track.
    pub(super) unreadable: Vec<(PathBuf, Option<u64>)>,
    /// What `left_out` has: each of them, with the sizes in it, and `None` for a file that cannot be
    /// looked at, as above.
    listed: Option<Vec<(PathBuf, HashSet<Option<u64>>)>>,
}

impl Hidden {
    /// Why it is not certain that the file of `track` is gone, with the place where it can be and
    /// what a prune then needs. `None` if nothing speaks against it, or the user has said so. This is
    /// asked of each track before it is deleted, for whatever reason. `perhaps` is a file that by the
    /// plan can be its own.
    pub(super) fn doubt(
        &mut self,
        track: &Track,
        perhaps: Option<&PathBuf>,
        opts: &ScanOptions,
    ) -> Option<(PathBuf, PruneNeeds)> {
        if opts.prune_confirmed {
            return None;
        }
        let perhaps = perhaps.map(|path| (path.clone(), FolderState::Perhaps));
        let (place, folder) = perhaps.or_else(|| self.place_for(track.backing_size, opts))?;
        let needs = PruneNeeds {
            recursive: track.backing_path.parent().is_some_and(is_gone),
            folder,
        };
        Some((place, needs))
    }

    /// Where a file of `size` can be. Of what was left out, no file is opened, and it is
    /// listed only when this is asked. One that cannot be listed says nothing: it was left
    /// out for that, perhaps.
    fn place_for(&mut self, size: u64, opts: &ScanOptions) -> Option<(PathBuf, FolderState)> {
        let mut unreadable = self.unreadable.iter();
        if let Some((path, _)) = unreadable.find(|(_, has)| has.is_none_or(|has| has == size)) {
            return Some((path.clone(), FolderState::Unread));
        }
        let left_out = &self.left_out;
        let listed = self.listed.get_or_insert_with(|| {
            let sizes = |path: &PathBuf| {
                let mut sizes = HashSet::new();
                sizes_in(path, &mut sizes, opts);
                (path.clone(), sizes)
            };
            left_out.iter().map(sizes).collect()
        });
        listed
            .iter()
            .find(|(_, sizes)| sizes.contains(&None) || sizes.contains(&Some(size)))
            .map(|(path, _)| (path.clone(), FolderState::LeftOut))
    }
}

fn sizes_in(path: &Path, sizes: &mut HashSet<Option<u64>>, opts: &ScanOptions) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) if is_gone(path) => return,
        // Its name is all there is to see of it.
        Err(_) => {
            if is_supported_audio(path) {
                sizes.insert(None);
            }
            return;
        }
    };
    if meta.is_file() && is_supported_audio(path) {
        sizes.insert(Some(meta.len()));
    } else if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        opts.looked();
        for entry in entries.flatten() {
            sizes_in(&entry.path(), sizes, opts);
        }
    }
}
