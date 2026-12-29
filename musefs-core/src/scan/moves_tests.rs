//! Between the look at the files and the write, anything can happen to either.

use super::moves::{self, Chain, make};
use super::plan::{Makes, Plan};
use super::*;
use crate::warn_limit::log_capture::{self, messages_containing};
use musefs_db::{NewArt, NewTrack, TrackArt};

/// Two songs that have swapped names, a third whose name went to a fourth, and what a
/// search makes of that.
struct Swapped {
    dir: tempfile::TempDir,
    db: Db,
    plan: Plan,
}

/// What a prune of all of `root` makes of these files.
fn plan_of(db: &Db, root: &Path, files: Vec<PathBuf>, opts: &ScanOptions) -> Plan {
    let files = moves::with_stamps(files, opts);
    let targets = library::Targets::one(root, &opts.exclude).unwrap();
    let mut walks = [library::Walk::of(targets.iter().next().unwrap().1, opts).unwrap()];
    let in_all = library::files_of(&targets, &mut walks, &opts.exclude);
    let scope = library::Scope::new(&targets, &in_all, opts);
    let (rows, inodes) = (db.list_tracks().unwrap(), InodeKeeping::default());
    let hidden = &mut moves::Hidden::default();
    let may_go = &mut |track: &musefs_db::Track| {
        matches!(scope.of_track(&track.backing_path), library::Reach::Of(_))
            && hidden.doubt(track, None, opts).is_none()
    };
    Plan::make(rows, files, &scope, Makes::All, opts, &inodes, may_go)
}

pub(super) fn wav(song: u8) -> Vec<u8> {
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
        let files = ["1.wav", "2.wav", "3.wav"].map(|name| root.join(name));
        // The one whose name was taken is in the way until a prune deletes its track.
        let opts = ScanOptions {
            prune: true,
            ..opts
        };
        let plan = plan_of(&db, &root, files.to_vec(), &opts);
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
        let chains: Vec<&Chain> = self.plan.chains.iter().collect();
        let (opts, inodes) = (ScanOptions::default(), InodeKeeping::default());
        let all = make(&self.db, &chains, &opts, &inodes).unwrap();
        let mut made = [false; 2];
        for (chain, was_made) in chains.into_iter().zip(all) {
            made[usize::from(chain.displaced().is_some())] = was_made;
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
        let Here::File(has) = Here::at(&track.backing_path) else {
            panic!("{} has no file", track.backing_path.display());
        };
        assert!(BackingStamp::from_track(&track).matches_live(&has));
    }
}

