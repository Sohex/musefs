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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use musefs_db::{BulkWriter, ChecksumWrite, Db, Track};

use super::{
    BATCH_FILES, ChecksumTier, Failure, FolderState, InodeKeeping, MatchStrictness, ProbeOutcome,
    Probed, ScanOptions, Unit, effective_jobs, hash_confirm, is_gone, is_supported_audio, is_there,
    linked_folder, probe_file_caught, refresh_structural_into, still_as_probed,
};
use crate::error::Result;
use crate::freshness::BackingStamp;

/// What a file is, as far as it takes to tell whose.
#[derive(Debug, Clone)]
pub(super) struct Found {
    pub(super) path: PathBuf,
    pub(super) stamp: BackingStamp,
    pub(super) fingerprint: Option<String>,
    content_hash: Option<String>,
}

impl Found {
    fn of(unit: Unit) -> Found {
        Found {
            path: unit.abs_path,
            stamp: unit.stamp,
            fingerprint: unit.fingerprint,
            content_hash: unit.content_hash,
        }
    }
}

/// The files that a pipeline does not write, for the plan to say first whose they are.
pub(super) struct Aside<'a> {
    when: &'a dyn Fn(&Unit) -> Result<bool>,
    pub(super) found: Vec<Found>,
}

impl<'a> Aside<'a> {
    pub(super) fn new(when: &'a dyn Fn(&Unit) -> Result<bool>) -> Self {
        Aside {
            when,
            found: Vec::new(),
        }
    }

    pub(super) fn wants(&self, unit: &Unit) -> Result<bool> {
        (self.when)(unit)
    }

    pub(super) fn take(&mut self, unit: Unit) {
        self.found.push(Found::of(unit));
    }
}

