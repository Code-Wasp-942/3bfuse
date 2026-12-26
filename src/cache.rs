use crate::blackboard::{BlackboardClient, RemoteFileHead};
use crate::config::AppPaths;
use anyhow::Context as _;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheStats {
    pub metadata_entries: u64,
    pub head_entries: u64,
    pub blob_count: u64,
    pub blob_bytes: u64,
}

pub struct CacheStore {
    db: Mutex<Connection>,
    blobs_dir: PathBuf,
    max_disk_bytes: u64,
    inflight_downloads: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    inflight_heads: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl CacheStore {
    pub fn open(paths: &AppPaths, max_disk_cache_mb: u64) -> anyhow::Result<Self> {
        paths.ensure_dirs()?;
        let db_path = paths.metadata_db();
        let conn = Connection::open(&db_path)
            .with_context(|| format!("open SQLite cache {}", db_path.display()))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            CREATE TABLE IF NOT EXISTS kv_cache (
                cache_key TEXT PRIMARY KEY,
                payload TEXT NOT NULL,
                fetched_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS remote_head (
                url TEXT PRIMARY KEY,
                size INTEGER,
                mtime INTEGER,
                fetched_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS blobs (
                url TEXT PRIMARY KEY,
                sha256 TEXT NOT NULL,
                size INTEGER NOT NULL,
                last_accessed INTEGER NOT NULL
            );
            ",
        )
        .context("initialize SQLite schema")?;

        Ok(Self {
            db: Mutex::new(conn),
            blobs_dir: paths.blobs_dir(),
            max_disk_bytes: max_disk_cache_mb.saturating_mul(1024 * 1024),
            inflight_downloads: Mutex::new(HashMap::new()),
            inflight_heads: Mutex::new(HashMap::new()),
        })
    }

    pub fn get_json<T: DeserializeOwned>(&self, key: &str, ttl_secs: u64) -> Option<T> {
        let now = now_unix();
        let db = self.db.lock();
        let row: Option<(String, i64)> = db
            .query_row(
                "SELECT payload, fetched_at FROM kv_cache WHERE cache_key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (payload, fetched_at) = row?;
        if now.saturating_sub(fetched_at) > ttl_secs as i64 {
            return None;
        }
        serde_json::from_str(&payload).ok()
    }

    /// Return stale cached JSON if live network fetch fails (offline resilience).
    pub fn get_json_stale<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let db = self.db.lock();
        let payload: Option<String> = db
            .query_row(
                "SELECT payload FROM kv_cache WHERE cache_key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        serde_json::from_str(&payload?).ok()
    }

    pub fn put_json<T: Serialize>(&self, key: &str, value: &T) {
        let Ok(payload) = serde_json::to_string(value) else {
            return;
        };
        let now = now_unix();
        let db = self.db.lock();
        let _ = db.execute(
            "INSERT INTO kv_cache (cache_key, payload, fetched_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(cache_key) DO UPDATE SET payload = excluded.payload, fetched_at = excluded.fetched_at",
            params![key, payload, now],
        );
    }

    pub fn invalidate_all_metadata(&self) -> anyhow::Result<()> {
        let db = self.db.lock();
        db.execute("DELETE FROM kv_cache", [])?;
        db.execute("DELETE FROM remote_head", [])?;
        Ok(())
    }

    pub fn invalidate_course_metadata(&self, course_id: &str) -> anyhow::Result<()> {
        let db = self.db.lock();
        let pattern = format!("%:{course_id}%");
        db.execute("DELETE FROM kv_cache WHERE cache_key LIKE ?1", params![pattern])?;
        Ok(())
    }

    pub fn get_head(&self, url: &str, ttl_secs: u64) -> Option<RemoteFileHead> {
        let now = now_unix();
        let db = self.db.lock();
        let row: Option<(Option<i64>, Option<i64>, i64)> = db
            .query_row(
                "SELECT size, mtime, fetched_at FROM remote_head WHERE url = ?1",
                params![url],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (size, mtime, fetched_at) = row?;
        if now.saturating_sub(fetched_at) > ttl_secs as i64 {
            return None;
        }
        Some(RemoteFileHead {
            size: size.map(|v| v as u64),
            mtime,
        })
    }

    pub fn put_head(&self, url: &str, head: RemoteFileHead) {
        let now = now_unix();
        let db = self.db.lock();
        let _ = db.execute(
            "INSERT INTO remote_head (url, size, mtime, fetched_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(url) DO UPDATE SET
               size = COALESCE(excluded.size, remote_head.size),
               mtime = COALESCE(excluded.mtime, remote_head.mtime),
               fetched_at = excluded.fetched_at",
            params![url, head.size.map(|v| v as i64), head.mtime, now],
        );
    }

    /// Resolve file size/mtime with single-flight deduplication and SQLite caching.
    pub async fn resolve_head(
        &self,
        bb: &BlackboardClient,
        url: &str,
        ttl_secs: u64,
    ) -> RemoteFileHead {
        if let Some(hit) = self.get_head(url, ttl_secs) {
            return hit;
        }
        // Check if blob is already downloaded on disk — exact size is free.
        if let Some((_, size)) = self.lookup_blob(url) {
            return RemoteFileHead {
                size: Some(size),
                mtime: None,
            };
        }

        let lock = {
            let mut map = self.inflight_heads.lock();
            map.entry(url.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        if let Some(hit) = self.get_head(url, ttl_secs) {
            return hit;
        }

        match bb.probe_remote_file(url).await {
            Ok(head) => {
                self.put_head(url, head);
                head
            }
            Err(e) => {
                log::debug!("HEAD probe failed for {url}: {e}");
                RemoteFileHead {
                    size: None,
                    mtime: None,
                }
            }
        }
    }

    pub fn lookup_blob(&self, url: &str) -> Option<(PathBuf, u64)> {
        let db = self.db.lock();
        let row: Option<(String, i64)> = db
            .query_row(
                "SELECT sha256, size FROM blobs WHERE url = ?1",
                params![url],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (sha, size) = row?;
        let path = self.blobs_dir.join(&sha);
        if path.exists() {
            let now = now_unix();
            let _ = db.execute(
                "UPDATE blobs SET last_accessed = ?1 WHERE url = ?2",
                params![now, url],
            );
            Some((path, size as u64))
        } else {
            let _ = db.execute("DELETE FROM blobs WHERE url = ?1", params![url]);
            None
        }
    }

    /// Ensure the remote file is cached on local disk (single-flight deduplicated) and return its local path + exact byte size.
    pub async fn ensure_blob(
        &self,
        bb: &BlackboardClient,
        url: &str,
    ) -> anyhow::Result<(PathBuf, u64)> {
        if let Some(hit) = self.lookup_blob(url) {
            return Ok(hit);
        }

        let lock = {
            let mut map = self.inflight_downloads.lock();
            map.entry(url.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        if let Some(hit) = self.lookup_blob(url) {
            return Ok(hit);
        }

        let sha = sha256_hex(url);
        let final_path = self.blobs_dir.join(&sha);
        let tmp_path = self
            .blobs_dir
            .join(format!("{sha}.{}.tmp", std::process::id()));

        let size = match bb.download_to_path(url, &tmp_path).await {
            Ok(n) => n,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(e);
            }
        };

        tokio::fs::rename(&tmp_path, &final_path).await?;

        let now = now_unix();
        {
            let db = self.db.lock();
            let _ = db.execute(
                "INSERT INTO blobs (url, sha256, size, last_accessed) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(url) DO UPDATE SET sha256 = excluded.sha256, size = excluded.size, last_accessed = excluded.last_accessed",
                params![url, sha, size as i64, now],
            );
            let _ = db.execute(
                "INSERT INTO remote_head (url, size, mtime, fetched_at) VALUES (?1, ?2, NULL, ?3)
                 ON CONFLICT(url) DO UPDATE SET size = excluded.size, fetched_at = excluded.fetched_at",
                params![url, size as i64, now],
            );
        }

        self.evict_lru_if_needed(url);
        Ok((final_path, size))
    }

    fn evict_lru_if_needed(&self, protect_url: &str) {
        if self.max_disk_bytes == 0 {
            return;
        }
        let db = self.db.lock();
        let total: i64 = db
            .query_row("SELECT COALESCE(SUM(size), 0) FROM blobs", [], |r| r.get(0))
            .unwrap_or(0);
        if (total as u64) <= self.max_disk_bytes {
            return;
        }

        let mut stmt = match db.prepare(
            "SELECT url, sha256, size FROM blobs WHERE url != ?1 ORDER BY last_accessed ASC",
        ) {
            Ok(s) => s,
            Err(_) => return,
        };
        let rows: Vec<(String, String, i64)> = stmt
            .query_map(params![protect_url], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        let mut remaining = total as u64;
        for (url, sha, size) in rows {
            if remaining <= self.max_disk_bytes {
                break;
            }
            let path = self.blobs_dir.join(&sha);
            let _ = std::fs::remove_file(path);
            let _ = db.execute("DELETE FROM blobs WHERE url = ?1", params![url]);
            remaining = remaining.saturating_sub(size as u64);
        }
    }

    pub fn stats(&self) -> CacheStats {
        let db = self.db.lock();
        let metadata_entries: i64 = db
            .query_row("SELECT COUNT(*) FROM kv_cache", [], |r| r.get(0))
            .unwrap_or(0);
        let head_entries: i64 = db
            .query_row("SELECT COUNT(*) FROM remote_head", [], |r| r.get(0))
            .unwrap_or(0);
        let blob_count: i64 = db
            .query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))
            .unwrap_or(0);
        let blob_bytes: i64 = db
            .query_row("SELECT COALESCE(SUM(size), 0) FROM blobs", [], |r| r.get(0))
            .unwrap_or(0);
        CacheStats {
            metadata_entries: metadata_entries as u64,
            head_entries: head_entries as u64,
            blob_count: blob_count as u64,
            blob_bytes: blob_bytes as u64,
        }
    }

    pub fn clear_all(&self) -> anyhow::Result<()> {
        let db = self.db.lock();
        db.execute("DELETE FROM kv_cache", [])?;
        db.execute("DELETE FROM remote_head", [])?;
        db.execute("DELETE FROM blobs", [])?;
        drop(db);

        if self.blobs_dir.exists() {
            for entry in std::fs::read_dir(&self.blobs_dir)? {
                let entry = entry?;
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_and_head_roundtrip() {
        let dir = std::env::temp_dir().join(format!("3bfuse-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = AppPaths {
            config_dir: dir.join("cfg"),
            cache_dir: dir.join("cache"),
        };
        let store = CacheStore::open(&paths, 10).unwrap();
        store.put_json("k1", &vec!["a", "b"]);
        let got: Option<Vec<String>> = store.get_json("k1", 60);
        assert_eq!(got, Some(vec!["a".to_string(), "b".to_string()]));

        store.put_head(
            "https://example.com/a.pdf",
            RemoteFileHead {
                size: Some(4096),
                mtime: Some(1_700_000_000),
            },
        );
        let head = store.get_head("https://example.com/a.pdf", 60).unwrap();
        assert_eq!(head.size, Some(4096));
        assert_eq!(head.mtime, Some(1_700_000_000));

        store.invalidate_all_metadata().unwrap();
        assert!(store.get_json::<Vec<String>>("k1", 60).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