/// Whatever is not as it was found stops the chain that it is of, whole, and no other.
#[test]
fn a_chain_of_which_something_has_changed_is_not_made() {
    type Change = fn(&Swapped);
    let changes: [(&str, [bool; 2], Change); 8] = [
        ("a file of the ring", [false, true], |world| {
            std::fs::write(world.at("1.wav"), wav(9)).unwrap();
        }),
        ("a file of the ring is gone", [false, true], |world| {
            std::fs::remove_file(world.at("2.wav")).unwrap();
        }),
        ("a track of the ring is gone", [false, true], |world| {
            world.db.delete_track(world.id("1.wav")).unwrap();
        }),
        ("another scan has read its file", [true, false], |world| {
            let track = world.db.get_track(world.id("4.wav")).unwrap().unwrap();
            let read = NewTrack {
                backing_path: track.backing_path,
                format: track.format,
                audio_offset: track.bounds.audio_offset(),
                audio_length: track.bounds.audio_length(),
                backing_size: track.backing_size,
                backing_mtime_ns: track.backing_mtime_ns + 1,
                backing_ctime_ns: track.backing_ctime_ns,
                backing_ino: track.backing_ino,
            };
            world.db.upsert_track(&read).unwrap();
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
    log_capture::install();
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
    // Each of the two is told of.
    let (one, two) = (root.join("1.wav"), root.join("2.wav"));
    let (one, two) = (one.display(), two.display());
    for said in [
        format!("skipping {one}: changed since it was read"),
        format!("kept the track of {two}: its file is {one} now"),
    ] {
        assert!(!messages_containing(&said).is_empty(), "{said}");
    }
    // Then nobody is in between, and it goes through.
    let stats = revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!((stats.pruned, stats.moved.len(), stats.failed), (1, 1, 0));
}

/// More than are written at a time, some of which have changed. Those stay as they are, with the
/// tracks in their way, and all others move.
#[test]
fn of_many_chains_only_those_with_a_change_are_not_made() {
    const SONGS: usize = 2 * BATCH_FILES + 10;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let at = |folder: &str, n: usize| root.join(folder).join(format!("{n:04}.wav"));
    for folder in ["old", "new"] {
        std::fs::create_dir(root.join(folder)).unwrap();
    }
    for n in 0..SONGS {
        let mut song = wav(1);
        let end = song.len() - 2;
        song[end..].copy_from_slice(&u16::try_from(n).unwrap().to_le_bytes());
        std::fs::write(at("old", n), song).unwrap();
    }
    let db = Db::open_in_memory().unwrap();
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    scan_directory_with(&db, &root, &opts).unwrap();
    let before = db.list_tracks().unwrap();
    // Each of the last ones goes to the name of one that is gone.
    let last = SONGS - 5;
    for n in 0..SONGS {
        let to = if n < last {
            at("new", n)
        } else {
            at("old", n - last)
        };
        std::fs::rename(at("old", n), to).unwrap();
    }
    for n in 0..5 {
        std::fs::remove_file(at("new", n)).unwrap();
    }
    let inodes = InodeKeeping::default();
    let files = (5..last).map(|n| at("new", n));
    let files = files.chain((0..5).map(|n| at("old", n))).collect();
    let plan = plan_of(&db, &root, files, &opts);
    let chains: Vec<&Chain> = plan.chains.iter().collect();
    assert_eq!(chains.len(), SONGS - 5);
    let changed = [at("new", 7), at("new", BATCH_FILES), at("old", 3)];
    for path in &changed {
        std::fs::write(path, wav(9)).unwrap();
    }
    let made = make(&db, &chains, &opts, &inodes).unwrap();
    let mut gone = 0;
    for (chain, made) in chains.iter().zip(made) {
        let m = chain.last();
        assert_eq!(made, !changed.contains(&m.to.path), "{:?}", m.to.path);
        let is_at = if made {
            &m.to.path
        } else {
            &m.track.backing_path
        };
        let now = db.get_track(m.track.id).unwrap().unwrap();
        assert_eq!(now.backing_path, *is_at);
        if let Some(displaced) = chain.displaced() {
            assert_eq!(db.get_track(displaced.id).unwrap().is_none(), made);
            gone += usize::from(made);
        }
    }
    assert_eq!(gone, 4);
    assert_eq!(db.list_tracks().unwrap().len(), before.len() - gone);
}

/// By their number, by how much is kept of them, and never none.
#[test]
fn a_batch_of_chains_has_its_limits() {
    let world = Swapped::new();
    let (ring, chain) = (world.plan.chains.iter())
        .partition::<Vec<&Chain>, _>(|c| matches!(c.end, moves::End::First));
    let kept_of = |chain: &Chain| -> u64 {
        let tracks = chain.moves().map(|m| &m.track);
        tracks
            .map(|t| t.backing_size - t.bounds.audio_length())
            .sum()
    };
    let (ring, chain) = (ring[0], chain[0]);
    assert_eq!((ring.len(), chain.len()), (2, 1));
    assert_eq!((kept_of(ring), kept_of(chain)), (88, 44));

    let batch_of = |chains: &[&Chain], max| moves::batch_of(chains, max).get();
    assert_eq!(
        batch_of(&vec![chain; BATCH_FILES + 1], u64::MAX),
        BATCH_FILES
    );
    assert_eq!(
        batch_of(&vec![ring; BATCH_FILES], u64::MAX),
        BATCH_FILES / 2
    );
    assert_eq!(batch_of(&[chain; 3], u64::MAX), 3);
    assert_eq!(batch_of(&[chain; 3], 88), 2);
    assert_eq!(batch_of(&[chain; 3], 131), 2);
    assert_eq!(batch_of(&[chain; 3], 132), 3);
    assert_eq!(batch_of(&[ring; 3], 88), 1);
    // One that is long does not come on top of those before it.
    let mut mixed = vec![chain; BATCH_FILES - 1];
    mixed.push(ring);
    assert_eq!(batch_of(&mixed, u64::MAX), BATCH_FILES - 1);
    assert_eq!(batch_of(&[ring; 3], 0), 1);
}

/// Each answer is that of the item at its place, however many are asked at a time.
#[test]
fn what_is_asked_of_many_comes_back_in_their_order() {
    let items: Vec<u64> = (0..50).collect();
    for jobs in [1, 2, 8] {
        let looks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&looks);
        let opts = ScanOptions {
            jobs,
            progress: Some(ProgressSink::new(move |_| {
                seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            })),
            ..ScanOptions::default()
        };
        let at_once = std::sync::atomic::AtomicUsize::new(0);
        let most = std::sync::atomic::AtomicUsize::new(0);
        let answers = moves::ask_all(&items, &opts, |n| {
            let now = at_once.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            most.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis((50 - n) / 10));
            at_once.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            n * 2
        });
        assert_eq!(answers, items.iter().map(|n| n * 2).collect::<Vec<_>>());
        assert_eq!(looks.load(std::sync::atomic::Ordering::Relaxed), 50);
        let most = most.load(std::sync::atomic::Ordering::SeqCst);
        assert!(most <= jobs && (jobs == 1) == (most == 1), "{jobs}: {most}");
    }
}

/// Of what is read again nothing is taken if it is another file by now.
#[test]
fn a_file_that_is_another_by_now_is_not_read_for_a_move() {
    let world = Swapped::new();
    let (opts, inodes) = (ScanOptions::default(), InodeKeeping::default());
    let planned = world.plan.chains[0].last();
    let of = |change: fn(&mut moves::SongFile)| {
        let mut to = planned.to.clone();
        change(&mut to);
        moves::Move {
            track: planned.track.clone(),
            left_behind: planned.left_behind,
            to,
        }
    };
    let is_read = |m: &moves::Move| moves::read_again(m, &opts, &inodes).is_some();
    assert!(is_read(&of(|_| {})));
    assert!(!is_read(&of(|to| to.stamp.mtime_ns += 1)));
    assert!(!is_read(&of(|to| to.song.fingerprint.push('0'))));
}

/// A link that led to the file of a track has to be one still, and to lead there.
#[test]
fn a_link_is_only_what_it_was_if_it_leads_to_the_same_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (file, link) = (root.join("a.wav"), root.join("link.wav"));
    std::fs::write(&file, wav(1)).unwrap();
    std::fs::write(root.join("b.wav"), wav(2)).unwrap();
    let stamp = BackingStamp::from_metadata(&std::fs::metadata(&file).unwrap());
    let is_as_found =
        |path: &Path| moves::LeftBehind::LinkTo(stamp).is_still_at(path, &mut HashMap::new());
    std::os::unix::fs::symlink("a.wav", &link).unwrap();
    assert!(is_as_found(&link));
    assert!(!is_as_found(&file));
    std::fs::remove_file(&link).unwrap();
    assert!(!is_as_found(&link));
    std::os::unix::fs::symlink("b.wav", &link).unwrap();
    assert!(!is_as_found(&link));
}

