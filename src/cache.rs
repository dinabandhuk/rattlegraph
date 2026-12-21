// A tiny hand-rolled binary cache format (no serde: Rattle has no crate registry to pull one
// from). Keyed by (relative path, mtime, size) per file so unchanged files are never re-parsed.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::parse::RawAnchor;

const MAGIC: &[u8; 4] = b"RGC1";

pub struct FileStamp {
    pub secs: u64,
    pub nanos: u32,
    pub size: u64,
}

pub struct CachedFile {
    pub stamp: FileStamp,
    pub anchors: Vec<RawAnchor>,
}

pub type Cache = HashMap<String, CachedFile>;

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Writer {
        Writer { buf: Vec::new() }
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
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }
    fn u32(&mut self) -> Option<u32> {
        let bytes = self.buf.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        let bytes = self.buf.get(self.pos..self.pos + 8)?;
        self.pos += 8;
        Some(u64::from_le_bytes(bytes.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let bytes = self.buf.get(self.pos..self.pos + len)?;
        self.pos += len;
        String::from_utf8(bytes.to_vec()).ok()
    }
}

pub fn cache_path(root: &Path) -> std::path::PathBuf {
    root.join(".rattlegraph").join("cache.bin")
}

pub fn load(root: &Path) -> Cache {
    let path = cache_path(root);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(_) => return Cache::new(),
    };
    load_bytes(&bytes).unwrap_or_else(Cache::new)
}

fn load_bytes(bytes: &[u8]) -> Option<Cache> {
    if bytes.len() < 4 || &bytes[0..4] != MAGIC {
        return None;
    }
    let mut reader = Reader::new(&bytes[4..]);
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
            anchors.push(RawAnchor { name, kind, line, signature });
        }
        cache.insert(
            path,
            CachedFile {
                stamp: FileStamp { secs, nanos, size },
                anchors,
            },
        );
    }
    Some(cache)
}

pub fn save(root: &Path, cache: &Cache) {
    let mut writer = Writer::new();
    writer.buf.extend_from_slice(MAGIC);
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
        }
    }
    let path = cache_path(root);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&path, &writer.buf);
}
