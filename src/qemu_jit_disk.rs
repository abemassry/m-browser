//! Compiled translation blocks kept on disk, from one QEMU run to the next.
//!
//! A resumed QEMU (a web tab, say) starts with no compiled code: every TB
//! of the guest's programs is interpreted until it has run QEMU_JIT_HOT
//! (5000) times, then compiled by Cranelift (about 1 ms each), as if the
//! programs had just started. Yet the TBs are the same as last time: the
//! same guest code translates to the same wasm bytes. This cache keeps the
//! machine code Cranelift made for each TB in a pack file, so that the next
//! QEMU that meets a TB loads it in microseconds, and as soon as QEMU asks
//! for it: QEMU already asks "is this TB compiled anywhere?" after
//! QEMU_JIT_WARM (50) runs (`wasi_jit_load_cached`).
//!
//! ```text
//! ~/.cache/m-browser/tb-<engine hash>.pack
//!   "MBTBPACK" version u32 (2)
//!   record*: "TBB2" | TB count n u32 | merged u8 + 3 zero bytes
//!            | code length u32 | n x (key hash u64, key length u32)
//!            | the n keys (the TBs' wasm bytes) | code (a serialized
//!            Module) | CRC32 of all before it
//! ```
//!
//! A record is one compiled module. TBs are compiled in batches, merged
//! into one module (qemu_jit_merge.rs), and stored as one record: TB k of a
//! merged record is the module's export `t<k>`; an unmerged record holds one
//! TB, exported as `start`. Loading a TB loads its whole batch, whose other
//! TBs a resumed guest is likely to need soon.
//!
//! The file name carries the engine's compatibility hash: another wasmtime
//! or other settings get another pack. Only the record headers are read at
//! start; a hit reads its record, checks the CRC and that the stored wasm
//! bytes are exactly the TB's (so a hash collision cannot run the wrong
//! code), and deserializes the module. The compiler threads append what they
//! compile, until the pack reaches its size limit. A pack of another version
//! is started afresh.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::hash::Hasher;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use wasmtime::{Engine, Module};

const FILE_MAGIC: &[u8; 8] = b"MBTBPACK";
const FILE_VERSION: u32 = 2;
const RECORD_MAGIC: &[u8; 4] = b"TBB2";
/// Record header: magic, TB count, merged flag (and padding), code length.
const HEADER_LEN: usize = 4 + 4 + 4 + 4;
/// Per TB in a record: key hash, key length.
const ENTRY_LEN: usize = 8 + 4;

/// The default size limit of the pack, in MiB (QEMU_JIT_DISK_CACHE_MB).
const DEFAULT_LIMIT_MB: u64 = 1024;

/// The compiled TBs on disk: one per process and engine configuration,
/// shared by every QEMU in it.
pub struct DiskCache {
    path: PathBuf,
    /// The pack, for reading records and appending new ones.
    file: Mutex<File>,
    /// Key hash -> (offset of the record, the TB's position in it).
    index: Mutex<HashMap<u64, (u64, u32), rustc_hash::FxBuildHasher>>,
    size: AtomicU64,
    limit: u64,
    pub hits: AtomicU64,
    pub stored: AtomicU64,
    pub load_ns: AtomicU64,
}

/// A record loaded from the pack: a compiled module and the TBs in it.
pub struct LoadedBatch {
    pub module: Module,
    /// The TBs' wasm bytes, in export order.
    pub keys: Vec<std::sync::Arc<[u8]>>,
    /// Merged: TB k is export `t<k>`; otherwise one TB, export `start`.
    pub merged: bool,
    /// The position of the requested TB in `keys`.
    pub index: u32,
}

/// The hash of a TB's wasm bytes: the index's key.
fn key_hash(key: &[u8]) -> u64 {
    let mut hasher = rustc_hash::FxHasher::default();
    hasher.write(key);
    hasher.write_usize(key.len());
    hasher.finish()
}