/// Only a file as large as that of the track can be it, and none that is not music, or not there.
#[test]
fn what_a_prune_cannot_find_a_file_in_is_a_matter_of_sizes() {
    let world = Swapped::new();
    let track = world.db.list_tracks().unwrap().remove(0);
    let root = world.dir.path().canonicalize().unwrap();
    let size = track.backing_size;
    let opts = ScanOptions::default();
    let folder = |left_out: Vec<PathBuf>, unreadable: Vec<(PathBuf, Option<u64>)>| {
        let mut hidden = moves::Hidden::default();
        (hidden.left_out, hidden.unreadable) = (left_out, unreadable);
        let doubt = hidden.doubt(&track, None, &opts);
        doubt.map(|(_, needs)| needs.folder)
    };
    let unread = root.join("unread.wav");
    for (has, state) in [
        (Some(size), Some(FolderState::Unread)),
        (None, Some(FolderState::Unread)),
        (Some(size + 1), None),
    ] {
        assert_eq!(
            folder(vec![], vec![(unread.clone(), has)]),
            state,
            "{has:?}"
        );
    }

    let left_out = root.join("left out");
    std::fs::create_dir(&left_out).unwrap();
    assert_eq!(folder(vec![root.join("gone.wav")], vec![]), None);
    std::fs::write(left_out.join("cover.jpg"), wav(1)).unwrap();
    std::fs::write(left_out.join("long.wav"), [wav(1), wav(1)].concat()).unwrap();
    assert_eq!(folder(vec![left_out.clone()], vec![]), None);
    std::fs::write(left_out.join("a.wav"), wav(1)).unwrap();
    assert_eq!(folder(vec![left_out], vec![]), Some(FolderState::LeftOut));
}

