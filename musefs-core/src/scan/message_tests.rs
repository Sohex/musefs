//! What is said of files whose track is not clear. There is often one thing that would settle it, and
//! that is what the message has to name.

use super::moves_tests::wav;
use super::*;
use crate::warn_limit::log_capture::{install, messages_containing};

struct Library {
    dir: tempfile::TempDir,
    db: Db,
}

fn options(change: impl FnOnce(&mut ScanOptions)) -> ScanOptions {
    let mut opts = ScanOptions::default();
    change(&mut opts);
    opts
}

impl Library {
    fn of(songs: &[(&str, u8)]) -> Library {
        install();
        let library = Library {
            dir: tempfile::tempdir().unwrap(),
            db: Db::open_in_memory().unwrap(),
        };
        for (name, song) in songs {
            library.write(name, *song);
        }
        scan_directory_with(&library.db, &library.root(), &ScanOptions::default()).unwrap();
        library
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root().join(name)
    }

    fn write(&self, name: &str, song: u8) {
        std::fs::create_dir_all(self.at(name).parent().unwrap()).unwrap();
        std::fs::write(self.at(name), wav(song)).unwrap();
    }

    /// The new name has the inode number of a file of its own, as from another drive.
    fn copy_away(&self, from: &str, to: &str) {
        std::fs::create_dir_all(self.at(to).parent().unwrap()).unwrap();
        std::fs::copy(self.at(from), self.at(to)).unwrap();
        std::fs::remove_file(self.at(from)).unwrap();
    }

    fn rename(&self, from: &str, to: &str) {
        std::fs::create_dir_all(self.at(to).parent().unwrap()).unwrap();
        std::fs::rename(self.at(from), self.at(to)).unwrap();
    }

    fn link(&self, to: &str, at: &str) {
        std::os::unix::fs::symlink(to, self.at(at)).unwrap();
    }

    /// The messages with the path of `name`.
    fn said_of(&self, name: &str) -> Vec<String> {
        messages_containing(self.at(name).to_str().unwrap())
    }

    /// The one that says why a file is left as it is.
    fn why(&self, name: &str) -> String {
        let mut said = self.said_of(name);
        said.retain(|line| line.contains("is left as it is"));
        assert_eq!(said.len(), 1, "{said:?}");
        said.remove(0)
    }

    fn scan(&self, target: &str, opts: &ScanOptions) -> ScanStats {
        scan_directory_with(&self.db, &self.at(target), opts).unwrap()
    }
}

fn excluding(name: &str, opts: &mut ScanOptions) {
    opts.exclude = Exclusions::new(&[name.into()]).unwrap();
}

#[test]
fn a_file_of_an_excluded_track_waits_for_a_scan_without_that() {
    for (strictness, hint) in [
        (MatchStrictness::Auto, "A scan without that can tell"),
        (
            MatchStrictness::Strict,
            "A scan without that and without `--match strict` can tell",
        ),
    ] {
        let library = Library::of(&[("k.wav", 1), ("out/a.wav", 2)]);
        library.copy_away("out/a.wav", "n.wav");
        let opts = options(|o| {
            excluding("out", o);
            o.strictness = strictness;
        });
        assert_eq!(library.scan("", &opts).failed, 1);
        let why = library.why("n.wav");
        let path = library.at("out/a.wav");
        assert!(
            why.contains(&format!("{}, which `--exclude` leaves out", path.display())),
            "{why}"
        );
        assert!(why.contains(hint), "{why}");
    }
}

/// A name that became a link is one thing, and a folder that did, without the file, another: there
/// the track is as good as gone.
#[test]
fn a_file_of_a_track_behind_a_link_waits_for_that() {
    let library = Library::of(&[("a.wav", 2), ("k.wav", 1)]);
    library.copy_away("a.wav", "n.wav");
    library.link("k.wav", "a.wav");
    assert_eq!(library.scan("", &ScanOptions::default()).failed, 1);
    let why = library.why("n.wav");
    assert!(why.contains("a.wav, which is a link by now"), "{why}");

    let library = Library::of(&[("al/a.wav", 2), ("k.wav", 1)]);
    library.copy_away("al/a.wav", "n.wav");
    std::fs::remove_dir(library.at("al")).unwrap();
    std::fs::create_dir(library.at("other")).unwrap();
    library.link("other", "al");
    assert_eq!(library.scan("", &ScanOptions::default()).failed, 1);
    let why = library.why("n.wav");
    assert!(
        why.contains("it can be that of more than one track"),
        "{why}"
    );
}

