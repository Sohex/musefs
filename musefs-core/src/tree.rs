use imbl::{HashMap as ImHashMap, OrdMap};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

/// The form in which names are compared where case does not count: Unicode lowercase.
/// That is not Unicode case folding, and nothing is normalized: `ß` and `ss` stay two
/// names, and so do an `é` of one character and one of two. APFS takes each pair for one
/// name. The guide says so (guide/mounting.md), and asks to hear of it if it matters.
/// Applied identically to every comparison (collision, disambiguation, lookup) - never
/// compare a folded value against an unfolded one.
fn fold(name: &str) -> String {
    name.to_lowercase()
}

/// The folded index key for an already-interned string: its own allocation when
/// folding leaves it unchanged (an all-lowercase value), a fresh one otherwise —
/// so a folded mount pays for a second copy only where it must. Serves both the
/// folded-children index (keyed on a node `Name`) and the inode allocator (keyed
/// on a folder's whole path).
fn fold_key(name: &Name) -> Name {
    let folded = fold(name);
    if folded == **name {
        Arc::clone(name)
    } else {
        Name::from(folded)
    }
}

/// Split a rendered path into the components the tree actually materializes:
/// non-empty, and never `.`/`..`. A plain (non-`$!{}`) template field whose tag
/// value is exactly `.` or `..` survives `sanitize_into` as a literal component,
/// so `insert_file` and `deepest_existing_ancestor` must both
/// reason over this same sequence or an incremental refresh diverges from a fresh
/// build (#518).
fn path_components(path: &str) -> impl Iterator<Item = &str> {
    path.split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
}

/// The synthetic telemetry directory `musefs-fuse` injects at the mount root
/// under `--expose-metrics` (`musefs-fuse/src/metrics_dir.rs`).
pub const METRICS_DIR_NAME: &str = ".musefs-metrics";

/// The macOS Spotlight opt-out marker `musefs-fuse` injects at the mount root
/// on macOS (`musefs-fuse/src/platform/spotlight.rs`).
pub const SPOTLIGHT_MARKER_NAME: &str = ".metadata_never_index";

/// Every name the FUSE layer may inject as a synthetic child of the mount root.
/// Such a name is *reserved* in the tree namespace: a rendered root component
/// that lands on one is pushed to its ` (2)` disambiguation rank exactly as a
/// colliding rendered name would be, so the synthetic entry always owns the base
/// key and `readdir` can never emit a name `lookup` will not return (#681).
///
/// The reservation is unconditional — independent of `--expose-metrics` and of
/// the target OS — so a mount's paths and inodes do not shift when the flag is
/// toggled or the same library is mounted on another platform. It applies at the
/// root only, because both surfaces are root children; a synthetic entry placed
/// deeper would need the reservation extended to that depth.
///
/// Entries must be lowercase: a case-insensitive mount matches the reservation
/// against the case-folded component (`is_reserved_root_name`).
pub const RESERVED_ROOT_NAMES: [&str; 2] = [METRICS_DIR_NAME, SPOTLIGHT_MARKER_NAME];

/// Why an incremental tree mutation could not complete; the caller falls back to
/// a full rebuild. Carries diagnostics instead of `()` (#95).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebuildError {
    /// A track collected for rebuild had no entry in `new_paths`.
    MissingRenderedPath(i64),
    /// Test-only injected failure (`force_apply_fail`).
    TestInjected,
}

/// Assigns the tree's inodes, and is kept across rebuilds so that they hold still.
///
/// A file's inode belongs to its *track*, for as long as the store has the track. The
/// kernel keeps one page cache per inode, and an open handle goes on reading the track
/// it was opened on, so an inode that passed from one track to another put two songs
/// in one cache (#836). Tied to the track, it also follows the file through a rename:
/// a handle that is held open keeps its attributes, and a later change reaches it.
///
/// A folder's inode belongs to its path, since nothing else identifies it: an unchanged
/// path keeps its inode and a new one gets a fresh one. Retired paths are dropped by
/// `prune_retired` once they outnumber live ones, bounding the map at 2x the live
/// folders between prunes; a path that returns after a prune gets a fresh inode rather
/// than its old one. In case-insensitive mounts the key is case-folded, so a folder
/// keeps its inode when an unrelated deletion flips a merged directory's display
/// casing (#305).
///
/// No inode is ever used for a second thing: files have the odd numbers above the
/// root's, straight from the track id, which the store never hands out twice (#678),
/// and folders the even ones, counted up.
#[derive(Debug, Clone)]
pub struct InodeAllocator {
    paths: ImHashMap<Name, u64>,
    next: u64,
    fold_keys: bool,
    /// Inodes of tracks whose id is out of [`track_inode`]'s range.
    strays: ImHashMap<i64, u64>,
}

impl InodeAllocator {
    pub fn new(case_insensitive: bool) -> InodeAllocator {
        let mut paths = ImHashMap::new();
        paths.insert(Name::from(""), VirtualTree::ROOT); // root path "" -> inode 1
        InodeAllocator {
            paths,
            next: 2,
            fold_keys: case_insensitive,
            strays: ImHashMap::new(),
        }
    }

    /// Transform a folder's path into its map key: case-folded when the mount is
    /// case-insensitive (so a survivor keeps its inode when an unrelated deletion
    /// flips a merged directory's display casing, #305), identity otherwise.
    /// Folding reuses `path`'s own allocation when it leaves the bytes unchanged.
    fn key(&self, path: &Name) -> Name {
        if self.fold_keys {
            fold_key(path)
        } else {
            Arc::clone(path)
        }
    }

    /// The inode for the folder at `path` (the disambiguated path from root), reused if
    /// seen before, else freshly allocated.
    fn folder(&mut self, path: &Name) -> u64 {
        let key = self.key(path);
        if let Some(&ino) = self.paths.get(&*key) {
            return ino;
        }
        let ino = self.count_up();
        self.paths.insert(key, ino);
        ino
    }

    /// The inode for the file that serves `track_id`.
    fn file(&mut self, track_id: i64) -> u64 {
        if let Some(ino) = self.inode_of(track_id) {
            return ino;
        }
        let ino = self.count_up();
        self.strays.insert(track_id, ino);
        ino
    }

    /// The inode that `track_id` has, or had when it was last in the tree.
    pub(crate) fn inode_of(&self, track_id: i64) -> Option<u64> {
        track_inode(track_id).or_else(|| self.strays.get(&track_id).copied())
    }

    /// The track with an id out of [`track_inode`]'s range that `inode` was given to.
    pub(crate) fn stray_track(&self, inode: u64) -> Option<i64> {
        (self.strays.iter()).find_map(|(&id, &given)| (given == inode).then_some(id))
    }

    fn count_up(&mut self) -> u64 {
        let ino = self.next;
        self.next += 2;
        ino
    }

    /// Drop retired folders once they outnumber live ones (map > 2x live folders),
    /// keeping each live path's existing inode. `next` is untouched, so a retired
    /// inode is never reissued. A retired path that reappears after a prune gets a
    /// fresh inode, and the kernel has dropped the old one's name since the refresh that
    /// retired it.
    ///
    /// An entry is live exactly when its inode is still in the tree, so retaining
    /// on that predicate keeps the same set as rebuilding the map from
    /// `path_of`: `folder` allocates a fresh inode on every key miss, so key ->
    /// inode is injective, and a node can only hold the inode its own current
    /// path interned to.
    pub(crate) fn prune_retired(&mut self, tree: &VirtualTree) {
        if self.paths.len() <= 2 * tree.children.len() {
            return;
        }
        self.paths.retain(|_, ino| tree.nodes.contains_key(ino));
    }

    /// Number of interned folder paths (telemetry: inode-allocator footprint, #394).
    pub fn interned_path_count(&self) -> usize {
        self.paths.len()
    }
}

/// The inode of the file that serves `track_id`, or `None` for an id no store hands
/// out: SQLite counts up from 1, so only a store written by other means has one below
/// that, or past the 2^62 that leave the number in range.
pub(crate) fn track_inode(track_id: i64) -> Option<u64> {
    u64::try_from(track_id)
        .ok()
        .filter(|id| (1..1 << 62).contains(id))
        .map(|id| 2 * id + 1)
}