/// It takes one file that is there, or one of which it is not known that it is gone.
#[test]
fn a_target_is_refused_if_all_of_its_files_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let at = |name: &str| root.join(name);
    std::fs::write(at("a.wav"), wav(1)).unwrap();
    std::os::unix::fs::symlink("a.wav", at("link.wav")).unwrap();
    let refused = |names: &[&str]| {
        let paths: Vec<PathBuf> = names.iter().map(|name| at(name)).collect();
        match refuse_if_all_gone(&root, paths.iter()) {
            Ok(()) => None,
            Err(crate::error::CoreError::LibraryMissing { tracks, .. }) => Some(tracks),
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(refused(&["b.wav", "c.wav", "link.wav"]), Some(3));
    assert_eq!(refused(&["b.wav", "a.wav"]), None);
    assert_eq!(refused(&["link.wav"]), None);
    assert_eq!(refused(&[]), None);
}

/// Someone tags the track of a file that is gone, once the prune has begun. It is kept, and that is
/// said, but not of one that is as it was.
#[test]
fn a_track_that_was_tagged_since_a_prune_began_is_kept() {
    log_capture::install();
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("music"), dir.path().join("musefs.db"));
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let db = Db::open(&store).unwrap();
    let [tagged, gone] = ["1.wav", "2.wav"].map(|name| root.join(name));
    for (path, song) in [(&tagged, 1), (&gone, 2), (&root.join("3.wav"), 3)] {
        std::fs::write(path, wav(song)).unwrap();
    }
    let mut opts = ScanOptions::default();
    scan_directory_with(&db, &root, &opts).unwrap();
    std::fs::remove_file(&tagged).unwrap();
    std::fs::remove_file(&gone).unwrap();
    let path = tagged.clone();
    AFTER_KNOWN_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let other = Db::open(&store).unwrap();
            let track = other.get_track_by_path(&path).unwrap().unwrap();
            let tag = Tag::new("title", "new", 0);
            other.replace_tags(track.id, &[tag]).unwrap();
        }));
    });
    opts.prune = true;
    let stats = revalidate_with(&db, &root, &opts).unwrap();
    AFTER_KNOWN_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(stats.pruned, 1);
    let is_said = |path: &Path| {
        let said = format!("kept {}: its track has changed meanwhile", path.display());
        !messages_containing(&said).is_empty()
    };
    assert!(is_said(&tagged) && !is_said(&gone));
    assert!(db.get_track_by_path(&tagged).unwrap().is_some());
}

/// Its picture goes with the track that another one displaced, also if the target is a file.
#[test]
fn a_prune_of_a_file_deletes_the_pictures_that_no_track_has() {
    let world = Swapped::new();
    let id = world.id("3.wav");
    let art = NewArt {
        data: vec![0xEE; 16],
    };
    let art_id = world.db.upsert_art(&art).unwrap();
    let link = TrackArt {
        art_id,
        picture_type: 3,
        description: String::new(),
        mime: "image/png".to_owned(),
        width: None,
        height: None,
        colors: 0,
        depth: 0,
        ordinal: 0,
    };
    world.db.set_track_art(id, &[link]).unwrap();
    let opts = ScanOptions {
        prune: true,
        ..ScanOptions::default()
    };
    let stats = revalidate_with(&world.db, &world.at("3.wav"), &opts).unwrap();
    assert_eq!((stats.pruned, stats.moved.len()), (1, 1));
    assert!(world.db.get_art(art_id).unwrap().is_none());
}