/// The files, each with what a look at it says, that are not known to be those of their tracks.
pub(super) fn with_stamps(paths: Vec<PathBuf>, opts: &ScanOptions) -> Vec<(PathBuf, BackingStamp)> {
    let stamps = ask_all(&paths, opts, |path| {
        let meta = std::fs::metadata(path).ok()?;
        Some(BackingStamp::from_metadata(&meta))
    });
    (paths.into_iter().zip(stamps))
        .filter_map(|(path, stamp)| Some((path, stamp?)))
        .collect()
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
    fn is_still_at(self, path: &Path, links: &mut HashMap<PathBuf, bool>) -> bool {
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
    pub(super) to: Found,
    /// The full hash of the file, if it took that to tell.
    content_hash: Option<String>,
}

impl Move {
    pub(super) fn new(
        track: Track,
        left_behind: LeftBehind,
        to: Found,
        content_hash: Option<String>,
    ) -> Move {
        Move {
            track,
            left_behind,
            to,
            content_hash,
        }
    }
}

/// Moves that can only be made together, since each but the last is to the path of the next.
#[derive(Debug)]
pub(super) struct Chain {
    pub(super) moves: Vec<Move>,
    /// The track that has the path of the last one, if none of these does. Its file is gone,
    /// and a prune deletes it.
    pub(super) displaced: Option<Track>,
}

impl Chain {
    /// Whether none of the old paths has a file.
    pub(super) fn leaves_nothing(&self) -> bool {
        !(self.moves.iter()).any(|m| matches!(m.left_behind, LeftBehind::File(_)))
    }

    /// Whether they only change places, and none goes to a name that is new.
    pub(super) fn is_ring(&self) -> bool {
        match (self.moves.first(), self.moves.last()) {
            (Some(first), Some(last)) => first.track.backing_path == last.to.path,
            _ => false,
        }
    }
}

fn look_at(path: &Path, window: usize, inodes: &InodeKeeping) -> Option<Found> {
    // The full hash is only read of one that it takes to tell.
    match probe_file_caught(path, window, ChecksumTier::Fingerprint, inodes) {
        Ok(ProbeOutcome::Probed(_, stamp, checksums)) => Some(Found {
            path: path.to_path_buf(),
            stamp,
            fingerprint: checksums.fingerprint,
            content_hash: checksums.content_hash,
        }),
        // That was read, and is no file that a track can have had.
        Ok(ProbeOutcome::Failed(Failure {
            refusal: Some(_),
            stamp: Some(stamp),
            ..
        })) => Some(Found {
            path: path.to_path_buf(),
            stamp,
            fingerprint: None,
            content_hash: None,
        }),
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

/// What each of these files is. `None` if that is not to be told.
pub(super) fn look_at_all(
    paths: &[PathBuf],
    opts: &ScanOptions,
    inodes: &InodeKeeping,
) -> HashMap<PathBuf, Option<Found>> {
    let found = ask_all(paths, opts, |path| look_at(path, opts.window, inodes));
    paths.iter().cloned().zip(found).collect()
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
    found: &Found,
    opts: &ScanOptions,
) -> std::result::Result<Option<String>, Refusal> {
    let stored = match (opts.strictness, &track.content_hash) {
        (MatchStrictness::Fast, _) | (MatchStrictness::Auto, None) => {
            return Ok(found.content_hash.clone());
        }
        (MatchStrictness::Strict, None) => return Err(Refusal::Another),
        (_, Some(stored)) => stored,
    };
    opts.looked();
    let hash = match &found.content_hash {
        Some(hash) => Some(hash.clone()),
        None => hash_confirm(&found.path, found.stamp).unwrap_or(None),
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
    while made.len() < chains.len() {
        let rest = &chains[made.len()..];
        let batch = &rest[..batch_of(rest, opts.batch_bytes)];
        made.extend(make_batch(db, batch, opts, inodes)?);
    }
    Ok(made)
}

/// How many of these chains to make at a time: as many as are within the limits, or one that is not
/// by itself.
pub(super) fn batch_of(chains: &[&Chain], max_bytes: u64) -> usize {
    let (mut files, mut bytes) = (0, 0u64);
    let fit = chains.iter().take_while(|chain| {
        files += chain.moves.len();
        for Move { track, .. } in &chain.moves {
            // All but the audio, so no less than what is kept of it.
            let audio = track.bounds.audio_length();
            bytes = bytes.saturating_add(track.backing_size.saturating_sub(audio));
        }
        files <= BATCH_FILES && bytes <= max_bytes
    });
    fit.count().max(1)
}

/// What is to be stored of the file that a track goes to: its place in it, and the full hash.
type Read = (Probed, Option<String>);

/// Read a file again, or `None` if it is another by now.
fn read_again(m: &Move, opts: &ScanOptions, inodes: &InodeKeeping) -> Option<Read> {
    let tier = match opts.checksum {
        ChecksumTier::None => ChecksumTier::Fingerprint,
        tier => tier,
    };
    match probe_file_caught(&m.to.path, opts.window, tier, inodes) {
        Ok(ProbeOutcome::Probed(mut file, stamp, checksums))
            if stamp == m.to.stamp && checksums.fingerprint == m.to.fingerprint =>
        {
            // Its pictures and tags are those that it had, by its fingerprint, and all of a long
            // chain would not fit in memory.
            file.pictures = Vec::new();
            file.binary_tags = Vec::new();
            file.tags = Vec::new();
            let hash = checksums.content_hash.or_else(|| m.content_hash.clone());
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
    let moves: Vec<&Move> = chains.iter().flat_map(|chain| &chain.moves).collect();
    // Read before the store is locked.
    let read = ask_all(&moves, opts, |m| read_again(m, opts, inodes));
    let mut links = HashMap::new();
    let mut is_reached = |m: &Move| linked_folder(&m.to.path, &mut links).is_none();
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
        let files: Vec<Option<Read>> = (looked_at.by_ref().take(chain.moves.len()))
            .map(|(read, as_found)| read.filter(|_| as_found))
            .collect();
        made.push(match files.into_iter().collect::<Option<Vec<Read>>>() {
            Some(files) => write(&mut store, chain, files)?,
            None => false,
        });
    }
    store.commit()?;
    let done = chains.iter().zip(&made).filter(|(_, made)| **made);
    for m in done.flat_map(|(chain, _)| &chain.moves) {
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
    let Chain {
        moves: chain,
        displaced,
    } = chain;
    let mut ids: HashSet<i64> = chain.iter().map(|m| m.track.id).collect();
    ids.extend(displaced.iter().map(|track| track.id));
    for m in chain {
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
    if chain.len() > 1 {
        for m in chain {
            point(store, m, Path::new(&format!("//{}", m.track.id)))?;
        }
    }
    for (m, (file, hash)) in chain.iter().zip(files) {
        point(store, m, &m.to.path)?;
        refresh_structural_into(
            &mut *store,
            &m.to.path,
            m.to.stamp,
            file,
            ChecksumWrite::from_computed(m.to.fingerprint.as_deref(), false),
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
    /// Files that could not be read.
    pub(super) unreadable: Vec<(PathBuf, BackingStamp)>,
    /// What `left_out` has: each of them, with the sizes in it.
    listed: Option<Vec<(PathBuf, HashSet<u64>)>>,
}

impl Hidden {
    /// Where a file of `size` can be. Of what was left out, no file is opened, and it is
    /// listed only when this is asked. One that cannot be listed says nothing: it was left
    /// out for that, perhaps.
    pub(super) fn place_for(
        &mut self,
        size: u64,
        opts: &ScanOptions,
    ) -> Option<(PathBuf, FolderState)> {
        if let Some((path, _)) = self.unreadable.iter().find(|(_, stamp)| stamp.size == size) {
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
            .find(|(_, sizes)| sizes.contains(&size))
            .map(|(path, _)| (path.clone(), FolderState::LeftOut))
    }
}

fn sizes_in(path: &Path, sizes: &mut HashSet<u64>, opts: &ScanOptions) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_file() && is_supported_audio(path) {
        sizes.insert(meta.len());
    } else if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        opts.looked();
        for entry in entries.flatten() {
            sizes_in(&entry.path(), sizes, opts);
        }
    }
}
