//! [`decide`] on every small library there is, judged by what must never happen.

use std::path::PathBuf;

use super::whose::{Bytes, Fate, FileFact, Plan, Rules, There, TrackFact, decide};

/// One world: at each path perhaps a track, as (inode, bytes), and perhaps a file, by its inode.
type Path = (Option<(Option<u64>, Option<u8>)>, Option<u64>);

/// In the place of a file: the path cannot be looked at.
const OUT_OF_REACH: u64 = 99;

struct World {
    tracks: Vec<TrackFact>,
    files: Vec<FileFact>,
}

fn world(paths: &[Path], bytes: &[Option<u8>]) -> World {
    let (mut tracks, mut files) = (Vec::new(), Vec::new());
    for (n, (track, file)) in paths.iter().enumerate() {
        let path = PathBuf::from(format!("/{n}"));
        let mut there = There::Nothing;
        if *file == Some(OUT_OF_REACH) {
            there = There::Unsure;
        } else if let Some(ino) = file {
            there = There::File(files.len());
            let bytes = bytes[usize::try_from(*ino).unwrap()];
            files.push(FileFact {
                path: path.clone(),
                ino: Some(*ino),
                size: 1,
                bytes: bytes.map_or(Bytes::Unread, |song| Bytes::Known(song.to_string())),
            });
        }
        if let Some((ino, song)) = track {
            tracks.push(TrackFact {
                path,
                ino: *ino,
                size: 1,
                fingerprint: song.map(|song| song.to_string()),
                there,
                looks_same: false,
                untouched: false,
            });
        }
    }
    World { tracks, files }
}

fn plan(world: &World, rules: Rules) -> Plan {
    decide(
        &world.tracks,
        &world.files,
        rules,
        &mut |_, _| true,
        &mut |_| true,
    )
}

/// The same with all in another order: what it says is not to turn on that.
fn reversed(world: &World) -> World {
    let last = world.files.len();
    let mut tracks: Vec<TrackFact> = world.tracks.iter().rev().cloned().collect();
    for track in &mut tracks {
        if let There::File(f) = &mut track.there {
            *f = last - 1 - *f;
        }
    }
    World {
        tracks,
        files: world.files.iter().rev().cloned().collect(),
    }
}

/// What is wrong with a plan, if anything. This goes by the facts, and by who has what in the end.
fn wrong(world: &World, plan: &Plan, rules: Rules) -> Option<String> {
    let World { tracks, files } = world;
    let mut has: Vec<Vec<usize>> = vec![Vec::new(); files.len()];
    let mut holds: Vec<Vec<usize>> = vec![Vec::new(); files.len()];
    // Those whose file it is, though they cannot go there.
    let mut claims: Vec<Vec<usize>> = vec![Vec::new(); files.len()];
    for (n, fate) in plan.iter().enumerate() {
        match (fate, tracks[n].there) {
            (Fate::Moves(f), _) => has[*f].push(n),
            (Fate::Held(f), _) => claims[*f].push(n),
            (Fate::Stays | Fate::Adopts, There::File(f)) => has[f].push(n),
            (Fate::Stays | Fate::Adopts, _) => return Some(format!("{n} has no file")),
            _ => {}
        }
        // Who still has the path in the store.
        if let (There::File(f), false) = (
            tracks[n].there,
            matches!(fate, Fate::Moves(_) | Fate::Displaced),
        ) {
            holds[f].push(n);
        }
    }
    for (f, file) in files.iter().enumerate() {
        if has[f].len() > 1 {
            return Some(format!("two tracks get {}", file.path.display()));
        }
        if let (Some(by), Some(holds)) = (has[f].first(), holds[f].first())
            && by != holds
        {
            return Some(format!("{} has a track already", file.path.display()));
        }
    }
    for (n, fate) in plan.iter().enumerate() {
        let track = &tracks[n];
        let song = |f: usize| match &files[f].bytes {
            Bytes::Known(song) => Some(song.clone()),
            _ => None,
        };
        if let Fate::Moves(f) = fate
            && (song(*f).is_none() || song(*f) != track.fingerprint)
        {
            return Some(format!("{n} goes to other bytes"));
        }
        // No other track that is left without a file has as good a claim to this one.
        if let Fate::Moves(f) = fate {
            if track.there == There::Unsure {
                return Some(format!("{n} may be where it was"));
            }
            let by_inode = |track: &TrackFact| track.ino.is_some() && track.ino == files[*f].ino;
            let rival = tracks.iter().zip(plan).position(|(other, fate)| {
                let is_without = matches!(
                    fate,
                    Fate::Perhaps(_) | Fate::Missing | Fate::Displaced | Fate::Adopts
                );
                is_without
                    && other.fingerprint == track.fingerprint
                    && (by_inode(other) || !by_inode(track))
            });
            if let Some(rival) = rival.filter(|_| !rules.confirmed) {
                return Some(format!("{n} gets what may be the file of {rival}"));
            }
            let unread = (0..files.len()).any(|f| song(f).is_none() && has[f].is_empty());
            if !by_inode(track) && unread {
                return Some(format!(
                    "{n} gets a copy, and its file may be the unread one"
                ));
            }
        }
        // Tags are lost if it is deleted, or its title is given to a file with other bytes.
        let is_lost = match (fate, track.there) {
            (Fate::Displaced, _) => true,
            (Fate::Adopts, There::File(f)) => song(f) != track.fingerprint,
            _ => false,
        };
        if *fate == Fate::Displaced && !rules.prune {
            return Some(format!("{n} is deleted without a prune"));
        }
        if !is_lost || rules.confirmed {
            continue;
        }
        for (f, file) in files.iter().enumerate() {
            let by_inode = track.ino.is_some() && track.ino == file.ino;
            let by_bytes = song(f).is_some() && song(f) == track.fingerprint;
            let not_known = song(f).is_none() || track.fingerprint.is_none();
            let is_own_path = track.there == There::File(f);
            if !(by_inode || by_bytes || not_known && !is_own_path) {
                continue;
            }
            // Unless another track has a claim to it that is at least as good.
            let is_of_another = has[f].iter().chain(&claims[f]).any(|&by| {
                by != n
                    && (!by_inode
                        || tracks[by].ino == file.ino
                        || tracks[by].there == There::File(f))
            });
            if !is_of_another {
                return Some(format!(
                    "{n} is lost, and {} may be its file",
                    file.path.display()
                ));
            }
        }
    }
    // Where each inode number is known, and there once at most, and all can be read, nothing is
    // unclear: each track goes to its file, or is held up on the way there.
    let numbers = |mut all: Vec<Option<u64>>| {
        let count = all.len();
        all.sort_unstable();
        all.dedup();
        all.len() == count && !all.contains(&None)
    };
    if numbers(tracks.iter().map(|t| t.ino).collect())
        && numbers(files.iter().map(|f| f.ino).collect())
    {
        for (n, track) in tracks.iter().enumerate() {
            let its = files.iter().position(|file| file.ino == track.ino);
            if let Some(f) = its
                && !matches!(track.there, There::Unsure)
                && track.there != There::File(f)
                && matches!(&files[f].bytes, Bytes::Known(song) if Some(song) == track.fingerprint.as_ref())
                && !matches!(plan[n], Fate::Moves(to) | Fate::Held(to) if to == f)
            {
                return Some(format!("{n} is not taken to its file"));
            }
        }
    }
    None
}