/// The track whose file has `inode`: [`track_inode`] the other way.
pub(crate) fn track_of_inode(inode: u64) -> Option<i64> {
    let id = i64::try_from(inode / 2).ok()?;
    (track_inode(id) == Some(inode)).then_some(id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NodeKind {
    Dir,
    File { track_id: i64 },
}

/// A name as the tree stores it: one refcounted allocation shared by the node
/// and by every map keyed on that name. A leaf name is held in five places
/// (six on a folded mount), which at ~200k tracks was the dominant resident
/// cost of the mount (#617); `Arc<str>` compares, orders and hashes by value,
/// so sharing is invisible to lookups and to the equivalence oracle.
type Name = Arc<str>;

/// A rendered path as the mount stores it: one refcounted allocation shared by the
/// refresh snapshot's `TrackRenderState` and the entries a tree is built from. Unlike a
/// leaf name a full path scales with tree depth and the `--template` shape, so a copy
/// of one per track shows.
type RenderedPath = Arc<str>;

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Node {
    pub parent: u64,
    pub name: Name,          // disambiguated name
    pub rendered_name: Name, // pre-disambiguation base name
    pub kind: NodeKind,
}

/// An in-memory virtual filesystem tree: directories derived from path components
/// and files mapped to track ids. See [`InodeAllocator`] for what an inode stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualTree {
    nodes: ImHashMap<u64, Node>,
    children: ImHashMap<u64, OrdMap<Name, u64>>,
    rendered_children: ImHashMap<u64, OrdMap<Name, OrdMap<Name, u64>>>,
    /// `parent -> fold(name) -> inode`, populated ONLY when `case_insensitive`.
    /// Kept in sync with `children` on every insert AND removal, so a folded
    /// `lookup` never resolves a stale inode even if the tree is mutated in place
    /// (production folded mounts only ever full-rebuild, but the public
    /// `build_with_ci` + mutators must stay consistent). Gives O(1) folded lookup
    /// and collision checks. Part of structural equality; built deterministically,
    /// so fresh and re-rendered folded trees compare equal.
    folded_children: ImHashMap<u64, ImHashMap<Name, u64>>,
    track_to_inode: ImHashMap<i64, u64>,
    /// `folder -> name that is tried first -> rank`: every rank below is known to be taken,
    /// so that thousands of tracks which want the same names do not each probe them from the
    /// start. The key is the first name tried with a rank of as many digits, so names that
    /// differ only in case, or behind what is cut off, share it: see `disambiguate`.
    /// Adding a name frees none, and removing one from a folder forgets the folder. Empty
    /// but while tracks are put in.
    ranks_taken: HashMap<u64, HashMap<Name, u32>>,
    /// When true, names are compared case-insensitively (dirs merge, files
    /// disambiguate). Defaults to false (exact matching, identical to Linux).
    case_insensitive: bool,
}

impl VirtualTree {
    pub const ROOT: u64 = 1;

    pub fn build(entries: &[(i64, RenderedPath)]) -> VirtualTree {
        VirtualTree::build_with(entries, &mut InodeAllocator::new(false))
    }

    /// Case-sensitive build (the default everywhere except a folded mount).
    /// Inodes are assigned via `alloc`, stable across rebuilds that reuse the same
    /// allocator.
    pub fn build_with(entries: &[(i64, RenderedPath)], alloc: &mut InodeAllocator) -> VirtualTree {
        VirtualTree::build_with_ci(entries, alloc, false)
    }

    /// Build with explicit case-folding. With `case_insensitive`, names fold:
    /// case-variant directories merge, case-variant files disambiguate.
    pub fn build_with_ci(
        entries: &[(i64, RenderedPath)],
        alloc: &mut InodeAllocator,
        case_insensitive: bool,
    ) -> VirtualTree {
        let mut tree = VirtualTree {
            nodes: ImHashMap::new(),
            children: ImHashMap::new(),
            rendered_children: ImHashMap::new(),
            folded_children: ImHashMap::new(),
            track_to_inode: ImHashMap::new(),
            ranks_taken: HashMap::new(),
            case_insensitive,
        };
        tree.nodes.insert(
            Self::ROOT,
            Node {
                parent: Self::ROOT,
                name: Name::from(""),
                rendered_name: Name::from(""),
                kind: NodeKind::Dir,
            },
        );
        tree.children.insert(Self::ROOT, OrdMap::new());
        tree.rendered_children.insert(Self::ROOT, OrdMap::new());
        for (track_id, path) in entries {
            tree.insert_file(*track_id, path, alloc);
        }
        tree.ranks_taken = HashMap::new();
        tree
    }

    /// Structural equality for the equivalence oracle: identical track→inode map,
    /// node set, AND children maps. Delegates to the derived `PartialEq` so adding a
    /// field to `VirtualTree` can never silently weaken the oracle. See SP2 Testing item 1.
    pub fn equiv(&self, other: &VirtualTree) -> bool {
        self == other
    }

    pub fn node(&self, inode: u64) -> Option<&Node> {
        self.nodes.get(&inode)
    }

    /// The parent inode of `inode` (root's parent is itself), or `None` if `inode`
    /// is unknown. Used by the FUSE layer to emit `..` directory entries.
    pub fn parent(&self, inode: u64) -> Option<u64> {
        self.nodes.get(&inode).map(|n| n.parent)
    }

    /// Child entries of `inode` as `(name, inode)`, ordered by name. `None` when
    /// `inode` is unknown or is not a directory.
    ///
    /// Yields an opaque iterator rather than the backing map so the
    /// persistent-collection crate stays an implementation detail — swapping it
    /// (as in the `im` -> `imbl` move) must not break this crate's public API.
    /// Callers wanting a single entry by name have `lookup`.
    pub fn children(&self, inode: u64) -> Option<impl ExactSizeIterator<Item = (&str, u64)>> {
        self.child_map(inode)
            .map(|kids| kids.iter().map(|(name, &ino)| (&**name, ino)))
    }

    /// The backing child map, for in-crate callers that need `OrdMap`'s
    /// by-name lookups rather than a walk.
    fn child_map(&self, inode: u64) -> Option<&OrdMap<Name, u64>> {
        self.children.get(&inode)
    }

    pub fn lookup(&self, parent: u64, name: &str) -> Option<u64> {
        if self.case_insensitive {
            self.folded_children
                .get(&parent)
                .and_then(|b| b.get(fold(name).as_str()).copied())
        } else {
            self.children
                .get(&parent)
                .and_then(|c| c.get(name).copied())
        }
    }

    /// Whether `parent` lists `child` as `name`, spelled just so. On a folding mount
    /// [`lookup`](VirtualTree::lookup) finds a child under other spellings too.
    pub fn lists(&self, parent: u64, name: &str, child: u64) -> bool {
        self.children
            .get(&parent)
            .is_some_and(|kids| kids.get(name) == Some(&child))
    }

    /// The names by which `track_ids` and the folders above them could be found in this
    /// tree and cannot in `new`: `(parent, name)`, each once. A name that now means
    /// another file or folder is one, and so is one whose spelling changed.
    pub(crate) fn names_gone_from(
        &self,
        new: &VirtualTree,
        track_ids: impl IntoIterator<Item = i64>,
    ) -> Vec<(u64, Arc<str>)> {
        let mut gone = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for id in track_ids {
            let mut at = self.inode_of_track(id);
            while let Some(ino) = at
                && ino != Self::ROOT
                && seen.insert(ino)
            {
                let Some(node) = self.nodes.get(&ino) else {
                    break;
                };
                if !new.lists(node.parent, &node.name, ino) {
                    gone.push((node.parent, Arc::clone(&node.name)));
                }
                at = Some(node.parent);
            }
        }
        gone
    }

    pub fn is_dir(&self, inode: u64) -> bool {
        matches!(self.nodes.get(&inode).map(|n| &n.kind), Some(NodeKind::Dir))
    }

    /// `(files, directories)` currently materialized: files are tracks, dirs are
    /// every directory node except the synthetic root. O(nodes), no path
    /// rendering — cheap enough to surface on mount (#522).
    pub fn entry_counts(&self) -> (u64, u64) {
        let files = self.track_to_inode.len() as u64;
        let dir_nodes = self
            .nodes
            .values()
            .filter(|n| matches!(n.kind, NodeKind::Dir))
            .count() as u64;
        (files, dir_nodes.saturating_sub(1))
    }

    /// The track a file inode serves. Test scaffolding, behind `test-support`
    /// (#710).
    #[cfg(any(test, feature = "test-support"))]
    pub fn track_id(&self, inode: u64) -> Option<i64> {
        match self.nodes.get(&inode).map(|n| &n.kind) {
            Some(NodeKind::File { track_id }) => Some(*track_id),
            _ => None,
        }
    }

    /// The inode of the file node serving `track_id`, if present.
    pub fn inode_of_track(&self, track_id: i64) -> Option<u64> {
        self.track_to_inode.get(&track_id).copied()
    }

    /// Put a track in the tree, unless an inode on its path is taken ([`Self::is_free`]).
    /// Then it is left out, and so are the folders made for it.
    fn insert_file(&mut self, track_id: i64, path: &RenderedPath, alloc: &mut InodeAllocator) {
        let comps: Vec<&str> = path_components(path).collect();
        if comps.is_empty() {
            return;
        }
        let mut dir = Self::ROOT;
        let mut dir_path = String::new();
        for comp in &comps[..comps.len() - 1] {
            let Some((child, child_path)) = self.ensure_dir(dir, &dir_path, comp, alloc) else {
                self.leave_out(track_id, dir);
                return;
            };
            dir = child;
            dir_path = child_path;
        }
        let inode = alloc.file(track_id);
        if !self.is_free(inode) {
            self.leave_out(track_id, dir);
            return;
        }
        let raw_name = comps[comps.len() - 1];
        let truncated = truncate_component(raw_name, true);
        let raw_name = truncated.as_ref();
        let (name, rendered) = self.intern_names(dir, raw_name);
        self.track_to_inode.insert(track_id, inode);
        self.nodes.insert(
            inode,
            Node {
                parent: dir,
                name: Arc::clone(&name),
                rendered_name: Arc::clone(&rendered),
                kind: NodeKind::File { track_id },
            },
        );
        self.children
            .get_mut(&dir)
            .unwrap()
            .insert(Arc::clone(&name), inode);
        self.insert_rendered_child(dir, &rendered, &name, inode);
        self.insert_folded_child(dir, &name, inode);
    }

    /// May a new node have `inode`? One that is in use must not be given again: the new
    /// node would take the place of the old one, and a folder that ends up below itself
    /// that way makes every walk up to the root go on for ever.
    ///
    /// The allocator gives each track and each folder a number of its own, so this holds
    /// already, as long as the store names a track once. It is checked here because the
    /// walks depend on it, whatever the allocator or the store does.
    fn is_free(&self, inode: u64) -> bool {
        !self.nodes.contains_key(&inode)
    }

    /// Say that `track_id` is not in the tree, and drop the folders that were made for it,
    /// of which `dir` is the last.
    fn leave_out(&mut self, track_id: i64, dir: u64) {
        log::error!(
            "track {track_id} is not shown: an inode it needs is in use already. This is a \
             bug in musefs, or the store is damaged"
        );
        self.prune_empty_dirs_upward(dir);
    }

    /// The folder `name` in `parent` and its path, made if it is not there yet. `None` if
    /// its inode is taken.
    fn ensure_dir(
        &mut self,
        parent: u64,
        parent_path: &str,
        name: &str,
        alloc: &mut InodeAllocator,
    ) -> Option<(u64, String)> {
        let truncated = truncate_component(name, false);
        let name = truncated.as_ref();
        if let Some(existing) = self.dir_child_named(parent, name) {
            let stored = &self.node(existing).expect("dir_child_named node").name;
            return Some((existing, join_path(parent_path, stored)));
        }
        let (unique, rendered) = self.intern_names(parent, name);
        let full = join_path(parent_path, &unique);
        let inode = alloc.folder(&Name::from(full.as_str()));
        if !self.is_free(inode) {
            return None;
        }
        self.nodes.insert(
            inode,
            Node {
                parent,
                name: Arc::clone(&unique),
                rendered_name: Arc::clone(&rendered),
                kind: NodeKind::Dir,
            },
        );
        self.children.insert(inode, OrdMap::new());
        self.rendered_children.insert(inode, OrdMap::new());
        self.children
            .get_mut(&parent)
            .unwrap()
            .insert(Arc::clone(&unique), inode);
        self.insert_rendered_child(parent, &rendered, &unique, inode);
        self.insert_folded_child(parent, &unique, inode);
        Some((inode, full))
    }

    /// The `(disambiguated, rendered)` name pair for a new child of `dir`, as
    /// shared handles. When disambiguation is a no-op — every name in a library
    /// without collisions — both halves are the SAME allocation, and each map
    /// keyed on either name stores a clone of one of these two handles rather
    /// than its own copy of the bytes (#617).
    fn intern_names(&mut self, dir: u64, rendered: &str) -> (Name, Name) {
        let unique = self.disambiguate(dir, rendered);
        if unique == rendered {
            let shared = Name::from(unique);
            (Arc::clone(&shared), shared)
        } else {
            (Name::from(unique), Name::from(rendered))
        }
    }

    /// Return `name` if free in `dir`, else append ` (k)` before the extension.
    /// Freeness is case-folded when the tree is case-insensitive.
    fn disambiguate(&mut self, dir: u64, name: &str) -> String {
        if !self.taken(dir, name) {
            return name.to_string();
        }
        // Two names that lead to the same candidate for one rank do so for every rank of as
        // many digits, since that is what decides how much of a long name is cut off.
        for (first, end) in (0..9).map(|digits| (10u32.pow(digits).max(2), 10u32.pow(digits + 1))) {
            let family = Name::from(self.rendered_key(&suffix_candidate(name, first)));
            let known = self.ranks_taken.get(&dir).and_then(|f| f.get(&family));
            for k in known.copied().unwrap_or(first)..end {
                let candidate = suffix_candidate(name, k);
                if !self.taken(dir, &candidate) {
                    let families = self.ranks_taken.entry(dir).or_default();
                    families.insert(family, k);
                    return candidate;
                }
            }
            let families = self.ranks_taken.entry(dir).or_default();
            families.insert(family, end);
        }
        unreachable!("no folder holds a billion names")
    }

    /// Mirror a child insertion into the folded index (no-op unless folding).
    fn insert_folded_child(&mut self, parent: u64, name: &Name, inode: u64) {
        if !self.case_insensitive {
            return;
        }
        self.folded_children
            .entry(parent)
            .or_default()
            .insert(fold_key(name), inode);
    }

    /// Mirror a child removal out of the folded index, dropping an emptied parent
    /// bucket so lookups never resolve a stale inode (no-op unless folding).
    fn remove_folded_child(&mut self, parent: u64, name: &str) {
        if !self.case_insensitive {
            return;
        }
        if let Some(bucket) = self.folded_children.get_mut(&parent) {
            bucket.remove(fold(name).as_str());
            if bucket.is_empty() {
                self.folded_children.remove(&parent);
            }
        }
    }

    /// True if `name` is one of the names the FUSE layer injects at the root,
    /// compared the way this tree compares every other name — case-folded on a
    /// case-insensitive mount, exact otherwise. `RESERVED_ROOT_NAMES` is lowercase,
    /// so the folded comparison needs no second fold of the constants.
    fn is_reserved_root_name(&self, name: &str) -> bool {
        if self.case_insensitive {
            RESERVED_ROOT_NAMES.contains(&fold(name).as_str())
        } else {
            RESERVED_ROOT_NAMES.contains(&name)
        }
    }

    /// True if `name` is already taken in `dir` (folded when case-insensitive) —
    /// by an existing child, or, at the root, by a name the FUSE layer injects
    /// there (#681). The reserved name is occupied by that synthetic entry as
    /// surely as by a node, so `disambiguate` must rank a rendered name that
    /// lands on one exactly as it ranks a collision with a real sibling.
    fn taken(&self, dir: u64, name: &str) -> bool {
        if dir == Self::ROOT && self.is_reserved_root_name(name) {
            return true;
        }
        if self.case_insensitive {
            self.folded_children
                .get(&dir)
                .is_some_and(|b| b.contains_key(fold(name).as_str()))
        } else {
            self.children
                .get(&dir)
                .is_some_and(|c| c.contains_key(name))
        }
    }

    /// The `rendered_children` key for a rendered name: case-folded on a
    /// case-insensitive mount, identity otherwise. The rendered index is keyed
    /// with it so a group is found the way every other name comparison in this
    /// tree works — case-variant rendered names share one group on a folded
    /// mount, exactly as their disambiguated names share one directory.
    fn rendered_key<'a>(&self, rendered: &'a str) -> Cow<'a, str> {
        if self.case_insensitive {
            Cow::Owned(fold(rendered))
        } else {
            Cow::Borrowed(rendered)
        }
    }

    /// An existing *directory* child of `dir` that RENDERED `rendered`, for merge
    /// reuse; `None` if absent or if only non-directories rendered that name.
    ///
    /// Keyed on the rendered name, not the stored one, because the rendered name
    /// is what identifies the directory a path component belongs to: the stored
    /// name may carry a ` (k)` rank this component knows nothing about. Merging
    /// on the stored name instead conflated the two — a directory that had been
    /// ranked away from its base name was re-created once per track rather than
    /// merged into, and an unrelated directory whose rendered name was literally
    /// that rank absorbed its contents. `deepest_existing_ancestor` navigates
    /// with this same predicate, so the build path and the incremental walk agree
    /// on which directory a component names.
    fn dir_child_named(&self, dir: u64, rendered: &str) -> Option<u64> {
        self.rendered_children
            .get(&dir)?
            .get(self.rendered_key(rendered).as_ref())?
            .values()
            .copied()
            .find(|&c| self.is_dir(c))
    }

    /// Cheap rename-relevance gate for the child of `dir` whose current key is
    /// `name` and pre-disambiguation name is `rendered`: true if perturbing that
    /// child (removal, or a dir's introducing-id change) could rename any sibling
    /// in a fresh build. Based on the fresh-build invariant: a non-empty collision
    /// group always occupies its base key. False positives only cost a redundant
    /// subtree rebuild; false negatives would break equivalence.
    fn collision_gate(&self, dir: u64, name: &str, rendered: &str) -> bool {
        // A suffixed member, or a literal name shaped like one (it may be the key
        // a pushed group member reclaims), is always rename-relevant.
        if name != rendered || is_suffix_shaped(name) {
            return true;
        }
        // `name == rendered`: this child owns its base key. Rename-relevant iff
        // some other child (file or dir) shares the rendered name. The first or
        // the second of the group is another one, however many there are.
        self.rendered_children
            .get(&dir)
            .and_then(|groups| groups.get(self.rendered_key(rendered).as_ref()))
            .is_some_and(|group| group.keys().any(|other| **other != *name))
    }

    /// All track ids referenced by file nodes (used to prune stale cache entries).
    pub fn track_ids(&self) -> std::collections::HashSet<i64> {
        self.nodes
            .values()
            .filter_map(|n| match &n.kind {
                NodeKind::File { track_id } => Some(*track_id),
                NodeKind::Dir => None,
            })
            .collect()
    }

    /// Number of live inodes (telemetry: virtual-tree footprint, #394).
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Inodes of `dir`'s direct children whose pre-disambiguation name is `rendered`.
    #[cfg(test)]
    fn children_by_rendered_with_examined(&self, dir: u64, rendered: &str) -> (Vec<u64>, usize) {
        match self
            .rendered_children
            .get(&dir)
            .and_then(|kids| kids.get(self.rendered_key(rendered).as_ref()))
        {
            None => (Vec::new(), 0),
            Some(same_rendered) => {
                let children: Vec<u64> = same_rendered.values().copied().collect();
                let examined = same_rendered.len();
                (children, examined)
            }
        }
    }

    /// Inodes of `dir`'s direct children whose pre-disambiguation name is `rendered`.
    #[cfg(test)]
    pub(crate) fn children_by_rendered(&self, dir: u64, rendered: &str) -> Vec<u64> {
        self.children_by_rendered_with_examined(dir, rendered).0
    }

    #[cfg(test)]
    fn children_by_rendered_examined_for_test(&self, dir: u64, rendered: &str) -> usize {
        self.children_by_rendered_with_examined(dir, rendered).1
    }

    fn insert_rendered_child(&mut self, parent: u64, rendered: &Name, name: &Name, inode: u64) {
        let key = if self.case_insensitive {
            fold_key(rendered)
        } else {
            Arc::clone(rendered)
        };
        self.rendered_children
            .entry(parent)
            .or_default()
            .entry(key)
            .or_default()
            .insert(Arc::clone(name), inode);
    }

    fn remove_rendered_child(&mut self, parent: u64, rendered: &str, name: &str) {
        self.ranks_taken.remove(&parent);
        let rendered = self.rendered_key(rendered).into_owned();
        let rendered = rendered.as_str();
        let Some(by_rendered) = self.rendered_children.get_mut(&parent) else {
            return;
        };
        let remove_bucket = match by_rendered.get_mut(rendered) {
            Some(same_rendered) => {
                same_rendered.remove(name);
                same_rendered.is_empty()
            }
            None => false,
        };
        if remove_bucket {
            by_rendered.remove(rendered);
        }
    }

    /// Minimum descendant track id under `ino` (a file's own id; a dir's min over
    /// files). Returns `i64::MAX` if `ino` has no file descendants (empty subtree).
    pub fn introducing_id(&self, ino: u64) -> i64 {
        if let Some(NodeKind::File { track_id }) = self.nodes.get(&ino).map(|n| &n.kind) {
            return *track_id;
        }
        let mut min = i64::MAX;
        let mut stack = vec![ino];
        while let Some(n) = stack.pop() {
            match self.nodes.get(&n).map(|x| &x.kind) {
                Some(NodeKind::File { track_id }) => min = min.min(*track_id),
                _ => {
                    if let Some(kids) = self.children.get(&n) {
                        for &c in kids.values() {
                            stack.push(c);
                        }
                    }
                }
            }
        }
        min
    }

    /// The full disambiguated path from root to `inode` (root returns "").
    fn path_of(&self, inode: u64) -> String {
        if inode == Self::ROOT {
            return String::new();
        }
        let mut parts = Vec::new();
        let mut cur = inode;
        while cur != Self::ROOT {
            let Some(n) = self.nodes.get(&cur) else {
                break;
            };
            parts.push(&*n.name);
            cur = n.parent;
        }
        parts.reverse();
        parts.join("/")
    }

    /// Remove the file node for `track_id` and prune now-empty ancestor dirs. Returns
    /// the inode of the nearest surviving ancestor directory plus, when dirs were
    /// pruned, the `(name, rendered_name)` of the topmost pruned dir (the direct
    /// child the survivor lost — for collision-gated dirty bookkeeping).
    pub fn remove_track(
        &mut self,
        track_id: i64,
        _alloc: &mut InodeAllocator,
    ) -> Option<(u64, Option<(Name, Name)>)> {
        let ino = self.track_to_inode.remove(&track_id)?;
        let parent = self.nodes.get(&ino)?.parent;
        let names = self
            .nodes
            .get(&ino)
            .map(|n| (n.name.clone(), n.rendered_name.clone()));
        self.nodes.remove(&ino);
        if let Some((name, rendered)) = names {
            if let Some(kids) = self.children.get_mut(&parent) {
                kids.remove(&name);
            }
            self.remove_rendered_child(parent, &rendered, &name);
            self.remove_folded_child(parent, &name);
        }
        Some(self.prune_empty_dirs_upward(parent))
    }

    /// Rebuild the subtree rooted at directory `dir` so its disambiguation matches a
    /// fresh `build_with`: collect every track currently under `dir`, remove them all
    /// (pruning), then re-insert in ascending track-id order using each track's
    /// RENDERED path from `new_paths`. `ensure_dir` reuses ancestors above `dir`, so
    /// only `dir`'s subtree is rebuilt. Errs if a collected track has no entry in
    /// `new_paths` (caller falls back to a full rebuild). See SP2 Component 3.
    pub(crate) fn rebuild_subtree(
        &mut self,
        dir: u64,
        new_paths: &std::collections::HashMap<i64, crate::refresh_diff::TrackRenderState>,
        alloc: &mut InodeAllocator,
    ) -> std::result::Result<(), RebuildError> {
        let mut ids = self.subtree_track_ids(dir);
        for id in &ids {
            self.remove_track(*id, alloc);
        }
        ids.sort_unstable();
        for id in ids {
            let path = new_paths
                .get(&id)
                .map(|s| &s.path)
                .ok_or(RebuildError::MissingRenderedPath(id))?;
            self.insert_file(id, path, alloc);
        }
        self.ranks_taken = HashMap::new();
        Ok(())
    }

    /// Every track under `dir`, in no particular order.
    fn subtree_track_ids(&self, dir: u64) -> Vec<i64> {
        let mut ids = Vec::new();
        let mut stack = vec![dir];
        while let Some(n) = stack.pop() {
            match self.nodes.get(&n).map(|x| &x.kind) {
                Some(NodeKind::File { track_id }) => ids.push(*track_id),
                _ => {
                    if let Some(kids) = self.children.get(&n) {
                        stack.extend(kids.values().copied());
                    }
                }
            }
        }
        ids
    }

    /// Apply an incremental change set in place, producing a tree byte-identical to a
    /// full `build_with` over the same final track set. `new_paths` maps every CURRENT
    /// Removal-side dirty propagation: walk `leaf` -> root. At each level the
    /// parent is dirtied only when the child link is rename-relevant
    /// (`collision_gate`, O(log)) AND the removed `id` was the child's
    /// introducing id (for the leaf itself `introducing_id` is an O(1) read of
    /// its own track id; the O(subtree) walk runs only at gated dir levels). A
    /// gated level where the min did NOT change ends the walk: `id` can't be
    /// the min of any ancestor either.
    ///
    /// `mins` has the folders' introducing ids that were worked out for this change set,
    /// so that each is worked out once, not once for each track in the folder.
    fn dirty_removed_ancestors(
        &self,
        leaf: u64,
        id: i64,
        dirty: &mut std::collections::HashSet<u64>,
        mins: &mut HashMap<u64, i64>,
    ) {
        let mut child = leaf;
        while child != Self::ROOT {
            let Some((parent, name, rendered)) = self
                .node(child)
                .map(|n| (n.parent, n.name.clone(), n.rendered_name.clone()))
            else {
                break;
            };
            if self.collision_gate(parent, &name, &rendered) {
                let min = *mins
                    .entry(child)
                    .or_insert_with(|| self.introducing_id(child));
                if min == id {
                    dirty.insert(parent);
                } else {
                    break;
                }
            }
            child = parent;
        }
    }

    /// Add-side dirty propagation: min-flip walk `d` -> root, collision-gated
    /// per level. A gated level where the added `id` is not the new min ends
    /// the walk: ancestor mins only decrease, so no higher flip is possible.
    fn dirty_min_flip_ancestors(
        &self,
        d: u64,
        id: i64,
        dirty: &mut std::collections::HashSet<u64>,
        mins: &mut HashMap<u64, i64>,
    ) {
        let mut child = d;
        while child != Self::ROOT {
            let Some((parent, name, rendered)) = self
                .node(child)
                .map(|n| (n.parent, n.name.clone(), n.rendered_name.clone()))
            else {
                break;
            };
            if self.collision_gate(parent, &name, &rendered) {
                let min = *mins
                    .entry(child)
                    .or_insert_with(|| self.introducing_id(child));
                if id < min {
                    dirty.insert(parent);
                } else {
                    break;
                }
            }
            child = parent;
        }
    }

    /// track id to its rendered path. Returns `Err(RebuildError)` on any inconsistency
    /// (caller falls back to full build). See SP2 Component 3.
    ///
    /// `reinserted` receives every track the mutation inserted: the added and moved
    /// ones, and every track under a subtree it rebuilt. No other track can have a new
    /// name, so a refresh checks these, not the whole tree, for names that are gone or
    /// lead somewhere else (#778).
    ///
    /// Cost is O(changed) when no rendered names collide (#69): a parent dir is
    /// dirtied — and its subtree rebuilt — only when `collision_gate` says the
    /// change can actually rename a sibling, and the O(subtree) `introducing_id`
    /// walks run only at gated levels. Returns the number of `rebuild_subtree`
    /// calls performed — the tests' observability for the O(changed) contract
    /// (a needless rebuild produces the same tree, so only the count can pin it).
    pub(crate) fn apply_changes_reinserting(
        &mut self,
        new_paths: &std::collections::HashMap<i64, crate::refresh_diff::TrackRenderState>,
        changed: &[i64],
        added: &[i64],
        removed: &[i64],
        alloc: &mut InodeAllocator,
        reinserted: &mut Vec<i64>,
    ) -> std::result::Result<usize, RebuildError> {
        use std::collections::HashSet;
        let mut dirty: HashSet<u64> = HashSet::new();
        let mut mins = HashMap::new();

        // Partition `changed` into path-moved vs unchanged-path (using current tree).
        let mut moved_out: Vec<i64> = Vec::new(); // remove old position
        let mut moved_in: Vec<i64> = Vec::new(); // insert new position
        for &id in changed {
            let new_path = new_paths
                .get(&id)
                .map(|s| &*s.path)
                .ok_or(RebuildError::MissingRenderedPath(id))?;
            match self.inode_of_track(id) {
                Some(leaf) if self.renders_to(leaf, new_path) => { /* path stable: nothing */ }
                Some(_) => {
                    moved_out.push(id);
                    moved_in.push(id);
                }
                None => {
                    // A `changed` id absent from the current tree is unexpected,
                    // but the add path is a superset that still yields a correct
                    // tree, so we tolerate it as an insert rather than bailing.
                    moved_in.push(id);
                }
            }
        }

        // (1) Dirty set on the OLD tree, BEFORE mutating.
        for &id in removed.iter().chain(moved_out.iter()) {
            let Some(leaf) = self.inode_of_track(id) else {
                continue;
            };
            self.dirty_removed_ancestors(leaf, id, &mut dirty, &mut mins);
        }
        for &id in added.iter().chain(moved_in.iter()) {
            let rendered = new_paths
                .get(&id)
                .map(|s| &*s.path)
                .ok_or(RebuildError::MissingRenderedPath(id))?;
            let d = self.deepest_existing_ancestor(rendered);
            self.dirty_min_flip_ancestors(d, id, &mut dirty, &mut mins);
        }

        // (2) Structural mutation. A pruned dir chain is rename-relevant for the
        // surviving parent only on a rendered-name collision (gated like step 1).
        for &id in removed.iter().chain(moved_out.iter()) {
            if let Some((surv, Some((name, rendered)))) = self.remove_track(id, alloc)
                && self.collision_gate(surv, &name, &rendered)
            {
                dirty.insert(surv);
            }
        }
        // Insert in ascending id order, as a fresh build does, not added before moved.
        // Of two pending ids that land on the same fresh key, the later one gets a
        // rank, and `is_ranked_in` below has the folder rebuilt for it.
        let mut to_insert: Vec<i64> = added.iter().chain(moved_in.iter()).copied().collect();
        to_insert.sort_unstable();
        reinserted.extend_from_slice(&to_insert);
        for id in to_insert {
            let rendered = new_paths
                .get(&id)
                .map(|s| &s.path)
                .ok_or(RebuildError::MissingRenderedPath(id))?;
            let d = self.deepest_existing_ancestor(rendered);
            self.insert_file(id, rendered, alloc);
            // The name was taken: by what was there before, by another track of this change, or
            // by a name that the FUSE layer adds to the root (#681). A new tree can rank them
            // the other way round, and the rank that this one got can be what a track with a
            // higher id is called, which has to make way for it. A name that was free changes
            // nothing for the others, also if its holder left in this change: if others share
            // it, `collision_gate` has seen that.
            if self.is_ranked_in(d, id) {
                dirty.insert(d);
            }
        }

        self.ranks_taken = HashMap::new();

        // (3) Keep only dirty dirs that still exist; (4) reduce to top-most and rebuild.
        let mut live_dirty: Vec<u64> = dirty
            .into_iter()
            .filter(|d| self.node(*d).is_some())
            .collect();
        // Shallow first, by component count: ROOT's path is "" (0 components),
        // which must sort before single-component dirs ("A", also 0 slashes).
        live_dirty.sort_by_key(|d| path_components(&self.path_of(*d)).count());
        let mut done: HashSet<u64> = HashSet::new();
        let mut rebuilds = 0usize;
        for d in live_dirty {
            // Re-check: a shallower rebuild_subtree may have pruned this dir.
            if self.node(d).is_none() {
                continue;
            }
            // Skip if an ancestor is already rebuilt.
            if self.ancestor_in(d, &done) {
                continue;
            }
            self.rebuild_subtree(d, new_paths, alloc)?;
            reinserted.extend(self.subtree_track_ids(d));
            rebuilds += 1;
            done.insert(d);
        }
        Ok(rebuilds)
    }

    /// [`VirtualTree::apply_changes_reinserting`] without the report, for the tests
    /// that pin the mutation itself.
    #[cfg(test)]
    pub(crate) fn apply_changes(
        &mut self,
        new_paths: &std::collections::HashMap<i64, crate::refresh_diff::TrackRenderState>,
        changed: &[i64],
        added: &[i64],
        removed: &[i64],
        alloc: &mut InodeAllocator,
    ) -> std::result::Result<usize, RebuildError> {
        self.apply_changes_reinserting(new_paths, changed, added, removed, alloc, &mut Vec::new())
    }

    /// Whether the child of `dir` that `track_id` is, or is in, has a rank.
    fn is_ranked_in(&self, dir: u64, track_id: i64) -> bool {
        let mut at = self.inode_of_track(track_id);
        while let Some(ino) = at
            && ino != Self::ROOT
            && let Some(node) = self.nodes.get(&ino)
        {
            if node.parent == dir {
                return node.name != node.rendered_name;
            }
            at = Some(node.parent);
        }
        false
    }

    /// Whether the file `leaf` was put in the tree for the rendered `path`.
    ///
    /// The names it is listed under do not tell. One can have got a rank for a collision, and
    /// a track that is retagged to be called just that has moved: its name is one that others
    /// may collide with now.
    fn renders_to(&self, leaf: u64, path: &str) -> bool {
        let comps: Vec<&str> = path_components(path).collect();
        let mut at = leaf;
        for (depth, comp) in comps.iter().enumerate().rev() {
            let Some(node) = self.nodes.get(&at) else {
                return false;
            };
            if *node.rendered_name != *truncate_component(comp, depth + 1 == comps.len()) {
                return false;
            }
            at = node.parent;
        }
        at == Self::ROOT
    }

    /// The deepest directory that exists in the current tree along the RENDERED path
    /// `rendered` (navigating by `rendered_name`). Returns ROOT if nothing below root
    /// exists.
    fn deepest_existing_ancestor(&self, rendered: &str) -> u64 {
        let comps: Vec<&str> = path_components(rendered).collect();
        let mut dir = Self::ROOT;
        // walk dir components only (exclude the final filename component)
        for comp in &comps[..comps.len().saturating_sub(1)] {
            // Navigate by the SAME key the tree stores: a dir component is keyed by
            // its NAME_MAX-truncated rendered name (`ensure_dir`), so an over-long
            // component must be truncated here too — otherwise the lookup misses,
            // the walk stops short, and the add-side dirty gate diverges from a full
            // rebuild (#535).
            let key = truncate_component(comp, false);
            match self.dir_child_named(dir, key.as_ref()) {
                Some(c) => dir = c,
                None => break,
            }
        }
        dir
    }

    /// True if any inode in `set` is an ancestor of `node` (or equals it).
    fn ancestor_in(&self, node: u64, set: &std::collections::HashSet<u64>) -> bool {
        let mut cur = node;
        loop {
            if set.contains(&cur) {
                return true;
            }
            if cur == Self::ROOT {
                return false;
            }
            cur = match self.node(cur) {
                Some(n) => n.parent,
                None => return false,
            };
        }
    }

    /// Walk up from `dir`, removing empty directories; return the first non-empty
    /// (surviving) ancestor and the `(name, rendered_name)` of the last (topmost)
    /// dir removed, if any.
    fn prune_empty_dirs_upward(&mut self, mut dir: u64) -> (u64, Option<(Name, Name)>) {
        let mut last_pruned = None;
        while dir != Self::ROOT && self.children.get(&dir).is_none_or(OrdMap::is_empty) {
            let Some(node) = self.nodes.get(&dir) else {
                break;
            };
            let parent = node.parent;
            let names = self
                .nodes
                .get(&dir)
                .map(|n| (n.name.clone(), n.rendered_name.clone()));
            self.children.remove(&dir);
            self.rendered_children.remove(&dir);
            self.folded_children.remove(&dir);
            self.nodes.remove(&dir);
            if let Some((name, rendered)) = &names {
                if let Some(kids) = self.children.get_mut(&parent) {
                    kids.remove(name);
                }
                self.remove_rendered_child(parent, rendered, name);
                self.remove_folded_child(parent, name);
            }
            last_pruned = names;
            dir = parent;
        }
        (dir, last_pruned)
    }
}

