//! The targets of one command, and all that is in them, found before the command writes anything.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{
    Double, Exclusions, FailureTally, FileId, ScanOptions, SkipTally, Walked, collect_audio_with,
    dir_key, is_supported_audio,
};
use crate::error::{CoreError, Result};

/// A target to make a pass over.
#[derive(Debug, Clone)]
pub(super) struct Target {
    /// Canonical, so that all that the walk yields is.
    pub(super) path: PathBuf,
    /// The canonical paths of the targets inside it. The walk can miss one, behind a folder that
    /// cannot be listed. They are part of the same pass, so each track is seen to once.
    pub(super) nested: Vec<PathBuf>,
}

/// Which of the targets of a command something is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct TargetNo(pub(super) usize);

/// The targets of one command. They are resolved once, for all that the command does.
#[derive(Debug, Clone, Default)]
pub(super) struct Targets {
    list: Vec<Target>,
    /// Each by its path, the nested ones with the target that they are in.
    all: HashMap<PathBuf, TargetNo>,
    /// The folder that has all of them.
    above: PathBuf,
}

impl Targets {
    pub(super) fn new(list: Vec<Target>) -> Targets {
        let mut above = (list.first()).map_or(PathBuf::new(), |target| target.path.clone());
        let mut all = HashMap::new();
        for (n, target) in list.iter().enumerate() {
            while !target.path.starts_with(&above) && above.pop() {}
            for path in std::iter::once(&target.path).chain(&target.nested) {
                all.entry(path.clone()).or_insert(TargetNo(n));
            }
        }
        Targets { list, all, above }
    }

    /// Resolve `path` as the one target.
    pub(super) fn one(path: &Path, exclude: &Exclusions) -> Result<Targets> {
        let path = resolve(path, exclude)?;
        Ok(Targets::new(vec![Target {
            path,
            nested: Vec::new(),
        }]))
    }

