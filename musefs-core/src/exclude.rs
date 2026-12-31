//! What a scan or a revalidate is told to leave alone (`--exclude`).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use crate::error::{CoreError, Result};

/// Folders and files to leave alone: what is stored of them stays as it is.
#[derive(Debug, Clone, Default)]
pub struct Exclusions(Vec<Exclusion>);

#[derive(Debug, Clone)]
struct Exclusion {
    /// As it was given.
    given: PathBuf,
    what: What,
}

#[derive(Debug, Clone)]
enum What {
    /// Everything of this name, at any depth below the target.
    Name(Vec<Character>),
    /// This one, as [`resolve`] has it.
    Path(Vec<PathBuf>),
}

impl Exclusions {
    /// Each of `given` is a name, with `*` for any number of characters and `?` for one, or
    /// a path if it has a slash in it other than at its end. A path is taken as it is, from
    /// the current folder.
    pub fn new(given: &[PathBuf]) -> Result<Self> {
        given
            .iter()
            .map(|given| Exclusion::new(given))
            .collect::<Result<_>>()
            .map(Self)
    }

    /// Say so of each path that is not there: it may be mistyped, or its drive not mounted.
    pub fn warn_of_missing(&self) {
        for exclusion in &self.0 {
            if let What::Path(paths) = &exclusion.what
                && let Some(path) = paths.last()
                && std::fs::symlink_metadata(path).is_err()
            {
                log::warn!(
                    "--exclude {}: there is no {} at the moment",
                    exclusion.given.display(),
                    path.display()
                );
            }
        }
    }

    /// Which of them leaves out `path`, as an index, of a walk of `root`. `path` can lie
    /// elsewhere, behind a link. Then its folders are nobody's choice, and only its own name
    /// counts.
    pub(crate) fn find(&self, path: &Path, root: &Path) -> Option<usize> {
        if self.0.is_empty() {
            return None;
        }
        let own_name = || path.file_name().map_or(Path::new(""), Path::new);
        let below = path.strip_prefix(root).unwrap_or_else(|_| own_name());
        let names: Vec<Vec<Character>> = below.iter().map(characters).collect();
        self.0.iter().position(|exclusion| match &exclusion.what {
            What::Name(pattern) => names.iter().any(|name| matches(pattern, name)),
            What::Path(excluded) => excluded.iter().any(|excluded| path.starts_with(excluded)),
        })
    }

    /// Whether the track of `path`, which is anywhere in the store, is to stay as it is in a
    /// scan of `root`. Of the folders above it, those that are above `root` too do not count.
    pub(crate) fn protects(&self, path: &Path, root: &Path) -> bool {
        let shared = path.ancestors().find(|folder| root.starts_with(folder));
        self.find(path, shared.unwrap_or(root)).is_some()
    }

