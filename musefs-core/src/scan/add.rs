//! `scan`: a track for each file that has none.
//!
//! What becomes of each file is settled for the whole command before any is written, so no pass
//! has to know what the one before it did.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use musefs_db::{Db, Track};

use super::library::{File, Reach, Scope, Target, TargetNo, Targets, Walk, files_of, resolve};
use super::moves::{self, LeftBehind, Open};
use super::plan::{Left, Makes, OfFile, Plan};
use super::survey::Survey;
use super::{
    InodeKeeping, ScanOptions, ScanProgress, ScanStats, Seen, ToRead, WritePolicy, changed_since,
    is_there, log_failure_summaries, run_pipeline, still_as_probed, unsettled,
};
use crate::error::Result;
use crate::freshness::BackingStamp;

/// What a scan does for one target.
#[derive(Default)]
struct Share {
    /// The names whose files are read and stored.
    to_read: Vec<ToRead>,
    already_present: u64,
    /// The files that are left as they are, and why.
    left: Vec<(PathBuf, String)>,
    moved: u64,
    /// The files that a track was to go to, and that changed before it did.
    changed: Vec<PathBuf>,
}

/// Scan all `targets` as one command, and say of each what came of it, in their order. The first
/// that cannot be read ends the command, once those before it are done.
pub(super) fn scan_all_in(
    db: &Db,
    targets: &[PathBuf],
    opts: &ScanOptions,
    inodes: &Arc<InodeKeeping>,
    each: &mut dyn FnMut(usize, Result<ScanStats>),
) -> Result<()> {
    let (mut list, mut walks, mut stopped) = (Vec::new(), Vec::new(), None);
    for path in targets {
        let walked = resolve(path, &opts.exclude).and_then(|path| {
            let nested = Vec::new();
            let target = Target { path, nested };
            Ok((Walk::of(&target, opts)?, target))
        });
        match walked {
            Ok((walk, target)) => {
                walks.push(walk);
                list.push(target);
            }
            Err(e) => {
                stopped = Some(e);
                break;
            }
        }
    }
    let targets = Targets::new(list);
    let files = files_of(&targets, &mut walks, &opts.exclude);
    let is_one_unseen = walks.iter().any(|walk| !walk.unseen.is_empty());
    let known = known_among(db, &files)?;
    #[cfg(test)]
    super::fire_hook(&super::AFTER_KNOWN_HOOK);
    db.apply_bulk_pragmas_self()?; // scan-scoped tuning on the caller's connection
    let mut shares = settle(db, &targets, &files, is_one_unseen, &known, opts, inodes)?;

    let policy = if opts.force {
        WritePolicy::Full
    } else {
        WritePolicy::Add
    };
    for (n, walk) in walks.iter().enumerate() {
        let Some(share) = shares.remove(&n) else {
            each(n, Ok(finish(ScanStats::default(), walk)));
            continue;
        };
        if let Some(p) = &opts.progress {
            p.emit(ScanProgress::Walked {
                total: share.to_read.len() as u64,
            });
        }
        let stats = run_pipeline(
            Some(db),
            share.to_read,
            opts,
            policy,
            &walk.failures,
            &Arc::default(),
            inodes,
        );
        let mut stats = match stats {
            Ok(stats) => stats,
            Err(e) => {
                each(n, Err(e));
                return Ok(());
            }
        };
        for path in &share.changed {
            changed_since(&walk.failures, path);
        }
        for (path, why) in &share.left {
            unsettled(&walk.failures, path, why);
        }
        stats.scanned += share.moved;
        stats.raced += share.changed.len() as u64;
        stats.failed += share.left.len() as u64;
        stats.already_present += share.already_present;
        each(n, Ok(finish(stats, walk)));
    }
    if let Some(e) = stopped {
        each(walks.len(), Err(e));
    }
    Ok(())
}