/// Of several tracks it names the one that is to be seen to first, whatever they are called.
#[test]
fn the_first_thing_to_see_to_is_what_is_said() {
    // Excluded, before what is behind a link.
    let library = Library::of(&[("a.wav", 2), ("k.wav", 1), ("z/a.wav", 2)]);
    std::fs::remove_file(library.at("z/a.wav")).unwrap();
    library.copy_away("a.wav", "n.wav");
    library.link("k.wav", "a.wav");
    assert_eq!(library.scan("", &options(|o| excluding("z", o))).failed, 1);
    let why = library.why("n.wav");
    assert!(why.contains("z/a.wav, which `--exclude`"), "{why}");

    // And that before what is just not there.
    let library = Library::of(&[("a.wav", 2), ("k.wav", 1), ("z.wav", 2)]);
    std::fs::remove_file(library.at("z.wav")).unwrap();
    library.copy_away("a.wav", "n.wav");
    library.link("k.wav", "z.wav");
    assert_eq!(library.scan("", &ScanOptions::default()).failed, 1);
    let why = library.why("n.wav");
    assert!(why.contains("z.wav, which is a link by now"), "{why}");
}

#[test]
fn a_file_that_cannot_be_read_waits_until_it_can() {
    use std::os::unix::fs::PermissionsExt;
    let library = Library::of(&[("a.wav", 2), ("k.wav", 1)]);
    library.copy_away("a.wav", "n.wav");
    let locked = std::fs::Permissions::from_mode(0o0);
    std::fs::set_permissions(library.at("n.wav"), locked).unwrap();
    if std::fs::File::open(library.at("n.wav")).is_ok() {
        return; // root
    }
    library.scan("", &ScanOptions::default());
    let why = library.why("n.wav");
    assert!(why.contains("it cannot be read, and can be"), "{why}");
}

/// The store has nothing of what was in the file.
#[test]
fn a_file_as_large_as_that_of_an_unknown_track_is_said_to_be() {
    let library = Library::of(&[("a.wav", 2), ("k.wav", 1)]);
    let track = library.db.get_track_by_path(&library.at("a.wav")).unwrap();
    let clear = ChecksumWrite::Clear;
    (library.db)
        .set_track_checksums(track.unwrap().id, clear, clear)
        .unwrap();
    library.copy_away("a.wav", "n.wav");
    assert_eq!(library.scan("", &ScanOptions::default()).failed, 1);
    let why = library.why("n.wav");
    let path = library.at("a.wav");
    assert!(
        why.contains(&format!("it is as large as {}", path.display())),
        "{why}"
    );
}

/// What a prune could not do, it takes `--confirm` for.
#[test]
fn what_would_make_room_for_a_track_is_said() {
    for (prune, flags) in [(false, "--prune`"), (true, "--prune --confirm`")] {
        let library = Library::of(&[("a.wav", 2), ("b.wav", 1), ("k.wav", 3)]);
        library.rename("b.wav", "a.wav");
        // It can be the one that was at `a.wav`.
        library.write("out/x.wav", 4);
        let opts = options(|o| {
            excluding("out", o);
            o.prune = prune;
        });
        revalidate_with(&library.db, &library.root(), &opts).unwrap();
        let why = library.why("a.wav");
        assert!(
            why.contains(&format!("; `musefs revalidate {flags} deletes")),
            "{prune}: {why}"
        );
    }
}