    /// Refuse a target that is left out, as it is given or as what it leads to. A scan does so
    /// itself. This is to know it of several before the first is read.
    pub fn check(&self, target: &Path) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        self.check_name(target)?;
        // Why one cannot be resolved is for its scan to say.
        std::fs::canonicalize(target).map_or(Ok(()), |real| self.check_target(&real, &real))
    }

    /// [`Exclusions::check`] for each of `targets`, and refuse one inside another that leaves
    /// it out. In a pass of its own it would be read after all, since what is above a target
    /// does not count for that.
    pub fn check_all(&self, targets: &[PathBuf]) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        for target in targets {
            self.check(target)?;
        }
        let real: HashSet<PathBuf> = targets
            .iter()
            .filter_map(|target| std::fs::canonicalize(target).ok())
            .collect();
        // By each path that leads there, not only the last: what is left out can be a link,
        // and then the target lies elsewhere, under none of the names on the way.
        for target in targets {
            for path in resolve(target).ok().flatten().unwrap_or_default() {
                for root in path.ancestors().filter(|&above| real.contains(above)) {
                    self.check_target(&path, root)?;
                }
            }
        }
        Ok(())
    }

    /// Refuse a target whose own name, as it is given, is left out. It may be a link, and then
    /// the file or folder that it leads to is of another name.
    pub(crate) fn check_name(&self, target: &Path) -> Result<()> {
        let name = target.file_name().map(Path::new);
        name.map_or(Ok(()), |name| {
            self.refuse(target, self.find(name, Path::new("")))
        })
    }

    /// Refuse a target that is left out, which cannot be what is meant.
    pub(crate) fn check_target(&self, target: &Path, root: &Path) -> Result<()> {
        // The name of the root itself counts for this.
        let above = root.parent().filter(|_| target == root).unwrap_or(root);
        self.refuse(target, self.find(target, above))
    }

    fn refuse(&self, target: &Path, by: Option<usize>) -> Result<()> {
        by.map_or(Ok(()), |n| {
            Err(CoreError::ExcludedTarget {
                target: target.to_path_buf(),
                exclude: self.0[n].given.clone(),
            })
        })
    }

    /// How much each of them left out, by its index. `None` when there are none.
    pub(crate) fn summary(&self, counts: &[u64]) -> Option<String> {
        let each = self.0.iter().zip(counts);
        let each: Vec<String> = each
            .map(|(exclusion, count)| format!("{}={count}", exclusion.given.display()))
            .collect();
        (!each.is_empty()).then(|| format!("excluded {}", each.join(", ")))
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

impl Exclusion {
    fn new(given: &Path) -> Result<Self> {
        let invalid = || CoreError::InvalidExclusion {
            exclude: given.to_path_buf(),
        };
        // `name/` is how a shell completes it, and other programs write it.
        let bytes = given.as_os_str().as_bytes();
        let end = bytes.iter().rposition(|b| *b != b'/').ok_or_else(invalid)?;
        let trimmed = &bytes[..=end];
        let name = Path::new(OsStr::from_bytes(trimmed))
            .file_name()
            .ok_or_else(invalid)?;
        let what = if trimmed.contains(&b'/') {
            let path = resolve(given).map_err(|e| {
                let said = format!("cannot tell where --exclude {} is: {e}", given.display());
                std::io::Error::new(e.kind(), said)
            })?;
            What::Path(path.ok_or_else(invalid)?)
        } else {
            // `.` and `..` have no name.
            What::Name(characters(name))
        };
        Ok(Self {
            given: given.to_path_buf(),
            what,
        })
    }
}

/// `path` with the links in it followed, whether or not it is there: the drive it is on may
/// not be, and what is stored of it is to be left alone all the same. In front of that, each
/// path on the way there that is a link by now: what is stored can be of a folder that was
/// there before the link. `None` if the links go round in a circle.
fn resolve(path: &Path) -> std::io::Result<Option<Vec<PathBuf>>> {
    let mut found = Vec::new();
    let mut resolved = PathBuf::from("/");
    let mut ahead = vec![std::path::absolute(path)?];
    let mut links = 0..MOST_LINKS;
    while let Some(path) = ahead.pop() {
        let mut parts = path.components();
        let Some(part) = parts.next() else {
            continue;
        };
        ahead.push(parts.as_path().to_path_buf());
        match part {
            Component::Normal(name) => {
                let next = resolved.join(name);
                match std::fs::read_link(&next) {
                    Ok(target) => {
                        if links.next().is_none() {
                            return Ok(None);
                        }
                        // What is ahead of it is in the order it comes in, from the end.
                        let folder = std::fs::canonicalize(&resolved).unwrap_or(resolved.clone());
                        let link = folder.join(name);
                        let rest = ahead.iter().rev().flat_map(|path| path.components());
                        found.push(link.components().chain(rest).collect());
                        ahead.push(target);
                    }
                    // There, and no link; or not there.
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::InvalidInput
                                | ErrorKind::NotFound
                                | ErrorKind::NotADirectory
                        ) =>
                    {
                        resolved = next;
                    }
                    // It may be a link to anywhere.
                    Err(e) => return Err(e),
                }
            }
            Component::ParentDir => {
                resolved.pop();
            }
            Component::RootDir => resolved = PathBuf::from("/"),
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    // As far as it is there, by the names it has on the disk: the case can differ.
    for there in resolved.ancestors() {
        if let Ok(named) = std::fs::canonicalize(there) {
            let rest = resolved.strip_prefix(there).unwrap_or(Path::new(""));
            resolved = named.components().chain(rest.components()).collect();
            break;
        }
    }
    found.push(resolved);
    Ok(Some(found))
}

/// As many as Linux follows.
const MOST_LINKS: u32 = 40;

/// A character of a name, or a byte that is part of none.
type Character = std::result::Result<char, u8>;

fn characters(name: &OsStr) -> Vec<Character> {
    let chunks = name.as_bytes().utf8_chunks();
    chunks
        .flat_map(|chunk| {
            let bytes = chunk.invalid().iter().map(|b| Err(*b));
            chunk.valid().chars().map(Ok).chain(bytes)
        })
        .collect()
}

fn matches(pattern: &[Character], name: &[Character]) -> bool {
    // After each part of the pattern: whether it can end before each character of the name.
    let mut ends = vec![false; name.len() + 1];
    ends[0] = true;
    for part in pattern {
        if *part == Ok('*') {
            let first = ends.iter().position(|end| *end).unwrap_or(ends.len());
            ends[first..].fill(true);
        } else {
            let fits = |c: &Character| *part == Ok('?') || part == c;
            let next = ends.iter().zip(name).map(|(end, c)| *end && fits(c));
            ends = std::iter::once(false).chain(next).collect();
        }
    }
    ends[name.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn excludes(given: &str, path: &str) -> bool {
        let exclusions = Exclusions::new(&[given.into()]).unwrap();
        exclusions
            .find(Path::new(path), Path::new("/no/music"))
            .is_some()
    }

    #[test]
    fn a_name_counts_at_any_depth_below_the_target() {
        for (given, path, wanted) in [
            ("lost+found", "/no/music/lost+found", true),
            ("lost+found", "/no/music/a/lost+found/b.flac", true),
            ("lost+found/", "/no/music/lost+found", true),
            ("lost+found", "/no/music/lost", false),
            ("lost+found", "/no/music/lost+found 2", false),
            ("Lost+Found", "/no/music/lost+found", false),
            (".Trash-*", "/no/music/.Trash-1000/a.flac", true),
            (".Trash-*", "/no/music/.Trash-", true),
            (".Trash-*", "/no/music/a.Trash-1000", false),
            ("*.wav", "/no/music/a/b.wav", true),
            ("*.wav", "/no/music/a/b.wave", false),
            ("a*b*c", "/no/music/a-b-b-c", true),
            ("a*b*c", "/no/music/a-c-b", false),
            ("**", "/no/music/x", true),
            ("?", "/no/music/\u{e9}", true),
            ("?", "/no/music/ab", false),
            ("??", "/no/music/a", false),
            ("[ab]", "/no/music/a", false),
            ("[ab]", "/no/music/[ab]", true),
            // Not the folders above the target, which was asked for.
            ("no", "/no/music/a.flac", false),
            ("music", "/no/music/a.flac", false),
            // Behind a link: only its own name.
            ("srv", "/srv/other/a.flac", false),
            ("other", "/srv/other", true),
        ] {
            assert_eq!(excludes(given, path), wanted, "{given} {path}");
        }
    }

    #[test]
    fn a_byte_that_is_no_character_is_only_itself() {
        let name = |bytes: &'static [u8]| PathBuf::from(OsStr::from_bytes(bytes));
        let exclusions = Exclusions::new(&[name(b"a\xff")]).unwrap();
        let root = Path::new("/m");
        assert!(exclusions.find(&root.join(name(b"a\xff")), root).is_some());
        assert!(exclusions.find(&root.join(name(b"a\xfe")), root).is_none());
        assert!(exclusions.find(&root.join("a\u{fffd}"), root).is_none());
    }

    #[test]
    fn a_path_is_resolved_whether_or_not_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("music/new")).unwrap();
        symlink("music", root.join("link")).unwrap();
        for (given, path, wanted) in [
            ("link/new", "music/new", true),
            ("link/new/", "music/new/a.flac", true),
            ("link/new", "music/newer", false),
            ("link/new", "music/a/new", false),
            ("link/gone/deep", "music/gone/deep/a.flac", true),
            ("link/gone/deep", "music/gone/a.flac", false),
            ("music/n*", "music/new", false),
        ] {
            let exclusions = Exclusions::new(&[root.join(given)]).unwrap();
            let found = exclusions.find(&root.join(path), &root.join("music"));
            assert_eq!(found.is_some(), wanted, "{given} {path}");
        }
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert!(excludes("./src", here.join("src/lib.rs").to_str().unwrap()));
    }

    /// As when the drive that a link leads to is not mounted. What is stored of it goes by
    /// where it leads.
    #[test]
    fn a_link_that_leads_nowhere_is_followed_all_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("music")).unwrap();
        for (target, link) in [
            (root.join("music/usb"), "absolute"),
            ("music/usb".into(), "relative"),
            ("../music/usb".into(), "music/up"),
            ("absolute/".into(), "twice"),
            ("music/gone/../usb".into(), "back"),
        ] {
            symlink(target, root.join(link)).unwrap();
            let exclusions = Exclusions::new(&[root.join(link).join("private")]).unwrap();
            let found = |path| exclusions.find(&root.join(path), &root.join("music"));
            assert!(found("music/usb/private/a.flac").is_some(), "{link}");
            assert!(found("music/usb/a.flac").is_none(), "{link}");
            let exclusions = Exclusions::new(&[root.join(link)]).unwrap();
            let found = |path| exclusions.find(&root.join(path), &root.join("music"));
            assert!(found("music/usb/a.flac").is_some(), "{link}");
        }
        // Without a link, too.
        let exclusions = Exclusions::new(&[root.join("music/gone/../usb/./x")]).unwrap();
        let found = exclusions.find(&root.join("music/usb/x"), &root);
        assert!(found.is_some());

        symlink("b", root.join("a")).unwrap();
        symlink("a", root.join("b")).unwrap();
        assert!(Exclusions::new(&[root.join("a/x")]).is_err());
    }

    /// It may be a link, and what is stored of where it leads would go unprotected.
    #[test]
    fn a_path_that_may_not_be_looked_at_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        symlink("/no/music", locked.join("link")).unwrap();
        let mode = |mode| std::fs::set_permissions(&locked, PermissionsExt::from_mode(mode));
        mode(0o000).unwrap();
        let through = Exclusions::new(&[locked.join("link/x")]);
        let itself = Exclusions::new(std::slice::from_ref(&locked));
        let as_root = std::fs::read_dir(&locked).is_ok();
        mode(0o755).unwrap();
        assert!(itself.is_ok());
        if as_root {
            eprintln!("skipping the rest: permissions are not enforced");
            return;
        }
        let said = through.unwrap_err().to_string();
        assert!(
            said.contains("--exclude") && said.contains("link/x"),
            "{said}"
        );
        assert!(said.contains("ermission denied"), "{said}");
        // What is no folder has nothing below it, and that is known.
        std::fs::write(dir.path().join("file"), "").unwrap();
        assert!(Exclusions::new(&[dir.path().join("file/x")]).is_ok());
    }

    #[test]
    fn what_names_nothing_is_refused() {
        for given in ["", "/", "//", ".", "..", "a/..", "../"] {
            let refused = Exclusions::new(&[given.into()]).unwrap_err();
            assert!(
                refused.to_string().contains("--exclude"),
                "{given}: {refused}"
            );
        }
    }

    #[test]
    fn a_target_that_is_left_out_is_refused() {
        let root = Path::new("/no/music");
        let exclusions = Exclusions::new(&["/no/music/x".into(), "y".into()]).unwrap();
        for (target, wanted) in [
            ("/no/music", true),
            ("/no/music/x/z", false),
            ("/no/music/y", false),
        ] {
            assert_eq!(
                exclusions.check_target(Path::new(target), root).is_ok(),
                wanted,
                "{target}"
            );
        }
        assert_eq!(
            exclusions.summary(&[0, 2]).unwrap(),
            "excluded /no/music/x=0, y=2"
        );
        assert!(Exclusions::default().summary(&[]).is_none());
    }

    #[test]
    fn a_track_beside_the_target_is_protected_by_the_folders_they_do_not_share() {
        let root = Path::new("/mnt/usb/music");
        for (given, path, wanted) in [
            ("new", "/mnt/usb/music/new/a.flac", true),
            ("new", "/mnt/usb/new/a.flac", true),
            ("/mnt/usb/new", "/mnt/usb/new/a.flac", true),
            ("/mnt/usb/new", "/mnt/usb/newer/a.flac", false),
            ("srv", "/srv/a.flac", true),
            // The target has these above it as well.
            ("usb", "/mnt/usb/music/a.flac", false),
            ("usb", "/mnt/usb/other/a.flac", false),
            ("music", "/mnt/usb/music/a.flac", false),
        ] {
            let exclusions = Exclusions::new(&[given.into()]).unwrap();
            assert_eq!(
                exclusions.protects(Path::new(path), root),
                wanted,
                "{given} {path}"
            );
        }
    }

    #[test]
    fn the_name_of_the_target_itself_counts_when_it_is_the_target() {
        let exclusions = Exclusions::new(&["music".into()]).unwrap();
        let [root, below] = ["/no/music", "/no/music/a"].map(Path::new);
        assert!(exclusions.check_target(root, root).is_err());
        assert!(exclusions.check_target(below, root).is_ok());
    }

    /// What is stored can be of a folder that a link has taken the place of since.
    #[test]
    fn a_path_with_links_in_it_is_left_out_by_each_name_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for folder in ["music", "drive/usb", "other"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        symlink("../drive/usb", root.join("music/usb")).unwrap();
        symlink(root.join("other"), root.join("drive/usb/deep")).unwrap();
        symlink("music", root.join("m")).unwrap();
        for (given, left_out, not) in [
            (
                "music/usb",
                &["music/usb/a", "drive/usb/a"][..],
                &["music/a", "drive/a", "other/a"][..],
            ),
            ("m/usb", &["music/usb/a", "drive/usb/a"], &["music/a"]),
            (
                "m/usb/deep/x",
                &["music/usb/deep/x", "drive/usb/deep/x/a", "other/x"],
                &["music/usb/a", "drive/usb/deep/a", "other/a"],
            ),
            (
                "m/usb/gone",
                &["music/usb/gone", "drive/usb/gone"],
                &["music/usb/a"],
            ),
        ] {
            let exclusions = Exclusions::new(&[root.join(given)]).unwrap();
            for (paths, wanted) in [(left_out, true), (not, false)] {
                for path in paths {
                    let found = exclusions.protects(&root.join(path), &root.join("music"));
                    assert_eq!(found, wanted, "{given}: {path}");
                }
            }
        }
    }

    #[test]
    fn a_link_that_is_left_out_by_its_own_name_is_no_target() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("skip.flac");
        std::fs::write(dir.path().join("a.flac"), "").unwrap();
        symlink("a.flac", &link).unwrap();
        let db = musefs_db::Db::open_in_memory().unwrap();
        let opts = crate::ScanOptions {
            exclude: Exclusions::new(&["skip.*".into()]).unwrap(),
            ..Default::default()
        };
        let refused = [
            crate::scan_directory_with(&db, &link, &opts).err(),
            crate::revalidate_with(&db, &link, &opts).err(),
        ];
        for refused in refused {
            let said = refused.unwrap().to_string();
            assert!(said.contains("skip.flac is a target"), "{said}");
        }
        let file = dir.path().join("a.flac");
        assert!(crate::scan_directory_with(&db, &file, &opts).is_ok());

        for (exclude, target, wanted) in [
            ("skip.*", &link, false),
            ("a.*", &link, false),
            ("skip.*", &file, true),
            ("skip.*", &dir.path().join("gone"), true),
        ] {
            let exclusions = Exclusions::new(&[exclude.into()]).unwrap();
            assert_eq!(exclusions.check(target).is_ok(), wanted, "{exclude}");
        }
    }

    #[test]
    fn a_path_that_is_not_there_is_said_to_be_missing() {
        crate::warn_limit::log_capture::install();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("there")).unwrap();
        let given = ["there", "not-there"].map(|name| dir.path().join(name));
        Exclusions::new(&given).unwrap().warn_of_missing();
        let named = dir.path().to_str().unwrap();
        let said = crate::warn_limit::log_capture::messages_containing(named);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("not-there"), "{said:?}");
    }

    /// A target inside another that leaves it out, by way of a link or not, in either order.
    #[test]
    fn a_target_that_another_leaves_out_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("music");
        let album = root.join("incoming/album");
        std::fs::create_dir_all(&album).unwrap();
        let link = dir.path().join("favorites");
        std::os::unix::fs::symlink(&album, &link).unwrap();
        // Left out as a link, which leads to a folder of another name.
        let drive = dir.path().join("drive/2");
        std::fs::create_dir_all(&drive).unwrap();
        std::fs::create_dir(root.join("more")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("drive"), root.join("more/incoming")).unwrap();
        let behind = root.join("more/incoming/2");
        let to_behind = dir.path().join("new");
        std::os::unix::fs::symlink(&behind, &to_behind).unwrap();
        let by_name = Exclusions::new(&["incoming".into()]).unwrap();
        for inner in [&behind, &to_behind, &root.join("../music/more/incoming/2")] {
            for targets in [[root.clone(), inner.clone()], [inner.clone(), root.clone()]] {
                let err = by_name.check_all(&targets).unwrap_err();
                assert!(matches!(err, CoreError::ExcludedTarget { .. }), "{err:?}");
            }
            by_name.check_all(std::slice::from_ref(inner)).unwrap();
        }
        for exclude in [PathBuf::from("incoming"), root.join("incoming")] {
            let by_path = exclude.is_absolute();
            let exclusions = Exclusions::new(&[exclude]).unwrap();
            for inner in [&album, &link] {
                for targets in [[root.clone(), inner.clone()], [inner.clone(), root.clone()]] {
                    let err = exclusions.check_all(&targets).unwrap_err();
                    assert!(matches!(err, CoreError::ExcludedTarget { .. }), "{err:?}");
                }
                // By itself, what is above it does not count for a name.
                assert_eq!(
                    exclusions.check_all(std::slice::from_ref(inner)).is_err(),
                    by_path
                );
            }
            exclusions.check_all(std::slice::from_ref(&root)).unwrap();
        }
        let other = Exclusions::new(&["other".into()]).unwrap();
        other.check_all(&[root, album, link]).unwrap();
    }
}
