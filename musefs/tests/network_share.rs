//! A mount that is shared over NFS or SMB: what a client sees that had listed it, once a song is
//! retagged or added. An NFS client goes by the time of a folder to tell whether the list it has
//! is still good.
//!
//! The judges are what the kernel's clients list and read, and the bytes that the test wrote.
//!
//! It mounts with `sudo`, musefs too, so that `/etc/fuse.conf` does not matter. Samba is one of
//! its own. The NFS export is for this machine only, and is taken back at the end.
#![cfg(target_os = "linux")]

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use common::servers::{Samba, run, sudo};
use common::{make_flac, musefs};
use rusqlite::Connection;

/// How long a client may take. Without the times it kept the old names for over a minute.
const SOON: Duration = Duration::from_secs(20);

#[derive(Clone, Copy)]
enum Over {
    /// The version.
    Nfs(&'static str),
    /// With the setting for the server that the guide gives.
    Smb(&'static str),
}

struct Share {
    over: Over,
    musefs: Child,
    // Before the folder, which cannot be removed until Samba has ended.
    samba: Option<Samba>,
    dir: tempfile::TempDir,
}

impl Share {
    /// Mount `store` with musefs, share that, and mount the share.
    fn new(over: Over, store: &Path) -> Share {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["server", "client"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
        }
        let musefs = sudo(env!("CARGO_BIN_EXE_musefs"))
            .arg("mount")
            .arg(dir.path().join("server"))
            .arg("--db")
            .arg(store)
            .args(["--template", "$artist/$title", "--allow-other"])
            .args(["--poll-interval-ms", "50"])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut share = Share {
            over,
            musefs,
            samba: None,
            dir,
        };
        let device = share.dir.path().metadata().unwrap().dev();
        let start = Instant::now();
        while share.at("server").metadata().unwrap().dev() == device {
            let ended = share.musefs.try_wait().unwrap();
            assert!(
                ended.is_none() && start.elapsed() < Duration::from_secs(60),
                "no mount, {ended:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let owner = share.dir.path().metadata().unwrap();
        let (kind, options, source) = match over {
            Over::Nfs(version) => {
                // A number that no other test has, since a FUSE filesystem has none to go by.
                let fsid = (owner.ino() & 0x7fff_ffff).max(1);
                run(sudo("exportfs")
                    .args([
                        "-o",
                        &format!("ro,no_subtree_check,no_root_squash,insecure,fsid={fsid}"),
                    ])
                    .arg(share.export()));
                ("nfs", format!("vers={version}"), share.export())
            }
            Over::Smb(option) => {
                let samba = Samba::new(share.dir.path(), &share.at("server"), option);
                let options = format!("guest,uid={},port={}", owner.uid(), samba.port);
                share.samba = Some(samba);
                ("cifs", options, "//127.0.0.1/music".to_owned())
            }
        };
        run(sudo("mount")
            .args(["-t", kind, "-o", &options, &source])
            .arg(share.at("client")));
        share
    }

    fn at(&self, side: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(side)
    }

    fn export(&self) -> String {
        format!("127.0.0.1:{}", self.at("server").display())
    }

    /// Wait until `side` lists `wanted`, by asking all the time.
    fn wait_for(&self, side: &str, wanted: &BTreeMap<&str, Vec<&str>>) {
        let start = Instant::now();
        loop {
            let listed = listing(&self.at(side));
            let same = listed.len() == wanted.len()
                && listed
                    .iter()
                    .zip(wanted)
                    .all(|(a, b)| a.0 == b.0 && a.1 == b.1);
            if same {
                return;
            }
            assert!(
                start.elapsed() < SOON,
                "the {side} still lists {listed:?}, not {wanted:?}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        // Not there, if it is the mounting that failed.
        let _ = sudo("umount").arg("-l").arg(self.at("client")).output();
        if let Over::Nfs(_) = self.over {
            let _ = sudo("exportfs").args(["-u", &self.export()]).output();
        }
        // It holds the mount, which musefs ends with.
        self.samba = None;
        let _ = sudo("umount").arg("-l").arg(self.at("server")).output();
        let start = Instant::now();
        while !matches!(self.musefs.try_wait(), Ok(Some(_))) {
            if start.elapsed() > Duration::from_secs(30) {
                eprintln!("musefs does not end: {}", self.musefs.id());
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The folders at `at`, and the songs in each.
fn listing(at: &Path) -> BTreeMap<String, Vec<String>> {
    let names = |at: &Path| {
        let entries = std::fs::read_dir(at).unwrap();
        let name = |e: std::io::Result<std::fs::DirEntry>| e.unwrap().file_name();
        let mut names: Vec<_> = entries.map(|e| name(e).into_string().unwrap()).collect();
        names.sort();
        names
    };
    let songs = |folder: String| {
        let songs = names(&at.join(&folder));
        (folder, songs)
    };
    names(at).into_iter().map(songs).collect()
}

fn a_client_sees_a_retag_and_a_new_song(over: Over) {
    let elsewhere = tempfile::tempdir().unwrap();
    let store = elsewhere.path().join("library.db");
    let music = elsewhere.path().join("music");
    std::fs::create_dir(&music).unwrap();
    let add = |artist: &str, title: &str| {
        let tags = [format!("ARTIST={artist}"), format!("TITLE={title}")];
        let song = make_flac(&tags.each_ref().map(String::as_str), title.as_bytes());
        std::fs::write(music.join(format!("{title}.flac")), song).unwrap();
        run(musefs().arg("scan").arg(&music).arg("--db").arg(&store));
    };
    add("A", "One");
    add("A", "Two");
    add("B", "Three");

    let share = Share::new(over, &store);
    let mut songs = BTreeMap::from([
        ("A", vec!["One.flac", "Two.flac"]),
        ("B", vec!["Three.flac"]),
    ]);
    let time = |folder: &str| {
        let folder = share.at("server").join(folder).metadata().unwrap();
        folder.modified().unwrap()
    };
    share.wait_for("server", &songs);
    share.wait_for("client", &songs);
    let before = ["A", "B"].map(time);

    let conn = Connection::open(&store).unwrap();
    let retag = "UPDATE tags SET value = 'Other' WHERE key = 'title' AND value = 'One'";
    assert_eq!(conn.execute(retag, []).unwrap(), 1);
    songs.insert("A", vec!["Other.flac", "Two.flac"]);
    share.wait_for("server", &songs);
    share.wait_for("client", &songs);
    let played = std::fs::read(share.at("client").join("A/Other.flac")).unwrap();
    assert!(played.ends_with(b"One"), "another song's audio");

    add("A", "Zero");
    songs.insert("A", vec!["Other.flac", "Two.flac", "Zero.flac"]);
    share.wait_for("server", &songs);
    share.wait_for("client", &songs);

    let after = ["A", "B"].map(time);
    assert!(after[0] > before[0], "the folder that changed");
    assert_eq!(after[1], before[1], "the other one");
}

#[test]
#[ignore = "requires sudo, Samba, an NFS server and /dev/fuse; run with: cargo test -p musefs --test network_share -- --ignored"]
fn over_nfs_4_2() {
    a_client_sees_a_retag_and_a_new_song(Over::Nfs("4.2"));
}

#[test]
#[ignore = "requires sudo, Samba, an NFS server and /dev/fuse; run with: cargo test -p musefs --test network_share -- --ignored"]
fn over_nfs_3() {
    a_client_sees_a_retag_and_a_new_song(Over::Nfs("3"));
}

#[test]
#[ignore = "requires sudo, Samba, an NFS server and /dev/fuse; run with: cargo test -p musefs --test network_share -- --ignored"]
fn over_smb_without_directory_leases() {
    a_client_sees_a_retag_and_a_new_song(Over::Smb("smb3 directory leases = no"));
}
