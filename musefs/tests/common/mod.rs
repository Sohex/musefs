//! What the tests that run the binary share. Not every one uses all of it.
#![allow(dead_code)]

#[cfg(target_os = "linux")]
pub mod servers;

use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

pub fn musefs() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_musefs"));
    // No MUSEFS_* should leak in from the developer's shell.
    cmd.env_clear();
    cmd
}

fn flac_block(block_type: u8, body: &[u8], is_last: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.push((if is_last { 0x80 } else { 0 }) | (block_type & 0x7F));
    let len = body.len();
    out.push(u8::try_from((len >> 16) & 0xFF).unwrap());
    out.push(u8::try_from((len >> 8) & 0xFF).unwrap());
    out.push(u8::try_from(len & 0xFF).unwrap());
    out.extend_from_slice(body);
    out
}

fn streaminfo_body() -> Vec<u8> {
    let mut b = vec![
        0x10, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0A, 0xC4, 0x42, 0xF0, 0x00,
        0x00, 0x00, 0x00,
    ];
    b.extend_from_slice(&[0u8; 16]);
    b
}

fn vorbis_comment_body(comments: &[&str]) -> Vec<u8> {
    let vendor = "orig";
    let mut out = Vec::new();
    out.extend_from_slice(&u32::try_from(vendor.len()).unwrap().to_le_bytes());
    out.extend_from_slice(vendor.as_bytes());
    out.extend_from_slice(&u32::try_from(comments.len()).unwrap().to_le_bytes());
    for c in comments {
        out.extend_from_slice(&u32::try_from(c.len()).unwrap().to_le_bytes());
        out.extend_from_slice(c.as_bytes());
    }
    out
}

pub fn make_flac(comments: &[&str], audio: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");
    out.extend_from_slice(&flac_block(0, &streaminfo_body(), false));
    out.extend_from_slice(&flac_block(4, &vorbis_comment_body(comments), true));
    out.extend_from_slice(audio);
    out
}

/// A mount by the binary, unmounted when it is dropped.
pub struct Mounted {
    child: Child,
    dir: tempfile::TempDir,
}

impl Mounted {
    /// Mount `db` with `flags`, and wait until it is there.
    pub fn new(db: &Path, flags: &[&str]) -> Mounted {
        let dir = tempfile::tempdir().unwrap();
        let mut command = musefs();
        // Where `fusermount3` is.
        command.env("PATH", std::env::var_os("PATH").unwrap());
        command.arg("mount").arg(dir.path()).arg("--db").arg(db);
        let mut said = tempfile::tempfile().unwrap();
        command.args(flags).stderr(said.try_clone().unwrap());
        let child = command.spawn().unwrap();
        let mut mounted = Mounted { child, dir };
        let start = Instant::now();
        let before = rustix::fs::stat(mounted.dir.path().parent().unwrap()).unwrap();
        while rustix::fs::stat(mounted.dir.path()).unwrap().st_dev == before.st_dev {
            let ended = mounted.child.try_wait().unwrap();
            if ended.is_some() || start.elapsed() > Duration::from_secs(120) {
                let mut stderr = String::new();
                said.rewind().unwrap();
                said.read_to_string(&mut stderr).unwrap();
                panic!("no mount, {ended:?}: {stderr}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        mounted
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // One that has ended has given up its number, which another process may have by now.
        if self.child.try_wait().is_ok_and(|ended| ended.is_some()) {
            return;
        }
        let pid = rustix::process::Pid::from_child(&self.child);
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        let _ = self.child.wait();
    }
}

/// Everything below `dir`, folders after what is in them.
pub fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            found.extend(walk(&entry.path()));
        }
        found.push(entry.path());
    }
    found
}
