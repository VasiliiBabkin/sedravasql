//! B38b: immutable paged row directory; bounded cache, full streaming validation.
//! Research only. No transaction publication or writable backend.
use sedravasql_native_engine::{Error, NativeEntry, Result, MAX_VALUE_BYTES};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    rc::Rc,
    time::Instant,
};
const MAGIC: &[u8; 8] = b"SEDRROW2";
const PAGE: usize = 4096;
const END: usize = PAGE - 32;
const MAX_ROWS: u64 = 1_000_000;
const MAX_FILE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_LEVELS: usize = 8;
const CACHE: usize = 32;
const MAX_CACHE: usize = 1024;
const BUF: usize = 65536;
type Key = (String, String);
fn bad() -> Error {
    Error::Invalid("B38b: invalid row image")
}
fn cap() -> Error {
    Error::Capacity("B38b: budget")
}
fn hash(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}
fn id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
fn u32at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64at(b: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(b[i..i + 8].try_into().unwrap())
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
#[derive(Clone)]
struct Leaf {
    revision: u64,
    offset: u64,
    len: usize,
    present: bool,
    digest: [u8; 32],
}
#[derive(Clone)]
enum Value {
    Row(Leaf),
    Child(u32),
}
struct Entry {
    key: Key,
    value: Value,
}
struct Node {
    entries: Vec<Entry>,
}
fn encode_key(k: &Key, out: &mut Vec<u8>) {
    out.push(k.0.len() as u8);
    out.push(k.1.len() as u8);
    out.extend(k.0.as_bytes());
    out.extend(k.1.as_bytes());
}
fn pack(k: &Key, v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode_key(k, &mut out);
    match v {
        Value::Child(i) => out.extend(i.to_be_bytes()),
        Value::Row(r) => {
            out.extend(r.revision.to_be_bytes());
            out.extend(r.offset.to_be_bytes());
            out.extend((r.len as u32).to_be_bytes());
            out.push(u8::from(r.present));
            out.extend(r.digest);
        }
    }
    out
}
struct PageWriter<'a> {
    file: &'a mut File,
    level: u8,
    next: u32,
    buf: [u8; PAGE],
    at: usize,
    count: u16,
}
impl<'a> PageWriter<'a> {
    fn new(file: &'a mut File, level: u8, next: u32) -> Self {
        Self {
            file,
            level,
            next,
            buf: [0; PAGE],
            at: 16,
            count: 0,
        }
    }
    fn push(&mut self, k: &Key, v: &Value) -> Result<()> {
        let b = pack(k, v);
        if self.at + b.len() > END {
            self.flush()?;
        }
        if self.at + b.len() > END {
            return Err(cap());
        }
        self.buf[self.at..self.at + b.len()].copy_from_slice(&b);
        self.at += b.len();
        self.count += 1;
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        if self.count == 0 {
            return Ok(());
        }
        self.buf[..8].copy_from_slice(MAGIC);
        self.buf[8..12].copy_from_slice(&self.next.to_be_bytes());
        self.buf[12] = self.level;
        self.buf[14..16].copy_from_slice(&self.count.to_be_bytes());
        let h = hash(&self.buf[..END]);
        self.buf[END..].copy_from_slice(&h);
        self.file.write_all(&self.buf)?;
        self.next = self.next.checked_add(1).ok_or_else(cap)?;
        self.buf.fill(0);
        self.at = 16;
        self.count = 0;
        Ok(())
    }
    fn finish(mut self) -> Result<u32> {
        self.flush()?;
        Ok(self.next)
    }
}
#[derive(Clone)]
struct Header {
    rows: u64,
    start: u64,
    total: u64,
    counts: Vec<u32>,
}
impl Header {
    fn pages(&self) -> u32 {
        self.counts.iter().sum()
    }
    fn root(&self) -> u32 {
        self.pages() - 1
    }
    fn encode(&self) -> [u8; PAGE] {
        let mut a = [0; PAGE];
        a[..8].copy_from_slice(MAGIC);
        a[8..16].copy_from_slice(&self.rows.to_be_bytes());
        a[16..24].copy_from_slice(&self.start.to_be_bytes());
        a[24..32].copy_from_slice(&self.total.to_be_bytes());
        a[32] = self.counts.len() as u8;
        for (i, n) in self.counts.iter().enumerate() {
            a[40 + i * 4..44 + i * 4].copy_from_slice(&n.to_be_bytes());
        }
        let h = hash(&a[..END]);
        a[END..].copy_from_slice(&h);
        a
    }
    fn decode(a: &[u8; PAGE], len: u64) -> Result<Self> {
        let rows = u64at(a, 8);
        let start = u64at(a, 16);
        let total = u64at(a, 24);
        let levels = a[32] as usize;
        if &a[..8] != MAGIC
            || hash(&a[..END]) != a[END..]
            || rows > MAX_ROWS
            || start < PAGE as u64
            || total != len
            || total > MAX_FILE
            || levels > MAX_LEVELS
            || a[33..40].iter().any(|&x| x != 0)
            || a[40 + 4 * levels..END].iter().any(|&x| x != 0)
        {
            return Err(bad());
        }
        let counts = (0..levels)
            .map(|i| u32at(a, 40 + i * 4))
            .collect::<Vec<_>>();
        if rows == 0 {
            if levels != 0 || start != PAGE as u64 || total != start {
                return Err(bad());
            }
        } else if counts.last() != Some(&1)
            || counts.iter().any(|&n| n == 0 || u64::from(n) > rows)
            || counts.windows(2).any(|w| w[0] <= w[1])
        {
            return Err(bad());
        }
        let pages = counts.iter().map(|&n| u64::from(n)).sum::<u64>();
        if start.checked_add(pages * PAGE as u64) != Some(total) {
            return Err(bad());
        }
        Ok(Self {
            rows,
            start,
            total,
            counts,
        })
    }
    fn level(&self, i: u32) -> Result<u8> {
        let mut at = 0;
        for (l, &n) in self.counts.iter().enumerate() {
            at += n;
            if i < at {
                return Ok(l as u8);
            }
        }
        Err(bad())
    }
}
fn take<'a>(a: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8]> {
    let b = a
        .get(*at..at.checked_add(n).ok_or_else(bad)?)
        .ok_or_else(bad)?;
    *at += n;
    Ok(b)
}
fn read_page(file: &mut File, start: u64, i: u32, positional: bool) -> Result<[u8; PAGE]> {
    let mut a = [0; PAGE];
    let offset = start + u64::from(i) * PAGE as u64;
    if positional {
        file.read_exact_at(&mut a, offset)?;
    } else {
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut a)?;
    }
    Ok(a)
}
fn read_node(file: &mut File, start: u64, i: u32, level: u8, payload_end: u64) -> Result<Node> {
    decode_node(&read_page(file, start, i, false)?, i, level, payload_end)
}
fn decode_node(a: &[u8; PAGE], i: u32, level: u8, payload_end: u64) -> Result<Node> {
    if &a[..8] != MAGIC
        || u32at(a, 8) != i
        || a[12] != level
        || a[13] != 0
        || hash(&a[..END]) != a[END..]
    {
        return Err(bad());
    }
    let count = u16::from_be_bytes(a[14..16].try_into().unwrap()) as usize;
    if count == 0 || count > (END - 16) / 8 {
        return Err(bad());
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(count);
    let mut at = 16;
    for _ in 0..count {
        let lens = take(&a[..END], &mut at, 2)?;
        let ns = std::str::from_utf8(take(&a[..END], &mut at, lens[0] as usize)?)
            .map_err(|_| bad())?
            .to_owned();
        let key = std::str::from_utf8(take(&a[..END], &mut at, lens[1] as usize)?)
            .map_err(|_| bad())?
            .to_owned();
        if !id(&ns) || !id(&key) {
            return Err(bad());
        }
        let k = (ns, key);
        if entries.last().is_some_and(|e| e.key >= k) {
            return Err(bad());
        }
        let value = if level == 0 {
            let b = take(&a[..END], &mut at, 53)?;
            let revision = u64at(b, 0);
            let offset = u64at(b, 8);
            let len = u32at(b, 16) as usize;
            let present = b[20] == 1;
            if revision == 0
                || b[20] > 1
                || (!present && len != 0)
                || len > MAX_VALUE_BYTES
                || offset < PAGE as u64
                || offset
                    .checked_add(len as u64)
                    .is_none_or(|e| e > payload_end)
            {
                return Err(bad());
            }
            Value::Row(Leaf {
                revision,
                offset,
                len,
                present,
                digest: b[21..].try_into().unwrap(),
            })
        } else {
            let b = take(&a[..END], &mut at, 4)?;
            let child = u32at(b, 0);
            if child >= i {
                return Err(bad());
            }
            Value::Child(child)
        };
        entries.push(Entry { key: k, value });
    }
    if a[at..END].iter().any(|&x| x != 0) {
        return Err(bad());
    }
    Ok(Node { entries })
}
fn read_row(e: &Entry, file: &mut impl Read) -> Result<NativeEntry> {
    let Value::Row(r) = &e.value else {
        return Err(bad());
    };
    let mut b = vec![0; r.len];
    file.read_exact(&mut b)?;
    decode_row(e, b)
}
fn decode_row(e: &Entry, b: Vec<u8>) -> Result<NativeEntry> {
    let Value::Row(r) = &e.value else {
        return Err(bad());
    };
    if b.len() != r.len || hash(&b) != r.digest || b.contains(&0) {
        return Err(bad());
    }
    Ok(NativeEntry {
        namespace: e.key.0.clone(),
        key: e.key.1.clone(),
        revision: r.revision,
        value: r
            .present
            .then_some(String::from_utf8(b).map_err(|_| bad())?),
    })
}
pub fn build(path: &Path, count: u64, rows: impl IntoIterator<Item = NativeEntry>) -> Result<()> {
    private_parent(path)?;
    if count > MAX_ROWS {
        return Err(cap());
    }
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    checked(path, &f)?;
    // Staging pages are automatically removed; no per-row in-memory directory.
    let temp = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(bad)?)?;
    let mut idx = temp.reopen()?;
    let mut data = BufWriter::with_capacity(BUF, f);
    data.write_all(&[0; PAGE])?;
    let mut writer = PageWriter::new(&mut idx, 0, 0);
    let mut at = PAGE as u64;
    let mut seen = 0;
    let mut prev: Option<Key> = None;
    for row in rows {
        let k = (row.namespace, row.key);
        let b = row.value.as_deref().unwrap_or("").as_bytes();
        if seen >= count
            || !id(&k.0)
            || !id(&k.1)
            || row.revision == 0
            || b.len() > MAX_VALUE_BYTES
            || b.contains(&0)
            || prev.as_ref().is_some_and(|p| p >= &k)
        {
            return Err(bad());
        }
        let leaf = Leaf {
            revision: row.revision,
            offset: at,
            len: b.len(),
            present: row.value.is_some(),
            digest: hash(b),
        };
        at = at
            .checked_add(b.len() as u64)
            .filter(|&n| n <= MAX_FILE)
            .ok_or_else(cap)?;
        data.write_all(b)?;
        writer.push(&k, &Value::Row(leaf))?;
        prev = Some(k);
        seen += 1;
    }
    if seen != count {
        return Err(bad());
    }
    let mut end = writer.finish()?;
    let mut counts = Vec::new();
    if end > 0 {
        counts.push(end)
    }
    let mut first = 0;
    let mut input = temp.reopen()?;
    while end - first > 1 {
        if counts.len() >= MAX_LEVELS {
            return Err(cap());
        }
        let mut w = PageWriter::new(&mut idx, counts.len() as u8, end);
        for i in first..end {
            let node = read_node(&mut input, 0, i, counts.len() as u8 - 1, at)?;
            w.push(&node.entries[0].key, &Value::Child(i))?;
        }
        let next = w.finish()?;
        counts.push(next - end);
        first = end;
        end = next;
    }
    let total = at
        .checked_add(u64::from(end) * PAGE as u64)
        .filter(|&n| n <= MAX_FILE)
        .ok_or_else(cap)?;
    input.seek(SeekFrom::Start(0))?;
    if std::io::copy(&mut input, &mut data)? != u64::from(end) * PAGE as u64 {
        return Err(bad());
    }
    data.flush()?;
    data.seek(SeekFrom::Start(0))?;
    data.write_all(
        &Header {
            rows: count,
            start: at,
            total,
            counts,
        }
        .encode(),
    )?;
    data.flush()?;
    if data.get_ref().metadata()?.len() != total {
        return Err(bad());
    }
    data.get_ref().sync_all()?;
    File::open(path.parent().ok_or_else(bad)?)?.sync_all()?;
    Ok(())
}
pub struct Reader {
    file: File,
    path: PathBuf,
    meta: fs::Metadata,
    h: Header,
    cache: VecDeque<(u32, Rc<Node>)>,
    reads: u64,
    bytes: u64,
    hits: u64,
    cache_limit: usize,
    positional: bool,
    profiling: bool,
    profile: [u128; 4],
}
impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_config(path, CACHE, false, false)
    }
    pub fn open_config(
        path: &Path,
        cache_limit: usize,
        positional: bool,
        profiling: bool,
    ) -> Result<Self> {
        if !(1..=MAX_CACHE).contains(&cache_limit) {
            return Err(cap());
        }

        private_parent(path)?;
        let mut file = File::open(path)?;
        let meta = checked(path, &file)?;
        let mut a = [0; PAGE];
        file.read_exact(&mut a)?;
        let h = Header::decode(&a, meta.len())?;
        let mut data = BufReader::with_capacity(BUF, File::open(path)?);
        checked(path, data.get_ref())?;
        data.seek(SeekFrom::Start(PAGE as u64))?;
        let mut other = File::open(path)?;
        checked(path, &other)?;
        let mut last: Option<Key> = None;
        let mut at = PAGE as u64;
        let mut seen = 0;
        for i in 0..h.counts.first().copied().unwrap_or(0) {
            let n = read_node(&mut file, h.start, i, 0, h.start)?;
            for e in &n.entries {
                let Value::Row(r) = &e.value else {
                    return Err(bad());
                };
                if seen >= h.rows || last.as_ref().is_some_and(|k| k >= &e.key) || r.offset != at {
                    return Err(bad());
                }
                read_row(e, &mut data)?;
                at += r.len as u64;
                last = Some(e.key.clone());
                seen += 1;
            }
        }
        if at != h.start || seen != h.rows {
            return Err(bad());
        }
        // Every level must reference the entire previous level once in order,
        // with exact first keys. No ownership bitmap or unbounded validation state.
        let (mut child_first, mut parent_first) = (0, h.counts.first().copied().unwrap_or(0));
        for level in 1..h.counts.len() {
            let mut child = child_first;
            let child_end = parent_first;
            let end = parent_first + h.counts[level];
            for i in parent_first..end {
                let n = read_node(&mut file, h.start, i, level as u8, h.start)?;
                for e in &n.entries {
                    let Value::Child(p) = e.value else {
                        return Err(bad());
                    };
                    if p != child || child >= child_end {
                        return Err(bad());
                    }
                    let c = read_node(&mut other, h.start, p, level as u8 - 1, h.start)?;
                    if c.entries[0].key != e.key {
                        return Err(bad());
                    }
                    child += 1;
                }
            }
            if child != child_end {
                return Err(bad());
            }
            child_first = parent_first;
            parent_first = end;
        }
        for f in [&file, &other, data.get_ref()] {
            if identity(&checked(path, f)?) != identity(&meta) {
                return Err(bad());
            }
        }
        Ok(Self {
            file,
            path: path.to_owned(),
            meta,
            h,
            cache: VecDeque::new(),
            reads: 0,
            bytes: 0,
            hits: 0,
            cache_limit,
            positional,
            profiling,
            profile: [0; 4],
        })
    }
    fn unchanged(&mut self) -> Result<()> {
        let t = self.profiling.then(Instant::now);
        if identity(&checked(&self.path, &self.file)?) != identity(&self.meta) {
            return Err(bad());
        }
        if let Some(t) = t {
            self.profile[0] += t.elapsed().as_nanos();
        }
        Ok(())
    }
    fn node(&mut self, i: u32) -> Result<Rc<Node>> {
        if let Some(pos) = self.cache.iter().position(|(id, _)| *id == i) {
            let item = self.cache.remove(pos).unwrap();
            let n = item.1.clone();
            self.cache.push_back(item);
            self.hits += 1;
            return Ok(n);
        }
        let t = self.profiling.then(Instant::now);
        let page = read_page(&mut self.file, self.h.start, i, self.positional)?;
        if let Some(t) = t {
            self.profile[1] += t.elapsed().as_nanos();
        }
        let t = self.profiling.then(Instant::now);
        let n = Rc::new(decode_node(&page, i, self.h.level(i)?, self.h.start)?);
        if let Some(t) = t {
            self.profile[2] += t.elapsed().as_nanos();
        }
        self.reads += 1;
        self.bytes += PAGE as u64;
        if self.cache.len() == self.cache_limit {
            self.cache.pop_front();
        }
        self.cache.push_back((i, n.clone()));
        Ok(n)
    }
    fn leaf(&mut self, ns: &str, key: &str) -> Result<(u32, Rc<Node>)> {
        let mut i = self.h.root();
        loop {
            let n = self.node(i)?;
            if self.h.level(i)? == 0 {
                return Ok((i, n));
            }
            let j = n
                .entries
                .partition_point(|e| (e.key.0.as_str(), e.key.1.as_str()) <= (ns, key))
                .saturating_sub(1);
            let Value::Child(child) = n.entries[j].value else {
                return Err(bad());
            };
            i = child;
        }
    }
    fn load(&mut self, e: &Entry) -> Result<NativeEntry> {
        let Value::Row(r) = &e.value else {
            return Err(bad());
        };
        let t = self.profiling.then(Instant::now);
        self.bytes += r.len as u64;
        let result = if self.positional {
            let mut b = vec![0; r.len];
            self.file.read_exact_at(&mut b, r.offset)?;
            decode_row(e, b)
        } else {
            self.file.seek(SeekFrom::Start(r.offset))?;
            read_row(e, &mut self.file)
        };
        if let Some(t) = t {
            self.profile[3] += t.elapsed().as_nanos();
        }
        result
    }
    pub fn get(&mut self, ns: &str, key: &str) -> Result<Option<NativeEntry>> {
        if !id(ns) || !id(key) {
            return Err(bad());
        }
        self.unchanged()?;
        let result = if self.h.rows == 0 {
            None
        } else {
            let (_, n) = self.leaf(ns, key)?;
            match n
                .entries
                .binary_search_by(|e| (e.key.0.as_str(), e.key.1.as_str()).cmp(&(ns, key)))
            {
                Ok(j) => Some(self.load(&n.entries[j])?),
                Err(_) => None,
            }
        };
        self.unchanged()?;
        Ok(result)
    }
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
        let mut out = Vec::new();
        if self.h.rows > 0 && lo < hi {
            let (mut i, first) = self.leaf(ns, lo)?;
            let mut first = Some(first);
            while i < self.h.counts[0] && out.len() < limit {
                let n = match first.take() {
                    Some(n) => n,
                    None => self.node(i)?,
                };
                for e in &n.entries {
                    let k = (e.key.0.as_str(), e.key.1.as_str());
                    if k < (ns, lo) {
                        continue;
                    }
                    if k >= (ns, hi) || out.len() == limit {
                        self.unchanged()?;
                        return Ok(out);
                    }
                    out.push(self.load(e)?);
                }
                i += 1;
            }
        }
        self.unchanged()?;
        Ok(out)
    }
    pub fn profile(&self) -> [u128; 4] {
        self.profile
    }
    pub fn metrics(&self) -> (u64, u64) {
        (self.reads, self.bytes)
    }
    pub fn cache_hits(&self) -> u64 {
        self.hits
    }
    #[allow(dead_code)] // used by the B39a research example
    pub fn row_count(&self) -> u64 {
        self.h.rows
    }
    pub fn pages(&self) -> u32 {
        self.h.pages()
    }
}