    /// The targets that lie in no other one, each with those inside it. Those are part of its pass.
    /// In one of their own they were counted twice, and a prune could refuse one, say that nothing
    /// was deleted, and delete it with the next (#854). A plugin gives thousands, which on a slow
    /// disk takes a while.
    pub(super) fn resolve(given: &[PathBuf], opts: &ScanOptions) -> Resolved {
        let mut unresolved = None;
        let mut paths = Vec::new();
        for (n, path) in given.iter().enumerate() {
            opts.looked();
            match opts
                .exclude
                .check_name(path)
                .and_then(|()| Ok(std::fs::canonicalize(path)?))
            {
                Ok(path) => paths.push(path),
                Err(e) => {
                    unresolved = Some((n, e));
                    break;
                }
            }
        }
        let mut first: HashMap<&Path, usize> = HashMap::new();
        for (n, path) in paths.iter().enumerate() {
            first.entry(path).or_insert(n);
        }
        let mut nested = vec![Vec::new(); paths.len()];
        let (mut covered, mut outer) = (Vec::new(), Vec::new());
        for (n, path) in paths.iter().enumerate() {
            // The shortest of the paths above it that is a target lies in no other one.
            let above = path.ancestors().filter_map(|dir| first.get(dir)).last();
            match above {
                Some(&m) if m != n => {
                    covered.push((n, m));
                    if *path != paths[m] {
                        nested[m].push(path.clone());
                    }
                }
                _ => outer.push(n),
            }
        }
        let list = outer.iter().map(|&n| Target {
            path: paths[n].clone(),
            nested: std::mem::take(&mut nested[n]),
        });
        Resolved {
            targets: Targets::new(list.collect()),
            given: outer,
            covered,
            unresolved,
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (TargetNo, &Target)> {
        (self.list.iter().enumerate()).map(|(n, target)| (TargetNo(n), target))
    }

    /// The innermost target that `path` is in, and the one whose pass comes to that.
    fn innermost(&self, path: &Path) -> Option<(&Path, TargetNo)> {
        path.ancestors()
            .find_map(|above| self.all.get_key_value(above))
            .map(|(path, n)| (path.as_path(), *n))
    }

    /// Whose the track or the file of `path` is to see to. What is excluded goes by the target that it
    /// is in. If it is in none, no more of the folders above it are left out of account than those that
    /// are above all targets.
    fn reach(&self, path: &Path, exclude: &Exclusions) -> Reach {
        let within = self.innermost(path);
        let target = within.map_or(&*self.above, |(target, _)| target);
        if exclude.protects(path, target) {
            Reach::Excluded
        } else {
            within.map_or(Reach::Outside, |(_, n)| Reach::Of(n))
        }
    }
}

/// What the targets that a command was given are.
pub(super) struct Resolved {
    pub(super) targets: Targets,
    /// The place of each of them among those that were given.
    pub(super) given: Vec<usize>,
    /// Those that are in another one, with that.
    pub(super) covered: Vec<(usize, usize)>,
    /// The first that cannot be reached. Those after it are not looked at.
    pub(super) unresolved: Option<(usize, CoreError)>,
}

/// Where a target is, once `--exclude` has nothing against it.
pub(super) fn resolve(path: &Path, exclude: &Exclusions) -> Result<PathBuf> {
    exclude.check_name(path)?;
    let canon = std::fs::canonicalize(path)?;
    exclude.check_target(&canon, &canon)?;
    Ok(canon)
}

/// A name that a walk came to.
#[derive(Debug, Clone)]
pub(super) struct Name {
    pub(super) path: PathBuf,
    /// The file that it is of. Without links followed each name counts as a file of its own.
    id: Option<FileId>,
}

/// What a walk of one target found.
pub(super) struct Walk {
    /// Every name of a file in a supported format, once.
    pub(super) names: Vec<Name>,
    pub(super) skips: SkipTally,
    /// What went wrong, here and later on.
    pub(super) failures: Arc<FailureTally>,
    /// What an exclusion left out.
    pub(super) left_out: Vec<PathBuf>,
    /// What has the name of a song, and could not be looked at.
    pub(super) unseen: Vec<PathBuf>,
}

impl Walk {
    pub(super) fn of(target: &Target, opts: &ScanOptions) -> Result<Walk> {
        let root = target.path.as_path();
        let failures = Arc::new(FailureTally::default());
        let mut skips = SkipTally::default();
        if root.is_file() {
            let mut names = Vec::new();
            if is_supported_audio(root) {
                let id = || Some(dir_key(&std::fs::metadata(root).ok()?));
                names.push(Name {
                    path: root.to_path_buf(),
                    id: opts.follow_symlinks.then(id).flatten(),
                });
            } else {
                skips.record(root);
            }
            return Ok(Walk {
                names,
                skips,
                failures,
                left_out: Vec::new(),
                unseen: Vec::new(),
            });
        }
        let mut files = Vec::new();
        let Walked {
            skips,
            doubles,
            ids,
            left_out,
            unseen,
        } = collect_audio_with(
            root,
            &target.nested,
            &opts.exclude,
            &mut files,
            opts.follow_symlinks,
            opts.progress.as_ref(),
            &failures,
        )?;
        let mut names: Vec<Name> = (files.into_iter())
            .map(|path| Name { path, id: None })
            .collect();
        for (id, n) in ids {
            names[n].id = Some(id);
        }
        let mut have: HashSet<PathBuf> = names.iter().map(|name| name.path.clone()).collect();
        for Double { path, of } in doubles {
            if is_supported_audio(&path) && have.insert(path.clone()) {
                names.push(Name { path, id: of });
            }
        }
        Ok(Walk {
            names,
            skips,
            failures,
            left_out,
            unseen,
        })
    }
}

/// A file, by all names that the command came to, each with the target that sees to it: the one that
/// it lies in, as for a track. If a link led out of all of them, that is the first with the link.
#[derive(Debug)]
pub(super) struct File {
    /// Sorted, so that nothing turns on the order of the targets, or on that of a folder.
    pub(super) names: Vec<(PathBuf, TargetNo)>,
}

/// The files of all these walks. A walk goes by its own target. A link can have led it into another
/// one, or out of all of them, to what is left out there.
pub(super) fn files_of(targets: &Targets, walks: &mut [Walk], exclude: &Exclusions) -> Vec<File> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut by_id: HashMap<FileId, usize> = HashMap::new();
    let mut files: Vec<File> = Vec::new();
    let mut behind_links = 0;
    for (n, walk) in walks.iter_mut().enumerate() {
        for Name { path, id } in std::mem::take(&mut walk.names) {
            if !seen.insert(path.clone()) {
                continue;
            }
            let target = match targets.reach(&path, exclude) {
                Reach::Excluded => {
                    log::debug!("excluded, though a link leads there: {}", path.display());
                    behind_links += 1;
                    walk.left_out.push(path);
                    continue;
                }
                Reach::Of(target) => target,
                Reach::Outside => TargetNo(n),
            };
            let name = (path, target);
            let known = id.and_then(|id| by_id.get(&id).copied());
            if let Some(at) = known {
                files[at].names.push(name);
                continue;
            }
            if let Some(id) = id {
                by_id.insert(id, files.len());
            }
            files.push(File { names: vec![name] });
        }
    }
    if behind_links > 0 {
        log::info!("excluded where links lead to: {behind_links}");
    }
    for file in &mut files {
        file.names.sort_by(|a, b| a.0.cmp(&b.0));
    }
    files
}

/// Whose the track of a path is to see to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reach {
    /// The pass over this target.
    Of(TargetNo),
    /// Nobody's: `--exclude` leaves it out, wherever it is.
    Excluded,
    Outside,
}

/// What a command is about. Each question of whether a path is for it, or for which target, is asked
/// here.
#[derive(Debug)]
pub(super) struct Scope<'a> {
    targets: &'a Targets,
    opts: &'a ScanOptions,
    /// All names of files in the targets.
    walked: HashMap<PathBuf, TargetNo>,
}

impl<'a> Scope<'a> {
    pub(super) fn new(targets: &'a Targets, files: &[File], opts: &'a ScanOptions) -> Scope<'a> {
        let names = files.iter().flat_map(|file| &file.names);
        Scope {
            targets,
            opts,
            walked: names.cloned().collect(),
        }
    }

    /// Of a track, by its path.
    pub(super) fn of_track(&self, path: &Path) -> Reach {
        self.targets.reach(path, &self.opts.exclude)
    }

    /// Of a file that a walk has come to. With links followed that can lie outside all targets. What is
    /// excluded is none of these.
    pub(super) fn of_file(&self, path: &Path) -> Option<TargetNo> {
        self.walked.get(path).copied()
    }

    /// Whether a forced scan gives the track of `path` the tags of the file that is there, whosever
    /// that was.
    pub(super) fn is_forced(&self, path: &Path) -> bool {
        self.opts.force && self.of_file(path).is_some()
    }
}