/// Join a parent path and a child name with `/`, treating an empty parent as root.
fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

/// Split `name` the way `disambiguate` does: the extension is everything after
/// the last `.`, unless the dot is the leading character (a dotfile stays whole).
fn split_suffix_parts(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], Some(&name[i + 1..])),
        _ => (name, None),
    }
}

/// Linux NAME_MAX: a single path component may be at most this many *bytes*.
/// A longer component makes lookup/readdir/stat fail with ENAMETOOLONG.
const NAME_MAX: usize = 255;

/// Largest char-boundary prefix of `s` that is at most `max` bytes.
fn truncate_bytes(s: &str, max: usize) -> &str {
    &s[..s.floor_char_boundary(max)]
}

/// Truncate a rendered component to NAME_MAX bytes. For a leaf (`preserve_ext`),
/// the stem is trimmed so `stem.ext` fits while the extension survives; if the
/// extension alone is too long, the whole name is truncated. Borrows when the
/// component already fits, so the common short-name path allocates nothing.
fn truncate_component(name: &str, preserve_ext: bool) -> Cow<'_, str> {
    if name.len() <= NAME_MAX {
        return Cow::Borrowed(name);
    }
    if preserve_ext && let (stem, Some(ext)) = split_suffix_parts(name) {
        // +1 for the '.' separator.
        if let Some(budget) = NAME_MAX.checked_sub(ext.len() + 1).filter(|b| *b > 0) {
            let stem_t = truncate_bytes(stem, budget);
            return Cow::Owned(format!("{stem_t}.{ext}"));
        }
    }
    Cow::Owned(truncate_bytes(name, NAME_MAX).to_string())
}

/// The rank-`k` disambiguated candidate for `name` (k >= 2): ` (k)` appended to
/// the stem, before any extension. Single source of the suffix format —
/// `disambiguate` generates with it.
fn suffix_candidate(name: &str, k: u32) -> String {
    let (stem, ext) = split_suffix_parts(name);
    let suffix = format!(" ({k})");
    let ext_part = match ext {
        Some(e) => format!(".{e}"),
        None => String::new(),
    };
    let budget = NAME_MAX.saturating_sub(suffix.len() + ext_part.len());
    let stem_t = truncate_bytes(stem, budget);
    format!("{stem_t}{suffix}{ext_part}")
}