fn finish(mut stats: ScanStats, walk: &Walk) -> ScanStats {
    stats.skipped = walk.skips.total;
    stats.unread = walk.failures.unread();
    // Per-extension breakdown of the skip count, so a large `skipped` is
    // diagnosable (#341). Log-only: never folded into `stats`/the CLI summary.
    //
    // `info`, not `warn`: every ordinary library has cover art, `.cue` and
    // `.log` sidecars, so a `warn` here fires on every healthy scan and teaches
    // operators to tune warnings out. The count itself is never hidden — the CLI
    // prints `skipped N` regardless of log level — so `-v` gates only the
    // breakdown, which is a diagnostic you go looking for (#651).
    if let Some(summary) = walk.skips.summary() {
        log::info!("{summary}");
    }
    log_failure_summaries(&walk.failures);
    stats
}

/// The names that have a track, by its id. A plugin passes every file it synced as its own target,
/// so for a few they are looked up one by one, and not all of the store is read.
fn known_among(db: &Db, files: &[File]) -> Result<HashMap<PathBuf, i64>> {
    const FEW: usize = 256;
    let names = || files.iter().flat_map(|file| &file.names);
    if names().count() > FEW {
        return Ok(db.list_backing_paths()?.into_iter().collect());
    }
    let mut known = HashMap::new();
    for (path, _) in names() {
        if let Some(track) = db.get_track_by_path(path)? {
            known.insert(path.clone(), track.id);
        }
    }
    Ok(known)
}

/// Decide what becomes of each file, and make the moves. All others wait for these: a new file can
/// have the name that a track goes from.
fn settle(
    db: &Db,
    targets: &Targets,
    files: &[File],
    is_one_unseen: bool,
    known: &HashMap<PathBuf, i64>,
    opts: &ScanOptions,
    inodes: &InodeKeeping,
) -> Result<HashMap<usize, Share>> {
    // Those that have a name without a track, with their other names: the track there may not be
    // their own.
    let is_new = |path: &PathBuf| !known.contains_key(path);
    let open = files
        .iter()
        .filter(|file| file.names.iter().any(|(path, _)| is_new(path)));
    let open: Vec<PathBuf> = (open.flat_map(|file| &file.names))
        .map(|(path, _)| path.clone())
        .collect();
    let mut open = moves::with_stamps(open, opts);
    open.is_one_unseen |= is_one_unseen;
    let mut stamps: HashMap<PathBuf, BackingStamp> = open.files.iter().cloned().collect();
    let scope = Scope::new(targets, files, opts);
    let mut plan = plan_for(db, &scope, open, opts, inodes)?;
    stamps.extend(std::mem::take(&mut plan.seen));

    let mut shares: HashMap<usize, Share> = HashMap::new();
    let chains: Vec<&moves::Chain> = plan.chains.iter().collect();
    let made = moves::make(db, &chains, opts, inodes)?;
    // The paths that a track has left by now.
    let mut vacated: HashSet<&Path> = HashSet::new();
    for (chain, made) in chains.iter().zip(made) {
        for m in chain.moves() {
            let target = scope.of_file(&m.to.path);
            let share = shares.entry(target.map_or(0, |n| n.0)).or_default();
            if made {
                share.moved += 1;
                vacated.insert(&m.track.backing_path);
            } else {
                share.changed.push(m.to.path.clone());
            }
        }
        if made {
            for m in chain.moves() {
                // The next one of the chain has it.
                vacated.remove(m.to.path.as_path());
                warn_of_one_outside(m, &plan, &scope);
            }
        }
    }

    for file in files {
        settle_one(file, known, &plan, &vacated, &stamps, opts, &mut shares);
    }
    if !opts.force {
        for (path, target, left) in in_the_way(&plan, &scope) {
            let share = shares.entry(target.0).or_default();
            share.left.push((path.clone(), left.why.clone()));
        }
    }
    Ok(shares)
}

