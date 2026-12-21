// The on-disk reverse-by-name call index: "every raw call site that mentions this name,
// anywhere in the repo" -- the one lookup direction (needed for `callers_of`) that can't be
// served from a single file's own data, so it has to aggregate across the whole repo.
//
// Building it touches every call once (unavoidable -- the same reason a cold `cargo build`
// touches every source file once), but only ever holds small, distinct-name-sized bookkeeping
// in memory while doing so: a count and a write cursor per distinct name, not a second copy of
// every call. The actual (potentially huge) grouped data goes straight to disk via `pwrite`,
// one record at a time, at the position its own counting pass already computed. A query later
// reads back only the one name's own slice via a single seek+read, never the rest of the file.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

const MAGIC: &[u8; 4] = b"RGX1";
const RECORD_SIZE: u64 = 8; // u32 caller_idx (global symbol index) + u32 qualifier_id (u32::MAX = none)
const NONE_SENTINEL: u32 = u32::MAX;

pub struct RevIndex {
    offsets: HashMap<u32, (u64, u32)>, // name_id -> (first record index, record count)
    data_start: u64,                   // byte offset in the file where the record blob begins
    file: Option<File>,                // None if the index is empty (nothing to read)
}

fn index_path(root: &Path) -> std::path::PathBuf {
    root.join(".rattlegraph").join("revindex.bin")
}

impl RevIndex {
    pub fn empty() -> RevIndex {
        RevIndex { offsets: HashMap::new(), data_start: 0, file: None }
    }

    /// Loads just the header (one entry per distinct name, not per call) -- cheap regardless of
    /// how many calls the repo has.
    pub fn load(root: &Path) -> RevIndex {
        let path = index_path(root);
        let mut file = match File::open(&path) {
            Ok(f) => f,
            Err(_) => return RevIndex::empty(),
        };
        let mut magic = [0u8; 4];
        if file.read_exact(&mut magic).is_err() || &magic != MAGIC {
            return RevIndex::empty();
        }
        let mut count_bytes = [0u8; 4];
        if file.read_exact(&mut count_bytes).is_err() {
            return RevIndex::empty();
        }
        let entry_count = u32::from_le_bytes(count_bytes) as usize;
        let mut offsets = HashMap::with_capacity(entry_count);
        let mut buf = [0u8; 16];
        for _ in 0..entry_count {
            if file.read_exact(&mut buf).is_err() {
                return RevIndex::empty();
            }
            let name_id = u32::from_le_bytes(buf[0..4].try_into().unwrap());
            let start = u64::from_le_bytes(buf[4..12].try_into().unwrap());
            let count = u32::from_le_bytes(buf[12..16].try_into().unwrap());
            offsets.insert(name_id, (start, count));
        }
        let data_start = 4 + 4 + (entry_count as u64) * 16;
        RevIndex { offsets, data_start, file: Some(file) }
    }

    /// Every raw (caller_idx, qualifier_id) call site that mentions `name_id` anywhere in the
    /// repo -- one seek + one bounded read, never the rest of the index.
    pub fn lookup(&self, name_id: u32) -> Vec<(usize, Option<u32>)> {
        let (start, count) = match self.offsets.get(&name_id) {
            Some(&v) => v,
            None => return Vec::new(),
        };
        let file = match &self.file {
            Some(f) => f,
            None => return Vec::new(),
        };
        let mut buf = vec![0u8; count as usize * RECORD_SIZE as usize];
        let pos = self.data_start + start * RECORD_SIZE;
        if file.read_exact_at(&mut buf, pos).is_err() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count as usize);
        for chunk in buf.chunks_exact(RECORD_SIZE as usize) {
            let caller_idx = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let qualifier_id = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            let qualifier = if qualifier_id == NONE_SENTINEL { None } else { Some(qualifier_id) };
            out.push((caller_idx as usize, qualifier));
        }
        out
    }

    /// Builds the index fresh. `make_calls` is called twice, each time producing a fresh
    /// iterator of (name_id, global_caller_idx, qualifier_id) triples over the same underlying
    /// data (once to count, once to write) -- a factory closure rather than a `Clone` iterator,
    /// so the caller never has to collect calls into a Vec first. Peak memory here is the
    /// distinct-name-sized bookkeeping, not a second copy of every call.
    pub fn build<F, I>(root: &Path, make_calls: F) -> RevIndex
    where
        F: Fn() -> I,
        I: Iterator<Item = (u32, u32, Option<u32>)>,
    {
        let mut counts: HashMap<u32, u32> = HashMap::new();
        for (name_id, _, _) in make_calls() {
            *counts.entry(name_id).or_insert(0) += 1;
        }

        let mut offsets: HashMap<u32, (u64, u32)> = HashMap::with_capacity(counts.len());
        let mut next_record: u64 = 0;
        for (&name_id, &count) in counts.iter() {
            offsets.insert(name_id, (next_record, count));
            next_record += count as u64;
        }
        let total_records = next_record;

        let path = index_path(root);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut header = Vec::with_capacity(8 + offsets.len() * 16);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&(offsets.len() as u32).to_le_bytes());
        for (&name_id, &(start, count)) in offsets.iter() {
            header.extend_from_slice(&name_id.to_le_bytes());
            header.extend_from_slice(&start.to_le_bytes());
            header.extend_from_slice(&count.to_le_bytes());
        }
        let data_start = header.len() as u64;

        // Read+write, not `File::create`'s write-only handle: `RevIndex::build` hands this same
        // handle back for immediate reads within the same process (a cold build followed by a
        // query in one invocation), not just for the write pass here.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create revindex file");
        file.set_len(data_start + total_records * RECORD_SIZE).ok();
        {
            let mut w = &file;
            let _ = w.write_all(&header);
        }

        // Assembled in one bounded buffer (8 bytes/record -- ~95MB even at ~12M calls) and
        // written with a single syscall, instead of one `pwrite` per record: at repo scale, that
        // was millions of individual syscalls, dwarfing the actual parsing/scanning work in
        // system time. The records themselves are tiny; it's the syscall count that was costly,
        // not the data volume.
        let mut data = vec![0u8; (total_records * RECORD_SIZE) as usize];
        let mut cursor: HashMap<u32, u32> = HashMap::with_capacity(offsets.len());
        for (name_id, caller_idx, qualifier_id) in make_calls() {
            let (start, _) = offsets[&name_id];
            let slot = cursor.entry(name_id).or_insert(0);
            let record_idx = start + *slot as u64;
            *slot += 1;
            let byte_pos = (record_idx * RECORD_SIZE) as usize;
            data[byte_pos..byte_pos + 4].copy_from_slice(&caller_idx.to_le_bytes());
            data[byte_pos + 4..byte_pos + 8].copy_from_slice(&qualifier_id.unwrap_or(NONE_SENTINEL).to_le_bytes());
        }
        let _ = file.write_at(&data, data_start);

        RevIndex { offsets, data_start, file: Some(file) }
    }
}
