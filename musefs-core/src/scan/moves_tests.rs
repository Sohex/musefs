//! Between the look at the files and the write, anything can happen to either.

use super::moves;
use super::whole::Whole;
use super::*;

/// Two songs that have swapped names, a third whose name went to a fourth, and what a
/// search makes of that.
struct Swapped {
    dir: tempfile::TempDir,
    db: Db,
    plan: std::sync::Arc<Whole>,
}

fn wav(song: u8) -> Vec<u8> {
    let mut wav = b"RIFF\x64\0\0\0WAVEfmt \x10\0\0\0".to_vec();
    wav.extend([1, 0, 1, 0, 0x44, 0xAC, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0]);
    wav.extend(b"data\x40\0\0\0");
    wav.extend([song; 64]);
    wav
}

impl Swapped {
    fn new() -> Swapped {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_in_memory().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for song in 1..=4 {
            std::fs::write(root.join(format!("{song}.wav")), wav(song)).unwrap();
        }
        let opts = ScanOptions::default();
        scan_directory_with(&db, &root, &opts).unwrap();
        let rename =
            |from: &str, to: &str| std::fs::rename(root.join(from), root.join(to)).unwrap();
        rename("1.wav", "parked");
        rename("2.wav", "1.wav");
        rename("parked", "2.wav");
        rename("4.wav", "3.wav");
        let inodes = InodeKeeping::default();
        let files = ["1.wav", "2.wav", "3.wav"].map(|name| root.join(name));
        // The one whose name was taken is in the way until a prune deletes its track.
        let opts = ScanOptions {
            prune: true,
            ..opts
        };
        let hidden = &mut moves::Hidden::default();
        let files = moves::with_stamps(files.to_vec()).collect();
        let targets = &opts.targets;
        let plan = targets.plan(&db, &root, Vec::new(), files, hidden, &opts, &inodes);
        let plan = plan.unwrap();
        assert_eq!(plan.chains.len(), 2);
        Swapped { dir, db, plan }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    /// The songs by the id of their tracks, and the path of each.
    fn stored(&self) -> Vec<(i64, PathBuf)> {
        let tracks = self.db.list_tracks().unwrap();
        tracks.into_iter().map(|t| (t.id, t.backing_path)).collect()
    }

    /// Make all chains, and say which were.
    fn make(&self) -> [bool; 2] {
        let mut made = [false; 2];
        for chain in &self.plan.chains {
            let ring = chain.displaced.is_none();
            made[usize::from(!ring)] = moves::make(
                &self.db,
                chain,
                &ScanOptions::default(),
                &InodeKeeping::default(),
            )
            .unwrap();
        }
        made
    }

    fn id(&self, name: &str) -> i64 {
        let track = self.db.get_track_by_path(&self.at(name)).unwrap();
        track.unwrap().id
    }
}

#[test]
fn a_ring_and_a_chain_are_made() {
    let world = Swapped::new();
    let ids = ["1.wav", "2.wav", "4.wav"].map(|name| world.id(name));
    assert_eq!(world.make(), [true, true]);
    assert_eq!(["2.wav", "1.wav", "3.wav"].map(|name| world.id(name)), ids);
    assert_eq!(world.stored().len(), 3);
    for track in world.db.list_tracks().unwrap() {
        let look = super::survey::look_for(&track, &mut HashMap::new());
        assert_eq!(look, super::survey::Look::Its);
    }
}

/// Whatever is not as it was found stops the chain that it is of, whole, and no other.
#[test]
fn a_chain_of_which_something_has_changed_is_not_made() {
    type Change = fn(&Swapped);
    let changes: [(&str, [bool; 2], Change); 7] = [
        ("a file of the ring", [false, true], |world| {
            std::fs::write(world.at("1.wav"), wav(9)).unwrap();
        }),
        ("a file of the ring is gone", [false, true], |world| {
            std::fs::remove_file(world.at("2.wav")).unwrap();
        }),
        ("a track of the ring is gone", [false, true], |world| {
            world.db.delete_track(world.id("1.wav")).unwrap();
        }),
        ("the file of the chain", [true, false], |world| {
            std::fs::write(world.at("3.wav"), wav(9)).unwrap();
        }),
        ("its old path has a file again", [true, false], |world| {
            std::fs::write(world.at("4.wav"), wav(4)).unwrap();
        }),
        ("the track in its way was tagged", [true, false], |world| {
            let tag = Tag::new("title", "mine", 0);
            world.db.replace_tags(world.id("3.wav"), &[tag]).unwrap();
        }),
        (
            "its track has another file by now",
            [true, false],
            |world| {
                let track = world.db.get_track(world.id("4.wav")).unwrap().unwrap();
                let stamp = BackingStamp::from_track(&track);
                world
                    .db
                    .retarget_track(
                        track.id,
                        &world.at("5.wav"),
                        stamp.size,
                        stamp.mtime_ns,
                        stamp.ctime_ns,
                        stamp.ino,
                        track.bounds.audio_offset(),
                        track.bounds.audio_length(),
                        ChecksumWrite::Keep,
                        ChecksumWrite::Keep,
                    )
                    .unwrap();
            },
        ),
    ];
    for (what, made, change) in changes {
        let world = Swapped::new();
        change(&world);
        let before = world.stored();
        assert_eq!(world.make(), made, "{what}");
        let after = world.stored();
        let same = before.iter().filter(|track| after.contains(track)).count();
        // Of the ring two have moved then, and of the chain one, and one is gone.
        let changed = if made[0] { 2 } else { 0 } + if made[1] { 2 } else { 0 };
        assert_eq!(before.len() - same, changed, "{what}");
    }
}

/// Its tags may be others by now. They go with it.
#[test]
fn a_track_that_was_tagged_meanwhile_still_moves() {
    let world = Swapped::new();
    let id = world.id("1.wav");
    world
        .db
        .replace_tags(id, &[Tag::new("title", "mine", 0)])
        .unwrap();
    assert_eq!(world.make(), [true, true]);
    assert_eq!(world.id("2.wav"), id);
    assert_eq!(world.db.get_tags(id).unwrap()[0].value, "mine");
}

/// A folder above that became a link has other files, whatever they look like.
#[test]
fn a_chain_to_a_folder_that_became_a_link_is_not_made() {
    let world = Swapped::new();
    let root = world.dir.path().canonicalize().unwrap();
    let away = tempfile::tempdir().unwrap();
    let moved = away.path().join("music");
    std::fs::rename(&root, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &root).unwrap();
    let before = world.stored();
    assert_eq!(world.make(), [false, false]);
    assert_eq!(world.stored(), before);
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&moved, &root).unwrap();
}