impl DiskCache {
    /// The cache for TBs compiled by `engine`, opened once per process;
    /// `None` with QEMU_JIT_DISK_CACHE=off or if the pack cannot be opened.
    /// `optimized`: the TBs are compiled with optimizations (QEMU_JIT_OPT);
    /// they get a pack of their own, because the engine's compatibility
    /// hash does not include the optimization level.
    pub fn shared(engine: &Engine, optimized: bool) -> Option<Arc<DiskCache>> {
        static CACHES: OnceLock<Mutex<HashMap<(u64, bool), Option<Arc<DiskCache>>>>> = OnceLock::new();
        if std::env::var("QEMU_JIT_DISK_CACHE").as_deref() == Ok("off") {
            return None;
        }
        let mut engine_hash = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&engine.precompile_compatibility_hash(), &mut engine_hash);
        let engine_hash = engine_hash.finish();
        let mut caches = CACHES.get_or_init(Default::default).lock().unwrap();
        caches
            .entry((engine_hash, optimized))
            .or_insert_with(|| {
                let tier = if optimized { "-speed" } else { "" };
                let path = crate::wasm::cache_dir().join(format!("tb-{engine_hash:016x}{tier}.pack"));
                match DiskCache::open(path.clone()) {
                    Ok(cache) => Some(Arc::new(cache)),
                    Err(e) => {
                        eprintln!("[qemu-jit] no compiled-TB cache on disk ({}: {e})", path.display());
                        None
                    }
                }
            })
            .clone()
    }

    fn open(path: PathBuf) -> std::io::Result<DiskCache> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new().read(true).append(true).create(true).open(&path)?;
        let len = file.metadata()?.len();
        let mut index = HashMap::default();
        let mut end = 0u64;
        let mut fresh = len == 0;
        if !fresh {
            let mut reader = std::io::BufReader::new(File::open(&path)?);
            let mut head = [0u8; 12];
            reader.read_exact(&mut head)?;
            if &head[..8] != FILE_MAGIC || u32::from_le_bytes(head[8..].try_into().unwrap()) != FILE_VERSION {
                eprintln!("[qemu-jit] compiled-TB cache: {} is of another version; starting it afresh", path.display());
                fresh = true;
            } else {
                end = 12;
                // Index the records; stop at the first incomplete one (a run
                // that ended while writing), which is cut off below.
                let mut header = [0u8; HEADER_LEN];
                while end + HEADER_LEN as u64 <= len {
                    if reader.read_exact(&mut header).is_err() || &header[..4] != RECORD_MAGIC {
                        break;
                    }
                    let count = u32::from_le_bytes(header[4..8].try_into().unwrap());
                    let code_len = u32::from_le_bytes(header[12..16].try_into().unwrap());
                    let mut entries = vec![0u8; count as usize * ENTRY_LEN];
                    if reader.read_exact(&mut entries).is_err() {
                        break;
                    }
                    let keys_len: u64 = entries
                        .chunks(ENTRY_LEN)
                        .map(|e| u64::from(u32::from_le_bytes(e[8..12].try_into().unwrap())))
                        .sum();
                    let total = (HEADER_LEN + entries.len()) as u64 + keys_len + u64::from(code_len) + 4;
                    if end + total > len {
                        break;
                    }
                    for (k, e) in entries.chunks(ENTRY_LEN).enumerate() {
                        let hash = u64::from_le_bytes(e[..8].try_into().unwrap());
                        index.entry(hash).or_insert((end, k as u32));
                    }
                    reader.seek_relative((keys_len + u64::from(code_len) + 4) as i64)?;
                    end += total;
                }
                if end < len {
                    eprintln!("[qemu-jit] compiled-TB cache: cutting off an incomplete record at {end}");
                    file.set_len(end)?;
                }
            }
        }
        if fresh {
            file.set_len(0)?;
            let mut head = FILE_MAGIC.to_vec();
            head.extend_from_slice(&FILE_VERSION.to_le_bytes());
            file.write_all(&head)?;
            end = head.len() as u64;
        }
        let limit = std::env::var("QEMU_JIT_DISK_CACHE_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_LIMIT_MB)
            << 20;
        eprintln!(
            "[qemu-jit] compiled-TB cache: {} TBs ({} MiB) in {}",
            index.len(),
            end >> 20,
            path.display()
        );
        Ok(DiskCache {
            path,
            file: Mutex::new(file),
            index: Mutex::new(index),
            size: AtomicU64::new(end),
            limit,
            hits: AtomicU64::new(0),
            stored: AtomicU64::new(0),
            load_ns: AtomicU64::new(0),
        })
    }

    /// The compiled batch holding the TB whose wasm bytes are `key`, if
    /// the cache has it.
    pub fn load(&self, engine: &Engine, key: &[u8]) -> Option<LoadedBatch> {
        let (offset, index) = *self.index.lock().unwrap().get(&key_hash(key))?;
        let started = Instant::now();
        let record = {
            let mut file = self.file.lock().unwrap();
            file.seek(SeekFrom::Start(offset)).ok()?;
            let mut header = [0u8; HEADER_LEN];
            file.read_exact(&mut header).ok()?;
            let count = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            let code_len = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
            let mut entries = vec![0u8; count * ENTRY_LEN];
            file.read_exact(&mut entries).ok()?;
            let keys_len: usize =
                entries.chunks(ENTRY_LEN).map(|e| u32::from_le_bytes(e[8..12].try_into().unwrap()) as usize).sum();
            let mut record = header.to_vec();
            record.extend_from_slice(&entries);
            let at = record.len();
            record.resize(at + keys_len + code_len + 4, 0);
            file.read_exact(&mut record[at..]).ok()?;
            record
        };
        let (body, crc) = record.split_at(record.len() - 4);
        if crc32fast::hash(body) != u32::from_le_bytes(crc.try_into().unwrap()) {
            return None;
        }
        let count = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
        let merged = body[8] != 0;
        let mut at = HEADER_LEN + count * ENTRY_LEN;
        let mut keys = Vec::with_capacity(count);
        for e in body[HEADER_LEN..at].chunks(ENTRY_LEN) {
            let len = u32::from_le_bytes(e[8..12].try_into().unwrap()) as usize;
            keys.push(std::sync::Arc::<[u8]>::from(&body[at..at + len]));
            at += len;
        }
        if keys.get(index as usize).map(|k| &k[..]) != Some(key) {
            return None;
        }
        // SAFETY: the code was written by `store_batch`, serialized for an
        // engine with the same compatibility hash (the file's name), and
        // its CRC checks; wasmtime checks that it suits `engine`.
        let module = unsafe { Module::deserialize(engine, &body[at..]) }.ok()?;
        self.hits.fetch_add(1, Ordering::Relaxed);
        self.load_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Some(LoadedBatch { module, keys, merged, index })
    }

    /// Keep a freshly compiled module holding the TBs `keys` (merged: TB k
    /// is export `t<k>`), unless the cache has them all or is full. `code`
    /// gives the serialized module, only called when it is needed.
    pub fn store_batch(&self, keys: &[&[u8]], merged: bool, code: impl FnOnce() -> Option<Vec<u8>>) {
        if keys.is_empty() || self.size.load(Ordering::Relaxed) >= self.limit {
            return;
        }
        if keys.iter().all(|k| self.index.lock().unwrap().contains_key(&key_hash(k))) {
            return;
        }
        let Some(code) = code() else { return };
        let keys_len: usize = keys.iter().map(|k| k.len()).sum();
        let mut record = Vec::with_capacity(HEADER_LEN + keys.len() * ENTRY_LEN + keys_len + code.len() + 4);
        record.extend_from_slice(RECORD_MAGIC);
        record.extend_from_slice(&(keys.len() as u32).to_le_bytes());
        record.extend_from_slice(&[merged as u8, 0, 0, 0]);
        record.extend_from_slice(&(code.len() as u32).to_le_bytes());
        for k in keys {
            record.extend_from_slice(&key_hash(k).to_le_bytes());
            record.extend_from_slice(&(k.len() as u32).to_le_bytes());
        }
        for k in keys {
            record.extend_from_slice(k);
        }
        record.extend_from_slice(&code);
        let crc = crc32fast::hash(&record);
        record.extend_from_slice(&crc.to_le_bytes());
        let mut file = self.file.lock().unwrap();
        let Ok(offset) = file.seek(SeekFrom::End(0)) else { return };
        if file.write_all(&record).is_err() {
            return;
        }
        drop(file);
        self.size.store(offset + record.len() as u64, Ordering::Relaxed);
        let mut index = self.index.lock().unwrap();
        for (k, key) in keys.iter().enumerate() {
            index.entry(key_hash(key)).or_insert((offset, k as u32));
        }
        drop(index);
        self.stored.fetch_add(keys.len() as u64, Ordering::Relaxed);
    }

    /// A line for the JIT statistics.
    pub fn report(&self) -> String {
        let hits = self.hits.load(Ordering::Relaxed);
        format!(
            "compiled-TB cache: {} batches loaded from disk ({:.0} us each), {} TBs stored, {} MiB in {}",
            hits,
            self.load_ns.load(Ordering::Relaxed) as f64 / 1e3 / hits.max(1) as f64,
            self.stored.load(Ordering::Relaxed),
            self.size.load(Ordering::Relaxed) >> 20,
            self.path.display()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saved_state::tests::TestDir;

    /// A TB-like module returning `value`.
    fn tb(value: i32) -> Vec<u8> {
        wat::parse_str(format!(
            r#"(module (import "env" "buffer" (memory 1)) (import "env" "table" (table 1 funcref))
                 (func (export "start") (param i32) (result i32) i32.const {value}))"#
        ))
        .unwrap()
    }

    fn run(engine: &Engine, module: &Module, export: &str) -> i32 {
        let mut store = wasmtime::Store::new(engine, ());
        let memory = wasmtime::Memory::new(&mut store, wasmtime::MemoryType::new(1, None)).unwrap();
        let table = wasmtime::Table::new(
            &mut store,
            wasmtime::TableType::new(wasmtime::RefType::FUNCREF, 1, None),
            wasmtime::Ref::Func(None),
        )
        .unwrap();
        let instance = wasmtime::Instance::new(&mut store, module, &[memory.into(), table.into()]).unwrap();
        let f = instance.get_typed_func::<i32, i32>(&mut store, export).unwrap();
        f.call(&mut store, 0).unwrap()
    }

    #[test]
    fn compiled_batches_survive_a_restart() {
        let dir = TestDir::new("tb-pack");
        let engine = Engine::default();
        let (a, b, c) = (tb(1), tb(2), tb(3));
        let merged = crate::qemu_jit_merge::merge(&[&a, &b]).unwrap();
        let path = dir.0.join("tb.pack");
        {
            let cache = DiskCache::open(path.clone()).unwrap();
            assert!(cache.load(&engine, &a).is_none());
            let module = Module::new(&engine, &merged).unwrap();
            cache.store_batch(&[&a, &b], true, || module.serialize().ok());
            assert!(cache.load(&engine, &c).is_none());
        }
        // A new process: the index is read from the file. Loading TB b
        // brings its batch, TB a included.
        let cache = DiskCache::open(path.clone()).unwrap();
        let batch = cache.load(&engine, &b).expect("loaded from disk");
        assert!(batch.merged);
        assert_eq!(batch.index, 1);
        assert_eq!(batch.keys.len(), 2);
        assert_eq!(&batch.keys[0][..], &a[..]);
        assert_eq!(run(&engine, &batch.module, "t1"), 2);
        assert_eq!(run(&engine, &batch.module, "t0"), 1);

        // A record cut short is dropped, and the pack goes on after it.
        drop(cache);
        let len = std::fs::metadata(&path).unwrap().len();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"TBB2\x01\x00").unwrap();
        drop(file);
        let cache = DiskCache::open(path.clone()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
        let single = Module::new(&engine, &c).unwrap();
        cache.store_batch(&[&c], false, || single.serialize().ok());
        drop(cache);
        let cache = DiskCache::open(path.clone()).unwrap();
        let batch = cache.load(&engine, &c).expect("unmerged TB");
        assert!(!batch.merged);
        assert_eq!(run(&engine, &batch.module, "start"), 3);
        assert!(cache.load(&engine, &a).is_some());

        // A pack of another version is started afresh.
        drop(cache);
        std::fs::write(&path, b"MBTBPACK\x01\x00\x00\x00TBC1").unwrap();
        let cache = DiskCache::open(path.clone()).unwrap();
        assert!(cache.load(&engine, &a).is_none());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 12);
    }
}
