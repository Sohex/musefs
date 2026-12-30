//! A library on a drive or a NAS: FAT32, exFAT, NFS and SMB, each mounted by the kernel. File
//! times are coarser there, and on some of them a remount gives every file another inode
//! number. musefs goes by both to tell whether a file has changed, so an untouched file has to
//! play after a remount, and a changed one must not be served as it was.
//!
//! The judges are the bytes that the test wrote, and the kernel's own mounts.
//!
//! It mounts with `sudo`. Samba is one of its own, on a spare port. The NFS export is for this
//! machine only, and is taken back at the end.
#![cfg(target_os = "linux")]

mod common;

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Mounted, make_flac, musefs};
use rusqlite::Connection;

const SONGS: [&str; 5] = ["untouched", "larger", "same size", "in place", "renamed"];
const CHANGED: [&str; 3] = ["larger", "same size", "in place"];
const EIO: i32 = 5;

/// How the library is mounted.
#[derive(Clone, Copy, PartialEq)]
enum On {
    Fat32,
    ExFat,
    /// The version.
    Nfs(&'static str),
    /// Further options.
    Smb(&'static str),
}

/// Run `program` as root.
fn sudo(program: &str) -> Command {
    let mut command = Command::new("sudo");
    command.args(["-n", program]);
    command
}

fn run(command: &mut Command) {
    let out = command
        .output()
        .unwrap_or_else(|e| panic!("{command:?}: {e}"));
    assert!(
        out.status.success(),
        "{command:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The library, on a filesystem of its own.
struct Library {
    on: On,
    // Before the folder, which cannot be removed until Samba has ended.
    samba: Option<Samba>,
    dir: tempfile::TempDir,
    /// The owner that files get where the filesystem keeps none.
    owner: String,
}

impl Library {
    fn new(on: On) -> Library {
        let dir = tempfile::tempdir().unwrap();
        let meta = dir.path().metadata().unwrap();
        for folder in ["mounted", "shared"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
        }
        let mut library = Library {
            on,
            owner: format!("uid={},gid={}", meta.uid(), meta.gid()),
            dir,
            samba: None,
        };
        let image = library.dir.path().join("drive");
        match on {
            On::Fat32 | On::ExFat => {
                let drive = std::fs::File::create(&image).unwrap();
                drive.set_len(64 << 20).unwrap();
                if on == On::Fat32 {
                    run(Command::new("mkfs.vfat").args(["-F", "32"]).arg(&image));
                } else {
                    run(Command::new("mkfs.exfat").arg(&image));
                }
            }
            On::Nfs(_) => {
                // A number of its own, since a tmpfs has none to go by.
                let fsid = meta.ino() & 0x7fff_ffff | 1;
                let options = format!("rw,no_subtree_check,no_root_squash,insecure,fsid={fsid}");
                run(sudo("exportfs")
                    .args(["-o", &options])
                    .arg(library.export()));
            }
            On::Smb(_) => library.samba = Some(Samba::new(library.dir.path(), &library.shared())),
        }
        library.mount();
        library
    }

    /// Where musefs sees it.
    fn path(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("mounted")
    }

    fn shared(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("shared")
    }

    fn export(&self) -> String {
        format!("127.0.0.1:{}", self.shared().display())
    }

    /// Where other programs write to it: on the NAS itself, or on the drive.
    ///
    /// Not through the mount, where NFS 4.2 with Linux 7.0 on both sides can give a file that
    /// was just written another time when the client is done with it, at the latest when it
    /// unmounts. One that was scanned before that is refused until `revalidate`.
    fn written_at(&self) -> PathBuf {
        match self.on {
            On::Fat32 | On::ExFat => self.path(),
            On::Nfs(_) | On::Smb(_) => self.shared(),
        }
    }

    fn mount(&self) {
        let owner = &self.owner;
        let image = self.dir.path().join("drive").display().to_string();
        let (kind, options, source) = match self.on {
            On::Fat32 => ("vfat", format!("loop,{owner}"), image),
            On::ExFat => ("exfat", format!("loop,{owner}"), image),
            On::Nfs(version) => ("nfs", format!("vers={version}"), self.export()),
            On::Smb(more) => {
                let port = self.samba.as_ref().unwrap().port;
                let options = format!("guest,{owner},port={port},{more}");
                ("cifs", options, "//127.0.0.1/music".to_owned())
            }
        };
        run(sudo("mount")
            .args(["-t", kind, "-o", &options, &source])
            .arg(self.path()));
    }

    fn remount(&self) {
        run(sudo("umount").arg(self.path()));
        self.mount();
    }

    /// The inode number of every file.
    fn inodes(&self) -> Vec<u64> {
        let of = |song| self.path().join(format!("{song}.flac")).metadata();
        SONGS.map(|song| of(song).unwrap().ino()).to_vec()
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // Not there, if it is the mounting that failed.
        let _ = sudo("umount").arg("-l").arg(self.path()).output();
        if let On::Nfs(_) = self.on {
            let _ = sudo("exportfs").args(["-u", &self.export()]).output();
        }
    }
}

struct Samba {
    child: Child,
    pid_file: PathBuf,
    port: u16,
}

impl Samba {
    /// Share `folder` as `music` with anyone on this machine. All else it writes is in `dir`.
    fn new(dir: &Path, folder: &Path) -> Samba {
        let state = dir.join("samba");
        std::fs::create_dir(&state).unwrap();
        let user = Command::new("id").arg("-un").output().unwrap().stdout;
        let user = String::from_utf8(user).unwrap();
        // Free now. Should another program take it meanwhile, Samba does not start.
        let port = {
            let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            free.local_addr().unwrap().port()
        };
        let [state_at, folder] = [&state, folder].map(|p| p.display());
        let config = format!(
            "[global]
            interfaces = lo
            bind interfaces only = yes
            smb ports = {port}
            map to guest = Bad User
            load printers = no
            disable spoolss = yes
            private dir = {state_at}
            lock directory = {state_at}
            state directory = {state_at}
            cache directory = {state_at}
            pid directory = {state_at}
            ncalrpc dir = {state_at}/ncalrpc
            log file = {state_at}/log
            [music]
            path = {folder}
            guest ok = yes
            read only = no
            force user = {user}"
        );
        let config_file = state.join("smb.conf");
        std::fs::write(&config_file, config).unwrap();
        // In a process group of its own, as is its default: when it ends, it ends the group.
        let child = sudo("smbd")
            .args(["--foreground", "--configfile"])
            .arg(&config_file)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut samba = Samba {
            child,
            pid_file: state.join("smbd.pid"),
            port,
        };
        let start = Instant::now();
        while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
            let ended = samba.child.try_wait().unwrap();
            assert!(
                ended.is_none() && start.elapsed() < Duration::from_secs(60),
                "no Samba, {ended:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        samba
    }
}

impl Drop for Samba {
    fn drop(&mut self) {
        let state = self.pid_file.parent().unwrap();
        let start = Instant::now();
        // It is root's, and `sudo` ends along with it.
        while !matches!(self.child.try_wait(), Ok(Some(_))) {
            if start.elapsed() < Duration::from_secs(10) {
                // The file is not there yet if Samba is slow to start.
                let _ = sudo("pkill").arg("-F").arg(&self.pid_file).output();
            } else if start.elapsed() < Duration::from_secs(20) {
                // By its command line. The brackets keep this from finding itself.
                let command = format!("{}/smb[.]conf", state.display());
                let _ = sudo("pkill").args(["-KILL", "-f", &command]).output();
            } else {
                eprintln!("Samba does not end: {}", self.child.id());
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Root's too, so the test could not remove its folder.
        let _ = sudo("rm").arg("-rf").arg(state).output();
    }
}

/// Bytes that no other song has.
fn audio(seed: u8, len: usize) -> Vec<u8> {
    let mut state = u32::from(seed) + 1;
    let next = |_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        state.to_le_bytes()[3]
    };
    (0..len).map(next).collect()
}

/// The audio of a FLAC file: what follows the last block of metadata.
fn audio_of(flac: &[u8]) -> &[u8] {
    let mut rest = flac.strip_prefix(b"fLaC").expect("a FLAC file");
    loop {
        let [kind, a, b, c] = *rest.first_chunk().unwrap();
        rest = &rest[4 + u32::from_be_bytes([0, a, b, c]) as usize..];
        if kind & 0x80 != 0 {
            return rest;
        }
    }
}

fn contains(bytes: &[u8], what: &str) -> bool {
    bytes.windows(what.len()).any(|w| w == what.as_bytes())
}

/// Every song that musefs lists, by its title, and its bytes or the error for it.
fn play(store: &Path) -> BTreeMap<String, std::io::Result<Vec<u8>>> {
    let mount = Mounted::new(store, &["--template", "$title"]);
    let played = std::fs::read_dir(mount.path()).unwrap().map(|entry| {
        let path = entry.unwrap().path();
        let title = path.file_stem().unwrap().to_str().unwrap().to_owned();
        (title, std::fs::read(&path))
    });
    played.collect()
}

/// Play all songs. Those in `refused` have to fail, and the rest to have the audio in `songs`
/// and the edited title.
fn check(when: &str, store: &Path, songs: &BTreeMap<&str, Vec<u8>>, refused: &[&str]) {
    let played = play(store);
    let edited: Vec<_> = songs.keys().map(|song| format!("Edited {song}")).collect();
    assert!(played.keys().eq(&edited), "{when}: {:?}", played.keys());
    for ((song, audio), title) in songs.iter().zip(&edited) {
        match &played[title] {
            Err(e) if refused.contains(song) => {
                assert_eq!(e.raw_os_error(), Some(EIO), "{when}: {song}: {e}");
            }
            Err(e) => panic!("{when}: {song} does not play: {e}"),
            Ok(_) if refused.contains(song) => panic!("{when}: {song} is served as it was"),
            Ok(bytes) => {
                assert!(audio_of(bytes) == audio, "{when}: {song}: other audio");
                assert!(
                    contains(bytes, &format!("TITLE={title}")),
                    "{when}: {song}: the edited title is gone"
                );
            }
        }
    }
}

fn play_change_and_remount(on: On) {
    let library = Library::new(on);
    // The store is not on it. That is another matter.
    let elsewhere = tempfile::tempdir().unwrap();
    let store = elsewhere.path().join("library.db");
    let musefs_on_library = |command: &str| {
        run(musefs()
            .arg(command)
            .arg(library.path())
            .arg("--db")
            .arg(&store));
    };

    let at = library.written_at();
    let mut songs = BTreeMap::new();
    for (seed, song) in (0..).zip(SONGS) {
        let audio = audio(seed, 300_000);
        let file = make_flac(&[&format!("TITLE={song}")], &audio);
        std::fs::write(at.join(format!("{song}.flac")), file).unwrap();
        songs.insert(song, audio);
    }
    musefs_on_library("scan");
    let conn = Connection::open(&store).unwrap();
    let edited = conn
        .execute(
            "UPDATE tags SET value = 'Edited ' || value WHERE key = 'title'",
            [],
        )
        .unwrap();
    assert_eq!(edited, SONGS.len());
    let tracks = |when: &str| {
        let n: usize = conn
            .query_row("SELECT count(*) FROM tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, SONGS.len(), "tracks {when}");
    };
    check("before anything", &store, &songs, &[]);

    let inodes = library.inodes();
    library.remount();
    // What makes these the filesystems to test. If it is no longer so, this shows less than
    // it did.
    let renumbers = matches!(on, On::Fat32 | On::ExFat | On::Smb("noserverino"));
    let kept = library.inodes() == inodes;
    assert_eq!(kept, !renumbers, "inode numbers kept over a remount");
    check("after a remount", &store, &songs, &[]);
    musefs_on_library("scan");
    musefs_on_library("revalidate");
    tracks("after a remount and a scan");
    check("after a remount and a scan", &store, &songs, &[]);

    if on == On::Fat32 {
        // A change within the two seconds that its times are coarse by cannot be seen there.
        std::thread::sleep(Duration::from_millis(2100));
    }
    // Longer tags, and for all but one the audio is shorter by as much. With the old layout,
    // some of the tags would be served as audio.

    for (seed, song) in (100..).zip(CHANGED) {
        let path = at.join(format!("{song}.flac"));
        let size = path.metadata().unwrap().len();
        let title = format!("TITLE={song}, from another program");
        let tags = make_flac(&[&title], &[]).len();
        let more = if song == "larger" { 1000 } else { 0 };
        let audio = audio(seed, usize::try_from(size).unwrap() - tags + more);
        let file = make_flac(&[&title], &audio);
        if song == "in place" {
            let old = std::fs::File::options().write(true).open(&path).unwrap();
            old.write_all_at(&file, 0).unwrap();
        } else {
            let new = at.join("new.tmp");
            std::fs::write(&new, file).unwrap();
            std::fs::rename(new, &path).unwrap();
        }
        assert_eq!(path.metadata().unwrap().len(), size + more as u64);
        songs.insert(song, audio);
    }
    std::fs::rename(at.join("renamed.flac"), at.join("other name.flac")).unwrap();
    library.remount();

    musefs_on_library("scan");
    tracks("after changes and a scan");
    check("after changes and a scan", &store, &songs, &CHANGED);
    musefs_on_library("revalidate");
    tracks("after changes and a revalidate");
    check("after changes and a revalidate", &store, &songs, &[]);
    library.remount();
    check("after the last remount", &store, &songs, &[]);
}

macro_rules! filesystems {
    ($($name:ident: $on:expr,)*) => {$(
        #[test]
        #[ignore = "requires sudo, Samba, an NFS server and /dev/fuse; run with: cargo test -p musefs --test library_filesystems -- --ignored"]
        fn $name() {
            play_change_and_remount($on);
        }
    )*};
}

filesystems! {
    a_library_on_fat32: On::Fat32,
    a_library_on_exfat: On::ExFat,
    a_library_on_nfs_4: On::Nfs("4"),
    a_library_on_nfs_3: On::Nfs("3"),
    a_library_on_smb: On::Smb("serverino"),
    a_library_on_smb_that_renumbers_files: On::Smb("noserverino"),
}