/// The path that a track goes from has another file, which gets none by this scan. It is outside
/// the target, so nobody else says so.
#[test]
fn a_file_outside_the_target_that_loses_its_track_is_told_of() {
    // Another file is there, or one that can be of several.
    for (names, expected) in [
        (
            &[("out/a.wav", 1)][..],
            "is another file now, which has no track",
        ),
        (
            &[("out/a.wav", 1), ("out/b.wav", 2), ("out/c.wav", 2)],
            "has no track now. It may be the file of another one",
        ),
    ] {
        let mut songs = names.to_vec();
        songs.push(("in/k.wav", 3));
        let library = Library::of(&songs);
        library.rename("out/a.wav", "in/n.wav");
        if names.len() == 1 {
            library.write("out/a.wav", 9);
        } else {
            library.copy_away("out/b.wav", "out/a.wav");
            std::fs::remove_file(library.at("out/c.wav")).unwrap();
        }
        assert_eq!(library.scan("in", &ScanOptions::default()).scanned, 1);
        let said = library.said_of("out/a.wav");
        let hits = said.iter().filter(|line| line.contains(expected)).count();
        assert_eq!(hits, 1, "{said:?}");
    }
    // In the target it gets a track, so there is nothing to say.
    let library = Library::of(&[("out/a.wav", 1), ("in/k.wav", 3)]);
    library.rename("out/a.wav", "in/n.wav");
    library.write("out/a.wav", 9);
    assert_eq!(library.scan("", &ScanOptions::default()).scanned, 2);
    let said = library.said_of("out/a.wav");
    assert!(
        !said.iter().any(|line| line.contains("no track")),
        "{said:?}"
    );
}

/// A number that no other test has.
#[test]
fn what_is_excluded_where_links_lead_is_counted() {
    const LINKS: usize = 7;
    let library = Library::of(&[("in/k.wav", 1)]);
    for n in 0..LINKS {
        let name = format!("out/{n}.wav");
        library.write(&name, u8::try_from(n).unwrap() + 2);
        library.link(&format!("../{name}"), &format!("in/{n}.wav"));
    }
    let opts = |name: &str| {
        options(|o| {
            excluding(name, o);
            o.follow_symlinks = true;
        })
    };
    library.scan("in", &opts("nothing"));
    library.scan("in", &opts("out"));
    let said = messages_containing("excluded where links lead to: ");
    let of = |count: usize| {
        let line = format!("excluded where links lead to: {count}");
        said.contains(&line)
    };
    assert!(of(LINKS) && !of(0), "{said:?}");
}

/// A command only looks at what it has to: on a disk at the other end of a network each look takes a
/// while.
fn looks(run: impl FnOnce(&mut ScanOptions)) -> usize {
    let looks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&looks);
    run(&mut ScanOptions {
        progress: Some(ProgressSink::new(move |progress| {
            if matches!(progress, ScanProgress::Looked) {
                seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        })),
        ..ScanOptions::default()
    });
    looks.load(std::sync::atomic::Ordering::Relaxed)
}

/// Its own files are all there, so nothing is to be looked for in the rest of the library.
#[test]
fn a_prune_with_a_new_file_does_not_look_outside_its_target() {
    let library = Library::of(&[("in/k.wav", 1)]);
    let prune = || {
        library.write("in/new.wav", 200);
        looks(|opts| {
            opts.prune = true;
            revalidate_with(&library.db, &library.at("in"), opts).unwrap();
        })
    };
    let alone = prune();
    for n in 0..30 {
        let name = format!("out/{n}.wav");
        library.write(&name, n + 2);
        // Not as large as the new one.
        let long = [wav(n + 2), vec![0; 2]].concat();
        std::fs::write(library.at(&name), long).unwrap();
    }
    library.scan("out", &ScanOptions::default());
    assert_eq!(prune(), alone);
}

/// One file was renamed. The others were only touched, so what is in them is not asked to tell whose
/// they are.
#[test]
fn files_that_were_touched_are_not_read_to_find_another() {
    let songs: Vec<(String, u8)> = (0..30).map(|n| (format!("{n}.wav"), n)).collect();
    let songs: Vec<(&str, u8)> = songs.iter().map(|(name, n)| (name.as_str(), *n)).collect();
    let of = |touched: bool| {
        let library = Library::of(&songs);
        library.rename("0.wav", "new.wav");
        if touched {
            for (name, _) in &songs[1..] {
                let file = std::fs::File::options().write(true).open(library.at(name));
                file.unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
            }
        }
        looks(|opts| {
            let stats = revalidate_with(&library.db, &library.root(), opts).unwrap();
            assert_eq!(stats.moved.len(), 1);
        })
    };
    assert_eq!(of(true), of(false));
}