fn check(paths: &[Path], bytes: &[Option<u8>]) {
    let world = world(paths, bytes);
    let other = reversed(&world);
    for (prune, confirmed) in [(false, false), (true, false), (true, true)] {
        let rules = Rules { prune, confirmed };
        let plan = plan(&world, rules);
        if let Some(wrong) = wrong(&world, &plan, rules) {
            panic!("{wrong}\n{paths:?}\nbytes {bytes:?}\n{rules:?}\n{plan:?}");
        }
        let named = |world: &World, plan: &Plan| {
            let mut all: Vec<_> = (plan.iter().zip(&world.tracks))
                .map(|(fate, track)| {
                    let to = match fate {
                        Fate::Moves(f) | Fate::Held(f) => Some(world.files[*f].path.clone()),
                        _ => None,
                    };
                    (track.path.clone(), std::mem::discriminant(fate), to)
                })
                .collect();
            all.sort_by(|a, b| a.0.cmp(&b.0));
            all
        };
        let turned = decide(
            &other.tracks,
            &other.files,
            rules,
            &mut |_, _| true,
            &mut |_| true,
        );
        assert_eq!(
            named(&world, &plan),
            named(&other, &turned),
            "it turns on the order\n{paths:?}\nbytes {bytes:?}\n{rules:?}"
        );
    }
}

/// Every library with `count` paths, of these.
fn every(count: usize, at_a_path: &[Path], bytes: &[Vec<Option<u8>>]) {
    let total = at_a_path.len().pow(u32::try_from(count).unwrap());
    for bytes in bytes {
        for mut n in 0..total {
            let mut paths = Vec::with_capacity(count);
            for _ in 0..count {
                paths.push(at_a_path[n % at_a_path.len()]);
                n /= at_a_path.len();
            }
            check(&paths, bytes);
        }
    }
}

fn paths_of(inodes: &[Option<u64>], songs: &[Option<u8>], files: u64) -> Vec<Path> {
    let mut tracks = vec![None];
    for ino in inodes {
        tracks.extend(songs.iter().map(|song| Some((*ino, *song))));
    }
    let files: Vec<Option<u64>> = [None, Some(OUT_OF_REACH)]
        .into_iter()
        .chain((0..files).map(Some))
        .collect();
    tracks
        .iter()
        .flat_map(|track| files.iter().map(|file| (*track, *file)))
        .collect()
}

#[test]
fn no_library_of_three_paths_loses_a_track_that_may_have_a_file() {
    let songs = [Some(1), Some(2), None];
    let paths = paths_of(&[Some(0), Some(1), None], &songs, 3);
    let mut bytes = Vec::new();
    for a in songs {
        for b in songs {
            bytes.extend(songs.map(|c| vec![a, b, c]));
        }
    }
    every(3, &paths, &bytes);
}

/// Enough for two hard links that go to the names of two others.
#[test]
fn no_library_of_four_paths_with_one_song_loses_a_track_that_may_have_a_file() {
    let paths = paths_of(&[Some(0), Some(1), None], &[Some(1)], 2);
    every(4, &paths, &[vec![Some(1); 2], vec![Some(1), None]]);
}
