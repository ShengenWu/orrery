//! On-disk cache of adapter reads, so a cold engine does not re-read the same bars.
//!
//! A cached read is keyed by everything that decides its contents: the source's registry entry,
//! the adapter binary (path, size, mtime), the source's instrument list (symbols and date ranges,
//! so new data invalidates it) and the request itself. Files live in
//! `~/Library/Caches/quant-bench/reads/` as Arrow IPC; the oldest are removed past the size cap.

use anyhow::{Context, Result};
use arrow_array::RecordBatch;
use arrow_ipc::reader::FileReader;
use arrow_ipc::writer::FileWriter;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Default size cap; override with `QB_READ_CACHE_MAX_GB`.
const DEFAULT_MAX_BYTES: u64 = 8 << 30;
pub const CACHE_FORMAT_VERSION: u32 = 2;

pub struct ReadCache {
    dir: Option<PathBuf>,
    max_bytes: u64,
}

/// What a cached read stores besides the bars.
#[derive(serde::Serialize, serde::Deserialize)]
struct Meta {
    #[serde(default = "legacy_cache_version")]
    version: u32,
    warnings: usize,
}

fn legacy_cache_version() -> u32 {
    1
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CacheStats {
    pub path: String,
    pub files: usize,
    pub bytes: u64,
    pub max_bytes: u64,
}

impl ReadCache {
    /// Disabled when `QB_NO_READ_CACHE` is set or there is no cache directory.
    pub fn open() -> Self {
        let dir = if std::env::var_os("QB_NO_READ_CACHE").is_some() {
            None
        } else {
            std::env::var_os("QB_READ_CACHE_DIR")
                .map(PathBuf::from)
                .or_else(|| dirs::cache_dir().map(|d| d.join("quant-bench").join("reads")))
        };
        let max_bytes = std::env::var("QB_READ_CACHE_MAX_GB")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .map(|gb| (gb * (1u64 << 30) as f64) as u64)
            .unwrap_or(DEFAULT_MAX_BYTES);
        Self { dir, max_bytes }
    }

    pub fn at(dir: PathBuf, max_bytes: u64) -> Self {
        Self { dir: Some(dir), max_bytes }
    }

    /// Stable 128-bit key from the parts (two seeded hashes).
    pub fn key(parts: &[&[u8]]) -> String {
        let h = |seed: u64| {
            let mut s = DefaultHasher::new();
            seed.hash(&mut s);
            for p in parts {
                p.len().hash(&mut s);
                p.hash(&mut s);
            }
            s.finish()
        };
        format!("{:016x}{:016x}", h(0x9e37_79b9_7f4a_7c15), h(0xc2b2_ae3d_27d4_eb4f))
    }

    /// Fingerprint of a file: path, size and mtime (a rebuilt adapter gets a new key).
    pub fn file_stamp(path: &Path) -> Vec<u8> {
        let meta = fs::metadata(path).ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{}|{}|{}", path.display(), size, mtime).into_bytes()
    }

    fn paths(&self, key: &str) -> Option<(PathBuf, PathBuf)> {
        let d = self.dir.as_ref()?;
        Some((d.join(format!("{}.arrow", key)), d.join(format!("{}.json", key))))
    }

    /// Batches and warning count of a cached read, or `None` on a miss (or an unreadable file).
    pub fn get(&self, key: &str) -> Option<(Vec<RecordBatch>, usize)> {
        let (data, meta) = self.paths(key)?;
        let m: Meta = serde_json::from_slice(&fs::read(&meta).ok()?).ok()?;
        if m.version != CACHE_FORMAT_VERSION {
            let _ = fs::remove_file(&data);
            let _ = fs::remove_file(&meta);
            return None;
        }
        let file = fs::File::open(&data).ok()?;
        let reader = FileReader::try_new(file, None).ok()?;
        let batches: std::result::Result<Vec<RecordBatch>, _> = reader.collect();
        match batches {
            Ok(b) => {
                // Recently used files survive pruning.
                if let Ok(f) = fs::File::options().append(true).open(&data) {
                    let _ = f.set_modified(SystemTime::now());
                }
                Some((b, m.warnings))
            }
            Err(e) => {
                tracing::warn!("discarding unreadable cached read {}: {}", data.display(), e);
                let _ = fs::remove_file(&data);
                let _ = fs::remove_file(&meta);
                None
            }
        }
    }

    pub fn put(&self, key: &str, batches: &[RecordBatch], warnings: usize) -> Result<()> {
        let Some((data, meta)) = self.paths(key) else { return Ok(()) };
        let Some(first) = batches.first() else { return Ok(()) };
        let dir = data.parent().unwrap();
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let suffix = format!("tmp{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
        let tmp = data.with_extension(format!("arrow.{suffix}"));
        let tmp_meta = meta.with_extension(format!("json.{suffix}"));
        let write_result = (|| -> Result<()> {
            let file = fs::File::create(&tmp)?;
            let mut w = FileWriter::try_new(file, &first.schema())?;
            for b in batches {
                w.write(b)?;
            }
            w.finish()?;
            Ok(())
        })();
        if write_result.is_err() { let _ = fs::remove_file(&tmp); }
        write_result?;
        // Serialize only publication so two writers cannot leave the winning
        // Arrow file paired with the other writer's warning count.
        static PUBLISH: std::sync::Mutex<()> = std::sync::Mutex::new(());
        {
            let _publish = PUBLISH.lock().unwrap();
            fs::rename(&tmp, &data)?;
            fs::write(&tmp_meta, serde_json::to_vec(&Meta { version: CACHE_FORMAT_VERSION, warnings })?)?;
            fs::rename(&tmp_meta, &meta)?;
        }
        self.prune();
        Ok(())
    }

    fn entries(&self) -> Vec<(PathBuf, u64, SystemTime)> {
        let Some(d) = &self.dir else { return vec![] };
        let Ok(rd) = fs::read_dir(d) else { return vec![] };
        rd.filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map(|x| x == "arrow").unwrap_or(false))
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                Some((e.path(), m.len(), m.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
            })
            .collect()
    }

    /// Remove the least recently used reads until the cache fits the cap.
    fn prune(&self) {
        let mut list = self.entries();
        let mut total: u64 = list.iter().map(|e| e.1).sum();
        if total <= self.max_bytes {
            return;
        }
        list.sort_by_key(|e| e.2);
        for (path, size, _) in list {
            if total <= self.max_bytes {
                break;
            }
            let _ = fs::remove_file(&path);
            let _ = fs::remove_file(path.with_extension("json"));
            total = total.saturating_sub(size);
        }
    }

    pub fn stats(&self) -> CacheStats {
        let list = self.entries();
        CacheStats {
            path: self.dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default(),
            files: list.len(),
            bytes: list.iter().map(|e| e.1).sum(),
            max_bytes: self.max_bytes,
        }
    }

    pub fn clear(&self) -> Result<CacheStats> {
        for (path, _, _) in self.entries() {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_file(path.with_extension("json"));
        }
        Ok(self.stats())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{Float64Array, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use std::sync::Arc;

    fn batch(v: f64) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("symbol", DataType::Utf8, false), Field::new("close", DataType::Float64, true)]));
        RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(vec!["US:A", "US:B"])), Arc::new(Float64Array::from(vec![Some(v), None]))]).unwrap()
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("qb-read-cache-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn concurrent_put_same_key() {
        let dir = dir("parallel");
        let cache = ReadCache::at(dir.clone(), 1 << 30);
        let key = ReadCache::key(&[b"same"]);
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let put = |n| {
                start.wait();
                cache.put(&key, &[batch(n as f64), batch(2.0)], n).unwrap();
            };
            let a = scope.spawn(move || put(1));
            put(3);
            a.join().unwrap();
        });
        let (batches, warnings) = cache.get(&key).unwrap();
        assert!(matches!(warnings, 1 | 3));
        assert_eq!(batches, [batch(warnings as f64), batch(2.0)]);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn round_trip_and_miss() {
        let d = dir("rt");
        let c = ReadCache::at(d.clone(), 1 << 30);
        let k = ReadCache::key(&[b"source", b"req"]);
        assert!(c.get(&k).is_none());
        c.put(&k, &[batch(1.0), batch(2.0)], 3).unwrap();
        let (b, w) = c.get(&k).unwrap();
        assert_eq!(w, 3);
        assert_eq!(b.len(), 2);
        assert_eq!(b[1], batch(2.0), "bars and nulls survive the round trip");
        assert_ne!(k, ReadCache::key(&[b"source", b"req2"]));
        assert_ne!(ReadCache::key(&[b"ab", b"c"]), ReadCache::key(&[b"a", b"bc"]), "part boundaries count");
        assert_eq!(c.clear().unwrap().files, 0);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn prunes_oldest_past_cap() {
        let d = dir("prune");
        let probe = ReadCache::at(d.clone(), u64::MAX);
        probe.put("probe", &[batch(0.0)], 0).unwrap();
        let one = probe.stats().bytes;
        probe.clear().unwrap();

        let c = ReadCache::at(d.clone(), one * 2);
        for (i, k) in ["a", "b", "c"].iter().enumerate() {
            c.put(k, &[batch(i as f64)], 0).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(c.get("a").is_none(), "oldest read is pruned");
        assert!(c.get("b").is_some() && c.get("c").is_some());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn removes_legacy_cache_entries() {
        let d = dir("legacy");
        let cache = ReadCache::at(d.clone(), 1 << 20);
        for (key, metadata) in [
            ("unversioned", r#"{"warnings":3}"#),
            ("v1", r#"{"version":1,"warnings":3}"#),
        ] {
            cache.put(key, &[batch(1.0)], 3).unwrap();
            let data = d.join(format!("{key}.arrow"));
            let meta = d.join(format!("{key}.json"));
            assert!(data.is_file());
            fs::write(&meta, metadata).unwrap();

            assert!(cache.get(key).is_none(), "legacy entry {key} was read");
            assert!(!data.exists(), "legacy data {key} was left behind");
            assert!(!meta.exists(), "legacy metadata {key} was left behind");
        }
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn v2_round_trip_preserves_categorical_values() {
        use arrow_array::ArrayRef;

        let d = dir("categories");
        let cache = ReadCache::at(d.clone(), 1 << 20);
        let bars = RecordBatch::try_from_iter([
            (
                "symbol",
                Arc::new(StringArray::from(vec!["US:A", "US:B", "US:C"])) as ArrayRef,
            ),
            (
                "close",
                Arc::new(Float64Array::from(vec![1.0, 2.0, 3.0])) as ArrayRef,
            ),
            (
                "sector",
                Arc::new(StringArray::from(vec![Some("Tech"), None, Some("")])) as ArrayRef,
            ),
        ])
        .unwrap();
        cache
            .put("categories", std::slice::from_ref(&bars), 4)
            .unwrap();

        let meta: serde_json::Value =
            serde_json::from_slice(&fs::read(d.join("categories.json")).unwrap()).unwrap();
        assert_eq!(meta, serde_json::json!({"version": 2, "warnings": 4}));
        let (cached, warnings) = cache.get("categories").unwrap();
        assert_eq!(warnings, 4);
        assert_eq!(cached, vec![bars]);
        fs::remove_dir_all(d).unwrap();
    }
}
