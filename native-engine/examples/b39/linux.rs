//! Linux-only reference adapter. Private test directory, exclusive flock.
//! Atomic CURRENT replacement; old and orphan generations retained.
use super::{
    paged,
    protocol::{Publication, State, MAX_COMMITS, MAX_HISTORY},
};
use sedravasql_native_engine::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
const MAX_ARTIFACTS: usize = 128;
const MAX_IMAGE: u64 = 4 * 1024 * 1024;
const MAX_HEAD: usize = 4096;
fn bad() -> Error {
    Error::Invalid("B39a: invalid publication")
}
fn digest(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}
fn private_dir(p: &Path) -> Result<()> {
    let m = fs::symlink_metadata(p)?;
    if !m.is_dir() || m.permissions().mode() & 0o077 != 0 {
        return Err(bad());
    }
    Ok(())
}
fn regular(p: &Path) -> Result<fs::Metadata> {
    let m = fs::symlink_metadata(p)?;
    if !m.is_file() || m.nlink() != 1 || m.permissions().mode() & 0o077 != 0 {
        return Err(bad());
    }
    Ok(m)
}
fn checked_open(p: &Path) -> Result<File> {
    let a = regular(p)?;
    let f = File::open(p)?;
    let b = f.metadata()?;
    if (a.dev(), a.ino(), a.len()) != (b.dev(), b.ino(), b.len()) {
        return Err(bad());
    }
    Ok(f)
}
fn bounded(p: &Path, limit: usize) -> Result<Vec<u8>> {
    let f = checked_open(p)?;
    if f.metadata()?.len() > limit as u64 {
        return Err(bad());
    }
    let mut b = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut b)?;
    if b.len() > limit {
        return Err(bad());
    }
    Ok(b)
}
fn file_hash(p: &Path) -> Result<String> {
    let mut f = checked_open(p)?;
    if f.metadata()?.len() > MAX_IMAGE {
        return Err(Error::Capacity("B39a reference image budget"));
    }
    let mut h = Sha256::new();
    let mut buf = [0; 65536];
    let mut seen = 0;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        seen += n as u64;
        if seen > MAX_IMAGE {
            return Err(bad());
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}
fn write_new(p: &Path, b: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(p)?;
    f.write_all(b)?;
    f.sync_all()?;
    Ok(())
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Head {
    sequence: u64,
    dir: String,
    rows_sha256: String,
    history_sha256: String,
}
fn encode(h: &Head) -> Result<Vec<u8>> {
    let data = serde_json::to_vec(h).map_err(|_| bad())?;
    let mut b = digest(&data).into_bytes();
    b.push(b'\n');
    b.extend(data);
    Ok(b)
}
fn decode(b: &[u8]) -> Result<Head> {
    let (h, data) = b.split_at_checked(65).ok_or_else(bad)?;
    if h[64] != b'\n' || h[..64] != digest(data).as_bytes()[..] {
        return Err(bad());
    }
    let p: Head = serde_json::from_slice(data).map_err(|_| bad())?;
    if p.sequence > MAX_COMMITS as u64
        || !p.dir.starts_with("gen-")
        || p.dir.len() > 64
        || !p
            .dir
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || encode(&p)? != b
    {
        return Err(bad());
    }
    Ok(p)
}
pub struct Disk {
    root: PathBuf,
    _lock: File,
    cut: Option<String>,
    poisoned: bool,
}
impl Disk {
    pub fn open(root: &Path, cut: Option<String>) -> Result<Self> {
        private_dir(root)?;
        let p = root.join("LOCK");
        // Linux flock is tied to the open file description; no stale lock
        // after process death. Trusted private directory; hostile same UID
        // and noncooperating writers are outside this experiment.
        if p.exists() {
            regular(&p)?;
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&p)?;
        let a = regular(&p)?;
        let b = lock.metadata()?;
        if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return Err(bad());
        }
        unsafe extern "C" {
            fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
        }
        // SAFETY: live owned fd; Linux LOCK_EX|LOCK_NB. No memory pointers.
        if unsafe { flock(lock.as_raw_fd(), 6) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self {
            root: root.to_owned(),
            _lock: lock,
            cut,
            poisoned: false,
        })
    }
    fn checkpoint(&self, name: &str) -> Result<()> {
        if self
            .cut
            .as_deref()
            .is_some_and(|s| s.strip_prefix("fail-") == Some(name))
        {
            return Err(std::io::Error::other("B39a injected publication failure").into());
        }
        if self.cut.as_deref() == Some(name) {
            println!("CUT {name}");
            std::io::stdout().flush()?;
            loop {
                std::thread::park();
            }
        }
        Ok(())
    }
    fn head(&self) -> Result<Head> {
        decode(&bounded(&self.root.join("CURRENT"), MAX_HEAD)?)
    }
    pub fn init(&mut self) -> Result<()> {
        // Explicit creation only in a fresh directory, never repair missing CURRENT.
        for e in fs::read_dir(&self.root)? {
            if e?.file_name() != "LOCK" {
                return Err(bad());
            }
        }
        self.poisoned = true;
        self.install(&State::default())?;
        self.poisoned = false;
        Ok(())
    }
    fn install(&mut self, next: &State) -> Result<()> {
        let mut count = 0;
        for e in fs::read_dir(&self.root)? {
            e?;
            count += 1;
            if count >= MAX_ARTIFACTS {
                return Err(Error::Capacity("B39a reference retained artifacts"));
            }
        }
        let bytes = next.bytes()?;
        let dir = tempfile::Builder::new()
            .prefix("gen-")
            .tempdir_in(&self.root)?;
        // Persist directory entry only by explicit parent sync below.
        let path = dir.keep();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        self.checkpoint("directory")?;
        let rows = path.join("rows");
        paged::build(&rows, next.rows.len() as u64, next.rows.values().cloned())?;
        self.checkpoint("rows")?;
        write_new(&path.join("history"), &bytes)?;
        self.checkpoint("history")?;
        let head = Head {
            sequence: next.sequence(),
            dir: path
                .file_name()
                .ok_or_else(bad)?
                .to_str()
                .ok_or_else(bad)?
                .into(),
            rows_sha256: file_hash(&rows)?,
            history_sha256: digest(&bytes),
        };
        File::open(&path)?.sync_all()?;
        File::open(&self.root)?.sync_all()?;
        self.checkpoint("generation_sync")?;
        let mut temp = tempfile::Builder::new()
            .prefix("head-")
            .tempfile_in(&self.root)?;
        temp.write_all(&encode(&head)?)?;
        temp.as_file().sync_all()?;
        self.checkpoint("head_sync")?;
        // Atomic replacement in same directory. No acknowledgement until
        // parent sync returns success. An error after rename is uncertain.
        temp.persist(self.root.join("CURRENT"))
            .map_err(|e| e.error)?;
        self.checkpoint("rename")?;
        File::open(&self.root)?.sync_all()?;
        self.checkpoint("published")?;
        Ok(())
    }
}
impl Publication for Disk {
    fn load(&mut self) -> Result<State> {
        if self.poisoned {
            return Err(Error::Unsupported(
                "B39a: reopen after uncertain publication".into(),
            ));
        }
        let head = self.head()?;
        let dir = self.root.join(&head.dir);
        private_dir(&dir)?;
        let rows = dir.join("rows");
        let history = bounded(&dir.join("history"), MAX_HISTORY)?;
        if digest(&history) != head.history_sha256 || file_hash(&rows)? != head.rows_sha256 {
            return Err(bad());
        }
        let state = State::decode(&history)?;
        if state.sequence() != head.sequence {
            return Err(bad());
        }
        let mut r = paged::Reader::open_config(&rows, 256, true, false)?;
        if r.row_count() != state.rows.len() as u64 {
            return Err(bad());
        }
        for e in state.rows.values() {
            if r.get(&e.namespace, &e.key)?.as_ref() != Some(e) {
                return Err(bad());
            }
        }
        Ok(state)
    }
    fn publish(&mut self, expected: u64, next: &State) -> Result<()> {
        if self.poisoned {
            return Err(bad());
        }
        if self.head()?.sequence != expected || expected.checked_add(1) != Some(next.sequence()) {
            return Err(Error::Conflict("B39a: stale generation".into()));
        }
        // Any install error conservatively poisons this handle.
        self.poisoned = true;
        self.install(next)?;
        self.poisoned = false;
        Ok(())
    }
}