/// The drive goes just after a track was deleted that was in the way of another. That one is
/// told of, and nothing more is deleted.
#[test]
fn a_drive_that_goes_after_the_moves_loses_no_more_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("music");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_in_memory().unwrap();
    for song in 1..=4 {
        std::fs::write(root.join(format!("{song}.wav")), wav(song)).unwrap();
    }
    let mut opts = ScanOptions::default();
    scan_directory_with(&db, &root, &opts).unwrap();
    std::fs::rename(root.join("2.wav"), root.join("1.wav")).unwrap();
    let gone = root.clone();
    AFTER_MOVES_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            std::fs::remove_dir_all(&gone).unwrap();
            std::fs::create_dir(&gone).unwrap();
        }));
    });
    opts.prune = true;
    let stats = revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!((stats.pruned, stats.moved.len(), stats.kept), (1, 1, 3));
    assert_eq!(db.list_tracks().unwrap().len(), 3);
}

/// Someone tags the track that is in the way, so that is kept. The file of the other is known
/// to be there, which `--confirm` says nothing against.
#[test]
fn a_track_that_is_held_up_outlasts_a_confirmed_prune() {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("music"), dir.path().join("musefs.db"));
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let db = Db::open(&store).unwrap();
    for song in 1..=3 {
        std::fs::write(root.join(format!("{song}.wav")), wav(song)).unwrap();
    }
    let mut opts = ScanOptions::default();
    scan_directory_with(&db, &root, &opts).unwrap();
    std::fs::rename(root.join("2.wav"), root.join("1.wav")).unwrap();
    let in_the_way = root.join("1.wav");
    AFTER_KNOWN_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let other = Db::open(&store).unwrap();
            let track = other.get_track_by_path(&in_the_way).unwrap().unwrap();
            let tag = Tag::new("title", "new", 0);
            other.replace_tags(track.id, &[tag]).unwrap();
        }));
    });
    (opts.prune, opts.prune_confirmed) = (true, true);
    let stats = revalidate_with(&db, &root, &opts).unwrap();
    AFTER_KNOWN_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert_eq!((stats.pruned, stats.raced), (0, 1));
    assert_eq!(db.list_tracks().unwrap().len(), 3);
    // Then nobody is in between, and it goes through.
    let stats = revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!((stats.pruned, stats.moved.len(), stats.failed), (1, 1, 0));
}
