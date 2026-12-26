//! What a scan or a revalidate is told to leave alone (`--exclude`).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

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
    /// This one, resolved.
    Path(PathBuf),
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
            if let What::Path(path) = &exclusion.what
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
            What::Path(excluded) => path.starts_with(excluded),
        })
    }

    /// Whether the track of `path`, which is anywhere in the store, is to stay as it is in a
    /// scan of `root`. Of the folders above it, those that are above `root` too do not count.
    pub(crate) fn protects(&self, path: &Path, root: &Path) -> bool {
        let shared = path.ancestors().find(|folder| root.starts_with(folder));
        self.find(path, shared.unwrap_or(root)).is_some()
    }

    /// Refuse a target that is left out, which cannot be what is meant.
    pub(crate) fn check_target(&self, target: &Path, root: &Path) -> Result<()> {
        // The name of the root itself counts for this.
        let above = root.parent().filter(|_| target == root).unwrap_or(root);
        self.find(target, above).map_or(Ok(()), |n| {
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
            What::Path(resolve(given)?)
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

/// `path` with the links in it followed, as far as it is there: the drive it is on may not
/// be, and what is stored of it is to be left alone all the same.
fn resolve(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    for there in path.ancestors() {
        if let Ok(resolved) = std::fs::canonicalize(there) {
            let rest = path.strip_prefix(there).unwrap_or(Path::new(""));
            return Ok(if rest == Path::new("") {
                resolved
            } else {
                resolved.join(rest)
            });
        }
    }
    Ok(path)
}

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
}
