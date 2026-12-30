//! A mount that others use: an ordinary account mounts, and other accounts read.
//!
//! The judges are `cat`, run as each account, and the bytes that the test wrote.
//!
//! It needs `sudo` to become other accounts. Everything runs in namespaces of its own, with a
//! `/etc/fuse.conf` that allows such a mount, so the machine's stays as it is, and the mount goes
//! when the script ends.
#![cfg(target_os = "linux")]

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::Command;

use common::{make_flac, musefs};

/// Mounts as the account `$2`:`$3`, then reads the song as that account, as root and as `nobody`.
/// What each gets goes to files in `$1`. The rest is the command that mounts.
const SCRIPT: &str = r#"
set -eu
dir=$1 uid=$2 gid=$3
shift 3
mount --bind "$dir/fuse.conf" /etc/fuse.conf
as() { setpriv --reuid="$1" --regid="$2" --clear-groups "${@:3}"; }
as "$uid" "$gid" "$@" 2> "$dir/musefs.err" &
for _ in $(seq 600); do
  as "$uid" "$gid" test -e "$dir/mnt/Song.flac" && break
  kill -0 $! || { cat "$dir/musefs.err" >&2; exit 1; }
  sleep 0.1
done
read_as() {
  as "$2" "$3" ls "$dir/mnt" > "$dir/$1.names" 2> "$dir/$1.names.err" || true
  as "$2" "$3" cat "$dir/mnt/Song.flac" > "$dir/$1.song" 2> "$dir/$1.song.err" || true
}
read_as owner "$uid" "$gid"
read_as root 0 0
read_as nobody "$(id -u nobody)" "$(id -g nobody)"
"#;

const NOTHING: (bool, bool) = (false, false);
const LISTS: (bool, bool) = (true, false);
const ALL: (bool, bool) = (true, true);

/// Whether the account that mounted, root and `nobody` can each list the mount, and read the song,
/// when it is mounted with `flags`.
fn let_in(flags: &[&str]) -> [(bool, bool); 3] {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    // Other accounts have to get as far as the mount.
    std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o755)).unwrap();
    let me = dir.path().metadata().unwrap();
    assert_ne!(me.uid(), 0, "an ordinary account has to run this");

    let audio: Vec<u8> = (0..50_000_u32).map(|i| i.to_le_bytes()[0]).collect();
    for folder in ["music", "mnt"] {
        std::fs::create_dir(path(folder)).unwrap();
    }
    let song = make_flac(&["TITLE=Song"], &audio);
    std::fs::write(path("music/1.flac"), song).unwrap();
    std::fs::write(path("fuse.conf"), "user_allow_other\n").unwrap();
    let scan = musefs()
        .arg("scan")
        .arg(path("music"))
        .arg("--db")
        .arg(path("store.db"))
        .output()
        .unwrap();
    assert!(scan.status.success(), "{scan:?}");

    let ran = Command::new("sudo")
        .args(["-n", "unshare", "--mount", "--pid", "--fork"])
        .args(["--mount-proc", "env", "LC_ALL=C"])
        .args(["bash", "-c", SCRIPT, "bash"])
        .arg(dir.path())
        .args([me.uid().to_string(), me.gid().to_string()])
        .args([env!("CARGO_BIN_EXE_musefs"), "mount"])
        .arg(path("mnt"))
        .arg("--db")
        .arg(path("store.db"))
        .args(["--template", "$title"])
        .args(flags)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{flags:?}: {said}");

    // What an account got, or nothing if it was denied.
    let got = |file: String| {
        let bytes = std::fs::read(path(&file)).unwrap();
        let err = std::fs::read_to_string(path(&format!("{file}.err"))).unwrap();
        if err.is_empty() {
            return Some(bytes);
        }
        assert!(
            err.contains("Permission denied"),
            "{flags:?}: {file}: {err}"
        );
        assert!(bytes.is_empty(), "{flags:?}: {file}");
        None
    };
    ["owner", "root", "nobody"].map(|who| {
        let names = got(format!("{who}.names"));
        let song = got(format!("{who}.song"));
        if let Some(names) = &names {
            assert_eq!(names, b"Song.flac\n", "{flags:?}: {who}");
        }
        if let Some(song) = &song {
            assert!(song.ends_with(&audio), "{flags:?}: {who}: other audio");
        }
        (names.is_some(), song.is_some())
    })
}

#[test]
#[ignore = "requires sudo and /dev/fuse; run with: cargo test -p musefs --test shared_mount -- --ignored"]
fn other_accounts_get_in_as_far_as_the_modes_let_them() {
    let with_modes = |file, dir| let_in(&["--allow-other", "--file-mode", file, "--dir-mode", dir]);
    assert_eq!(let_in(&[]), [ALL, NOTHING, NOTHING]);
    assert_eq!(let_in(&["--allow-other"]), [ALL, ALL, ALL]);
    assert_eq!(with_modes("440", "550"), [ALL, ALL, NOTHING]);
    // The folder does not keep `nobody` from the song here, so its own mode has to.
    assert_eq!(with_modes("440", "555"), [ALL, ALL, LISTS]);
}
