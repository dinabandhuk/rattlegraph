// A tiny hand-rolled binary cache format (no serde: Rattle has no crate registry to pull one
// from). Keyed by (relative path, mtime, size) per file so unchanged files are never re-parsed.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::Path;

use crate::scan::METHOD;
use crate::intern::Interner;
use crate::parse::{RawAnchor, RawCall};

// Bumped from RGC2: call names/qualifiers are now interned ids (a global string table written
// once), not a String per occurrence -- at tens of millions of calls, that was the dominant
// memory cost. An older-format file is simply treated as absent (full reparse once), never
// misread.
/// Set on a stored caller number when the call is a method call.
pub const METHOD_BIT: u32 = 1 << 31;
const MAGIC: &[u8; 4] = b"RGCa";

pub struct FileStamp {
    pub secs: u64,
    pub nanos: u32,
    pub size: u64,
}

pub struct CachedFile {
    pub stamp: FileStamp,
    pub anchors: Vec<RawAnchor>,
    pub calls: Vec<RawCall>,
}

pub type Cache = HashMap<String, CachedFile>;

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn with_capacity(cap: usize) -> Writer {
        Writer { buf: Vec::with_capacity(cap) }
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }
    fn opt_u32(&mut self, v: Option<u32>) {
        match v {
            Some(x) => {
                self.buf.push(1);
                self.u32(x);
            }
            None => self.buf.push(0),
        }
    }
}

/// Reads the file as it goes, so loading never holds the whole of it beside what it builds.
struct Reader {
    src: BufReader<File>,
    /// Bytes not yet read, which bounds every length the file states.
    left: u64,
}

impl Reader {
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let mut bytes = [0u8; N];
        self.src.read_exact(&mut bytes).ok()?;
        self.left = self.left.checked_sub(N as u64)?;
        Some(bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.array::<4>()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.array::<8>()?))
    }
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if len as u64 > self.left {
            return None;
        }
        let mut bytes = vec![0u8; len];
        self.src.read_exact(&mut bytes).ok()?;
        self.left -= len as u64;
        String::from_utf8(bytes).ok()
    }
    fn opt_u32(&mut self) -> Option<Option<u32>> {
        let [tag] = self.array::<1>()?;
        match tag {
            0 => Some(None),
            1 => Some(Some(self.u32()?)),
            _ => None,
        }
    }
}

pub fn cache_path(root: &Path) -> std::path::PathBuf {
    root.join(".rattlegraph").join("cache.bin")
}

/// Loads the cache plus the interner whose ids its `RawCall`s reference. On any read/parse
/// failure, or an older cache format, returns a fresh empty cache and interner -- a cold full
/// reparse, not a crash.
pub fn load(root: &Path) -> (Cache, Interner) {
    load_file(&cache_path(root)).unwrap_or_else(|| (Cache::new(), Interner::new()))
}

fn load_file(path: &Path) -> Option<(Cache, Interner)> {
    let file = File::open(path).ok()?;
    let left = file.metadata().ok()?.len();
    let mut reader = Reader { src: BufReader::new(file), left };
    if &reader.array::<4>()? != MAGIC {
        return None;
    }
    let intern_count = reader.u32()?;
    let mut strings = Vec::with_capacity(intern_count as usize);
    for _ in 0..intern_count {
        strings.push(reader.str()?);
    }
    let interner = Interner::from_strings(strings);

    let file_count = reader.u32()?;
    let mut cache = Cache::new();
    for _ in 0..file_count {
        let path = reader.str()?;
        let secs = reader.u64()?;
        let nanos = reader.u32()?;
        let size = reader.u64()?;
        let anchor_count = reader.u32()?;
        let mut anchors = Vec::with_capacity(anchor_count as usize);
        for _ in 0..anchor_count {
            let name = reader.str()?;
            let kind = reader.str()?;
            let line = reader.u32()?;
            let signature = reader.str()?;
            let owner = reader.str()?;
            let has_self = reader.u32()? != 0;
            anchors.push(RawAnchor { name, kind, line, signature, owner, has_self });
        }
        let call_count = reader.u32()?;
        let mut calls = Vec::with_capacity(call_count as usize);
        for _ in 0..call_count {
            let caller_index = reader.u32()?;
            let name = reader.u32()?;
            let qualifier = reader.opt_u32()?;
            let flags = if caller_index & METHOD_BIT != 0 { METHOD } else { 0 };
            let caller_index = caller_index & !METHOD_BIT;
            calls.push(RawCall { caller_index, name, qualifier, flags });
        }
        cache.insert(
            path,
            CachedFile {
                stamp: FileStamp { secs, nanos, size },
                anchors,
                calls,
            },
        );
    }
    Some((cache, interner))
}

// Exact serialized size, so `save` can allocate its buffer once instead of growing it by
// doubling as it writes -- at hundreds of MB (and more, as a repo grows into the millions of
// lines this format needs to scale to), the tail reallocations each copy everything written so
// far, which is pure waste when the final size is this cheap to compute up front.
fn str_size(s: &str) -> usize {
    4 + s.len()
}

fn measure(cache: &Cache, interner: &Interner) -> usize {
    let mut size = MAGIC.len() + 4;
    for s in interner.strings() {
        size += str_size(s);
    }
    size += 4;
    for (path, file) in cache.iter() {
        size += str_size(path);
        size += 8 + 4 + 8; // stamp: secs, nanos, size
        size += 4;
        for anchor in &file.anchors {
            size += str_size(&anchor.name) + str_size(&anchor.kind) + 4 + str_size(&anchor.signature) + str_size(&anchor.owner) + 4;
        }
        size += 4;
        for call in &file.calls {
            size += 4 + 4 + if call.qualifier.is_some() { 5 } else { 1 };
        }
    }
    size
}

pub fn save(root: &Path, cache: &Cache, interner: &Interner) {
    let mut writer = Writer::with_capacity(measure(cache, interner));
    writer.buf.extend_from_slice(MAGIC);
    let strings = interner.strings();
    writer.u32(strings.len() as u32);
    for s in strings {
        writer.str(s);
    }
    writer.u32(cache.len() as u32);
    for (path, file) in cache.iter() {
        writer.str(path);
        writer.u64(file.stamp.secs);
        writer.u32(file.stamp.nanos);
        writer.u64(file.stamp.size);
        writer.u32(file.anchors.len() as u32);
        for anchor in &file.anchors {
            writer.str(&anchor.name);
            writer.str(&anchor.kind);
            writer.u32(anchor.line);
            writer.str(&anchor.signature);
            writer.str(&anchor.owner);
            writer.u32(u32::from(anchor.has_self));
        }
        writer.u32(file.calls.len() as u32);
        for call in &file.calls {
            let method = if call.flags & METHOD != 0 { METHOD_BIT } else { 0 };
            writer.u32(call.caller_index | method);
            writer.u32(call.name);
            writer.opt_u32(call.qualifier);
        }
    }
    let path = cache_path(root);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&path, &writer.buf);
}
