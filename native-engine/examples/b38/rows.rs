//! B38a research only: immutable ordered binary row image, bounded streaming
//! construction/verification and direct disk reads. Not a writable SQL store.
use sedravasql_native_engine::{Error, NativeEntry, Result, MAX_VALUE_BYTES};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"SEDRROW1";
const HEADER: u64 = 64;
const SLOT: usize = 344;
const MAX_ROWS: u64 = 1_000_000;
const MAX_FILE: u64 = 2 * 1024 * 1024 * 1024;
const BUFFER: usize = 64 * 1024;
fn bad() -> Error {
    Error::Invalid("B38 row image: invalid structure or checksum")
}
fn capacity() -> Error {
    Error::Capacity("B38 row image: budget exceeded")
}
fn hash(x: &[u8]) -> [u8; 32] {
    Sha256::digest(x).into()
}
fn id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
fn u64_at(x: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(x[i..i + 8].try_into().unwrap())
}
fn base(n: u64) -> Result<u64> {
    if n > MAX_ROWS {
        return Err(capacity());
    }
    Ok(HEADER + n * SLOT as u64)
}
fn private_parent(p: &Path) -> Result<()> {
    let m = fs::symlink_metadata(p.parent().ok_or_else(bad)?)?;
    if !m.is_dir() || m.permissions().mode() & 0o077 != 0 {
        return Err(bad());
    }
    Ok(())
}
fn identity(m: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}
fn checked(p: &Path, f: &File) -> Result<fs::Metadata> {
    let a = fs::symlink_metadata(p)?;
    let b = f.metadata()?;
    if !a.is_file()
        || a.nlink() != 1
        || a.permissions().mode() & 0o077 != 0
        || identity(&a) != identity(&b)
    {
        return Err(bad());
    }
    Ok(b)
}
fn header(count: u64, total: u64) -> [u8; 64] {
    let mut a = [0; 64];
    a[..8].copy_from_slice(MAGIC);
    a[8..16].copy_from_slice(&count.to_be_bytes());
    a[16..24].copy_from_slice(&total.to_be_bytes());
    let digest = hash(&a[..32]);
    a[32..].copy_from_slice(&digest);
    a
}
struct Slot {
    ns: String,
    key: String,
    revision: u64,
    offset: u64,
    len: usize,
    present: bool,
    digest: [u8; 32],
}
impl Slot {
    fn encode(row: &NativeEntry, offset: u64) -> Result<[u8; SLOT]> {
        let v = row.value.as_deref().unwrap_or("").as_bytes();
        if !id(&row.namespace)
            || !id(&row.key)
            || row.revision == 0
            || v.len() > MAX_VALUE_BYTES
            || v.contains(&0)
        {
            return Err(bad());
        }
        let mut a = [0; SLOT];
        let n = row.namespace.len();
        let k = row.key.len();
        a[..n].copy_from_slice(row.namespace.as_bytes());
        a[128..128 + k].copy_from_slice(row.key.as_bytes());
        a[256..264].copy_from_slice(&row.revision.to_be_bytes());
        a[264..272].copy_from_slice(&offset.to_be_bytes());
        a[272..276].copy_from_slice(&(v.len() as u32).to_be_bytes());
        a[276] = u8::from(row.value.is_some());
        a[277] = n as u8;
        a[278] = k as u8;
        a[280..312].copy_from_slice(&hash(v));
        let digest = hash(&a[..312]);
        a[312..].copy_from_slice(&digest);
        Ok(a)
    }
    fn decode(a: &[u8; SLOT], start: u64, total: u64) -> Result<Self> {
        if hash(&a[..312]) != a[312..] || a[279] != 0 || a[276] > 1 {
            return Err(bad());
        }
        let n = a[277] as usize;
        let k = a[278] as usize;
        if !(1..=128).contains(&n)
            || !(1..=128).contains(&k)
            || a[n..128].iter().any(|&x| x != 0)
            || a[128 + k..256].iter().any(|&x| x != 0)
        {
            return Err(bad());
        }
        let ns = std::str::from_utf8(&a[..n]).map_err(|_| bad())?.to_owned();
        let key = std::str::from_utf8(&a[128..128 + k])
            .map_err(|_| bad())?
            .to_owned();
        let revision = u64_at(a, 256);
        let offset = u64_at(a, 264);
        let len = u32::from_be_bytes(a[272..276].try_into().unwrap()) as usize;
        let present = a[276] == 1;
        if !id(&ns)
            || !id(&key)
            || revision == 0
            || len > MAX_VALUE_BYTES
            || (!present && len != 0)
            || offset < start
            || offset.checked_add(len as u64).is_none_or(|x| x > total)
        {
            return Err(bad());
        }
        Ok(Self {
            ns,
            key,
            revision,
            offset,
            len,
            present,
            digest: a[280..312].try_into().unwrap(),
        })
    }
    fn row(self, reader: &mut impl Read) -> Result<NativeEntry> {
        let mut b = vec![0; self.len];
        reader.read_exact(&mut b)?;
        if hash(&b) != self.digest || b.contains(&0) {
            return Err(bad());
        }
        let value = String::from_utf8(b).map_err(|_| bad())?;
        Ok(NativeEntry {
            namespace: self.ns,
            key: self.key,
            revision: self.revision,
            value: self.present.then_some(value),
        })
    }
}
/// Caller owns a new private temporary destination; on failure it may contain
/// partial bytes and must never be published. Source iterator must be sorted.
pub fn build(path: &Path, count: u64, rows: impl IntoIterator<Item = NativeEntry>) -> Result<()> {
    private_parent(path)?;
    let start = base(count)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    checked(path, &file)?;
    let mut payload = OpenOptions::new().write(true).open(path)?;
    checked(path, &payload)?;
    payload.seek(SeekFrom::Start(start))?;
    let mut data = BufWriter::with_capacity(BUFFER, payload);
    let mut dir = BufWriter::with_capacity(BUFFER, file);
    dir.write_all(&[0; 64])?;
    let mut at = start;
    let mut seen = 0;
    let mut prev: Option<(String, String)> = None;
    for row in rows {
        if seen >= count
            || prev
                .as_ref()
                .is_some_and(|p| (&p.0, &p.1) >= (&row.namespace, &row.key))
        {
            return Err(bad());
        }
        let a = Slot::encode(&row, at)?;
        let v = row.value.as_deref().unwrap_or("").as_bytes();
        at = at
            .checked_add(v.len() as u64)
            .filter(|&x| x <= MAX_FILE)
            .ok_or_else(capacity)?;
        dir.write_all(&a)?;
        data.write_all(v)?;
        prev = Some((row.namespace, row.key));
        seen += 1;
    }
    if seen != count {
        return Err(bad());
    }
    data.flush()?;
    dir.flush()?;
    dir.seek(SeekFrom::Start(0))?;
    dir.write_all(&header(count, at))?;
    dir.flush()?;
    if dir.get_ref().metadata()?.len() != at {
        return Err(bad());
    }
    dir.get_ref().sync_all()?;
    File::open(path.parent().ok_or_else(bad)?)?.sync_all()?;
    Ok(())
}
pub struct Reader {
    file: File,
    path: PathBuf,
    meta: fs::Metadata,
    count: u64,
    total: u64,
    reads: u64,
    bytes: u64,
}
impl Reader {
    /// Full streaming validation, no in-memory directory, no bitmap of rows.
    pub fn open(path: &Path) -> Result<Self> {
        private_parent(path)?;
        let file = File::open(path)?;
        let meta = checked(path, &file)?;
        let mut dir = BufReader::with_capacity(BUFFER, file);
        let mut h = [0; 64];
        dir.read_exact(&mut h)?;
        let count = u64_at(&h, 8);
        let total = u64_at(&h, 16);
        let start = base(count)?;
        if &h[..8] != MAGIC
            || h[24..32] != [0; 8]
            || hash(&h[..32]) != h[32..]
            || total != meta.len()
            || total < start
            || total > MAX_FILE
        {
            return Err(bad());
        }
        let mut data = BufReader::with_capacity(BUFFER, File::open(path)?);
        checked(path, data.get_ref())?;
        data.seek(SeekFrom::Start(start))?;
        let mut prev: Option<(String, String)> = None;
        let mut at = start;
        for _ in 0..count {
            let mut a = [0; SLOT];
            dir.read_exact(&mut a)?;
            let s = Slot::decode(&a, start, total)?;
            if s.offset != at
                || prev
                    .as_ref()
                    .is_some_and(|p| (&p.0, &p.1) >= (&s.ns, &s.key))
            {
                return Err(bad());
            }
            at += s.len as u64;
            let row = s.row(&mut data)?;
            prev = Some((row.namespace, row.key));
        }
        if at != total
            || identity(&checked(path, dir.get_ref())?) != identity(&meta)
            || identity(&checked(path, data.get_ref())?) != identity(&meta)
        {
            return Err(bad());
        }
        Ok(Self {
            file: dir.into_inner(),
            path: path.to_owned(),
            meta,
            count,
            total,
            reads: 0,
            bytes: 0,
        })
    }
    fn unchanged(&self) -> Result<()> {
        if identity(&checked(&self.path, &self.file)?) != identity(&self.meta) {
            return Err(bad());
        }
        Ok(())
    }
    fn slot(&mut self, i: u64) -> Result<Slot> {
        if i >= self.count {
            return Err(bad());
        }
        self.file.seek(SeekFrom::Start(HEADER + i * SLOT as u64))?;
        let mut a = [0; SLOT];
        self.file.read_exact(&mut a)?;
        self.reads += 1;
        self.bytes += SLOT as u64;
        Slot::decode(&a, base(self.count)?, self.total)
    }
    fn lower(&mut self, ns: &str, key: &str) -> Result<u64> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let s = self.slot(mid)?;
            if (s.ns.as_str(), s.key.as_str()) < (ns, key) {
                lo = mid + 1
            } else {
                hi = mid
            }
        }
        Ok(lo)
    }
    fn load(&mut self, s: Slot) -> Result<NativeEntry> {
        self.file.seek(SeekFrom::Start(s.offset))?;
        self.bytes += s.len as u64;
        s.row(&mut self.file)
    }
    pub fn get(&mut self, ns: &str, key: &str) -> Result<Option<NativeEntry>> {
        if !id(ns) || !id(key) {
            return Err(bad());
        }
        self.unchanged()?;
        let i = self.lower(ns, key)?;
        let row = if i == self.count {
            None
        } else {
            let s = self.slot(i)?;
            if s.ns == ns && s.key == key {
                Some(self.load(s)?)
            } else {
                None
            }
        };
        self.unchanged()?;
        Ok(row)
    }
    /// Half-open lexical range, includes tombstones; no unbounded result buffer.
    pub fn range(
        &mut self,
        ns: &str,
        lo: &str,
        hi: &str,
        limit: usize,
    ) -> Result<Vec<NativeEntry>> {
        if !id(ns) || !id(lo) || !id(hi) || !(1..=256).contains(&limit) {
            return Err(bad());
        }
        self.unchanged()?;
        let mut i = self.lower(ns, lo)?;
        let mut out = Vec::new();
        while i < self.count && out.len() < limit {
            let s = self.slot(i)?;
            if s.ns != ns || s.key.as_str() >= hi {
                break;
            }
            out.push(self.load(s)?);
            i += 1;
        }
        self.unchanged()?;
        Ok(out)
    }
    pub fn metrics(&self) -> (u64, u64) {
        (self.reads, self.bytes)
    }
}