/// What a scan does of one file. It gets one track at most, whatever names it has.
fn settle_one(
    file: &File,
    known: &HashMap<PathBuf, i64>,
    plan: &Plan,
    vacated: &HashSet<&Path>,
    stamps: &HashMap<PathBuf, BackingStamp>,
    opts: &ScanOptions,
    shares: &mut HashMap<usize, Share>,
) {
    let to_read = |path: &PathBuf| ToRead {
        path: path.clone(),
        seen: match stamps.get(path) {
            _ if opts.force => Seen::Any,
            Some(stamp) => Seen::As(*stamp),
            None => Seen::Not,
        },
    };
    let mut free = None;
    let mut has_track = false;
    for (path, target) in &file.names {
        if matches!(plan.files.get(path), Some(OfFile::Gets(_))) {
            has_track = true;
            continue;
        }
        let Some(id) = known
            .get(path)
            .filter(|_| !vacated.contains(path.as_path()))
        else {
            free = free.or(Some((path, target)));
            continue;
        };
        // Each name that has a track is a row of its own to keep up to date.
        let share = shares.entry(target.0).or_default();
        if opts.force {
            share.to_read.push(to_read(path));
        } else {
            share.already_present += 1;
        }
        has_track |= opts.force || plan.track(*id).has_its_path();
    }
    let Some((path, target)) = free.filter(|_| !has_track) else {
        return;
    };
    let share = shares.entry(target.0).or_default();
    match plan.files.get(path) {
        // With a track of its own it would look as if it were none of the files that are missing,
        // and a prune would delete the tracks that it can be of. One that `--match` has refused is
        // known to be none of these, and `--force` is to add it.
        Some(OfFile::Undecided {
            why,
            is_refused: false,
        }) if !opts.force => {
            let is_as_read = (stamps.get(path)).is_none_or(|stamp| still_as_probed(path, *stamp));
            if is_as_read {
                share.left.push((path.clone(), why.clone()));
            } else {
                share.changed.push(path.clone());
            }
        }
        _ => share.to_read.push(to_read(path)),
    }
}

/// Of the files that have a track, those that stand in the way of a new one.
fn in_the_way<'a>(
    plan: &'a Plan,
    scope: &'a Scope<'_>,
) -> impl Iterator<Item = (&'a PathBuf, TargetNo, &'a Left)> {
    let is_refused = |path: &PathBuf| {
        let of_file = plan.files.get(path);
        matches!(
            of_file,
            Some(OfFile::Undecided {
                is_refused: true,
                ..
            })
        )
    };
    plan.files.iter().filter_map(move |(path, of_file)| {
        let OfFile::Left(left) = of_file else {
            return None;
        };
        let is_for_this = left.is_near_new && !left.perhaps.as_ref().is_some_and(is_refused);
        let target = scope.of_file(path).or_else(|| match scope.of_track(path) {
            Reach::Of(target) => Some(target),
            Reach::Excluded | Reach::Outside => None,
        });
        Some((path, target.filter(|_| is_for_this)?, left))
    })
}

/// What has the old path of a track that went elsewhere has none itself now. In the targets it
/// gets one.
fn warn_of_one_outside(m: &moves::Move, plan: &Plan, scope: &Scope<'_>) {
    let path = &m.track.backing_path;
    if !matches!(m.left_behind, LeftBehind::File(_))
        || scope.of_file(path).is_some()
        || !is_there(path, &mut HashMap::new())
    {
        return;
    }
    match plan.files.get(path) {
        Some(OfFile::Undecided { .. }) => log::warn!(
            "{} has no track now. It may be the file of another one that was renamed: `musefs \
             revalidate` of a folder that has both can tell",
            path.display()
        ),
        Some(OfFile::Freed) => log::warn!(
            "{} is another file now, which has no track; `musefs scan` of its folder adds it",
            path.display()
        ),
        _ => {}
    }
}

/// Whose the files of `open` are. The rest of the store is only looked at if a track that one of
/// them can be of is without its file.
fn plan_for(
    db: &Db,
    scope: &Scope<'_>,
    open: Open,
    opts: &ScanOptions,
    inodes: &InodeKeeping,
) -> Result<Plan> {
    if Survey::is_settled(db, &open.files, scope, opts)? {
        return Ok(Plan::default());
    }
    let makes = if opts.force {
        Makes::ToNewFromNothing
    } else {
        Makes::ToNew
    };
    let rows = db.list_tracks()?;
    // It deletes none.
    let may_go = &mut |_: &Track| false;
    Ok(Plan::make(rows, open, scope, makes, opts, inodes, may_go))
}
