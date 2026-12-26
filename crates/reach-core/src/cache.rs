//! Local best-effort page cache under `<state_root>/cache/pages/<sha256>.json`.

use crate::{state, ReachError, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default TTL (10 minutes).
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(600);
/// Max single entry size (1 MiB).
const MAX_ENTRY_BYTES: u64 = 1024 * 1024;
/// Total cache size budget (50 MiB).
const MAX_CACHE_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedPage {
    pub version: u32,
    pub url: String,
    pub backend: String,
    pub fetched_at: String,
    pub fetched_epoch: f64,
    pub content_sha256: String,
    pub items: Vec<Value>,
}

impl CachedPage {
    /// Age of this entry in whole seconds relative to `now`.
    pub fn age_seconds(&self, now_epoch: f64) -> u64 {
        (now_epoch - self.fetched_epoch).max(0.0) as u64
    }
}

pub fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Deterministic SHA-256 fingerprint over the text bodies of `items`.
pub fn items_content_sha256(items: &[Value]) -> String {
    let mut hasher = Sha256::new();
    for item in items {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            hasher.update(text.as_bytes());
            hasher.update(b"\n");
        }
    }
    format!("{:x}", hasher.finalize())
}

#[derive(Clone, Debug)]
pub struct PageCache {
    dir: PathBuf,
}

impl PageCache {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            dir: root.into().join("cache").join("pages"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn entry_path(&self, url: &str) -> PathBuf {
        self.dir
            .join(format!("{}.json", sha256_hex(url.as_bytes())))
    }

    /// Return a fresh entry within `max_age`, or `None` on miss/expiry/error.
    pub fn get(&self, url: &str, max_age: Duration) -> Option<CachedPage> {
        if max_age.is_zero() {
            return None;
        }
        let path = self.entry_path(url);
        let raw = state::read_private(&path, MAX_ENTRY_BYTES).ok()?;
        let entry: CachedPage = serde_json::from_str(&raw).ok()?;
        if entry.version != 1 || entry.url != url {
            return None;
        }
        let age = (now_epoch() - entry.fetched_epoch).max(0.0);
        if age > max_age.as_secs_f64() {
            return None;
        }
        Some(entry)
    }

    /// Store items atomically; entries over `MAX_ENTRY_BYTES` are skipped.
    pub fn put(&self, url: &str, backend: &str, items: &[Value]) -> Result<CachedPage> {
        let entry = CachedPage {
            version: 1,
            url: url.to_string(),
            backend: backend.to_string(),
            fetched_at: Utc::now().to_rfc3339(),
            fetched_epoch: now_epoch(),
            content_sha256: items_content_sha256(items),
            items: items.to_vec(),
        };
        let bytes = serde_json::to_vec(&entry)
            .map_err(|e| ReachError::new("UPSTREAM_BROKEN", e.to_string()))?;
        if bytes.len() as u64 > MAX_ENTRY_BYTES {
            return Ok(entry);
        }
        state::private_dir(&self.dir)?;
        state::atomic_write(&self.entry_path(url), &bytes)?;
        let _ = self.prune(MAX_CACHE_BYTES);
        Ok(entry)
    }

    /// Evict oldest entries until total size fits `budget`.
    fn prune(&self, budget: u64) -> Result<()> {
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total: u64 = 0;
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Ok(());
        };
        for item in entries.flatten() {
            let path = item.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if !meta.file_type().is_file() {
                    continue;
                }
                let size = meta.len();
                let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                total = total.saturating_add(size);
                files.push((path, size, modified));
            }
        }
        if total <= budget {
            return Ok(());
        }
        files.sort_by_key(|(_, _, modified)| *modified);
        for (path, size, _) in files {
            if total <= budget {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn miss_put_hit_and_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let cache = PageCache::new(dir.path());
        let url = "https://example.com/article";
        assert!(cache.get(url, DEFAULT_MAX_AGE).is_none());

        let items = vec![json!({"url": url, "title": "Example", "text": "Hello world"})];
        let saved = cache.put(url, "jina", &items).unwrap();
        assert_eq!(saved.content_sha256, sha256_hex(b"Hello world\n"));

        let hit = cache.get(url, DEFAULT_MAX_AGE).expect("expected cache hit");
        assert_eq!(hit.backend, "jina");
        assert_eq!(hit.content_sha256, saved.content_sha256);
        assert_eq!(hit.items.len(), 1);

        // Zero max_age bypasses the cache.
        assert!(cache.get(url, Duration::ZERO).is_none());

        // Expired entry returns None.
        let mut stale = hit;
        stale.fetched_epoch = now_epoch() - 120.0;
        let bytes = serde_json::to_vec(&stale).unwrap();
        state::atomic_write(&cache.entry_path(url), &bytes).unwrap();
        assert!(cache.get(url, Duration::from_secs(60)).is_none());
    }

    #[test]
    fn prune_removes_oldest_entries_over_budget() {
        let dir = tempfile::tempdir().unwrap();
        let cache = PageCache::new(dir.path());
        let text = "a".repeat(400);
        let first = cache
            .put("https://example.com/1", "jina", &[json!({"text": text})])
            .unwrap();
        let first_path = cache.entry_path("https://example.com/1");
        let older = SystemTime::now() - Duration::from_secs(60);
        fs::OpenOptions::new()
            .write(true)
            .open(&first_path)
            .unwrap()
            .set_modified(older)
            .unwrap();
        let _second = cache
            .put("https://example.com/2", "jina", &[json!({"text": text})])
            .unwrap();
        assert!(!first.content_sha256.is_empty());
        let first_size = fs::metadata(&first_path).unwrap().len();
        cache.prune(first_size).unwrap();
        assert!(cache
            .get("https://example.com/1", DEFAULT_MAX_AGE)
            .is_none());
        assert!(cache
            .get("https://example.com/2", DEFAULT_MAX_AGE)
            .is_some());
    }
}