/// True if `name` could be a `suffix_candidate` output. Such a name may be the
/// key another rendered-name group's member would claim in a fresh build, so
/// perturbing it must conservatively trigger a parent rebuild.
fn is_suffix_shaped(name: &str) -> bool {
    let (stem, _) = split_suffix_parts(name);
    let Some(open) = stem.rfind(" (") else {
        return false;
    };
    let Some(inner) = stem[open + 2..].strip_suffix(')') else {
        return false;
    };
    inner.parse::<u32>().is_ok_and(|k| k >= 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh_diff::TrackRenderState;

    fn trs(path: &str) -> TrackRenderState {
        TrackRenderState {
            content_version: 0,
            extension: "flac",
            path: path.into(),
        }
    }

    #[test]
    fn build_with_keeps_inodes_stable_across_rebuilds() {
        let mut alloc = InodeAllocator::new(false);
        let t1 = VirtualTree::build_with(&[(10, "Alice/Song.flac".into())], &mut alloc);
        let alice1 = t1.lookup(VirtualTree::ROOT, "Alice").unwrap();
        let song1 = t1.lookup(alice1, "Song.flac").unwrap();
        let t2 = VirtualTree::build_with(
            &[
                (10, "Alice/Song.flac".into()),
                (20, "Bob/Other.flac".into()),
            ],
            &mut alloc,
        );
        let alice2 = t2.lookup(VirtualTree::ROOT, "Alice").unwrap();
        let song2 = t2.lookup(alice2, "Song.flac").unwrap();
        assert_eq!(alice1, alice2);
        assert_eq!(song1, song2);
        let bob2 = t2.lookup(VirtualTree::ROOT, "Bob").unwrap();
        assert!(bob2 != alice2 && bob2 != song2);
    }

    #[test]
    fn node_count_and_interned_path_count_track_tree_size() {
        let mut alloc = InodeAllocator::new(false);
        let tree = VirtualTree::build_with(
            &[(10, "Alice/Song.flac".into()), (20, "Bob/Tune.flac".into())],
            &mut alloc,
        );
        // root + Alice + Alice/Song.flac + Bob + Bob/Tune.flac
        assert_eq!(tree.node_count(), 5);
        // interned: "" (root) + the two folders; a file needs no path
        assert_eq!(alloc.interned_path_count(), 3);
    }

    /// Every stored handle for the child `name` of `dir`: the `children` key,
    /// the `rendered_children` outer key (keyed by `rendered`), and that
    /// bucket's inner key. Interning means all of them are one allocation.
    fn stored_handles<'a>(
        tree: &'a VirtualTree,
        dir: u64,
        rendered: &str,
        name: &str,
    ) -> Vec<&'a Name> {
        let (child_key, _) = tree
            .children
            .get(&dir)
            .and_then(|kids| kids.get_key_value(name))
            .expect("children key");
        let (outer_key, bucket) = tree
            .rendered_children
            .get(&dir)
            .and_then(|by_rendered| by_rendered.get_key_value(rendered))
            .expect("rendered_children outer key");
        let (inner_key, _) = bucket.get_key_value(name).expect("rendered_children key");
        vec![child_key, outer_key, inner_key]
    }

    #[test]
    fn undisambiguated_names_are_stored_as_one_shared_allocation() {
        let tree = VirtualTree::build(&[(10, "Alice/Song.flac".into())]);
        let alice = tree.lookup(VirtualTree::ROOT, "Alice").unwrap();
        let song = tree.lookup(alice, "Song.flac").unwrap();
        // Both a dir (ensure_dir) and a leaf (insert_file) intern their names.
        for (parent, ino, name) in [
            (VirtualTree::ROOT, alice, "Alice"),
            (alice, song, "Song.flac"),
        ] {
            let node = tree.node(ino).expect("node");
            assert!(
                Arc::ptr_eq(&node.name, &node.rendered_name),
                "{name}: an undisambiguated node holds one name, not two"
            );
            for handle in stored_handles(&tree, parent, name, name) {
                assert!(
                    Arc::ptr_eq(handle, &node.name),
                    "{name}: every child-map key shares the node's allocation"
                );
            }
        }
    }

    #[test]
    fn disambiguated_name_shares_each_half_of_the_pair() {
        let tree = VirtualTree::build(&[(10, "D/song.flac".into()), (20, "D/song.flac".into())]);
        let d = tree.lookup(VirtualTree::ROOT, "D").unwrap();
        let bumped = tree.lookup(d, "song (2).flac").unwrap();
        let node = tree.node(bumped).expect("node");
        assert_eq!(&*node.rendered_name, "song.flac");
        assert!(
            !Arc::ptr_eq(&node.name, &node.rendered_name),
            "a collision genuinely needs two distinct names"
        );
        let handles = stored_handles(&tree, d, "song.flac", "song (2).flac");
        assert!(Arc::ptr_eq(handles[0], &node.name), "children key");
        // The outer `rendered_children` key is NOT this node's `rendered_name`: it was
        // interned by the first node to render "song.flac", and this one collided
        // afterwards. Pin it against that first node, so a copied outer key still
        // fails — the bumped node's own `rendered_name` stays a second allocation of
        // the same value, which is one per collision and rare by construction.
        let first = tree
            .node(tree.lookup(d, "song.flac").unwrap())
            .expect("first");
        assert!(
            Arc::ptr_eq(handles[1], &first.name),
            "rendered outer key shares with the node that interned it"
        );
        assert!(Arc::ptr_eq(handles[2], &node.name), "rendered inner key");
    }

    /// Names that many tracks render to, among tracks whose own name looks like a rank.
    /// Each gets the first rank that is free, also after one was taken out. What they are to
    /// get is written out, so that it owes nothing to how the tree works it out.
    /// The more digits a rank has, the more is cut off a long name. So two of them can want
    /// the same names from the first rank, from 10 or from 100 on, or never.
    #[test]
    fn long_names_get_the_first_free_rank() {
        for fold in [false, true] {
            let mut alloc = InodeAllocator::new(fold);
            let mut tree = VirtualTree::build_with_ci(&[], &mut alloc, fold);
            let mut taken = std::collections::HashSet::new();
            let tails = [
                "a",
                "ba",
                "aaaa",
                "baaa",
                "aaaaa",
                "baaaa",
                "caaaa",
                "aaaaaa",
                "baaaaa",
                "aaaaaaaaa",
                "baaaaaaaa",
                "AAAA",
            ];
            for id in 0..900 {
                let tail = tails[id % tails.len()];
                let stem = format!("{}{tail}", "x".repeat(250 - tail.len()));
                let ranked = (2..).map(|rank| {
                    let rank = format!(" ({rank}).flac");
                    format!("{}{rank}", &stem[..255 - rank.len()])
                });
                let first = format!("{stem}.flac");
                let mut wanted = std::iter::once(first.clone()).chain(ranked);
                let as_compared = |name: &str| {
                    if fold {
                        name.to_lowercase()
                    } else {
                        name.into()
                    }
                };
                let wanted = wanted.find(|name| taken.insert(as_compared(name))).unwrap();
                let id = i64::try_from(id).unwrap();
                tree.insert_file(id, &format!("D/{first}").into(), &mut alloc);
                let node = tree.node(tree.inode_of_track(id).unwrap()).unwrap();
                assert_eq!(*node.name, *wanted, "track {id}, fold: {fold}");
            }
        }
    }

    /// Names that clash with many others, though none is the same as another, or few are.
    #[test]
    fn a_change_among_names_that_clash_matches_a_new_tree() {
        let case = |i: i64| {
            let letter = |(bit, c): (usize, char)| {
                if i >> bit & 1 == 1 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            };
            "abc".chars().enumerate().map(letter).collect::<String>()
        };
        let long = |i: i64| format!("{}{}", "x".repeat(247), 100 + i / 2);
        let names: [&dyn Fn(i64) -> String; 2] = [&case, &long];
        for (name, fold) in names.into_iter().zip([true, false]) {
            let path = |i: i64| format!("D/{}.flac", name(i)).into();
            let all: Vec<(i64, RenderedPath)> = (0..8).map(|i| (i, path(i))).collect();
            for gone in 0..8 {
                let mut alloc = InodeAllocator::new(fold);
                let mut tree = VirtualTree::build_with_ci(&all, &mut alloc, fold);
                let mut left = all.clone();
                left.remove(usize::try_from(gone).unwrap());
                let states: std::collections::HashMap<i64, TrackRenderState> =
                    left.iter().map(|(id, path)| (*id, trs(path))).collect();
                tree.apply_changes(&states, &[], &[], &[gone], &mut alloc)
                    .unwrap();
                let wanted = VirtualTree::build_with_ci(&left, &mut alloc.clone(), fold);
                assert_eq!(paths_of(&tree), paths_of(&wanted), "without {gone}");
            }
        }
    }

    #[test]
    fn a_name_gets_the_first_free_rank() {
        // (the name, what it gets, what it gets where case is folded). The Greek ones are one
        // name in two cases, whose last letter has a third form at the end of a word.
        let table = [
            ("a (3).flac", "a (3).flac", "a (3).flac"),
            ("a.flac", "a.flac", "a.flac"),
            ("A.flac", "A.flac", "A (2).flac"),
            ("a.flac", "a (2).flac", "a (4).flac"),
            ("a (5).flac", "a (5).flac", "a (5).flac"),
            ("a.flac", "a (4).flac", "a (6).flac"),
            ("A.flac", "A (2).flac", "A (7).flac"),
            ("a (3).flac", "a (3) (2).flac", "a (3) (2).flac"),
            ("a.flac", "a (6).flac", "a (8).flac"),
            (
                "\u{391}\u{3a3}.flac",
                "\u{391}\u{3a3}.flac",
                "\u{391}\u{3a3}.flac",
            ),
            (
                "\u{3b1}\u{3c3}.flac",
                "\u{3b1}\u{3c3}.flac",
                "\u{3b1}\u{3c3} (2).flac",
            ),
            (
                "\u{391}\u{3a3}.flac",
                "\u{391}\u{3a3} (2).flac",
                "\u{391}\u{3a3} (2).flac",
            ),
        ];
        for fold in [false, true] {
            let mut alloc = InodeAllocator::new(fold);
            let mut tree = VirtualTree::build_with_ci(&[], &mut alloc, fold);
            let mut put = |tree: &mut VirtualTree, id: i64, name: &str| {
                tree.insert_file(id, &format!("D/{name}").into(), &mut alloc);
                let node = tree.node(tree.inode_of_track(id).unwrap()).unwrap();
                node.name.to_string()
            };
            for (id, (name, exact, folded)) in (1..).zip(table) {
                let wanted = if fold { folded } else { exact };
                assert_eq!(put(&mut tree, id, name), wanted, "track {id}, fold: {fold}");
            }
            for rank in 9..200 {
                let rank = if fold { rank } else { rank - 2 };
                assert_eq!(
                    put(&mut tree, 100 + rank, "a.flac"),
                    format!("a ({rank}).flac")
                );
            }
            // The fourth has a rank in the middle, which is free after it.
            let freed = if fold { "a (4).flac" } else { "a (2).flac" };
            tree.remove_track(4, &mut InodeAllocator::new(fold));
            assert_eq!(put(&mut tree, 1000, "a.flac"), freed);
        }
    }

    /// #836: an open handle and the kernel's pages both go by the inode, so it has to
    /// stay with the track whatever the track is called, and never pass to another.
    #[test]
    fn a_file_inode_stays_with_its_track() {
        let mut alloc = InodeAllocator::new(false);
        let before = VirtualTree::build_with(
            &[(10, "D/X.flac".into()), (20, "D/Y.flac".into())],
            &mut alloc,
        );
        let (ten, twenty) = (before.inode_of_track(10), before.inode_of_track(20));
        assert!(ten.is_some() && twenty.is_some() && ten != twenty);
        let after = VirtualTree::build_with(
            &[(10, "D/Y.flac".into()), (20, "E/X.flac".into())],
            &mut alloc,
        );
        let d = after.lookup(VirtualTree::ROOT, "D").unwrap();
        assert_eq!(after.lookup(d, "Y.flac"), ten);
        assert_eq!(after.inode_of_track(20), twenty);
        // Both render the one name, and are still two files.
        let same = VirtualTree::build_with(
            &[(10, "D/X.flac".into()), (20, "D/X.flac".into())],
            &mut alloc,
        );
        assert_eq!(same.inode_of_track(10), ten);
        assert_eq!(same.inode_of_track(20), twenty);
        assert_eq!(same.node_count(), 4);
    }

    /// Files have odd inodes above the root's and folders even ones, so neither can
    /// ever be the other, whatever ids a store holds.
    #[test]
    fn files_and_folders_never_share_an_inode() {
        assert_eq!(track_inode(1), Some(3));
        assert_eq!(track_inode((1 << 62) - 1), Some((1 << 63) - 1));
        for id in [i64::MIN, -1, 0, 1 << 62, i64::MAX] {
            assert_eq!(track_inode(id), None);
        }
        for id in [1, 2, (1 << 62) - 1] {
            assert_eq!(track_of_inode(track_inode(id).unwrap()), Some(id));
        }
        // The root, a folder, and the numbers past the last file's.
        for inode in [0, 1, 2, 4, (1 << 63) + 1, u64::MAX - 2, u64::MAX] {
            assert_eq!(track_of_inode(inode), None, "{inode}");
        }
        let mut alloc = InodeAllocator::new(false);
        let odd_ids = [(-1, "A/a.flac".into()), (0, "B/b.flac".into())];
        let entries = [&odd_ids[..], &[(1, "C/c.flac".into())]].concat();
        let tree = VirtualTree::build_with(&entries, &mut alloc);
        assert_eq!(tree.node_count(), 7, "root, three folders and three files");
        assert_eq!(tree.inode_of_track(1), Some(3));
        let again = VirtualTree::build_with(&entries, &mut alloc);
        assert!(tree.equiv(&again), "an id out of range keeps its inode too");
    }

    /// An inode that is in use is not given to a second node, be it a file's or a
    /// folder's. The track that needed it is left out, with the folders made for it, and
    /// the rest of the tree is as if it had never been there.
    #[test]
    fn a_track_whose_inode_is_taken_is_left_out() {
        type Tamper = fn(&mut InodeAllocator);
        let rest: [(i64, RenderedPath); 2] = [(1, "A/x.flac".into()), (2, "A/y.flac".into())];
        let cases: [(&str, i64, &str, Tamper); 6] = [
            ("a track that is there already", 1, "B/C/z.flac", |_| {}),
            ("a file on the root", -1, "B/C/z.flac", |a| {
                a.strays.insert(-1, VirtualTree::ROOT);
            }),
            ("a file on its own folder", -1, "B/z.flac", |a| {
                a.paths.insert("B".into(), 40);
                a.strays.insert(-1, 40);
            }),
            ("a folder on the root", 3, "B/C/z.flac", |a| {
                a.paths.insert("B/C".into(), VirtualTree::ROOT);
            }),
            ("a folder on the one it is in", 3, "B/C/z.flac", |a| {
                a.paths.insert("B".into(), 40);
                a.paths.insert("B/C".into(), 40);
            }),
            ("a folder on a file", 3, "A/C/z.flac", |a| {
                a.paths.insert("A/C".into(), track_inode(1).unwrap());
            }),
        ];
        for (what, id, path, tamper) in cases {
            for ci in [false, true] {
                let alloc = || {
                    let mut alloc = InodeAllocator::new(false);
                    tamper(&mut alloc);
                    alloc
                };
                let without = VirtualTree::build_with_ci(&rest, &mut alloc(), ci);
                let mut entries = rest.to_vec();
                entries.push((id, path.into()));
                let with = VirtualTree::build_with_ci(&entries, &mut alloc(), ci);
                assert!(with.equiv(&without), "{what}");
                assert_eq!(with.nodes.len(), without.nodes.len(), "{what}");
                assert_eq!(with.path_of(track_inode(2).unwrap()), "A/y.flac", "{what}");
            }
        }
    }

    /// Every name that no longer leads where it did, once, folders included.
    #[test]
    fn names_gone_are_those_that_vanished_or_mean_something_else() {
        let mut alloc = InodeAllocator::new(false);
        let old = VirtualTree::build_with(
            &[
                (1, "A/X.flac".into()),
                (2, "A/Y.flac".into()),
                (3, "Gone/In/Z.flac".into()),
                (4, "A/Stays.flac".into()),
            ],
            &mut alloc,
        );
        let new = VirtualTree::build_with(
            &[
                (1, "A/Y.flac".into()),
                (2, "A/Other.flac".into()),
                (4, "A/Stays.flac".into()),
            ],
            &mut alloc,
        );
        let at = |path: &str| {
            path.split('/').fold(VirtualTree::ROOT, |dir, name| {
                old.lookup(dir, name).unwrap()
            })
        };
        let mut gone = old.names_gone_from(&new, [1, 2, 3, 4]);
        gone.sort();
        let mut want: Vec<(u64, Arc<str>)> = vec![
            (at("A"), "X.flac".into()),
            (at("A"), "Y.flac".into()),
            (at("Gone/In"), "Z.flac".into()),
            (at("Gone"), "In".into()),
            (VirtualTree::ROOT, "Gone".into()),
        ];
        want.sort();
        assert_eq!(gone, want);
        assert!(old.names_gone_from(&old, [1, 2, 3, 4]).is_empty());
    }

    /// On a folding mount a merged folder can change its spelling and keep its inode.
    /// The old spelling still finds it, but a kernel that cached it would go on doing
    /// so once the folder is gone, when only the new spelling is known.
    #[test]
    fn a_name_that_changed_its_spelling_is_gone() {
        let mut alloc = InodeAllocator::new(true);
        let old = VirtualTree::build_with_ci(
            &[(1, "abba/a.flac".into()), (2, "ABBA/b.flac".into())],
            &mut alloc,
            true,
        );
        let new = VirtualTree::build_with_ci(&[(2, "ABBA/b.flac".into())], &mut alloc, true);
        let abba = old.lookup(VirtualTree::ROOT, "abba").unwrap();
        assert_eq!(new.lookup(VirtualTree::ROOT, "abba"), Some(abba));
        assert!(!new.lists(VirtualTree::ROOT, "abba", abba));
        assert_eq!(
            old.names_gone_from(&new, [2]),
            vec![(VirtualTree::ROOT, "abba".into())]
        );
    }

    #[test]
    fn folded_index_shares_an_already_folded_name() {
        let tree = VirtualTree::build_with_ci(
            &[(10, "artist/song.flac".into())],
            &mut InodeAllocator::new(true),
            true,
        );
        let artist = tree.lookup(VirtualTree::ROOT, "artist").unwrap();
        let song = tree.lookup(artist, "song.flac").unwrap();
        let node = tree.node(song).expect("node");
        let (folded_key, _) = tree
            .folded_children
            .get(&artist)
            .and_then(|bucket| bucket.get_key_value("song.flac"))
            .expect("folded key");
        assert!(
            Arc::ptr_eq(folded_key, &node.name),
            "folding a lowercase name must not allocate a sixth copy"
        );
    }

    #[test]
    fn inode_of_track_maps_file_nodes() {
        let t = VirtualTree::build(&[(10, "Alice/Song.flac".into()), (20, "Bob/Tune.flac".into())]);
        let alice = t.lookup(VirtualTree::ROOT, "Alice").unwrap();
        let song = t.lookup(alice, "Song.flac").unwrap();
        assert_eq!(t.inode_of_track(10), Some(song));
        assert!(t.inode_of_track(20).is_some());
        assert_eq!(t.inode_of_track(999), None);
    }

    #[test]
    fn entry_counts_counts_files_and_non_root_dirs() {
        // Two tracks under two album dirs plus a nested dir: 3 files, 3 dirs
        // (Alice, Bob, Bob/Live) — the synthetic root is never counted.
        let t = VirtualTree::build(&[
            (10, "Alice/Song.flac".into()),
            (20, "Bob/Tune.flac".into()),
            (30, "Bob/Live/Encore.flac".into()),
        ]);
        assert_eq!(t.entry_counts(), (3, 3));
        assert_eq!(VirtualTree::build(&[]).entry_counts(), (0, 0));
    }

    #[test]
    fn build_with_does_not_recycle_a_vanished_inode() {
        let mut alloc = InodeAllocator::new(false);
        let t1 = VirtualTree::build_with(&[(10, "Gone/X.flac".into())], &mut alloc);
        let gone = t1.lookup(VirtualTree::ROOT, "Gone").unwrap();
        let x = t1.lookup(gone, "X.flac").unwrap();
        let t2 = VirtualTree::build_with(&[(20, "New/Y.flac".into())], &mut alloc);
        let new = t2.lookup(VirtualTree::ROOT, "New").unwrap();
        let y = t2.lookup(new, "Y.flac").unwrap();
        assert!(new != gone && new != x && y != gone && y != x);
    }

    #[test]
    fn prune_retired_bounds_map_under_churn() {
        let mut alloc = InodeAllocator::new(false);
        for generation in 0..100 {
            let entries = vec![(1, format!("Gen{generation}/a.flac").into())];
            let tree = VirtualTree::build_with(&entries, &mut alloc);
            alloc.prune_retired(&tree);
            assert!(
                alloc.paths.len() <= 2 * tree.children.len(),
                "gen {generation}: map {} exceeds 2x live {}",
                alloc.paths.len(),
                tree.children.len()
            );
        }
    }

    #[test]
    fn prune_retired_keeps_live_inodes_stable() {
        let mut alloc = InodeAllocator::new(false);
        let tree = VirtualTree::build_with(&[(1, "Keep/song.flac".into())], &mut alloc);
        let keep_dir = tree.lookup(VirtualTree::ROOT, "Keep").unwrap();
        let keep_file = tree.lookup(keep_dir, "song.flac").unwrap();
        let mut last = tree;
        for generation in 0..10 {
            let entries = vec![
                (1, "Keep/song.flac".into()),
                (2, format!("Gen{generation}/x.flac").into()),
            ];
            last = VirtualTree::build_with(&entries, &mut alloc);
            alloc.prune_retired(&last);
        }
        let d = last.lookup(VirtualTree::ROOT, "Keep").unwrap();
        let f = last.lookup(d, "song.flac").unwrap();
        assert_eq!((d, f), (keep_dir, keep_file), "live paths must keep inodes");
    }

    #[test]
    fn pruned_path_reborn_gets_fresh_inode_never_recycled() {
        let mut alloc = InodeAllocator::new(false);
        let t1 = VirtualTree::build_with(&[(1, "Gone/x.flac".into())], &mut alloc);
        let gone_dir = t1.lookup(VirtualTree::ROOT, "Gone").unwrap();
        // Churn well past the threshold so a prune drops the retired entries.
        for generation in 0..10 {
            let t = VirtualTree::build_with(
                &[(1, format!("Gen{generation}/x.flac").into())],
                &mut alloc,
            );
            alloc.prune_retired(&t);
        }
        assert!(
            !alloc.paths.contains_key("Gone"),
            "retired path must be pruned"
        );
        // Rebirth: same rendered path, strictly fresh inodes (next is monotone).
        let t2 = VirtualTree::build_with(&[(1, "Gone/x.flac".into())], &mut alloc);
        let d2 = t2.lookup(VirtualTree::ROOT, "Gone").unwrap();
        assert!(d2 > gone_dir, "a fresh inode, never a recycled one");
    }

    #[test]
    fn prune_retired_waits_for_threshold() {
        // Drives the map to exactly 2x live folders: prune must NOT fire at
        // equality (pins the `<=` boundary for the mutation gate). Three live folders,
        // the root among them, since at two "twice" and "two more" are the same.
        let mut alloc = InodeAllocator::new(false);
        let build = |alloc: &mut InodeAllocator, a: &str, b: &str| {
            let tree = VirtualTree::build_with(
                &[
                    (1, format!("{a}/x.flac").into()),
                    (2, format!("{b}/y.flac").into()),
                ],
                alloc,
            );
            alloc.prune_retired(&tree);
            tree
        };
        let t1 = build(&mut alloc, "A", "B"); // paths: "", A, B = 3
        let a_dir = t1.lookup(VirtualTree::ROOT, "A").unwrap();
        build(&mut alloc, "C", "D"); // paths 5, live 3 -> 5 <= 6, no prune
        build(&mut alloc, "D", "E"); // paths 6, live 3 -> 6 <= 6, still no prune
        assert_eq!(
            alloc.paths.get("A"),
            Some(&a_dir),
            "at exactly 2x live the retired entries must survive"
        );
        let t4 = build(&mut alloc, "E", "F"); // paths 7 > 6: prune fires
        assert!(
            !alloc.paths.contains_key("A"),
            "past 2x live the prune must fire"
        );
        assert_eq!(
            alloc.paths.len(),
            t4.children.len(),
            "pruned map is exactly the live set"
        );
    }

    #[test]
    fn disambiguate_keeps_dotfile_whole_and_splits_normal_ext() {
        let t = VirtualTree::build(&[
            (10, "D/.hidden".into()),
            (20, "D/.hidden".into()),
            (30, "D/a.ext".into()),
            (40, "D/a.ext".into()),
        ]);
        let d = t.lookup(VirtualTree::ROOT, "D").unwrap();
        assert!(t.lookup(d, ".hidden").is_some());
        assert!(t.lookup(d, ".hidden (2)").is_some());
        assert!(
            t.lookup(d, " (2).hidden").is_none(),
            "must not split at the index-0 dot"
        );
        assert!(t.lookup(d, "a.ext").is_some());
        assert!(t.lookup(d, "a (2).ext").is_some());
    }

    #[test]
    fn reserved_root_names_are_lowercase_and_single_components() {
        // `is_reserved_root_name` folds the candidate and compares it against these
        // constants unfolded, so a non-lowercase entry would never match on a
        // case-insensitive mount. They must also survive `path_components` intact.
        for name in RESERVED_ROOT_NAMES {
            assert_eq!(fold(name), name, "{name} must already be case-folded");
            assert_eq!(
                path_components(name).collect::<Vec<_>>(),
                vec![name],
                "{name} must be one materializable component"
            );
        }
        assert!(RESERVED_ROOT_NAMES.contains(&METRICS_DIR_NAME));
        assert!(RESERVED_ROOT_NAMES.contains(&SPOTLIGHT_MARKER_NAME));
    }

    #[test]
    fn reserved_root_file_is_pushed_off_the_synthetic_name() {
        // #681: a track rendering straight to the synthetic name at the root. The
        // base key stays free for the FUSE-injected entry, and the track is served
        // at the ` (2)` rank instead of duplicating the name in readdir.
        let t = VirtualTree::build(&[(1, METRICS_DIR_NAME.into())]);
        assert_eq!(
            t.lookup(VirtualTree::ROOT, METRICS_DIR_NAME),
            None,
            "the reserved base key must stay free for the synthetic entry"
        );
        let pushed = t
            .lookup(VirtualTree::ROOT, ".musefs-metrics (2)")
            .expect("the track must be reachable at the pushed name");
        assert_eq!(t.track_id(pushed), Some(1));
        assert_eq!(
            t.children(VirtualTree::ROOT).unwrap().count(),
            1,
            "the push must not leave a second root entry behind"
        );
    }

    #[test]
    fn reserved_root_dir_merges_under_one_pushed_name() {
        // Every track under the reserved directory must land in the SAME pushed
        // directory: the reservation is a property of the rendered component, so
        // `ensure_dir` merges into it exactly as it would without the push.
        let t = VirtualTree::build(&[
            (1, format!("{METRICS_DIR_NAME}/a.flac").into()),
            (2, format!("{METRICS_DIR_NAME}/b.flac").into()),
        ]);
        assert_eq!(
            t.children(VirtualTree::ROOT)
                .unwrap()
                .map(|(n, _)| n.to_owned())
                .collect::<Vec<_>>(),
            vec![".musefs-metrics (2)".to_string()],
        );
        let dir = t.lookup(VirtualTree::ROOT, ".musefs-metrics (2)").unwrap();
        assert!(t.is_dir(dir));
        assert!(t.lookup(dir, "a.flac").is_some());
        assert!(t.lookup(dir, "b.flac").is_some());
    }

    #[test]
    fn spotlight_marker_name_is_reserved_on_every_platform() {
        // Reserved unconditionally, so a library mounts to the same paths and
        // inodes on macOS (where the marker is injected) and off it.
        let t = VirtualTree::build(&[(1, format!("{SPOTLIGHT_MARKER_NAME}/a.flac").into())]);
        assert_eq!(t.lookup(VirtualTree::ROOT, SPOTLIGHT_MARKER_NAME), None);
        assert!(
            t.lookup(VirtualTree::ROOT, ".metadata_never_index (2)")
                .is_some()
        );
    }

    #[test]
    fn reserved_name_is_only_reserved_at_the_root() {
        // The synthetic surfaces are root children; a deeper directory of the same
        // name collides with nothing and must be left alone.
        let t = VirtualTree::build(&[(1, format!("A/{METRICS_DIR_NAME}/a.flac").into())]);
        let a = t.lookup(VirtualTree::ROOT, "A").unwrap();
        assert!(
            t.lookup(a, METRICS_DIR_NAME).is_some(),
            "a non-root component keeps its rendered name"
        );
    }

    #[test]
    fn reserved_name_does_not_capture_a_longer_name() {
        // Only an exact component match is reserved: the check must not fire on a
        // name that merely starts with (or extends) a reserved one.
        let t = VirtualTree::build(&[
            (1, ".musefs-metrics.flac".into()),
            (2, ".musefs-metrics-2".into()),
        ]);
        assert!(
            t.lookup(VirtualTree::ROOT, ".musefs-metrics.flac")
                .is_some()
        );
        assert!(t.lookup(VirtualTree::ROOT, ".musefs-metrics-2").is_some());
    }

    #[test]
    fn reserved_root_name_folds_on_a_case_insensitive_mount() {
        // A folded mount resolves `.MUSEFS-METRICS` and `.musefs-metrics` to the
        // same key, so the case variant must be pushed too — otherwise the FUSE
        // lookup of the synthetic name would resolve to the user's directory.
        let mut alloc = InodeAllocator::new(true);
        let t =
            VirtualTree::build_with_ci(&[(1, ".MUSEFS-METRICS/a.flac".into())], &mut alloc, true);
        assert_eq!(t.lookup(VirtualTree::ROOT, METRICS_DIR_NAME), None);
        assert!(t.lookup(VirtualTree::ROOT, ".MUSEFS-METRICS (2)").is_some());
    }

    #[test]
    fn reserved_dir_stays_distinct_from_a_literal_suffixed_dir() {
        // The pushed directory keeps its true rendered name, so a directory that
        // literally renders `.musefs-metrics (2)` is a different rendered group and
        // keeps its own contents instead of absorbing, or being absorbed by, the
        // pushed one.
        let t = VirtualTree::build(&[
            (1, format!("{METRICS_DIR_NAME}/a.flac").into()),
            (2, ".musefs-metrics (2)/b.flac".into()),
        ]);
        let pushed = t.lookup(VirtualTree::ROOT, ".musefs-metrics (2)").unwrap();
        let literal = t
            .lookup(VirtualTree::ROOT, ".musefs-metrics (2) (2)")
            .unwrap();
        assert_ne!(pushed, literal);
        assert!(t.lookup(pushed, "a.flac").is_some());
        assert!(
            t.lookup(pushed, "b.flac").is_none(),
            "contents must not mix"
        );
        assert!(t.lookup(literal, "b.flac").is_some());
    }

    #[test]
    fn a_ranked_away_directory_is_merged_into_not_recreated() {
        // The merge is keyed on the rendered name, so every track under one
        // rendered directory lands in one directory even when a same-rendered file
        // pushed it off its base name. Keyed on the STORED name it was re-created
        // per track: "X (2)/a.flac", "X (3)/b.flac", one directory per track.
        let t = VirtualTree::build(&[
            (1, "X".into()),
            (2, "X/a.flac".into()),
            (3, "X/b.flac".into()),
        ]);
        assert_eq!(
            t.children(VirtualTree::ROOT)
                .unwrap()
                .map(|(n, _)| n.to_owned())
                .collect::<Vec<_>>(),
            vec!["X".to_string(), "X (2)".to_string()],
        );
        let dir = t.lookup(VirtualTree::ROOT, "X (2)").unwrap();
        assert!(t.lookup(dir, "a.flac").is_some());
        assert!(t.lookup(dir, "b.flac").is_some());
    }

    #[test]
    fn a_literal_suffixed_dir_does_not_absorb_a_ranked_away_one() {
        // The same distinction without a reserved name in sight: "X (2)" as a
        // rendered name is its own group, not the rank the pushed "X" directory
        // was moved to.
        let t = VirtualTree::build(&[
            (1, "X".into()),
            (2, "X/a.flac".into()),
            (3, "X (2)/b.flac".into()),
        ]);
        let pushed = t.lookup(VirtualTree::ROOT, "X (2)").unwrap();
        let literal = t.lookup(VirtualTree::ROOT, "X (2) (2)").unwrap();
        assert_ne!(pushed, literal);
        assert!(t.lookup(pushed, "a.flac").is_some());
        assert!(t.lookup(literal, "b.flac").is_some());
    }

    #[test]
    fn reserved_push_stacks_with_ordinary_disambiguation() {
        // The pushed name is an ordinary key: a track that genuinely renders to it
        // ranks against the pushed one by track id, as any collision group does.
        let t = VirtualTree::build(&[
            (1, METRICS_DIR_NAME.into()),
            (2, ".musefs-metrics (2)".into()),
        ]);
        assert_eq!(t.lookup(VirtualTree::ROOT, METRICS_DIR_NAME), None);
        let first = t.lookup(VirtualTree::ROOT, ".musefs-metrics (2)").unwrap();
        let second = t
            .lookup(VirtualTree::ROOT, ".musefs-metrics (2) (2)")
            .unwrap();
        assert_eq!(t.track_id(first), Some(1));
        assert_eq!(t.track_id(second), Some(2));
    }

    #[test]
    fn disambiguate_resolves_three_way_collision() {
        let t = VirtualTree::build(&[
            (10, "D/song.flac".into()),
            (20, "D/song.flac".into()),
            (30, "D/song.flac".into()),
        ]);
        let d = t.lookup(VirtualTree::ROOT, "D").unwrap();
        assert!(t.lookup(d, "song.flac").is_some());
        assert!(t.lookup(d, "song (2).flac").is_some());
        assert!(t.lookup(d, "song (3).flac").is_some());
    }

    #[test]
    fn case_insensitive_merges_directories() {
        // Two artist dirs differing only by case collapse into one; both titles
        // live under the first-seen casing.
        let entries = vec![(1i64, "Foo/A".into()), (2i64, "foo/B".into())];
        let tree = VirtualTree::build_with_ci(&entries, &mut InodeAllocator::new(true), true);
        let foo = tree.lookup(VirtualTree::ROOT, "Foo").expect("Foo dir");
        // Case-insensitive lookup resolves any casing to the same inode.
        assert_eq!(tree.lookup(VirtualTree::ROOT, "foo"), Some(foo));
        assert_eq!(tree.lookup(VirtualTree::ROOT, "FOO"), Some(foo));
        // Exactly one child of root (the merged dir), with both files under it.
        assert_eq!(tree.children(VirtualTree::ROOT).unwrap().len(), 1);
        assert!(tree.lookup(foo, "A").is_some());
        assert!(tree.lookup(foo, "B").is_some());
        assert_eq!(tree.children(foo).unwrap().len(), 2);
    }

    /// What the guide says of `--case-insensitive` (guide/mounting.md).
    #[test]
    fn case_insensitive_compares_names_in_lowercase_and_does_not_fold_or_normalize() {
        let table = [
            ("Björk", "BJÖRK", true),
            ("Straße", "STRASSE", false),
            ("Beyonc\u{e9}", "Beyonce\u{301}", false),
        ];
        for (first, second, same) in table {
            let build = |names: &[&str]| {
                let entries: Vec<(i64, RenderedPath)> = (1..)
                    .zip(names)
                    .map(|(id, name)| (id, format!("{name}/{id}.flac").into()))
                    .collect();
                VirtualTree::build_with_ci(&entries, &mut InodeAllocator::new(true), true)
            };

            let one = build(&[first]);
            let found = one.lookup(VirtualTree::ROOT, second);
            assert_eq!(found.is_some(), same, "looking {second} up as {first}");

            let both = build(&[first, second]);
            let folders = [first, second].map(|name| both.lookup(VirtualTree::ROOT, name).unwrap());
            assert_eq!(folders[0] == folders[1], same, "{first} and {second}");
            let listed = both.children(VirtualTree::ROOT).unwrap().len();
            assert_eq!(listed, if same { 1 } else { 2 }, "{first} and {second}");
        }
    }

    #[test]
    fn case_insensitive_disambiguates_leaf_files() {
        // Two files in the same dir whose names differ only by case must NOT
        // collide: the second is disambiguated.
        let entries = vec![(1i64, "Dir/Song".into()), (2i64, "Dir/song".into())];
        let tree = VirtualTree::build_with_ci(&entries, &mut InodeAllocator::new(true), true);
        let dir = tree.lookup(VirtualTree::ROOT, "Dir").expect("Dir");
        let names: Vec<String> = tree
            .children(dir)
            .unwrap()
            .map(|(name, _)| name.to_owned())
            .collect();
        // First-seen "Song" keeps its name; "song" becomes "song (2)".
        assert!(names.contains(&"Song".to_string()));
        assert!(names.contains(&"song (2)".to_string()));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn case_sensitive_keeps_both_dirs_separate() {
        // Control: with folding OFF, "Foo" and "foo" are distinct dirs and a
        // differently-cased query misses.
        let entries = vec![(1i64, "Foo/A".into()), (2i64, "foo/B".into())];
        let tree = VirtualTree::build_with_ci(&entries, &mut InodeAllocator::new(false), false);
        assert_eq!(tree.children(VirtualTree::ROOT).unwrap().len(), 2);
        assert_ne!(
            tree.lookup(VirtualTree::ROOT, "Foo"),
            tree.lookup(VirtualTree::ROOT, "foo")
        );
        assert_eq!(tree.lookup(VirtualTree::ROOT, "FOO"), None);
    }

    #[test]
    fn case_insensitive_removal_keeps_folded_lookup_consistent() {
        // A folded tree mutated in place must not resolve a removed name via the
        // folded index (the index is maintained on removal, not just insert).
        let entries = vec![(1i64, "Dir/Song".into()), (2i64, "Dir/Other".into())];
        let mut tree = VirtualTree::build_with_ci(&entries, &mut InodeAllocator::new(true), true);
        let dir = tree.lookup(VirtualTree::ROOT, "dir").expect("dir");
        assert!(tree.lookup(dir, "song").is_some());

        tree.remove_track(1, &mut InodeAllocator::new(false));

        // The removed file no longer resolves (any casing); the sibling still does.
        assert_eq!(tree.lookup(dir, "song"), None);
        assert_eq!(tree.lookup(dir, "Song"), None);
        assert!(tree.lookup(dir, "other").is_some());
    }

    #[test]
    fn folded_dir_recase_keeps_survivor_inode() {
        // #305: track 1 seen first wins the merged directory's casing ("Foo");
        // track 2 merges under it. Removing track 1 lets the next full rebuild
        // re-derive the casing from track 2 alone, rendering "foo". Track 2's
        // rendered path is unchanged, so its inode must be stable.
        let mut alloc = InodeAllocator::new(true);
        let entries = vec![(1i64, "Foo/A".into()), (2i64, "foo/B".into())];
        let tree = VirtualTree::build_with_ci(&entries, &mut alloc, true);
        let before = tree.inode_of_track(2).expect("track 2 inode");

        let rebuilt = VirtualTree::build_with_ci(&[(2i64, "foo/B".into())], &mut alloc, true);
        let after = rebuilt
            .inode_of_track(2)
            .expect("track 2 inode after rebuild");

        assert_eq!(
            before, after,
            "survivor inode must survive a folded dir re-case"
        );
        // Scope is inode stability only: the directory legitimately re-cases to "foo".
        assert!(rebuilt.lookup(VirtualTree::ROOT, "foo").is_some());
    }

    #[test]
    fn folded_inode_key_keeps_disambiguated_siblings_distinct() {
        // Guard that folding the key never collapses a legitimately-disambiguated
        // pair: "Song" and "song" fold equal, so the second becomes "song (2)";
        // their fold-keys ("dir/song" vs "dir/song (2)") differ, so do their inodes.
        let mut alloc = InodeAllocator::new(true);
        let entries = vec![(1i64, "Dir/Song".into()), (2i64, "Dir/song".into())];
        let tree = VirtualTree::build_with_ci(&entries, &mut alloc, true);
        let a = tree.inode_of_track(1).expect("track 1 inode");
        let b = tree.inode_of_track(2).expect("track 2 inode");
        assert_ne!(
            a, b,
            "disambiguated folded siblings must not collapse to one inode"
        );

        let dir = tree.lookup(VirtualTree::ROOT, "Dir").expect("Dir");
        assert_eq!(tree.lookup(dir, "Song"), Some(a));
        assert_eq!(tree.lookup(dir, "song (2)"), Some(b));
    }

    #[test]
    fn child_by_rendered_finds_disambiguated_node() {
        let t = VirtualTree::build(&[(10, "D/song.flac".into()), (20, "D/song.flac".into())]);
        let d = t.lookup(VirtualTree::ROOT, "D").unwrap();
        let base = t.lookup(d, "song.flac").unwrap();
        let suffixed = t.lookup(d, "song (2).flac").unwrap();

        assert_eq!(t.children_by_rendered(d, "song.flac"), vec![suffixed, base]);
        assert_eq!(t.children_by_rendered_examined_for_test(d, "song.flac"), 2);
    }

    #[test]
    fn deepest_existing_ancestor_preserves_rendered_dir_vs_file_order() {
        let t = VirtualTree::build(&[(1, "X".into()), (2, "X/a.flac".into())]);
        let file = t.lookup(VirtualTree::ROOT, "X").unwrap();
        let dir = t.lookup(VirtualTree::ROOT, "X (2)").unwrap();

        assert_eq!(
            t.children_by_rendered(VirtualTree::ROOT, "X"),
            vec![file, dir]
        );
        assert_eq!(
            t.deepest_existing_ancestor("X/new.flac"),
            dir,
            "same-rendered file must not hide the matching directory"
        );
    }

    #[test]
    fn children_by_rendered_updates_when_collision_member_removed() {
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(
            &[(10, "D/song.flac".into()), (20, "D/song.flac".into())],
            &mut alloc,
        );
        let d = t.lookup(VirtualTree::ROOT, "D").unwrap();
        let survivor = t.lookup(d, "song (2).flac").unwrap();

        t.remove_track(10, &mut alloc);

        assert_eq!(t.children_by_rendered(d, "song.flac"), vec![survivor]);
        assert_eq!(t.children_by_rendered_examined_for_test(d, "song.flac"), 1);
    }

    #[test]
    fn children_by_rendered_updates_when_empty_dir_pruned() {
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(
            &[(10, "A/B/x.flac".into()), (20, "A/C/y.flac".into())],
            &mut alloc,
        );
        let a = t.lookup(VirtualTree::ROOT, "A").unwrap();
        assert_eq!(t.children_by_rendered_examined_for_test(a, "B"), 1);

        t.remove_track(10, &mut alloc);

        assert!(t.children_by_rendered(a, "B").is_empty());
        assert_eq!(t.children_by_rendered_examined_for_test(a, "B"), 0);
        assert_eq!(t.children_by_rendered_examined_for_test(a, "C"), 1);
    }

    #[test]
    fn deepest_existing_ancestor_rendered_miss_does_not_scan_root_fanout() {
        let entries: Vec<(i64, RenderedPath)> = (0..1024)
            .map(|i| {
                (
                    i64::from(i),
                    RenderedPath::from(format!("Artist {i:04}/Album {i:04}/Track.flac")),
                )
            })
            .collect();
        let t = VirtualTree::build(&entries);

        assert_eq!(
            t.deepest_existing_ancestor("Unknown/Unknown/new.flac"),
            VirtualTree::ROOT
        );
        assert_eq!(
            t.children_by_rendered_examined_for_test(VirtualTree::ROOT, "Unknown"),
            0,
            "rendered-name miss should examine no same-rendered candidates"
        );
    }

    #[test]
    fn introducing_id_is_min_descendant_track_id() {
        let mut alloc = InodeAllocator::new(false);
        let t = VirtualTree::build_with(
            &[(30, "A/B/x.flac".into()), (10, "A/C/y.flac".into())],
            &mut alloc,
        );
        let a = t.lookup(VirtualTree::ROOT, "A").unwrap();
        assert_eq!(t.introducing_id(a), 10);
    }

    #[test]
    fn remove_track_prunes_empty_ancestors_b() {
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(
            &[(10, "A/B/x.flac".into()), (20, "C/y.flac".into())],
            &mut alloc,
        );
        t.remove_track(10, &mut alloc);
        assert!(t.inode_of_track(10).is_none());
        assert!(t.lookup(VirtualTree::ROOT, "A").is_none());
        assert!(t.lookup(VirtualTree::ROOT, "C").is_some());
    }

    #[test]
    fn remove_track_keeps_parent_with_surviving_sibling() {
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(
            &[(10, "A/x.flac".into()), (20, "A/y.flac".into())],
            &mut alloc,
        );
        let surviving = t.remove_track(10, &mut alloc);
        assert!(t.inode_of_track(10).is_none());
        // `A` must survive because `y.flac` still lives under it; remove_track
        // returns A's inode (nearest surviving ancestor) and no pruned dir.
        let a = t.lookup(VirtualTree::ROOT, "A").expect("A must survive");
        assert_eq!(surviving, Some((a, None)));
        assert!(t.lookup(a, "y.flac").is_some());
    }

    fn paths_of(t: &VirtualTree) -> std::collections::BTreeMap<String, u64> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![(VirtualTree::ROOT, String::new())];
        while let Some((ino, pfx)) = stack.pop() {
            if let Some(kids) = t.children(ino) {
                for (name, child) in kids {
                    let p = if pfx.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{pfx}/{name}")
                    };
                    if t.is_dir(child) {
                        stack.push((child, p));
                    } else {
                        out.insert(p, child);
                    }
                }
            }
        }
        out
    }

    #[test]
    fn rebuild_subtree_reports_missing_rendered_path() {
        use std::collections::HashMap;
        let mut alloc = InodeAllocator::new(false);
        let mut tree = VirtualTree::build_with(&[(10, "Alice/Song.flac".into())], &mut alloc);
        let dir = tree.lookup(VirtualTree::ROOT, "Alice").unwrap();
        let new_paths: HashMap<i64, TrackRenderState> = HashMap::new(); // omits track 10
        let err = tree
            .rebuild_subtree(dir, &new_paths, &mut alloc)
            .unwrap_err();
        assert_eq!(err, RebuildError::MissingRenderedPath(10));
    }

    #[test]
    fn rebuild_subtree_reclaims_freed_base_name() {
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(
            &[(10, "D/song.flac".into()), (20, "D/song.flac".into())],
            &mut alloc,
        );
        let d = t.lookup(VirtualTree::ROOT, "D").unwrap();
        t.remove_track(10, &mut alloc);
        // new_paths after removal: only id 20 remains, rendered "D/song.flac".
        let mut np = std::collections::HashMap::new();
        np.insert(20, trs("D/song.flac"));
        t.rebuild_subtree(d, &np, &mut alloc).unwrap();
        let reborn = t.lookup(d, "song.flac").unwrap();
        assert_eq!(t.inode_of_track(20), Some(reborn));
        assert!(t.lookup(d, "song (2).flac").is_none());
    }

    #[test]
    fn rebuild_subtree_matches_build_for_dir_vs_file() {
        // $album="X.flac" produces dir "X.flac"; a sibling file also "X.flac".
        let entries = vec![(1, "P/X.flac".into()), (2, "P/X.flac/t.flac".into())];
        let reference = VirtualTree::build(&entries);
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(&entries, &mut alloc);
        let p = t.lookup(VirtualTree::ROOT, "P").unwrap();
        let np: std::collections::HashMap<i64, TrackRenderState> =
            entries.iter().map(|&(id, ref p)| (id, trs(p))).collect();
        t.rebuild_subtree(p, &np, &mut alloc).unwrap();
        assert_eq!(
            paths_of(&t).keys().collect::<Vec<_>>(),
            paths_of(&reference).keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn apply_changes_handles_dir_vs_file_min_id_flip() {
        // P has dir "X.flac" (from $album="X.flac", tracks 1 & 9) and file "X.flac"
        // (track 5). Ascending id: dir introduced by 1 claims "X.flac"; file 5 -> "X (2).flac".
        let entries = vec![
            (1, "X.flac/a.flac".into()),
            (9, "X.flac/b.flac".into()),
            (5, "X.flac".into()), // a FILE rendered "X.flac" in root
        ];
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(&entries, &mut alloc);
        // Delete track 1 (the dir's min). Dir's introducing id rises to 9; file 5 (id 5 < 9)
        // should now claim base "X.flac" and the dir become "X.flac (2)".
        // Production establishes the build path's canonical order by sorting
        // ascending by id in `render_entries` (its `order_entries` helper, #188)
        // — not by inheriting `list_tracks`'s ORDER BY. The reference must use
        // that same canonical order to be a meaningful oracle; the inner build
        // primitive deliberately does NOT sort (these tests feed it id-unordered
        // inputs).
        let mut new_entries = vec![(9, "X.flac/b.flac".into()), (5, "X.flac".into())];
        new_entries.sort_by_key(|(id, _)| *id);
        let reference = VirtualTree::build(&new_entries);
        let new_paths: std::collections::HashMap<i64, TrackRenderState> = new_entries
            .iter()
            .map(|&(id, ref p)| (id, trs(p)))
            .collect();
        t.apply_changes(&new_paths, &[], &[], &[1], &mut alloc)
            .unwrap();
        assert_eq!(
            paths_of(&t).keys().collect::<Vec<_>>(),
            paths_of(&reference).keys().collect::<Vec<_>>(),
            "dir-vs-file min-id flip must match a full rebuild"
        );
    }

    #[test]
    fn apply_changes_handles_add_side_min_id_flip() {
        // Initial: file "X.flac" (id 2) claims the base name; dir "X.flac"
        // (introduced by id 5) is disambiguated to "X.flac (2)".
        let entries = vec![(2, "X.flac".into()), (5, "X.flac/a.flac".into())];
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(&entries, &mut alloc);
        // ADD track 1 under the dir: its id (1) is now the dir's min (< file's 2), so a
        // full rebuild gives the DIR the base name and the file becomes "X.flac (2)".
        let mut new_entries = vec![
            (1, "X.flac/b.flac".into()),
            (2, "X.flac".into()),
            (5, "X.flac/a.flac".into()),
        ];
        new_entries.sort_by_key(|(id, _)| *id);
        let reference = VirtualTree::build(&new_entries);
        let new_paths: std::collections::HashMap<i64, TrackRenderState> = new_entries
            .iter()
            .map(|&(id, ref p)| (id, trs(p)))
            .collect();
        t.apply_changes(&new_paths, &[], &[1], &[], &mut alloc)
            .unwrap();
        assert_eq!(
            paths_of(&t).keys().collect::<Vec<_>>(),
            paths_of(&reference).keys().collect::<Vec<_>>(),
            "add-side dir-vs-file min-id flip must match a full rebuild"
        );
    }

    #[test]
    fn apply_changes_handles_moved_track_across_dirs() {
        // A track moves from one album dir to another (a `changed` id whose rendered
        // path differs from its current placement): it must be removed from the old
        // leaf and inserted at the new one, matching a canonical full rebuild.
        let entries = vec![
            (1, "Old/a.flac".into()),
            (2, "Old/b.flac".into()),
            (3, "New/c.flac".into()),
        ];
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(&entries, &mut alloc);
        // Track 2 moves Old -> New.
        let mut new_entries = vec![
            (1, "Old/a.flac".into()),
            (2, "New/b.flac".into()),
            (3, "New/c.flac".into()),
        ];
        new_entries.sort_by_key(|(id, _)| *id);
        let reference = VirtualTree::build(&new_entries);
        let new_paths: std::collections::HashMap<i64, TrackRenderState> = new_entries
            .iter()
            .map(|&(id, ref p)| (id, trs(p)))
            .collect();
        t.apply_changes(&new_paths, &[2], &[], &[], &mut alloc)
            .unwrap();
        assert_eq!(
            paths_of(&t).keys().collect::<Vec<_>>(),
            paths_of(&reference).keys().collect::<Vec<_>>(),
            "moved track must match a full rebuild"
        );
    }

    #[test]
    fn apply_changes_unchanged_path_is_noop_for_changed_id() {
        // A `changed` id whose rendered path is identical (e.g. a tag edit that does
        // not affect the template) must leave structure untouched.
        let entries = vec![(1, "A/x.flac".into()), (2, "A/y.flac".into())];
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(&entries, &mut alloc);
        let reference = VirtualTree::build(&entries);
        let new_paths: std::collections::HashMap<i64, TrackRenderState> =
            entries.iter().map(|&(id, ref p)| (id, trs(p))).collect();
        let rebuilds = t
            .apply_changes(&new_paths, &[1], &[], &[], &mut alloc)
            .unwrap();
        assert_eq!(rebuilds, 0, "a stable-path changed id must rebuild nothing");
        assert_eq!(
            paths_of(&t).keys().collect::<Vec<_>>(),
            paths_of(&reference).keys().collect::<Vec<_>>(),
            "unchanged-path changed id must be a no-op"
        );
    }

    /// Oracle helper for the collision pins below: apply `changed`/`added`/`removed`
    /// against `before`, then require full `equiv` (inodes included) with a
    /// `build_with` over `after` on a cloned allocator — the same oracle the
    /// facade's debug-assert uses — AND that exactly `expected_rebuilds`
    /// subtree rebuilds ran (the O(changed) contract: a needless rebuild yields
    /// the same tree, so only the count can pin it).
    ///
    /// `after` is sorted ascending by id before building the reference, mirroring
    /// the canonical order production establishes in `render_entries` (#188). The
    /// `build_with` primitive itself does NOT sort, so the oracle must.
    fn assert_apply_matches_build(
        before: &[(i64, RenderedPath)],
        after: &[(i64, RenderedPath)],
        changed: &[i64],
        added: &[i64],
        removed: &[i64],
        expected_rebuilds: usize,
    ) {
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(before, &mut alloc);
        let mut after_sorted = after.to_vec();
        after_sorted.sort_by_key(|(id, _)| *id);
        let new_paths: std::collections::HashMap<i64, TrackRenderState> = after_sorted
            .iter()
            .map(|&(id, ref p)| (id, trs(p)))
            .collect();
        let rebuilds = t
            .apply_changes(&new_paths, changed, added, removed, &mut alloc)
            .unwrap();
        assert_eq!(rebuilds, expected_rebuilds, "subtree rebuild count");
        let mut ref_alloc = alloc.clone();
        let reference = VirtualTree::build_with(&after_sorted, &mut ref_alloc);
        assert!(
            t.equiv(&reference),
            "incremental tree diverged from build_with\n  applied: {:?}\n  reference: {:?}",
            paths_of(&t).keys().collect::<Vec<_>>(),
            paths_of(&reference).keys().collect::<Vec<_>>(),
        );
    }

    #[test]
    fn apply_changes_add_under_reserved_root_dir_matches_build() {
        // The pushed name is what the tree stores, so the add-side walk must find
        // the existing reserved directory and merge into it with no rebuild — the
        // same shape as adding to any other existing directory (#681).
        let before = vec![(1, ".musefs-metrics/a.flac".into())];
        let after = vec![
            (1, ".musefs-metrics/a.flac".into()),
            (2, ".musefs-metrics/b.flac".into()),
        ];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 0);
    }

    #[test]
    fn apply_changes_add_reserved_root_file_matches_build() {
        // A new root file landing on the reserved name. The base key is held by the
        // synthetic entry, so the file gets a rank, and that rebuilds the root — one
        // rebuild rather than none, which is the conservative side.
        let before = vec![(1, "Z/a.flac".into())];
        let after = vec![(1, "Z/a.flac".into()), (2, ".musefs-metrics".into())];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 1);
    }

    #[test]
    fn apply_changes_lower_id_reranks_a_reserved_group() {
        // Why a rank on the reserved name must rebuild the folder. The group does
        // not own its base name — the synthetic entry does — so the fresh-build
        // invariant that holds elsewhere ("a non-empty group occupies its base
        // key") does not hold here. A later-arriving LOWER id outranks the sitting
        // member, and without the rebuild the incremental tree would leave id 5 at
        // ` (2)` and put id 2 at ` (3)`, the reverse of a fresh build.
        let before = vec![(5, ".musefs-metrics".into())];
        let after = vec![(2, ".musefs-metrics".into()), (5, ".musefs-metrics".into())];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 1);
    }

    #[test]
    fn apply_changes_second_reserved_root_file_collides_and_rebuilds() {
        // Two tracks pushed onto the same key are an ordinary collision group:
        // the second gets a rank, and the root is rebuilt.
        let before = vec![(1, ".musefs-metrics".into())];
        let after = vec![(1, ".musefs-metrics".into()), (2, ".musefs-metrics".into())];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 1);
    }

    #[test]
    fn apply_changes_dot_component_collision_matches_build() {
        // id 2's rendered path carries a literal "." component (a plain field whose
        // tag value sanitized to exactly "."). `insert_file` strips it to "A/t.flac",
        // colliding with id 1 — so it gets a rank, which has to mark "A"
        // for rebuild. Before the unify, the refresh reasoned over ["A", ".", "t.flac"]
        // and skipped the rebuild, diverging from a fresh build (#518).
        let before = vec![(1, "A/t.flac".into())];
        let after = vec![(1, "A/t.flac".into()), (2, "A/./t.flac".into())];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 1);
    }

    #[test]
    fn apply_changes_dotdot_component_collision_matches_build() {
        // Same as above for a literal ".." component.
        let before = vec![(1, "A/t.flac".into())];
        let after = vec![(1, "A/t.flac".into()), (2, "A/../t.flac".into())];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 1);
    }

    #[test]
    fn apply_changes_remove_base_of_collision_group_renames_survivor() {
        // ids 1,2 both render "A/t.flac": 1 -> "t.flac", 2 -> "t (2).flac".
        // Removing 1 must give 2 the base name back.
        let before = vec![(1, "A/t.flac".into()), (2, "A/t.flac".into())];
        let after = vec![(2, "A/t.flac".into())];
        assert_apply_matches_build(&before, &after, &[], &[], &[1], 1);
    }

    #[test]
    fn apply_changes_remove_literal_suffix_name_frees_key_for_pushed_member() {
        // id 2's RENDERED name is literally "t (2).flac" (its name equals its
        // rendered name), which pushed group-"t.flac" member id 3 to "t (3).flac".
        // Removing 2 frees the key: a fresh build puts 3 at "t (2).flac".
        let before = vec![
            (1, "A/t.flac".into()),
            (2, "A/t (2).flac".into()),
            (3, "A/t.flac".into()),
        ];
        let after = vec![(1, "A/t.flac".into()), (3, "A/t.flac".into())];
        assert_apply_matches_build(&before, &after, &[], &[], &[2], 1);
    }

    #[test]
    fn apply_changes_add_smaller_id_into_collision_group_shifts_member() {
        // id 5 holds base "t.flac"; adding id 2 with the same rendered name must
        // re-rank the group: 2 -> "t.flac", 5 -> "t (2).flac".
        let before = vec![(5, "A/t.flac".into())];
        let after = vec![(2, "A/t.flac".into()), (5, "A/t.flac".into())];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 1);
    }

    #[test]
    fn apply_changes_add_smaller_id_under_over_long_dir_matches_build() {
        // The dir component exceeds NAME_MAX, so the tree stores its truncated
        // rendered name. The add-side dirty walk must navigate by that truncated
        // key — otherwise `deepest_existing_ancestor` misses the existing dir,
        // the collision goes undetected, and the re-rank (2 -> base, 5 -> "(2)")
        // never happens, diverging from a full rebuild (#535).
        let long = "d".repeat(NAME_MAX + 45);
        let before = vec![(5, format!("{long}/t.flac").into())];
        let after = vec![
            (2, format!("{long}/t.flac").into()),
            (5, format!("{long}/t.flac").into()),
        ];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 1);
    }

    #[test]
    fn apply_changes_add_smaller_id_with_over_long_leaf_matches_build() {
        // The colliding component is the FILENAME and exceeds NAME_MAX. It has
        // to be truncated as a LEAF (preserving the extension) to match the stored key
        // — truncating it as a dir yields a different key, the collision goes
        // undetected, and the re-rank (2 -> base, 5 -> "(2)") never
        // happens, diverging from a full rebuild (#535).
        let long = format!("{}.flac", "x".repeat(NAME_MAX + 45));
        let before = vec![(5, format!("A/{long}").into())];
        let after = vec![
            (2, format!("A/{long}").into()),
            (5, format!("A/{long}").into()),
        ];
        assert_apply_matches_build(&before, &after, &[], &[2], &[], 1);
    }

    /// A name that is the new one without its extension, as a folder would be shortened, is
    /// not in the way of it, and nothing is rebuilt.
    #[test]
    fn an_over_long_file_is_looked_for_by_the_name_that_it_gets() {
        let entries: Vec<(i64, RenderedPath)> = vec![
            (1, "x".repeat(255).into()),
            (2, format!("{}.flac", "x".repeat(300)).into()),
        ];
        assert_apply_matches_build(&entries[..1], &entries, &[], &[2], &[], 0);
    }

    #[test]
    fn apply_changes_dir_reclaims_base_name_when_colliding_file_removed() {
        // File id 1 rendered "X" owns the base; the dir for id 2's "X/a.flac" was
        // disambiguated to "X (2)". Removing the file must rename the dir to "X".
        let before = vec![(1, "X".into()), (2, "X/a.flac".into())];
        let after = vec![(2, "X/a.flac".into())];
        assert_apply_matches_build(&before, &after, &[], &[], &[1], 1);
    }

    #[test]
    fn apply_changes_remove_min_id_without_collisions_matches_build() {
        // The removed id is the introducing id of its whole ancestor chain but no
        // rendered names collide: equivalence must hold with no sibling churn.
        let before = vec![
            (1, "A/B/t1.flac".into()),
            (2, "A/B/t2.flac".into()),
            (3, "C/u.flac".into()),
        ];
        let after = vec![(2, "A/B/t2.flac".into()), (3, "C/u.flac".into())];
        assert_apply_matches_build(&before, &after, &[], &[], &[1], 0);
    }

    #[test]
    fn apply_changes_add_new_top_level_dir_with_min_id_matches_build() {
        // The added id is smaller than every existing id (a root-wide min flip)
        // and lands under a brand-new top-level dir with no collisions.
        let before = vec![(5, "A/t1.flac".into()), (6, "A/t2.flac".into())];
        let after = vec![
            (1, "B/u.flac".into()),
            (5, "A/t1.flac".into()),
            (6, "A/t2.flac".into()),
        ];
        assert_apply_matches_build(&before, &after, &[], &[1], &[], 0);
    }

    #[test]
    fn apply_changes_moved_and_added_ids_colliding_on_fresh_key_rank_by_id() {
        // id 3 (moved) and id 7 (added) both land on the brand-new key "B/t.flac".
        // The insertions must rank by id (3 -> base, 7 -> " (2)"), not by
        // added-before-moved processing order. The rank may be a name that another
        // track has, so the folder is rebuilt.
        let before = vec![(3, "A/old.flac".into()), (5, "A/keep.flac".into())];
        let after = vec![
            (3, "B/t.flac".into()),
            (5, "A/keep.flac".into()),
            (7, "B/t.flac".into()),
        ];
        assert_apply_matches_build(&before, &after, &[3], &[7], &[], 1);
    }

    /// A name whose holder leaves in the same change is free, as in a new tree, and nothing
    /// is rebuilt for it (#966). If others share the name, one of them may get it instead.
    #[test]
    fn a_name_that_is_left_in_the_same_change_is_free() {
        let keep = (9, RenderedPath::from("A/keep.flac"));
        let before = vec![(5, "A/t.flac".into()), keep.clone()];
        for new in [2, 7] {
            // Its holder is removed.
            let after = vec![(new, "A/t.flac".into()), keep.clone()];
            assert_apply_matches_build(&before, &after, &[], &[new], &[5], 0);
            // It is renamed.
            let after = vec![
                (new, "A/t.flac".into()),
                (5, "A/other.flac".into()),
                keep.clone(),
            ];
            assert_apply_matches_build(&before, &after, &[5], &[new], &[], 0);
        }
        let before = vec![(5, "A/t.flac".into()), (6, "A/t.flac".into()), keep.clone()];
        for new in [2, 7] {
            let after = vec![
                (new, "A/t.flac".into()),
                (6, "A/t.flac".into()),
                keep.clone(),
            ];
            assert_apply_matches_build(&before, &after, &[], &[new], &[5], 1);
        }
    }

    /// The rank that a new collision gives to track 3 is what track 9 is called, which makes
    /// way for it in a new tree.
    #[test]
    fn a_rank_given_on_insertion_can_take_the_name_of_a_later_track() {
        let before = vec![(9, "X (2)".into())];
        let after = vec![(1, "X".into()), (3, "X".into()), (9, "X (2)".into())];
        assert_apply_matches_build(&before, &after, &[], &[1, 3], &[], 1);
        // Without a clash nothing is rebuilt, whatever the names look like.
        let after = vec![(1, "X".into()), (3, "Y".into()), (9, "X (2)".into())];
        assert_apply_matches_build(&before, &after, &[], &[1, 3], &[], 0);
    }

    #[test]
    fn apply_changes_same_dir_move_with_colliding_dir_rebuilds_root_once() {
        // Dir "D" (introduced by id 1) collides with file id 2 rendered "D", and
        // id 1 moves WITHIN D. The removal-side walk conservatively dirties ROOT
        // (it can't know the track lands back inside D), but exactly once — the
        // add-side equality (id == D's introducing id) must not double anything.
        let before = vec![
            (1, "D/x.flac".into()),
            (2, "D".into()),
            (3, "D/z.flac".into()),
        ];
        let after = vec![
            (1, "D/y.flac".into()),
            (2, "D".into()),
            (3, "D/z.flac".into()),
        ];
        assert_apply_matches_build(&before, &after, &[1], &[], &[], 1);
    }

    #[test]
    fn apply_changes_added_min_id_under_colliding_dir_rebuilds_parent() {
        // File id 2 rendered "D" owns the base key; the dir for id 5's
        // "D/x.flac" was disambiguated to "D (2)". Adding id 1 under the dir
        // flips its introducing id below the file's — a fresh build now gives
        // the DIR the base name. The add-side min-flip walk must catch this.
        let before = vec![(2, "D".into()), (5, "D/x.flac".into())];
        let after = vec![
            (1, "D/y.flac".into()),
            (2, "D".into()),
            (5, "D/x.flac".into()),
        ];
        assert_apply_matches_build(&before, &after, &[], &[1], &[], 1);
    }

    /// Track 2 is listed under a name that only a collision gave it, and is then retagged to
    /// be called that. It has the same name, and a track that comes after it does not.
    #[test]
    fn a_track_retagged_to_its_ranked_name_has_moved() {
        let folders = |second: &str| {
            vec![
                (1, "X".into()),
                (2, format!("{second}/Y.flac").into()),
                (3, "X (2)/Z.flac".into()),
            ]
        };
        assert_apply_matches_build(&folders("X"), &folders("X (2)"), &[2], &[], &[], 1);
        let files = |second: &str| vec![(1, "a.flac".into()), (2, second.into())];
        assert_apply_matches_build(&files("a.flac"), &files("a (2).flac"), &[2], &[], &[], 1);
    }

    /// Random edits among names that are each other's ranks, for files and for folders.
    #[test]
    fn edits_among_names_that_look_like_ranks_match_a_new_tree() {
        const PATHS: [&str; 12] = [
            "X",
            "X (2)",
            "X (3)",
            "X (2) (2)",
            "X/Y",
            "X (2)/Y",
            "X (2)/Y (2)",
            "X/Y/Z",
            "X/Y (2)/Z",
            "X (2)/Y/Z",
            "X/Y/Z (2)",
            "X/Y (2)",
        ];
        assert_edits_match_a_new_tree(&PATHS);
    }

    /// The same with names over 255 bytes. A file keeps its extension when its name is
    /// shortened, and a folder does not, so what is one name for files is two for folders.
    #[test]
    fn edits_among_over_long_names_match_a_new_tree() {
        let (l, d) = ("l".repeat(300), "d".repeat(250));
        let paths = [
            format!("{l}.flac"),
            format!("{l}l.flac"),
            format!("{}.flac", &l[..250]),
            format!("{} (2).flac", &l[..246]),
            l[..255].to_string(),
            l.clone(),
            format!("{l}/Y"),
            format!("{l}.flac/Y"),
            format!("{} (2)", &l[..251]),
            format!("{} (2)/Y", &l[..251]),
            format!("{d}.verylong"),
            format!("{d}.verylong/Y"),
            format!("{d}.very/Y"),
            format!("X/{l}.flac"),
            format!("X/{l}l.flac"),
            format!("X/{l}.flac/Z"),
        ];
        assert_edits_match_a_new_tree(&paths.each_ref().map(String::as_str));
    }

    fn assert_edits_match_a_new_tree(names: &[&str]) {
        let mut seed = 1u64;
        let mut below = |n: u64| {
            // An LCG: its high bits are the random ones.
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % n
        };
        let mut alloc = InodeAllocator::new(false);
        let mut tree = VirtualTree::build_with(&[], &mut alloc);
        let mut paths = std::collections::BTreeMap::<i64, RenderedPath>::new();
        for step in 0..4000 {
            let (mut changed, mut added, mut removed) = (vec![], vec![], vec![]);
            for id in 1..=6 {
                if below(3) > 0 {
                    continue;
                }
                let path = names[usize::try_from(below(names.len() as u64)).unwrap()];
                if below(5) == 0 {
                    if paths.remove(&id).is_some() {
                        removed.push(id);
                    }
                } else if paths.insert(id, path.into()).is_some() {
                    changed.push(id);
                } else {
                    added.push(id);
                }
            }
            let states = paths.iter().map(|(&id, path)| (id, trs(path))).collect();
            let mut told = [changed.clone(), removed.clone()].concat();
            let before = tree.clone();
            tree.apply_changes_reinserting(
                &states, &changed, &added, &removed, &mut alloc, &mut told,
            )
            .unwrap();
            let all: Vec<_> = paths.iter().map(|(&id, path)| (id, path.clone())).collect();
            let wanted = VirtualTree::build_with(&all, &mut alloc.clone());
            assert_eq!(paths_of(&tree), paths_of(&wanted), "step {step}: {paths:?}");
            assert!(tree.equiv(&wanted), "step {step}");
            // And no name that is gone goes unreported.
            let sorted = |mut names: Vec<_>| {
                names.sort();
                names
            };
            assert_eq!(
                sorted(before.names_gone_from(&tree, told)),
                sorted(before.names_gone_from(&tree, before.track_ids())),
                "step {step}"
            );
            alloc.prune_retired(&tree);
        }
    }

    #[test]
    fn a_track_that_renders_to_the_same_path_stays() {
        let long = "l".repeat(300);
        let paths = [
            "A/x.flac".to_string(),
            "A/x.flac".to_string(),
            "./B//y.flac".to_string(),
            format!("{long}/{long}.flac"),
        ];
        let all: Vec<(i64, RenderedPath)> =
            (1..).zip(paths.iter().map(|p| p.as_str().into())).collect();
        let tree = VirtualTree::build(&all);
        for (id, path) in &all {
            let leaf = tree.inode_of_track(*id).unwrap();
            assert!(tree.renders_to(leaf, path), "{path}");
            for other in [
                "x.flac",
                "C/A/x.flac",
                "A/x (2).flac",
                "C/x.flac",
                "A/z.flac",
            ] {
                assert!(!tree.renders_to(leaf, other), "{path} and {other}");
            }
        }
    }

    #[test]
    fn apply_changes_rebuilds_topmost_dirty_dir_only() {
        // Two collision-gated removals dirty ROOT and "A". Shallow-first
        // reduction must rebuild ROOT once and skip "A" as covered.
        let before = vec![
            (1, "t.flac".into()),
            (2, "t.flac".into()),
            (10, "A/u.flac".into()),
            (11, "A/u.flac".into()),
        ];
        let after = vec![(2, "t.flac".into()), (11, "A/u.flac".into())];
        assert_apply_matches_build(&before, &after, &[], &[], &[1, 10], 1);
    }

    #[test]
    fn rebuild_subtree_recurses_multi_level_and_prunes_intermediate() {
        // A two-level subtree under the rebuilt dir: the DFS must reach `t.flac`
        // through the intermediate `Sub` dir, and re-inserting only the survivor
        // must prune the now-empty intermediate dir.
        let entries = vec![
            (1, "P/Sub/t.flac".into()),
            (2, "P/Sub/u.flac".into()),
            (3, "P/keep.flac".into()),
        ];
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(&entries, &mut alloc);
        let p = t.lookup(VirtualTree::ROOT, "P").unwrap();
        // Drop both tracks under Sub; rebuild P from the survivors only.
        t.remove_track(1, &mut alloc);
        t.remove_track(2, &mut alloc);
        let new_entries = vec![(3, "P/keep.flac".into())];
        let reference = VirtualTree::build(&new_entries);
        let np: std::collections::HashMap<i64, TrackRenderState> = new_entries
            .iter()
            .map(|&(id, ref p)| (id, trs(p)))
            .collect();
        t.rebuild_subtree(p, &np, &mut alloc).unwrap();
        let p2 = t.lookup(VirtualTree::ROOT, "P").unwrap();
        assert!(
            t.lookup(p2, "Sub").is_none(),
            "empty intermediate dir pruned"
        );
        assert!(t.lookup(p2, "keep.flac").is_some());
        assert_eq!(
            paths_of(&t).keys().collect::<Vec<_>>(),
            paths_of(&reference).keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn equiv_distinguishes_structurally_different_trees() {
        // `build` is deterministic (fresh allocator from the same base), so two
        // builds of identical entries are equiv; different structure is not.
        let a = VirtualTree::build(&[(10, "A/x.flac".into())]);
        let same = VirtualTree::build(&[(10, "A/x.flac".into())]);
        let different = VirtualTree::build(&[(10, "B/x.flac".into())]);
        assert!(a.equiv(&same), "identical builds must be equiv");
        assert!(
            !a.equiv(&different),
            "different structure must not be equiv (guards equiv->true)"
        );
    }

    #[test]
    fn path_of_returns_full_disambiguated_path() {
        let t = VirtualTree::build(&[(10, "A/B/x.flac".into())]);
        let a = t.lookup(VirtualTree::ROOT, "A").unwrap();
        let b = t.lookup(a, "B").unwrap();
        let x = t.lookup(b, "x.flac").unwrap();
        assert_eq!(t.path_of(x), "A/B/x.flac");
        assert_eq!(t.path_of(b), "A/B");
        assert_eq!(t.path_of(VirtualTree::ROOT), "");
    }

    #[test]
    fn deepest_existing_ancestor_walks_existing_rendered_dirs() {
        let t = VirtualTree::build(&[(10, "A/B/x.flac".into())]);
        let a = t.lookup(VirtualTree::ROOT, "A").unwrap();
        let b = t.lookup(a, "B").unwrap();
        // Both A and B exist: the deepest existing dir for a file under A/B is B.
        assert_eq!(t.deepest_existing_ancestor("A/B/new.flac"), b);
        // A exists but Q does not: the walk stops at A.
        assert_eq!(t.deepest_existing_ancestor("A/Q/new.flac"), a);
        // Nothing below root exists along this path.
        assert_eq!(t.deepest_existing_ancestor("Z/new.flac"), VirtualTree::ROOT);
    }

    #[test]
    fn ancestor_in_detects_ancestor_and_self() {
        let t = VirtualTree::build(&[(10, "A/B/x.flac".into())]);
        let a = t.lookup(VirtualTree::ROOT, "A").unwrap();
        let b = t.lookup(a, "B").unwrap();
        let mut set = std::collections::HashSet::new();
        set.insert(a);
        assert!(t.ancestor_in(b, &set), "A is an ancestor of B");
        assert!(
            t.ancestor_in(a, &set),
            "a node is its own ancestor for this check"
        );
        let empty = std::collections::HashSet::new();
        assert!(
            !t.ancestor_in(b, &empty),
            "no ancestor present (guards ancestor_in->false)"
        );
    }

    #[test]
    fn over_long_leaf_truncates_to_255_keeping_extension() {
        let path = RenderedPath::from(format!("{}.flac", "t".repeat(300)));
        let t = VirtualTree::build(&[(10, path)]);
        let mut kids = t.children(VirtualTree::ROOT).unwrap();
        assert_eq!(kids.len(), 1);
        let (name, _) = kids.next().unwrap();
        assert!(name.len() <= 255, "leaf is {} bytes", name.len());
        assert!(
            std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("flac")),
            "extension preserved"
        );
    }

    #[test]
    fn over_long_directory_component_truncates_to_255() {
        let path = RenderedPath::from(format!("{}/Song.flac", "d".repeat(300)));
        let t = VirtualTree::build(&[(10, path)]);
        let dir = t
            .children(VirtualTree::ROOT)
            .unwrap()
            .next()
            .unwrap()
            .0
            .to_owned();
        assert!(dir.len() <= 255, "dir is {} bytes", dir.len());
    }

    #[test]
    fn over_long_component_truncates_on_utf8_boundary() {
        let path = RenderedPath::from(format!("{}.flac", "€".repeat(100)));
        let t = VirtualTree::build(&[(10, path)]);
        let name = t
            .children(VirtualTree::ROOT)
            .unwrap()
            .next()
            .unwrap()
            .0
            .to_owned();
        assert!(name.len() <= 255);
        assert!(
            std::path::Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
        );
    }

    #[test]
    fn colliding_over_long_leaves_stay_distinct_and_within_255() {
        let path = RenderedPath::from(format!("{}.flac", "x".repeat(300)));
        let entries: Vec<(i64, RenderedPath)> = (0..12).map(|i| (i, path.clone())).collect();
        let t = VirtualTree::build(&entries);
        let kids = t.children(VirtualTree::ROOT).unwrap();
        assert_eq!(kids.len(), 12, "all collisions disambiguated distinctly");
        for (name, _) in kids {
            // Each name packs to the full NAME_MAX: the base leaf trims its stem to
            // leave room for `.flac`, and every ` (k)`-disambiguated sibling trims
            // per-rank to land on exactly 255 bytes. Pinning the exact length (not
            // just `<= 255`) guards suffix_candidate's budget arithmetic.
            assert_eq!(name.len(), 255, "{name:?}");
        }
    }

    #[test]
    fn over_long_leaf_with_oversize_extension_truncates_whole_name() {
        // When the extension alone is NAME_MAX-1 bytes there is zero byte budget for
        // any stem, so the leaf falls back to a plain whole-name truncation rather
        // than emitting an empty-stem `.ext`. Guards truncate_component's
        // `budget > 0` filter.
        let path = RenderedPath::from(format!("{}.{}", "s".repeat(300), "e".repeat(254)));
        let t = VirtualTree::build(&[(10, path)]);
        let name = t
            .children(VirtualTree::ROOT)
            .unwrap()
            .next()
            .unwrap()
            .0
            .to_owned();
        assert!(name.len() <= 255, "{} bytes", name.len());
        assert!(
            !name.starts_with('.'),
            "no empty-stem leading dot: {name:?}"
        );
        assert!(
            name.starts_with('s'),
            "whole-name truncation keeps the stem prefix"
        );
    }

    #[test]
    fn over_long_collisions_render_deterministically() {
        let path = RenderedPath::from(format!("{}.flac", "y".repeat(300)));
        let entries: Vec<(i64, RenderedPath)> = (0..5).map(|i| (i, path.clone())).collect();
        let a = VirtualTree::build(&entries);
        let b = VirtualTree::build(&entries);
        let ak: Vec<_> = a
            .children(VirtualTree::ROOT)
            .unwrap()
            .map(|(name, _)| name.to_owned())
            .collect();
        let bk: Vec<_> = b
            .children(VirtualTree::ROOT)
            .unwrap()
            .map(|(name, _)| name.to_owned())
            .collect();
        assert_eq!(ak, bk);
    }

    #[test]
    fn dot_and_dotdot_plain_components_are_dropped() {
        // A plain field rendering to exactly "." or ".." (e.g. an artist tagged ".")
        // must not create a directory that collides with readdir's hardcoded "."/"..".
        let t = VirtualTree::build(&[(10, "./Song.flac".into()), (20, "../Tune.flac".into())]);
        assert!(t.lookup(VirtualTree::ROOT, ".").is_none());
        assert!(t.lookup(VirtualTree::ROOT, "..").is_none());
        // The dropped level collapses; the leaf lands directly under root.
        assert!(t.lookup(VirtualTree::ROOT, "Song.flac").is_some());
        assert!(t.lookup(VirtualTree::ROOT, "Tune.flac").is_some());
    }

    /// Builds a many-album library and re-tags ONE track (renaming its leaf
    /// within its own album dir, no rendered-name collision). The
    /// `apply_changes` rebuild-subtree count for such a change is 0 — it is
    /// handled by remove+insert — and must stay 0 *regardless of library size*.
    /// A regression that over-dirties (rebuilding album subtrees on every change)
    /// would make the count scale with album count, tripping this gate. (This
    /// guards `apply_changes`'s O(changed) contract; it does NOT guard the
    /// facade's choice to call `apply_changes` vs a full `build_with`.)
    fn library(albums: usize) -> Vec<(i64, RenderedPath)> {
        let mut e = Vec::new();
        for a in 0..albums {
            for t in 0..3 {
                let id = i64::try_from(a * 3 + t).unwrap();
                e.push((id, RenderedPath::from(format!("Album{a:04}/t{t}.flac"))));
            }
        }
        e
    }

    fn rebuilds_for_one_retag(albums: usize) -> usize {
        let entries = library(albums);
        let mut alloc = InodeAllocator::new(false);
        let mut t = VirtualTree::build_with(&entries, &mut alloc);
        // Re-tag track id 1 (Album0000/t1.flac) → renamed leaf in the SAME dir.
        let changed_id: i64 = 1;
        let mut new_entries = entries.clone();
        for (id, path) in &mut new_entries {
            if *id == changed_id {
                *path = RenderedPath::from("Album0000/renamed.flac");
            }
        }
        let new_paths: std::collections::HashMap<i64, TrackRenderState> = new_entries
            .iter()
            .map(|&(id, ref p)| (id, trs(p)))
            .collect();
        t.apply_changes(&new_paths, &[changed_id], &[], &[], &mut alloc)
            .unwrap()
    }

    #[test]
    fn apply_changes_rebuild_count_is_size_invariant() {
        const EXPECTED_REBUILDS: usize = 0;
        let small = rebuilds_for_one_retag(43); // 129 tracks
        let large = rebuilds_for_one_retag(683); // 2049 tracks
        assert_eq!(small, EXPECTED_REBUILDS, "small-library rebuild count");
        assert_eq!(
            large, EXPECTED_REBUILDS,
            "large-library rebuild count must not scale with size (O(changed), not O(N))",
        );
    }
}
